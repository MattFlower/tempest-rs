//! Unified [`CloudClient`] over both Claude Code Cloud (`ccr-byoc-2025-07-29`)
//! and Anthropic Managed Agents (`managed-agents-2026-04-01`).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use crate::credentials::{
    CloudAuthStatus, CloudCredentialsProvider, CredentialStore, KeychainApiKeyStore,
    ManagedApiKeySource, ResolvedOAuth, SystemCloudCredentialsProvider, mask_api_key,
};
use crate::http::{Endpoints, HttpTransport, UreqTransport};
use crate::{
    CloudEnvironment, CloudSession, CreateCloudSessionRequest, CreateManagedSessionRequest,
    CreateManagedSessionResult, Error, ListSessionsResult, ManagedAgentDef, Result, SessionEvent,
    SessionSource, ccr, managed,
};

#[derive(Clone)]
pub struct CloudClient {
    endpoints: Endpoints,
    transport: Arc<dyn HttpTransport>,
    api_key_store: Arc<dyn CredentialStore>,
    creds: Arc<dyn CloudCredentialsProvider>,
    /// True when constructed via [`CloudClient::system`], so non-live test harnesses
    /// can avoid hitting real credentials or the network unless a fake client was injected.
    system_default: bool,
    /// Cached `(access_token, org_uuid)` resolved via `/api/oauth/profile`.
    cached_org: Arc<Mutex<Option<(String, String)>>>,
}

impl CloudClient {
    pub fn system() -> Self {
        Self {
            endpoints: Endpoints::default(),
            transport: Arc::new(UreqTransport),
            api_key_store: Arc::new(KeychainApiKeyStore::new()),
            creds: Arc::new(SystemCloudCredentialsProvider),
            system_default: true,
            cached_org: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_parts(
        endpoints: Endpoints,
        transport: Arc<dyn HttpTransport>,
        api_key_store: Arc<dyn CredentialStore>,
        creds: Arc<dyn CloudCredentialsProvider>,
    ) -> Self {
        Self {
            endpoints,
            transport,
            api_key_store,
            creds,
            system_default: false,
            cached_org: Arc::new(Mutex::new(None)),
        }
    }

    pub fn is_system_default(&self) -> bool {
        self.system_default
    }

    /// Return the configured Managed Agents API key (Keychain or env) so
    /// `ant beta:sessions connect` can authenticate using the same credential
    /// saved in Settings → Claude Cloud.
    pub fn managed_api_key_for_terminal(&self, allow_keychain: bool) -> Option<String> {
        self.resolve_managed_api_key(allow_keychain).ok().flatten().map(|(k, _)| k)
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    /// Save a Managed Agents Anthropic API key in the dedicated store.
    pub fn save_managed_api_key(&self, key: &str) -> Result<()> {
        self.api_key_store.save_api_key(key)
    }

    /// Remove any saved Managed Agents Anthropic API key.
    pub fn clear_managed_api_key(&self) -> Result<()> {
        self.api_key_store.clear_api_key()
    }

    fn resolve_managed_api_key(
        &self,
        allow_keychain: bool,
    ) -> Result<Option<(String, ManagedApiKeySource)>> {
        if (allow_keychain || !self.api_key_store.uses_system_keychain())
            && let Some(key) = self.api_key_store.load_api_key()?
        {
            return Ok(Some((key, ManagedApiKeySource::Keychain)));
        }
        if let Some(key) = self.creds.env_api_key() {
            return Ok(Some((key, ManagedApiKeySource::Env)));
        }
        Ok(None)
    }

    fn require_managed_api_key(&self, allow_keychain: bool) -> Result<String> {
        self.resolve_managed_api_key(allow_keychain)?
            .map(|(k, _)| k)
            .ok_or_else(|| {
                Error::NotConfigured(
                    "No Anthropic API key configured for Managed Agents. Add one in Settings → Claude Cloud or set ANTHROPIC_API_KEY.".into(),
                )
            })
    }

    fn resolve_ccr_auth(&self, allow_keychain: bool) -> Result<(ResolvedOAuth, String)> {
        let oauth = self
            .creds
            .resolve_oauth(allow_keychain)
            .map_err(Error::Unauthorized)?
            .ok_or_else(|| {
                Error::NotConfigured(
                    "No Claude Code OAuth sign-in found. Sign in with `claude` or set CLAUDE_CODE_OAUTH_TOKEN.".into(),
                )
            })?;
        if let Some(org) = oauth.org_uuid.clone() {
            return Ok((oauth, org));
        }
        if let Ok(guard) = self.cached_org.lock()
            && let Some((tok, org)) = guard.as_ref()
            && tok == &oauth.access_token
        {
            return Ok((oauth, org.clone()));
        }
        let org =
            ccr::fetch_org_uuid(self.transport.as_ref(), &self.endpoints, &oauth.access_token)
                .map_err(|err| redact_error(err, &oauth.access_token))?;
        if let Ok(mut guard) = self.cached_org.lock() {
            *guard = Some((oauth.access_token.clone(), org.clone()));
        }
        Ok((oauth, org))
    }

    /// Inspect and verify connection status for both Claude Code Cloud and
    /// Managed Agents. Credentials found locally are checked against the
    /// remote API so revoked tokens or invalid keys are not reported as
    /// connected.
    pub fn auth_status(&self, allow_keychain: bool) -> CloudAuthStatus {
        let mut status = CloudAuthStatus::default();
        match self.creds.resolve_oauth(allow_keychain) {
            Ok(Some(oauth)) => {
                status.claude_code_source = Some(oauth.source);
                status.claude_code_plan = oauth.plan_label.clone();
                let org_result = if let Some(org) = oauth.org_uuid.clone() {
                    Ok(org)
                } else if let Ok(guard) = self.cached_org.lock()
                    && let Some((tok, org)) = guard.as_ref()
                    && tok == &oauth.access_token
                {
                    Ok(org.clone())
                } else {
                    ccr::fetch_org_uuid(
                        self.transport.as_ref(),
                        &self.endpoints,
                        &oauth.access_token,
                    )
                    .inspect(|org| {
                        if let Ok(mut guard) = self.cached_org.lock() {
                            *guard = Some((oauth.access_token.clone(), org.clone()));
                        }
                    })
                };
                match org_result {
                    Ok(org) => {
                        match ccr::list_environments(
                            self.transport.as_ref(),
                            &self.endpoints,
                            &oauth.access_token,
                            &org,
                        ) {
                            Ok(_) => {
                                status.claude_code_connected = true;
                                status.claude_code_org_uuid = Some(org);
                            }
                            Err(err) => {
                                status.claude_code_org_uuid = Some(org);
                                status.claude_code_note =
                                    Some(redact_secret(&err.to_string(), &oauth.access_token));
                            }
                        }
                    }
                    Err(err) => {
                        status.claude_code_note =
                            Some(redact_secret(&err.to_string(), &oauth.access_token));
                    }
                }
            }
            Ok(None) => {}
            Err(note) => {
                status.claude_code_note = Some(note);
            }
        }
        match self.resolve_managed_api_key(allow_keychain) {
            Ok(Some((key, source))) => {
                status.managed_agents_source = Some(source);
                status.managed_agents_key_hint = Some(mask_api_key(&key));
                match self.verify_managed_api_key(&key) {
                    Ok(_) => {
                        status.managed_agents_connected = true;
                    }
                    Err(err) => {
                        status.managed_agents_note = Some(redact_secret(&err.to_string(), &key));
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                status.managed_agents_note = Some(err.to_string());
            }
        }
        status
    }

    /// Verify that a Managed Agents API key is accepted by listing agents.
    pub fn verify_managed_api_key(&self, key: &str) -> Result<usize> {
        let trimmed = key.trim();
        let agents = managed::list_agents(self.transport.as_ref(), &self.endpoints, trimmed)
            .map_err(|err| redact_error(err, trimmed))?;
        Ok(agents.len())
    }

    /// List sessions for one specific backend, returning errors directly.
    pub fn list_sessions_for(
        &self,
        source: SessionSource,
        include_archived: bool,
        allow_keychain: bool,
    ) -> Result<Vec<CloudSession>> {
        let mut sessions = match source {
            SessionSource::ClaudeCodeCloud => {
                let (oauth, org) = self.resolve_ccr_auth(allow_keychain)?;
                ccr::list_sessions(
                    self.transport.as_ref(),
                    &self.endpoints,
                    &oauth.access_token,
                    &org,
                    include_archived,
                )
                .map_err(|err| redact_error(err, &oauth.access_token))?
            }
            SessionSource::ManagedAgent => {
                let key = self.require_managed_api_key(allow_keychain)?;
                managed::list_sessions(
                    self.transport.as_ref(),
                    &self.endpoints,
                    &key,
                    include_archived,
                )?
            }
        };
        sessions.sort_by(|a, b| {
            b.sort_timestamp_ms().cmp(&a.sort_timestamp_ms()).then_with(|| a.id.cmp(&b.id))
        });
        Ok(sessions)
    }

    /// List sessions from one or both backends, newest first.
    pub fn list_sessions(
        &self,
        source: Option<SessionSource>,
        include_archived: bool,
        allow_keychain: bool,
    ) -> ListSessionsResult {
        let mut out = ListSessionsResult::default();
        let want_ccr = source.is_none() || source == Some(SessionSource::ClaudeCodeCloud);
        let want_managed = source.is_none() || source == Some(SessionSource::ManagedAgent);

        if want_ccr {
            match self.list_sessions_for(
                SessionSource::ClaudeCodeCloud,
                include_archived,
                allow_keychain,
            ) {
                Ok(sessions) => out.sessions.extend(sessions),
                Err(Error::NotConfigured(_)) if source.is_none() => {}
                Err(err) => out.warnings.push(format!("Claude Code Cloud: {err}")),
            }
        }

        if want_managed {
            match self.list_sessions_for(
                SessionSource::ManagedAgent,
                include_archived,
                allow_keychain,
            ) {
                Ok(sessions) => out.sessions.extend(sessions),
                Err(Error::NotConfigured(_)) if source.is_none() => {}
                Err(err) => out.warnings.push(format!("Managed Agents: {err}")),
            }
        }

        out.sessions.sort_by(|a, b| {
            b.sort_timestamp_ms().cmp(&a.sort_timestamp_ms()).then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub fn list_managed_agents(&self) -> Result<Vec<ManagedAgentDef>> {
        self.list_managed_agents_with(true)
    }

    pub fn list_managed_agents_with(&self, allow_keychain: bool) -> Result<Vec<ManagedAgentDef>> {
        let key = self.require_managed_api_key(allow_keychain)?;
        managed::list_agents(self.transport.as_ref(), &self.endpoints, &key)
    }

    pub fn list_environments(
        &self,
        source: SessionSource,
        allow_keychain: bool,
    ) -> Result<Vec<CloudEnvironment>> {
        match source {
            SessionSource::ClaudeCodeCloud => {
                let (oauth, org) = self.resolve_ccr_auth(allow_keychain)?;
                ccr::list_environments(
                    self.transport.as_ref(),
                    &self.endpoints,
                    &oauth.access_token,
                    &org,
                )
                .map_err(|err| redact_error(err, &oauth.access_token))
            }
            SessionSource::ManagedAgent => {
                let key = self.require_managed_api_key(allow_keychain)?;
                managed::list_environments(self.transport.as_ref(), &self.endpoints, &key)
            }
        }
    }

    pub fn get_session(
        &self,
        source: SessionSource,
        session_id: &str,
        allow_keychain: bool,
    ) -> Result<CloudSession> {
        match source {
            SessionSource::ClaudeCodeCloud => {
                let (oauth, org) = self.resolve_ccr_auth(allow_keychain)?;
                ccr::get_session(
                    self.transport.as_ref(),
                    &self.endpoints,
                    &oauth.access_token,
                    &org,
                    session_id,
                )
                .map_err(|err| redact_error(err, &oauth.access_token))
            }
            SessionSource::ManagedAgent => {
                let key = self.require_managed_api_key(allow_keychain)?;
                managed::get_session(self.transport.as_ref(), &self.endpoints, &key, session_id)
            }
        }
    }

    pub fn list_events(
        &self,
        source: SessionSource,
        session_id: &str,
        allow_keychain: bool,
    ) -> Result<Vec<SessionEvent>> {
        match source {
            SessionSource::ClaudeCodeCloud => {
                let (oauth, org) = self.resolve_ccr_auth(allow_keychain)?;
                ccr::list_events(
                    self.transport.as_ref(),
                    &self.endpoints,
                    &oauth.access_token,
                    &org,
                    session_id,
                )
                .map_err(|err| redact_error(err, &oauth.access_token))
            }
            SessionSource::ManagedAgent => {
                let key = self.require_managed_api_key(allow_keychain)?;
                managed::list_events(self.transport.as_ref(), &self.endpoints, &key, session_id)
            }
        }
    }

    pub fn create_cloud_session(
        &self,
        req: &CreateCloudSessionRequest,
        allow_keychain: bool,
    ) -> Result<CloudSession> {
        let (oauth, org) = self.resolve_ccr_auth(allow_keychain)?;
        ccr::create_session(
            self.transport.as_ref(),
            &self.endpoints,
            &oauth.access_token,
            &org,
            req,
        )
        .map_err(|err| redact_error(err, &oauth.access_token))
    }

    pub fn create_managed_session(
        &self,
        req: &CreateManagedSessionRequest,
    ) -> Result<CreateManagedSessionResult> {
        self.create_managed_session_with(req, true)
    }

    pub fn create_managed_session_with(
        &self,
        req: &CreateManagedSessionRequest,
        allow_keychain: bool,
    ) -> Result<CreateManagedSessionResult> {
        let key = self.require_managed_api_key(allow_keychain)?;
        managed::create_session(self.transport.as_ref(), &self.endpoints, &key, req)
    }

    pub fn send_message(
        &self,
        source: SessionSource,
        session_id: &str,
        text: &str,
        allow_keychain: bool,
    ) -> Result<()> {
        match source {
            SessionSource::ClaudeCodeCloud => {
                let (oauth, org) = self.resolve_ccr_auth(allow_keychain)?;
                ccr::send_message(
                    self.transport.as_ref(),
                    &self.endpoints,
                    &oauth.access_token,
                    &org,
                    session_id,
                    text,
                )
                .map_err(|err| redact_error(err, &oauth.access_token))
            }
            SessionSource::ManagedAgent => {
                let key = self.require_managed_api_key(allow_keychain)?;
                managed::send_message(
                    self.transport.as_ref(),
                    &self.endpoints,
                    &key,
                    session_id,
                    text,
                )
            }
        }
    }

    pub fn send_tool_confirmation(
        &self,
        session_id: &str,
        tool_use_id: &str,
        allow: bool,
        deny_message: Option<&str>,
    ) -> Result<()> {
        self.send_tool_confirmation_with(session_id, tool_use_id, allow, deny_message, true)
    }

    pub fn send_tool_confirmation_with(
        &self,
        session_id: &str,
        tool_use_id: &str,
        allow: bool,
        deny_message: Option<&str>,
        allow_keychain: bool,
    ) -> Result<()> {
        let key = self.require_managed_api_key(allow_keychain)?;
        managed::send_tool_confirmation(
            self.transport.as_ref(),
            &self.endpoints,
            &key,
            session_id,
            tool_use_id,
            allow,
            deny_message,
        )
    }

    pub fn interrupt_managed_session(&self, session_id: &str) -> Result<()> {
        self.interrupt_managed_session_with(session_id, true)
    }

    pub fn interrupt_managed_session_with(
        &self,
        session_id: &str,
        allow_keychain: bool,
    ) -> Result<()> {
        let key = self.require_managed_api_key(allow_keychain)?;
        managed::interrupt(self.transport.as_ref(), &self.endpoints, &key, session_id)
    }

    pub fn archive_session(
        &self,
        source: SessionSource,
        session_id: &str,
        allow_keychain: bool,
    ) -> Result<CloudSession> {
        match source {
            SessionSource::ClaudeCodeCloud => {
                let (oauth, org) = self.resolve_ccr_auth(allow_keychain)?;
                ccr::archive_session(
                    self.transport.as_ref(),
                    &self.endpoints,
                    &oauth.access_token,
                    &org,
                    session_id,
                )
                .map_err(|err| redact_error(err, &oauth.access_token))
            }
            SessionSource::ManagedAgent => {
                let key = self.require_managed_api_key(allow_keychain)?;
                managed::archive_session(self.transport.as_ref(), &self.endpoints, &key, session_id)
            }
        }
    }

    pub fn stream_managed_events(
        &self,
        session_id: &str,
        stop: &AtomicBool,
        on_event: impl FnMut(SessionEvent),
    ) -> Result<()> {
        self.stream_managed_events_with_open(session_id, true, stop, || {}, on_event)
    }

    pub fn stream_managed_events_with(
        &self,
        session_id: &str,
        allow_keychain: bool,
        stop: &AtomicBool,
        on_event: impl FnMut(SessionEvent),
    ) -> Result<()> {
        self.stream_managed_events_with_open(session_id, allow_keychain, stop, || {}, on_event)
    }

    /// Follow live SSE events for a Managed Agent session, invoking `on_open`
    /// once the stream response headers arrive so callers can backfill REST
    /// history strictly after subscription without missing events in the gap.
    pub fn stream_managed_events_with_open(
        &self,
        session_id: &str,
        allow_keychain: bool,
        stop: &AtomicBool,
        on_open: impl FnMut(),
        on_event: impl FnMut(SessionEvent),
    ) -> Result<()> {
        let key = self.require_managed_api_key(allow_keychain)?;
        managed::stream_events(
            self.transport.as_ref(),
            &self.endpoints,
            &key,
            session_id,
            stop,
            on_open,
            on_event,
        )
    }
}

fn redact_secret(text: &str, secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return text.to_owned();
    }
    text.replace(trimmed, "<redacted>")
}

fn redact_error(err: Error, secret: &str) -> Error {
    match err {
        Error::Unauthorized(msg) => Error::Unauthorized(redact_secret(&msg, secret)),
        Error::Api(msg) => Error::Api(redact_secret(&msg, secret)),
        Error::Network(msg) => Error::Network(redact_secret(&msg, secret)),
        other => other,
    }
}
