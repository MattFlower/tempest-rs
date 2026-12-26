//! HTTP(S) to Linear or ptrack, and where Linear's endpoints are.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tempest_core::config::IssueTracker;

use crate::{Error, Result};

/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Linear's addresses. Tests point them at [`crate::fake`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    /// The GraphQL API.
    pub api: String,
    /// Where the browser is sent to approve Tempest.
    pub authorize: String,
    /// Where codes and refresh tokens are exchanged for tokens.
    pub token: String,
    /// Where tokens are revoked.
    pub revoke: String,
    /// Where files put in issues are, such as images.
    pub files: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            api: "https://api.linear.app/graphql".into(),
            authorize: "https://linear.app/oauth/authorize".into(),
            token: "https://api.linear.app/oauth/token".into(),
            revoke: "https://api.linear.app/oauth/revoke".into(),
            files: "https://uploads.linear.app".into(),
        }
    }
}

impl Endpoints {
    /// All of them on one base address (`http://127.0.0.1:1234`), as
    /// [`crate::fake`] serves them.
    pub fn at(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            api: format!("{base}/graphql"),
            authorize: format!("{base}/oauth/authorize"),
            token: format!("{base}/oauth/token"),
            revoke: format!("{base}/oauth/revoke"),
            files: format!("{base}/files"),
        }
    }
}

/// One shared client: rustls with ring, trusting what macOS trusts, and
/// answering every status rather than turning 4xx into an error, since
/// they explain themselves in the body.
fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        #[allow(deprecated)] // the workspace's TLS is ring throughout
        let crypto = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(crypto)
            .build();
        ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .user_agent(concat!("Tempest/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent()
    })
}

/// A status and the body that came with it.
pub(crate) struct Reply {
    pub status: u16,
    pub body: String,
}

impl Reply {
    pub fn json(&self) -> Option<Value> {
        serde_json::from_str(&self.body).ok()
    }
}

fn read(
    tracker: IssueTracker,
    result: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Reply> {
    let mut response = result.map_err(|error| Error::Network(tracker, error.to_string()))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(16 * 1024 * 1024)
        .read_to_string()
        .map_err(|error| Error::Network(tracker, error.to_string()))?;
    Ok(Reply { status, body })
}

/// GET a file of at most `limit` bytes, with an `Authorization` header if
/// given: its status and what came with it. The header does not go along to
/// another host should the answer be a redirect.
pub(crate) fn get_file(
    tracker: IssueTracker,
    url: &str,
    authorization: Option<&str>,
    limit: u64,
) -> Result<(u16, Vec<u8>)> {
    let failed = |error: ureq::Error| match error {
        ureq::Error::BodyExceedsLimit(_) => {
            Error::Api(tracker, format!("it is larger than {} MB", limit / 1024 / 1024))
        }
        error => Error::Network(tracker, error.to_string()),
    };
    let mut request = agent().get(url);
    if let Some(authorization) = authorization {
        request = request.header("Authorization", authorization);
    }
    let mut response = request.call().map_err(failed)?;
    let body = response.body_mut().with_config().limit(limit).read_to_vec().map_err(failed)?;
    Ok((response.status().as_u16(), body))
}

/// POST a JSON body, with an `Authorization` header if given.
pub(crate) fn post_json(
    tracker: IssueTracker,
    url: &str,
    authorization: Option<&str>,
    body: &Value,
) -> Result<Reply> {
    let mut request = agent().post(url);
    if let Some(authorization) = authorization {
        request = request.header("Authorization", authorization);
    }
    read(tracker, request.send_json(body))
}

/// POST a form (`application/x-www-form-urlencoded`) to Linear.
pub(crate) fn post_form(url: &str, fields: &[(&str, &str)]) -> Result<Reply> {
    read(IssueTracker::Linear, agent().post(url).send_form(fields.iter().copied()))
}
