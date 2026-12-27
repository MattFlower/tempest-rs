//! What is ptrack's own: connecting to a server with its address and an API
//! key, and the addresses it is asked at. Everything else is Linear's API,
//! which [`crate::api`] speaks to both.

use serde_json::{Value, json};
use tempest_core::issue::ptrack::{issue_url, normalize_address};

use crate::api::{Answer, LinearClient};
use crate::credentials::{Account, Connection, Credentials};
use crate::{Error, Result};

/// The environment variables read when no sign-in is kept. Both are needed:
/// ptrack is self-hosted, so there is no address to fall back on.
pub const API_KEY_VAR: &str = "PTRACK_API_KEY";
pub const ADDRESS_VAR: &str = "PTRACK_URL";

/// The permissions a key needs, as ptrack names them.
pub const READ_PERMISSION: &str = "Read";
pub const WRITE_PERMISSION: &str = "Create and update issues";

/// An issue no server has.
const NO_ISSUE: &str = "00000000-0000-4000-8000-000000000000";

pub(crate) fn api_url(address: &str) -> String {
    format!("{address}/graphql")
}

/// Where the server at `address` serves its own MCP tools.
pub fn mcp_url(address: &str) -> String {
    format!("{address}/mcp")
}

/// Where to download an image from the server at `address`, given how an issue
/// there names it: `/images/ID`, or the same with the address before it.
/// `None` for anything else.
pub(crate) fn image_url(address: &str, url: &str) -> Option<String> {
    let id = url.strip_prefix(address).unwrap_or(url).strip_prefix("/images/")?;
    let is_id = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric());
    is_id.then(|| format!("{address}/images/{id}"))
}

/// The credentials in the environment's `PTRACK_API_KEY` and `PTRACK_URL`.
pub(crate) fn from_variables(
    key: Option<String>,
    address: Option<String>,
) -> Result<Option<Credentials>> {
    let Some(key) = key else {
        return Ok(None);
    };
    let address = normalize_address(&address.unwrap_or_default()).map_err(|error| {
        Error::SignIn(format!("{API_KEY_VAR} also needs {ADDRESS_VAR}. {error}"))
    })?;
    // What it may do is not known until it is refused.
    Ok(Some(Credentials::Ptrack { address, key, can_write: true }))
}

/// Give each issue in an answer its address on the server Tempest is connected
/// to. ptrack makes one from the request's host and guesses at the scheme, so
/// the same issue could come back with another.
pub(crate) fn set_issue_urls(answer: &mut Value, address: &str) {
    match answer {
        Value::Array(values) => {
            values.iter_mut().for_each(|value| set_issue_urls(value, address));
        }
        Value::Object(fields) => {
            let url = fields
                .get("identifier")
                .and_then(Value::as_str)
                .map(|identifier| issue_url(address, identifier));
            if let (Some(url), Some(kept)) = (url, fields.get_mut("url")) {
                *kept = json!(url);
            }
            fields.values_mut().for_each(|value| set_issue_urls(value, address));
        }
        _ => {}
    }
}

impl LinearClient {
    /// Check a ptrack server's address and one of its keys, then keep them.
    pub fn connect_ptrack(&self, address: &str, key: &str) -> Result<Connection> {
        let address = normalize_address(address).map_err(Error::SignIn)?;
        let key = key.trim().to_owned();
        let mut credentials =
            Credentials::Ptrack { address: address.clone(), key, can_write: true };
        let viewer = self.viewer_for(&credentials).map_err(|error| match error {
            Error::SignInExpired(..) => Error::SignIn("ptrack did not accept that key.".into()),
            error => error,
        })?;
        // Any key may say whose it is; reading an issue takes a permission.
        let read = json!({ "query": "{ teams(first: 1) { nodes { id } } }" });
        match self.ask(&credentials, &read)? {
            Answer::Data(_) => {}
            Answer::Forbidden(_) => {
                return Err(Error::SignIn(format!(
                    "That key may not read issues. Tempest needs one with the permissions \"{READ_PERMISSION}\" and \"{WRITE_PERMISSION}\"."
                )));
            }
            Answer::Refused(detail) => {
                return Err(Error::SignInExpired(self.tracker(), detail));
            }
            Answer::Failed(error) => return Err(error),
        }
        let changes = self.can_change_issues(&credentials)?;
        if let Credentials::Ptrack { can_write, .. } = &mut credentials {
            *can_write = changes;
        }
        // ptrack has no email addresses, and names every organization "ptrack".
        let account = Account {
            name: viewer.name,
            email: String::new(),
            organization: address,
            url_key: String::new(),
        };
        self.auth().save(credentials, Some(account))?;
        self.auth().connection()
    }

    /// Whether the key may change issues. There is no way to ask, so this
    /// changes nothing on an issue that does not exist: a key that may is told
    /// the issue is missing, one that may not is refused first. Any other
    /// answer says nothing about the key.
    fn can_change_issues(&self, credentials: &Credentials) -> Result<bool> {
        let probe = json!({
            "query": "mutation($id: String!) { issueUpdate(id: $id, input: {}) { success } }",
            "variables": { "id": NO_ISSUE },
        });
        match self.ask(credentials, &probe)? {
            Answer::Forbidden(_) => Ok(false),
            Answer::Data(_) => Ok(true),
            Answer::Failed(Error::Api(_, message))
                if message.to_ascii_lowercase().contains("not found") =>
            {
                Ok(true)
            }
            Answer::Failed(error) => Err(error),
            Answer::Refused(detail) => Err(Error::SignInExpired(self.tracker(), detail)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_needs_both_variables() {
        let from = |key: Option<&str>, address: Option<&str>| {
            from_variables(key.map(str::to_owned), address.map(str::to_owned))
        };
        assert_eq!(from(None, Some("http://localhost:7878")).unwrap(), None);
        let found = from(Some("ptk_x"), Some("http://localhost:7878/")).unwrap().unwrap();
        assert_eq!(found.server_address(), Some("http://localhost:7878"));
        assert_eq!(found.authorization(), "ptk_x");
        assert!(!format!("{found:?}").contains("ptk_x"), "{found:?}");
        for address in [None, Some("localhost:7878")] {
            let error = from(Some("ptk_x"), address).unwrap_err().to_string();
            assert!(error.starts_with("PTRACK_API_KEY also needs PTRACK_URL."), "{error}");
        }
    }
}
