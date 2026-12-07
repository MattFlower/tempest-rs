use std::sync::atomic::AtomicBool;

use tempest_claude_cloud::fake::FakeAnthropicServer;
use tempest_claude_cloud::{
    CreateCloudSessionRequest, CreateManagedSessionRequest, ManagedRepoMount, SessionEventKind,
    SessionSource, SessionStatus, pending_tool_approvals,
};

#[test]
fn lists_creates_follows_steers_and_archives_both_backends() {
    let server = FakeAnthropicServer::start();
    let client = server.client();

    let status = client.auth_status(false);
    assert!(status.claude_code_connected);
    assert!(status.managed_agents_connected);
    assert_eq!(status.claude_code_plan.as_deref(), Some("Max 20x"));

    // List both backends together, sorted newest first.
    let listed = client.list_sessions(None, false, false);
    assert!(listed.warnings.is_empty(), "{:?}", listed.warnings);
    assert_eq!(listed.sessions.len(), 2);
    assert_eq!(listed.sessions[0].id, "sesn_01managed");
    assert_eq!(listed.sessions[0].source, SessionSource::ManagedAgent);
    assert_eq!(listed.sessions[0].status, SessionStatus::RequiresAction);
    assert_eq!(listed.sessions[1].id, "session_01cloud");
    assert_eq!(listed.sessions[1].source, SessionSource::ClaudeCodeCloud);
    assert_eq!(
        listed.sessions[1].web_url.as_deref(),
        Some("https://claude.ai/code/session_01cloud")
    );

    // Managed agent events + pending tool approval -> approve -> running.
    let events = client.list_events(SessionSource::ManagedAgent, "sesn_01managed", false).unwrap();
    let pending = pending_tool_approvals(&events);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].tool_use_id, "sevt_2");
    assert_eq!(pending[0].tool_name, "bash");

    client.send_tool_confirmation("sesn_01managed", "sevt_2", true, None).unwrap();
    let events_after =
        client.list_events(SessionSource::ManagedAgent, "sesn_01managed", false).unwrap();
    assert!(pending_tool_approvals(&events_after).is_empty());
    assert_eq!(
        client.get_session(SessionSource::ManagedAgent, "sesn_01managed", false).unwrap().status,
        SessionStatus::Running
    );

    // Interrupt moves Managed Agent back to idle.
    client.interrupt_managed_session("sesn_01managed").unwrap();
    assert_eq!(
        client.get_session(SessionSource::ManagedAgent, "sesn_01managed", false).unwrap().status,
        SessionStatus::Idle
    );

    // SSE live streaming delivers events cleanly.
    let stop = AtomicBool::new(false);
    let mut streamed = Vec::new();
    client.stream_managed_events("sesn_01managed", &stop, |ev| streamed.push(ev)).unwrap();
    assert_eq!(streamed.len(), 1);
    assert_eq!(streamed[0].kind, SessionEventKind::AgentMessage);
    assert_eq!(streamed[0].text, "Live streamed update from SSE.");

    // Send follow-up message to Claude Code Cloud session.
    client
        .send_message(
            SessionSource::ClaudeCodeCloud,
            "session_01cloud",
            "Also add a regression test",
            false,
        )
        .unwrap();
    let cloud_events =
        client.list_events(SessionSource::ClaudeCodeCloud, "session_01cloud", false).unwrap();
    assert!(cloud_events.iter().any(|e| e.text.contains("regression test")));

    // Create new Claude Code Cloud session (auto-discovering cloud environment).
    let created_cloud = client
        .create_cloud_session(
            &CreateCloudSessionRequest {
                prompt: "Implement feature X".into(),
                title: Some("Feature X".into()),
                environment_id: None,
                repo_url: Some("https://github.com/acme/tempest".into()),
                branch: Some("main".into()),
                model: Some("claude-opus-4-6".into()),
            },
            false,
        )
        .unwrap();
    assert_eq!(created_cloud.source, SessionSource::ClaudeCodeCloud);
    assert_eq!(created_cloud.title, "Feature X");
    assert_eq!(created_cloud.branch.as_deref(), Some("main"));

    // Create new Managed Agent session with agent + env + repo mount + branch + model + prompt.
    let agents = client.list_managed_agents().unwrap();
    let envs = client.list_environments(SessionSource::ManagedAgent, false).unwrap();
    let created_managed_res = client
        .create_managed_session(&CreateManagedSessionRequest {
            agent_id: agents[0].id.clone(),
            environment_id: envs[0].id.clone(),
            title: Some("Security Sweep".into()),
            model: Some("claude-opus-4-6".into()),
            prompt: Some("Scan for unsafe blocks".into()),
            repo: Some(ManagedRepoMount {
                url: "https://github.com/acme/tempest".into(),
                mount_path: "/workspace/tempest".into(),
                branch: Some("release".into()),
                authorization_token: None,
            }),
        })
        .unwrap();
    assert!(created_managed_res.prompt_error.is_none());
    let created_managed = created_managed_res.session;
    assert_eq!(created_managed.source, SessionSource::ManagedAgent);
    assert_eq!(created_managed.title, "Security Sweep");
    assert_eq!(created_managed.status, SessionStatus::Running);
    assert_eq!(created_managed.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(created_managed.branch.as_deref(), Some("release"));
    let created_events =
        client.list_events(SessionSource::ManagedAgent, &created_managed.id, false).unwrap();
    assert!(created_events.iter().any(|e| e.text.contains("Scan for unsafe blocks")));

    // Archiving a Managed session sets status=Archived even when the wire status is "terminated".
    let archived_managed =
        client.archive_session(SessionSource::ManagedAgent, &created_managed.id, false).unwrap();
    assert_eq!(archived_managed.status, SessionStatus::Archived);

    // Archive hides session unless `include_archived` is requested.
    let archived =
        client.archive_session(SessionSource::ClaudeCodeCloud, &created_cloud.id, false).unwrap();
    assert_eq!(archived.status, SessionStatus::Archived);
    let active_only = client.list_sessions(Some(SessionSource::ClaudeCodeCloud), false, false);
    assert!(!active_only.sessions.iter().any(|s| s.id == created_cloud.id));
    let with_archived = client.list_sessions(Some(SessionSource::ClaudeCodeCloud), true, false);
    assert!(with_archived.sessions.iter().any(|s| s.id == created_cloud.id));
}

#[test]
fn single_connected_backend_works_without_warnings() {
    let server = FakeAnthropicServer::start();
    let managed_only = server.client_with(false, true);
    let listed = managed_only.list_sessions(None, false, false);
    assert!(listed.warnings.is_empty());
    assert_eq!(listed.sessions.len(), 1);
    assert_eq!(listed.sessions[0].source, SessionSource::ManagedAgent);

    let cloud_only = server.client_with(true, false);
    let listed = cloud_only.list_sessions(None, false, false);
    assert!(listed.warnings.is_empty());
    assert_eq!(listed.sessions.len(), 1);
    assert_eq!(listed.sessions[0].source, SessionSource::ClaudeCodeCloud);
}

#[test]
fn parses_ccr_tool_results_parallel_tool_calls_rescheduling_and_rejects_bad_creds() {
    use serde_json::json;
    use std::sync::Arc;
    use tempest_claude_cloud::credentials::{
        MemoryApiKeyStore, OAuthCredentialSource, ResolvedOAuth, StaticOAuthProvider,
    };
    use tempest_claude_cloud::{CloudClient, ccr};

    assert_eq!(SessionStatus::parse("rescheduling"), SessionStatus::Rescheduling);
    assert!(SessionStatus::Rescheduling.is_active());

    // CCR user event carrying tool_result is classified as ToolResult, not UserMessage.
    let user_tool_result = json!({
        "type": "user",
        "uuid": "u1",
        "message": {
            "role": "user",
            "content": [
                { "type": "tool_result", "tool_use_id": "tu_1", "content": "exit 0", "is_error": false }
            ]
        }
    });
    let parsed = ccr::parse_events(&user_tool_result);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].kind, SessionEventKind::ToolResult);
    assert_eq!(parsed[0].tool_use_id.as_deref(), Some("tu_1"));
    assert_eq!(parsed[0].text, "exit 0");

    // CCR assistant event with text + two parallel tool_use blocks emits three distinct events.
    let parallel = json!({
        "type": "assistant",
        "uuid": "a1",
        "message": {
            "role": "assistant",
            "content": [
                { "type": "text", "text": "Checking two files." },
                { "type": "tool_use", "id": "tu_a", "name": "Read", "input": { "path": "a.rs" } },
                { "type": "tool_use", "id": "tu_b", "name": "Grep", "input": { "pattern": "foo" } }
            ]
        }
    });
    let parsed = ccr::parse_events(&parallel);
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].kind, SessionEventKind::AgentMessage);
    assert_eq!(parsed[1].kind, SessionEventKind::ToolUse);
    assert_eq!(parsed[1].tool_name.as_deref(), Some("Read"));
    assert_eq!(parsed[1].tool_use_id.as_deref(), Some("tu_a"));
    assert_eq!(parsed[2].kind, SessionEventKind::ToolUse);
    assert_eq!(parsed[2].tool_name.as_deref(), Some("Grep"));
    assert_eq!(parsed[2].tool_use_id.as_deref(), Some("tu_b"));

    // Invalid credentials must not report connected in auth_status.
    let server = FakeAnthropicServer::start();
    let bad_client = CloudClient::with_parts(
        server.endpoints(),
        Arc::new(server),
        Arc::new(MemoryApiKeyStore::with_key("sk-ant-revoked")),
        Arc::new(StaticOAuthProvider {
            oauth: Some(ResolvedOAuth {
                access_token: "oauth-revoked".into(),
                org_uuid: None,
                source: OAuthCredentialSource::Env,
                plan_label: None,
            }),
            env_api_key: None,
        }),
    );
    let st = bad_client.auth_status(false);
    assert!(!st.claude_code_connected);
    assert!(st.claude_code_note.is_some());
    assert!(!st.managed_agents_connected);
    assert!(st.managed_agents_note.is_some());
}
