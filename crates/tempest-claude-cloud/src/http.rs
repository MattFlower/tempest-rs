//! HTTPS client and SSE stream reader for Anthropic Cloud & Managed Agents APIs.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::Value;

use crate::{Error, Result, extract_api_error};

/// Default timeout for regular JSON API calls.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Connect timeout for SSE streams (body read itself has no total deadline so
/// long-running sessions stay connected across multi-minute turns).
const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Base API address. Defaults to `https://api.anthropic.com` (or
/// `ANTHROPIC_BASE_URL` when set); tests may override it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub api_base: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        let base = std::env::var("ANTHROPIC_BASE_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "https://api.anthropic.com".to_owned());
        Self { api_base: base }
    }
}

impl Endpoints {
    pub fn at(base: &str) -> Self {
        Self { api_base: base.trim_end_matches('/').to_owned() }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.api_base, path)
    }
}

/// Raw HTTP reply (status code + body).
#[derive(Clone, Debug)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

impl Reply {
    pub fn json(&self) -> Result<Value> {
        serde_json::from_str(&self.body)
            .map_err(|err| Error::Api(format!("unexpected JSON response: {err}")))
    }

    pub fn check_ok(self) -> Result<Value> {
        if (200..300).contains(&self.status) {
            if self.body.trim().is_empty() {
                return Ok(Value::Null);
            }
            return self.json();
        }
        let msg = extract_api_error(self.status, &self.body);
        if matches!(self.status, 401 | 403) {
            Err(Error::Unauthorized(msg))
        } else {
            Err(Error::Api(msg))
        }
    }
}

/// Pluggable HTTP + SSE transport so production uses `ureq` over TLS while
/// tests run deterministically in-process without requiring network sockets.
pub trait HttpTransport: Send + Sync {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Reply>;
    fn post_json(&self, url: &str, headers: &[(&str, &str)], body: &Value) -> Result<Reply>;
    fn stream_sse(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        stop: &AtomicBool,
        on_open: &mut dyn FnMut(),
        on_data: &mut dyn FnMut(&str),
    ) -> Result<()>;
}

/// Production HTTPS transport backed by `ureq` + `rustls` (ring + platform verifier).
#[derive(Default)]
pub struct UreqTransport;

fn tls_config() -> ureq::tls::TlsConfig {
    #[allow(deprecated)] // the workspace's TLS is ring throughout
    let crypto = Arc::new(rustls::crypto::ring::default_provider());
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(crypto)
        .build()
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .tls_config(tls_config())
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .user_agent(concat!("Tempest/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent()
    })
}

fn stream_agent() -> &'static ureq::Agent {
    static STREAM: OnceLock<ureq::Agent> = OnceLock::new();
    STREAM.get_or_init(|| {
        ureq::Agent::config_builder()
            .tls_config(tls_config())
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(STREAM_CONNECT_TIMEOUT))
            .timeout_recv_response(Some(STREAM_HEADER_TIMEOUT))
            .user_agent(concat!("Tempest/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent()
    })
}

fn read_reply(
    result: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Reply> {
    let mut response = result.map_err(|err| Error::Network(err.to_string()))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(16 * 1024 * 1024)
        .read_to_string()
        .map_err(|err| Error::Network(err.to_string()))?;
    Ok(Reply { status, body })
}

impl HttpTransport for UreqTransport {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Reply> {
        let mut req = agent().get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        read_reply(req.call())
    }

    fn post_json(&self, url: &str, headers: &[(&str, &str)], body: &Value) -> Result<Reply> {
        let mut req = agent().post(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        read_reply(req.send_json(body))
    }

    fn stream_sse(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        stop: &AtomicBool,
        on_open: &mut dyn FnMut(),
        on_data: &mut dyn FnMut(&str),
    ) -> Result<()> {
        let mut req = stream_agent().get(url).header("Accept", "text/event-stream");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let response = req.call().map_err(|err| Error::Network(err.to_string()))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let mut body = response.into_body();
            let text = body.with_config().limit(1024 * 1024).read_to_string().unwrap_or_default();
            let msg = extract_api_error(status, &text);
            return if matches!(status, 401 | 403) {
                Err(Error::Unauthorized(msg))
            } else {
                Err(Error::Api(msg))
            };
        }
        on_open();
        let reader = BufReader::new(response.into_body().into_reader());
        read_sse_lines(reader, stop, on_data)
    }
}

/// Parse an SSE `text/event-stream` reader, delivering every complete `data:`
/// event block until EOF or `stop` is raised.
pub(crate) fn read_sse_lines<R: BufRead>(
    mut reader: R,
    stop: &AtomicBool,
    on_data: &mut dyn FnMut(&str),
) -> Result<()> {
    let mut line = String::new();
    let mut data_buf = String::new();

    while !stop.load(Ordering::Relaxed) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                // Only blank-line-terminated SSE blocks are complete; discard any
                // unterminated fragment if the stream cuts off at EOF.
                data_buf.clear();
                break;
            }
            Ok(_) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    if !data_buf.is_empty() {
                        on_data(data_buf.trim_end());
                        data_buf.clear();
                    }
                } else if let Some(rest) = trimmed.strip_prefix("data:") {
                    if !data_buf.is_empty() {
                        data_buf.push('\n');
                    }
                    data_buf.push_str(rest.strip_prefix(' ').unwrap_or(rest));
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(err) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                return Err(Error::Network(err.to_string()));
            }
        }
    }
    Ok(())
}

pub(crate) fn get_json(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<Value> {
    transport.get(url, headers)?.check_ok()
}

pub(crate) fn post_json(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> Result<Value> {
    transport.post_json(url, headers, body)?.check_ok()
}
