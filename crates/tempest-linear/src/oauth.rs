//! "Connect with Linear": OAuth 2 authorization code with PKCE.
//!
//! [`SignIn::start`] listens on this Mac's loopback at [`REDIRECT_PORT`] and
//! gives the address to open in the browser. Once the person approves,
//! Linear sends the browser to [`redirect_uri`], [`SignIn::finish`] takes the
//! code from that request, checks `state`, and exchanges the code for tokens.
//! PKCE stands in for a client secret, so none is shipped: the client ID is
//! public, and a code is worth nothing without the verifier this process
//! made.
//!
//! Linear's tokens last 24 hours and its refresh tokens 30 days, and every
//! refresh returns a new pair ([`refresh`]); see [`crate::credentials`] for
//! how a sign-in is kept fresh.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use tempest_core::config::IssueTracker::Linear;

use crate::credentials::{Credentials, now_secs};
use crate::http::{self, Endpoints};
use crate::{Error, Result};
use tempest_core::redact::redact_sent_in_form;

/// Tempest's OAuth application in Linear (public: any workspace can connect).
pub const CLIENT_ID: &str = "6162318cffe176b2aaded884367cfaee";

/// The loopback port Linear sends the browser back to. It is registered with
/// the application, so it cannot move.
pub const REDIRECT_PORT: u16 = 47821;

/// The path Linear sends the browser back to.
pub const REDIRECT_PATH: &str = "/oauth/linear/callback";

/// What Tempest asks to do: read issues, teams and workflow states, and
/// update issue statuses when creating or archiving worktrees.
pub const SCOPES: &str = "read,write";

/// How long the browser has to come back.
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The redirect address registered with the application.
pub fn redirect_uri() -> String {
    redirect_uri_on(REDIRECT_PORT)
}

fn redirect_uri_on(port: u16) -> String {
    format!("http://localhost:{port}{REDIRECT_PATH}")
}

/// `bytes` random bytes, URL-safe base64 without padding.
fn random_text(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| Error::SignIn("This Mac would not give random bytes.".into()))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

/// The S256 challenge for a PKCE verifier.
pub fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()))
}

/// Where to send the browser to approve Tempest.
pub fn authorize_url(
    endpoints: &Endpoints,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPES)
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        // Ask every time, so another workspace can be chosen after
        // disconnecting.
        .append_pair("prompt", "consent")
        .finish();
    format!("{}?{query}", endpoints.authorize)
}

/// A sign-in under way: listening for the browser to come back.
pub struct SignIn {
    /// Open this in the browser.
    pub url: String,
    listeners: Vec<TcpListener>,
    state: String,
    verifier: String,
    redirect_uri: String,
    client_id: String,
    endpoints: Endpoints,
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignIn").field("url", &self.url).finish_non_exhaustive()
    }
}

impl SignIn {
    /// Start listening on [`REDIRECT_PORT`] for Tempest's application.
    pub fn start(endpoints: &Endpoints) -> Result<Self> {
        Self::start_with(endpoints, CLIENT_ID, REDIRECT_PORT)
    }

    /// Start with another client ID and port (`0` picks a free one): tests.
    pub fn start_with(endpoints: &Endpoints, client_id: &str, port: u16) -> Result<Self> {
        let first = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).map_err(
            |error| {
                Error::SignIn(if error.kind() == std::io::ErrorKind::AddrInUse {
                    format!(
                        "Port {port} on this Mac is in use, and Linear can only send the browser back there. Quit what is using it and try again."
                    )
                } else {
                    format!("Could not listen for Linear on port {port}: {error}")
                })
            },
        )?;
        let port = first.local_addr().map(|addr| addr.port()).unwrap_or(port);
        let mut listeners = vec![first];
        // `localhost` may resolve to either; IPv6 loopback may be off.
        if let Ok(v6) = TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, port))) {
            listeners.push(v6);
        }
        for listener in &listeners {
            listener
                .set_nonblocking(true)
                .map_err(|error| Error::SignIn(format!("Could not listen for Linear: {error}")))?;
        }
        let state = random_text(24)?;
        let verifier = random_text(48)?;
        let redirect_uri = redirect_uri_on(port);
        let url =
            authorize_url(endpoints, client_id, &redirect_uri, &state, &challenge_for(&verifier));
        Ok(Self {
            url,
            listeners,
            state,
            verifier,
            redirect_uri,
            client_id: client_id.to_owned(),
            endpoints: endpoints.clone(),
        })
    }

    /// Wait for the browser to come back (until `timeout`, or until
    /// `cancelled` says so), then exchange its code for tokens.
    pub fn finish(self, timeout: Duration, cancelled: &dyn Fn() -> bool) -> Result<Credentials> {
        self.finish_with(timeout, cancelled, Ok)
    }

    /// As [`SignIn::finish`], then `complete` the sign-in with the tokens
    /// (look up who signed in, keep them) before the browser is told how it
    /// went: it says "connected" only once `complete` has succeeded. Nothing
    /// is completed once `cancelled` says so.
    pub fn finish_with<T>(
        self,
        timeout: Duration,
        cancelled: &dyn Fn() -> bool,
        complete: impl FnOnce(Credentials) -> Result<T>,
    ) -> Result<T> {
        let (code, mut browser) = self.wait_for_code(timeout, cancelled)?;
        let outcome = exchange_code(
            &self.endpoints,
            &self.client_id,
            &code,
            &self.verifier,
            &self.redirect_uri,
        )
        .and_then(|credentials| {
            if cancelled() {
                return Err(cancelled_error());
            }
            complete(credentials)
        });
        match &outcome {
            Ok(_) => respond(
                &mut browser,
                "200 OK",
                "Tempest is connected to Linear. You can close this tab.",
            ),
            Err(error) => respond(
                &mut browser,
                "200 OK",
                &format!(
                    "Tempest could not finish connecting to Linear: {error} You can close this tab."
                ),
            ),
        }
        outcome
    }

    fn wait_for_code(
        &self,
        timeout: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(String, TcpStream)> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancelled() {
                return Err(cancelled_error());
            }
            if Instant::now() >= deadline {
                return Err(Error::SignIn(
                    "The browser did not come back from Linear in time. Try again.".into(),
                ));
            }
            for listener in &self.listeners {
                if let Ok((stream, _)) = listener.accept()
                    && let Some(outcome) = self.answer(stream)
                {
                    return outcome;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Read one request on the loopback. `None` when it is not the
    /// callback (a favicon, say) and the wait goes on.
    fn answer(&self, mut stream: TcpStream) -> Option<Result<(String, TcpStream)>> {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let target = read_request_target(&mut stream)?;
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        if path != REDIRECT_PATH {
            respond(&mut stream, "404 Not Found", "Not found.");
            return None;
        }
        let mut code = None;
        let mut state = None;
        let mut error = None;
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "code" => code = Some(value.into_owned()),
                "state" => state = Some(value.into_owned()),
                "error" => error = Some(value.into_owned()),
                _ => {}
            }
        }
        if state.as_deref() != Some(self.state.as_str()) {
            // Not from the sign-in this process started; keep waiting.
            respond(
                &mut stream,
                "400 Bad Request",
                "This link is not from the sign-in Tempest is waiting for.",
            );
            return None;
        }
        if let Some(error) = error {
            let declined = error == "access_denied";
            respond(
                &mut stream,
                "200 OK",
                if declined {
                    "Tempest was not connected to Linear. You can close this tab."
                } else {
                    "Linear could not connect Tempest. You can close this tab."
                },
            );
            return Some(Err(Error::SignIn(if declined {
                "Connecting to Linear was declined.".into()
            } else {
                format!("Linear could not connect Tempest ({error}).")
            })));
        }
        let Some(code) = code.filter(|code| !code.is_empty()) else {
            respond(&mut stream, "400 Bad Request", "Linear sent no code.");
            return Some(Err(Error::SignIn("Linear sent the browser back without a code.".into())));
        };
        // Answered once the sign-in is complete (`finish_with`).
        Some(Ok((code, stream)))
    }
}

/// What a cancelled sign-in ends with.
pub fn cancelled_error() -> Error {
    Error::SignIn("Connecting to Linear was cancelled.".into())
}

/// `text` safe to put in an HTML page.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The target of an HTTP request line (`GET /path?query HTTP/1.1`).
fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(2).any(|w| w == b"\r\n") && buf.len() < 16 * 1024 {
        let read = stream.read(&mut chunk).ok().filter(|n| *n > 0)?;
        buf.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().next()?;
    let mut parts = line.split(' ');
    let (method, target) = (parts.next()?, parts.next()?);
    (method == "GET").then(|| target.to_owned())
}

fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let body = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Tempest</title></head>\
         <body style=\"font-family:-apple-system,sans-serif;margin:4em auto;max-width:32em;\
         text-align:center;color:#444\"><p>{}</p></body></html>",
        escape_html(message)
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Read a token endpoint answer into credentials. `sent` is what must not be
/// shown should the answer repeat it, as it is or as the form had it.
fn read_tokens(reply: http::Reply, sent: &[&str]) -> Result<Credentials> {
    let json = reply.json();
    if reply.status != 200 {
        let detail = json
            .as_ref()
            .and_then(|j| j["error_description"].as_str().or_else(|| j["error"].as_str()))
            .map(|detail| redact_sent_in_form(detail, sent))
            .unwrap_or_else(|| format!("HTTP {}", reply.status));
        let invalid_grant =
            json.as_ref().and_then(|j| j["error"].as_str()) == Some("invalid_grant");
        return Err(if invalid_grant || reply.status == 401 {
            Error::SignInExpired(Linear, detail)
        } else {
            Error::Api(Linear, detail)
        });
    }
    let json =
        json.ok_or_else(|| Error::Network(Linear, "Linear's token answer was not JSON.".into()))?;
    let access_token = json["access_token"].as_str().filter(|t| !t.is_empty());
    let refresh_token = json["refresh_token"].as_str().filter(|t| !t.is_empty());
    let (Some(access_token), Some(refresh_token)) = (access_token, refresh_token) else {
        return Err(Error::Api(Linear, "Linear's token answer had no tokens.".into()));
    };
    let expires_in = json["expires_in"].as_u64().unwrap_or(24 * 60 * 60);
    // `scope` is a space-separated string (an array for apps made before
    // December 2023).
    let scope = match &json["scope"] {
        serde_json::Value::String(scope) => scope.clone(),
        serde_json::Value::Array(scopes) => {
            scopes.iter().filter_map(|s| s.as_str()).collect::<Vec<_>>().join(" ")
        }
        _ => String::new(),
    };
    Ok(Credentials::OAuth {
        access_token: access_token.to_owned(),
        refresh_token: refresh_token.to_owned(),
        expires_at: now_secs() + expires_in,
        scope,
    })
}

/// Exchange an authorization code (and the PKCE verifier) for tokens.
pub fn exchange_code(
    endpoints: &Endpoints,
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Credentials> {
    let reply = http::post_form(
        &endpoints.token,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("code_verifier", verifier),
        ],
    )?;
    read_tokens(reply, &[code, verifier])
}

/// Exchange a refresh token for a new pair. The old refresh token stops
/// working once the new one is used.
pub fn refresh(endpoints: &Endpoints, client_id: &str, refresh_token: &str) -> Result<Credentials> {
    let reply = http::post_form(
        &endpoints.token,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
        ],
    )?;
    read_tokens(reply, &[refresh_token])
}

/// Revoke a token (and with a refresh token, its pair). Already revoked
/// counts as done.
pub fn revoke(endpoints: &Endpoints, token: &str, hint: &str) -> Result<()> {
    let reply = http::post_form(&endpoints.revoke, &[("token", token), ("token_type_hint", hint)])?;
    match reply.status {
        200 | 400 | 401 => Ok(()),
        status => Err(Error::Api(Linear, format!("revoking the sign-in answered HTTP {status}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_url_carries_pkce_and_state() {
        let endpoints = Endpoints::default();
        let url = authorize_url(&endpoints, "cid", &redirect_uri(), "st", &challenge_for("v"));
        assert!(url.starts_with("https://linear.app/oauth/authorize?client_id=cid&"), "{url}");
        assert!(
            url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A47821%2Foauth%2Flinear%2Fcallback")
        );
        assert!(url.contains("response_type=code"));
        assert!(url.contains("scope=read%2Cwrite"), "{url}");
        assert!(url.contains("state=st"));
        assert!(url.contains("code_challenge_method=S256"));
        // RFC 7636 appendix B.
        assert_eq!(
            challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
}
