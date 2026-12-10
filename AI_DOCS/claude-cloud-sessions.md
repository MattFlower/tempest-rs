# Claude Cloud & Managed Agents Sessions

Tempest supports viewing, creating, following, steering, and bridging remote sessions across both Anthropic cloud session planes via the headless `tempest-claude-cloud` crate, the `ClaudeCloudView` overlay (`crates/tempest-panels/src/claude_cloud_view.rs`), **Settings → Claude Cloud**, and the `tempest cloud` CLI.

## The Two Anthropic Remote Session Planes

### 1. Claude Code Cloud (`claude.ai/code`, `claude --cloud`, `claude --teleport`)
- **Beta header**: `anthropic-beta: ccr-byoc-2025-07-29`, `anthropic-version: 2023-06-01`
- **Authentication**: Reuses Claude Code's existing OAuth token (`CLAUDE_CODE_OAUTH_TOKEN`, `~/.claude/.credentials.json`, or macOS Keychain item `"Claude Code-credentials"` — the same lookup `tempest_core::subscription` uses) plus the organization UUID (`x-organization-uuid`), resolved from `CLAUDE_CODE_ORG_UUID`, `~/.claude.json` (`oauthAccount.organizationUuid`), or `GET /api/oauth/profile` (`anthropic-beta: oauth-2025-04-20`).
- **Endpoints**:
  - `GET /v1/environment_providers/private/organizations/{org_uuid}/environments`
  - `GET /v1/sessions`, `POST /v1/sessions`, `GET /v1/sessions/{id}`
  - `GET /v1/sessions/{id}/events`, `POST /v1/sessions/{id}/events`
  - `POST /v1/sessions/{id}/archive`
- **Local & browser integration**:
  - **Open in Browser**: opens `https://claude.ai/code/<session_id>` inside a Tempest browser tab.
  - **Teleport Here**: launches a local Claude tab running `claude --teleport <session_id>` with Tempest's `--settings` hooks, `--mcp-config`, and Keychain environment variables in a matching repository worktree (or the active worktree).
  - **Follow Live**: polls session status and events every 4 s off the main thread while active.

### 2. Anthropic Managed Agents (`managed-agents-2026-04-01`)
- **Beta header**: `anthropic-beta: managed-agents-2026-04-01`, `anthropic-version: 2023-06-01`
- **Authentication**: `x-api-key` from Tempest's dedicated Keychain service (`<channel>-claude-cloud`, separate from agents' environment variables, configurable in **Settings → Claude Cloud**), falling back to `ANTHROPIC_API_KEY`. Base URL defaults to `https://api.anthropic.com` and honors `ANTHROPIC_BASE_URL`.
- **Endpoints**:
  - `GET /v1/agents`, `GET /v1/environments`
  - `GET /v1/sessions`, `POST /v1/sessions`, `GET /v1/sessions/{id}`, `POST /v1/sessions/{id}/archive`
  - `GET /v1/sessions/{id}/events`, `POST /v1/sessions/{id}/events`
  - `GET /v1/sessions/{id}/events/stream` (Server-Sent Events)
- **Capabilities**:
  - **Live SSE streaming**: streams `agent.message`, `agent.tool_use`, `agent.tool_result`, `session.status_*`, and error events on a dedicated background thread with `AtomicBool` cancellation on view switch or close.
  - **Tool confirmations**: surfaces `agent.tool_use` events awaiting confirmation (`evaluated_permission: "ask"` / `stop_reason.type == "requires_action"`) with **Allow** / **Deny** (`user.tool_confirmation`).
  - **Interrupt**: sends `user.interrupt` to halt the current turn without tearing down the session.
  - **Connect Terminal**: opens a terminal tab running `ant beta:sessions connect <session_id>` when Anthropic's `ant` CLI is installed.

## Cloud sessions as worktrees
A Claude Code Cloud session can be listed under a repository in the sidebar. Core: `tempest_core::cloud_worktrees`. App: `app_view/cloud_worktrees.rs`.

- **Path**: it is named `claude-cloud://<session id>` wherever a worktree path is used (pane trees, saved state, terminal labels). It is neither a local path nor a host path: code that reads files must ask `cloud_worktrees::is_local_path`, not `!hosts::is_host_path`.
- **Kept in** `cloud-worktrees.json`: only sessions started from New Worktree → Claude Cloud or added with Show in Sidebar, not the account's whole list. Removing one leaves the session running; Archive ends it.
- **Tabs**: a Claude tab runs `claude --cloud <session id>` in a local terminal, in the repository's checkout. `claude --cloud` takes anything that is not a session id as the prompt of a **new** session, so `is_attachable_cloud_session_id` guards every id. Other kinds of tab, and commands that need files (`NEEDS_FILES`), are refused with a notice.
- **Status**: no hooks of ours run where the session does, so it is polled (`GET /v1/sessions/{id}`) every 15 s off the main thread, except once archived or terminated. The attention system gets it under the worktree path, in place of a terminal id. Running to idle counts a turn, as does an idle session whose `updated_at` moved on; a turn not seen is kept in `cloud-worktrees.json`. Having the worktree in front marks it seen.
- **Tests** must set `core.config.claude_path` to a stand-in: the real `claude` would attach to a session.

## Security & Testing
- All session, agent, environment, and tool-use IDs are validated (`[A-Za-z0-9_:-]+`, never starting with `-`, max 160 chars) before interpolation into API URLs, browser addresses, or CLI flags (`--teleport`, `ant beta:sessions connect`).
- The Managed Agents API key is kept in `<channel>-claude-cloud` (honoring `TEMPEST_KEYCHAIN_SERVICE`), never written to `config.json`, and only injected as `ANTHROPIC_API_KEY` into `ant beta:sessions connect` terminals (never into general agent or shell terminals unless explicitly configured by the user).
- `tempest-claude-cloud` provides an in-process `HttpTransport` trait with `fake::FakeAnthropicServer` (`test-support` feature) implementing both APIs and SSE streaming without binding TCP sockets, used by unit tests, `tempest cloud` CLI tests, and `tempest-app` GPUI harness tests.
