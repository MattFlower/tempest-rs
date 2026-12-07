//! Credentials for Claude Code Cloud (OAuth + org UUID) and Managed Agents
//! (API key).
//!
//! - **Claude Code Cloud** reuses Claude Code's own OAuth token
//!   (`CLAUDE_CODE_OAUTH_TOKEN`, `~/.claude/.credentials.json`, or macOS
//!   Keychain item `"Claude Code-credentials"`) and resolves the organization
//!   UUID from `CLAUDE_CODE_ORG_UUID`, `~/.claude.json`, or
//!   `GET /api/oauth/profile`.
//! - **Managed Agents** uses an Anthropic API key stored in Tempest's own
//!   Keychain service (`<channel>-claude-cloud`, separate from agents' env
//!   vars) or `ANTHROPIC_API_KEY` from the environment.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempest_core::config::home_dir;
use tempest_core::secrets::{MacKeychain, SecretError, SecretStore};
use tempest_core::subscription::{CredentialOptions, CredentialSource, read_claude_credentials};

use crate::{Error, Result};

/// Environment variable read for Managed Agents when no key is saved in Keychain.
pub const API_KEY_VAR: &str = "ANTHROPIC_API_KEY";
/// Optional environment variable overriding the Claude Code organization UUID.
pub const ORG_UUID_VAR: &str = "CLAUDE_CODE_ORG_UUID";
/// Keychain account holding the Managed Agents API key.
const KEYCHAIN_ACCOUNT: &str = "MANAGED_AGENTS_API_KEY";

/// Where the Claude Code OAuth token came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthCredentialSource {
    Env,
    File,
    Keychain,
}

impl OAuthCredentialSource {
    pub fn label(self) -> &'static str {
        match self {
            OAuthCredentialSource::Env => "CLAUDE_CODE_OAUTH_TOKEN",
            OAuthCredentialSource::File => "~/.claude/.credentials.json",
            OAuthCredentialSource::Keychain => "Claude Code Keychain",
        }
    }
}

/// Where the Managed Agents API key came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedApiKeySource {
    Keychain,
    Env,
}

impl ManagedApiKeySource {
    pub fn label(self) -> &'static str {
        match self {
            ManagedApiKeySource::Keychain => "Saved in Keychain",
            ManagedApiKeySource::Env => "ANTHROPIC_API_KEY",
        }
    }
}

/// Summary of both backends' credential status for Settings and CLI `status`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudAuthStatus {
    pub claude_code_connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_source: Option<OAuthCredentialSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_org_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_note: Option<String>,
    pub managed_agents_connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_agents_source: Option<ManagedApiKeySource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_agents_key_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_agents_note: Option<String>,
}

/// Resolved Claude Code Cloud OAuth credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedOAuth {
    pub access_token: String,
    pub org_uuid: Option<String>,
    pub source: OAuthCredentialSource,
    pub plan_label: Option<String>,
}

impl std::fmt::Debug for ResolvedOAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedOAuth")
            .field("org_uuid", &self.org_uuid)
            .field("source", &self.source)
            .field("plan_label", &self.plan_label)
            .finish_non_exhaustive()
    }
}

/// Storage for the Managed Agents API key.
pub trait CredentialStore: Send + Sync {
    fn load_api_key(&self) -> Result<Option<String>>;
    fn save_api_key(&self, key: &str) -> Result<()>;
    fn clear_api_key(&self) -> Result<()>;
    /// True when reading touches the OS Keychain/keyring (skipped in non-live
    /// test runs where `allow_keychain` is false).
    fn uses_system_keychain(&self) -> bool {
        false
    }
}

/// macOS Keychain / Linux Secret Service store, honoring `TEMPEST_KEYCHAIN_SERVICE`.
pub struct KeychainApiKeyStore {
    keychain: MacKeychain,
}

impl KeychainApiKeyStore {
    pub fn new() -> Self {
        let service = match tempest_core::secrets::keychain_service_override() {
            Some(service) => format!("{service}-claude-cloud"),
            None => format!("{}-claude-cloud", tempest_core::config::default_dir_name()),
        };
        Self { keychain: MacKeychain::new(service) }
    }
}

impl Default for KeychainApiKeyStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialStore for KeychainApiKeyStore {
    fn load_api_key(&self) -> Result<Option<String>> {
        match self.keychain.get(KEYCHAIN_ACCOUNT) {
            Ok(Some(text)) => {
                let trimmed = text.trim();
                Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
            }
            Ok(None) | Err(SecretError::Unsupported | SecretError::NoSecretService(_)) => Ok(None),
            Err(err) => Err(Error::Store(err.to_string())),
        }
    }

    fn save_api_key(&self, key: &str) -> Result<()> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidInput("API key must not be empty".into()));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(Error::InvalidInput("API key contains control characters".into()));
        }
        self.keychain.set(KEYCHAIN_ACCOUNT, trimmed).map_err(|err| Error::Store(err.to_string()))
    }

    fn clear_api_key(&self) -> Result<()> {
        self.keychain.delete(KEYCHAIN_ACCOUNT).map_err(|err| Error::Store(err.to_string()))
    }

    fn uses_system_keychain(&self) -> bool {
        true
    }
}

/// In-memory API key store for tests.
#[derive(Default)]
pub struct MemoryApiKeyStore {
    key: Mutex<Option<String>>,
}

impl MemoryApiKeyStore {
    pub fn with_key(key: impl Into<String>) -> Self {
        Self { key: Mutex::new(Some(key.into())) }
    }
}

impl CredentialStore for MemoryApiKeyStore {
    fn load_api_key(&self) -> Result<Option<String>> {
        Ok(self.key.lock().unwrap().clone())
    }

    fn save_api_key(&self, key: &str) -> Result<()> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidInput("API key must not be empty".into()));
        }
        *self.key.lock().unwrap() = Some(trimmed.to_owned());
        Ok(())
    }

    fn clear_api_key(&self) -> Result<()> {
        *self.key.lock().unwrap() = None;
        Ok(())
    }
}

/// Provider for Claude Code OAuth tokens and organization UUIDs.
pub trait CloudCredentialsProvider: Send + Sync {
    fn resolve_oauth(
        &self,
        allow_keychain: bool,
    ) -> std::result::Result<Option<ResolvedOAuth>, String>;
    fn env_api_key(&self) -> Option<String>;
}

/// Production provider reading environment, `~/.claude/.credentials.json`,
/// `~/.claude.json`, and (when allowed) the macOS Keychain.
#[derive(Default)]
pub struct SystemCloudCredentialsProvider;

impl SystemCloudCredentialsProvider {
    fn read_claude_json_org_uuid(env: &BTreeMap<String, String>) -> Option<String> {
        if let Some(uuid) = env.get(ORG_UUID_VAR).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            return Some(uuid.to_owned());
        }
        let mut candidates = Vec::new();
        if let Some(dir) = env.get("CLAUDE_CONFIG_DIR").map(|s| s.trim()).filter(|s| !s.is_empty())
        {
            candidates.push(PathBuf::from(dir).join(".claude.json"));
        }
        candidates.push(home_dir().join(".claude.json"));
        for path in candidates {
            if let Ok(raw) = std::fs::read_to_string(path)
                && let Some(uuid) = parse_org_uuid_from_claude_json(&raw)
            {
                return Some(uuid);
            }
        }
        None
    }
}

impl CloudCredentialsProvider for SystemCloudCredentialsProvider {
    fn resolve_oauth(
        &self,
        allow_keychain: bool,
    ) -> std::result::Result<Option<ResolvedOAuth>, String> {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let now_ms =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        let keychain_reader = |service: &str| {
            let cmd = ["/usr/bin/security", "find-generic-password", "-s", service, "-w"]
                .map(str::to_owned);
            match tempest_core::process::run_with_timeout(
                &cmd,
                None,
                None,
                None,
                std::time::Duration::from_secs(5),
            ) {
                Some(ran) => tempest_core::subscription::KeychainLookup {
                    stdout: ran.stdout,
                    exit_code: ran.exit_code,
                    timed_out: ran.timed_out,
                },
                None => tempest_core::subscription::KeychainLookup {
                    stdout: String::new(),
                    exit_code: Some(44),
                    timed_out: false,
                },
            }
        };
        let options = CredentialOptions {
            env: &env,
            credentials_file: None,
            skip_env: false,
            skip_file: false,
            read_keychain: if allow_keychain && cfg!(target_os = "macos") {
                Some(&keychain_reader)
            } else {
                None
            },
            now_ms,
        };
        let lookup = read_claude_credentials(&options);
        if lookup.keychain_blocked {
            return Err(
                "Claude Keychain access timed out or was denied — set CLAUDE_CODE_OAUTH_TOKEN or sign in with `claude`".into()
            );
        }
        let Some((creds, src)) = lookup.credentials else {
            return Ok(None);
        };
        let source = match src {
            CredentialSource::Env => OAuthCredentialSource::Env,
            CredentialSource::File => OAuthCredentialSource::File,
            CredentialSource::Keychain => OAuthCredentialSource::Keychain,
        };
        let plan_label = tempest_core::subscription::format_claude_plan_label(
            creds.subscription_type.as_deref(),
            creds.rate_limit_tier.as_deref(),
        );
        let org_uuid = Self::read_claude_json_org_uuid(&env);
        Ok(Some(ResolvedOAuth { access_token: creds.access_token, org_uuid, source, plan_label }))
    }

    fn env_api_key(&self) -> Option<String> {
        std::env::var(API_KEY_VAR).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
    }
}

/// Static credentials provider for tests.
#[derive(Clone, Default)]
pub struct StaticOAuthProvider {
    pub oauth: Option<ResolvedOAuth>,
    pub env_api_key: Option<String>,
}

impl CloudCredentialsProvider for StaticOAuthProvider {
    fn resolve_oauth(
        &self,
        _allow_keychain: bool,
    ) -> std::result::Result<Option<ResolvedOAuth>, String> {
        Ok(self.oauth.clone())
    }

    fn env_api_key(&self) -> Option<String> {
        self.env_api_key.clone()
    }
}

/// Extract `oauthAccount.organizationUuid` from `~/.claude.json`.
pub fn parse_org_uuid_from_claude_json(raw: &str) -> Option<String> {
    let json: Value = serde_json::from_str(raw).ok()?;
    json.get("oauthAccount")
        .and_then(|acc| acc.get("organizationUuid"))
        .and_then(Value::as_str)
        .or_else(|| json.get("organizationUuid").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Mask an API key for display (e.g. `sk-ant-…9f2a`), always hiding at least
/// four characters so short keys are never disclosed in full.
pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    let count = trimmed.chars().count();
    if count < 15 {
        return "••••••••".to_owned();
    }
    let prefix: String = trimmed.chars().take(7).collect();
    let suffix: String = trimmed.chars().skip(count - 4).collect();
    format!("{prefix}…{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_org_uuid_from_claude_json() {
        let raw = r#"{"oauthAccount":{"organizationUuid":"org-uuid-1234","emailAddress":"a@b.c"}}"#;
        assert_eq!(parse_org_uuid_from_claude_json(raw).as_deref(), Some("org-uuid-1234"));
        assert_eq!(parse_org_uuid_from_claude_json("{}"), None);
    }

    #[test]
    fn masks_api_keys_safely() {
        assert_eq!(mask_api_key("sk-ant-api03-abcdefgh1234"), "sk-ant-…1234");
        assert_eq!(mask_api_key("short"), "••••••••");
        assert_eq!(mask_api_key("abcdefghijk"), "••••••••");
    }
}
