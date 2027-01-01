//! Preparing a coding agent's launch on an SSH host: the helpers there,
//! the hooks and MCP configuration written for it, a resumed session's
//! check, and the Keychain variables sent only where the user allowed.
//!
//! Shared by the app (a tab opened in a host folder) and the `tempest`
//! command line on this Mac (an agent started in a worktree placed on a
//! host).

use std::collections::BTreeMap;
use std::time::Duration;

use tempest_core::hosts;
use tempest_core::issue::ImageFolder as _;
use tempest_hc::windows::NO_GIT_FOR_WINDOWS;
use tempest_hc::{ExecOutput, HcClient, HcError};

use crate::host_images::HostImageFolder;
use crate::types::AgentKind;
use crate::windows_agent;

/// Timeout for quick filesystem steps on the host.
const FS_TIMEOUT: Duration = Duration::from_secs(20);
/// Timeout for probing Codex hook trust on a remote host.
const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Probe a connected SSH host (read-only) for OS/arch, `$HOME`, and installed
/// `tempest` / `tempest-hook` versions. Installs nothing.
pub fn probe_host_helpers(
    client: &HcClient,
    machine: &str,
    expected_version: &str,
) -> Result<tempest_core::host_helpers::HostHelpersStatus, String> {
    let out = match client.exec_argv(
        Some(machine),
        &["/bin/sh", "-c", tempest_core::host_helpers::PROBE_HOST_HELPERS_SCRIPT],
        None,
        &BTreeMap::new(),
        None,
        FS_TIMEOUT,
    ) {
        Err(error) if error.kind() != Some(NO_GIT_FOR_WINDOWS) => {
            return Err(hc_error(machine, error));
        }
        out => out,
    };
    if let Some(windows) = client.known_windows(machine) {
        // There are no helpers for it, whatever the script made of it.
        return Ok(tempest_core::host_helpers::HostHelpersStatus::Unsupported {
            os: "Windows".to_owned(),
            arch: windows.arch,
            home: windows.home,
        });
    }
    let out = out.map_err(|error| hc_error(machine, error))?;
    if out.timed_out {
        return Err(format!("Checking Tempest helpers on {machine} timed out."));
    }
    if !out.succeeded() {
        let reason = helper_stderr_detail(&out);
        return Err(if reason.is_empty() {
            format!("Could not check Tempest helpers on {machine}.")
        } else {
            reason
        });
    }
    tempest_core::host_helpers::parse_probe_output(
        &String::from_utf8_lossy(&out.stdout),
        expected_version,
    )
}

fn helper_stderr_detail(out: &ExecOutput) -> String {
    let raw = String::from_utf8_lossy(&out.stderr);
    let kept = if out.truncated {
        match raw.rsplit_once('\n') {
            Some((whole, _)) => whole,
            None => "",
        }
    } else {
        raw.as_ref()
    };
    tempest_core::redact::without_secrets_in_output_with_path_headers(kept).trim().to_owned()
}

fn hc_error(machine: &str, error: HcError) -> String {
    match error.kind() {
        Some("unavailable") => format!("{machine} is out of reach."),
        Some("machine_unknown") => format!("{machine} is no longer one of the hosts."),
        Some("not_found") => "Not found".to_owned(),
        Some("not_text") => "This file is not text.".to_owned(),
        _ => tempest_core::redact::without_secrets_in_output_with_path_headers(&error.to_string()),
    }
}

static CODEX_HOST_TRUST_CACHE: std::sync::OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<(String, String), tempest_core::agents::CodexHookTrust>,
    >,
> = std::sync::OnceLock::new();

/// Clear cached Codex hook trust hashes for `machine` (e.g. after updating helpers).
pub fn clear_codex_host_trust_cache(machine: &str) {
    if let Some(cache) = CODEX_HOST_TRUST_CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(m, _), _| m != machine);
    }
}

/// Inputs for preparing a coding agent launch on an SSH host off the main thread.
pub struct HostAgentLaunchRequest<'a> {
    pub machine: &'a str,
    pub remote_folder: &'a str,
    pub remote_cwd: &'a str,
    pub worktree_path: &'a str,
    pub folder_name: &'a str,
    pub terminal_id: &'a str,
    pub kind: &'a str,
    pub resume: bool,
    pub session_id: Option<&'a str>,
    /// When true (e.g. opt-in exact resume during Move Worktree to Host), `session_id` MUST be
    /// valid and present at its exact expected path on the host along a symlink-free ancestor
    /// chain (and match `expected_session_sha256` if supplied); otherwise refuse launch instead
    /// of silently starting a fresh session without a hand-off prompt.
    pub require_exact_session: bool,
    /// Optional expected SHA-256 of the uploaded exact-resume transcript verified on the opened FD.
    pub expected_session_sha256: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub config: &'a tempest_core::config::AppConfig,
    /// Explicit per-host opt-in from `HostFolders::forward_keys(machine)`.
    pub forward_keys: bool,
    /// Keychain store, consulted *only* when `forward_keys` is true.
    pub secrets: Option<&'a dyn tempest_core::secrets::SecretStore>,
    /// Cached helper status if already probed; when `None`, probes now.
    pub known_helpers: Option<tempest_core::host_helpers::HostHelpersStatus>,
}

/// Result of preparing a coding agent launch on an SSH host.
pub struct PreparedHostAgent {
    pub command: tempest_core::agents::AgentCommand,
    /// Fresh helper probe result, when this launch probed the host.
    pub probed_helpers: Option<tempest_core::host_helpers::HostHelpersStatus>,
}

fn write_remote_private_file(
    client: &HcClient,
    machine: &str,
    dir: &str,
    name: &str,
    contents: &str,
) -> Result<String, String> {
    let out = client
        .exec_argv(
            Some(machine),
            &["/bin/sh", "-c", hosts::REMOTE_WRITE_PRIVATE_FILE_SCRIPT, "_", dir, name],
            None,
            &BTreeMap::new(),
            Some(contents.as_bytes()),
            FS_TIMEOUT,
        )
        .map_err(|error| hc_error(machine, error))?;
    if !out.succeeded() {
        let reason = helper_stderr_detail(&out);
        return Err(if reason.is_empty() {
            format!("Could not write {name} on {machine}")
        } else {
            reason
        });
    }
    Ok(format!("{}/{name}", dir.trim_end_matches('/')))
}

fn remote_session_exists(
    client: &HcClient,
    machine: &str,
    kind: &str,
    session_id: &str,
    remote_cwd: &str,
    strict_exact: bool,
    expected_sha256: Option<&str>,
) -> Result<bool, String> {
    if strict_exact && matches!(kind, "claude" | "pi") {
        // FD-bound ancestor-symlink-safe probe (plus optional SHA-256 content identity check)
        // so swapping a project directory or symlink after upload can never launch another session.
        const STRICT_EXACT_PROBE_PY: &str = r#"import hashlib, os, stat, sys
home = os.path.realpath(os.environ.get("HOME", ""))
rel, filename, want_full, want_sha = sys.argv[1:5]
if not home.startswith("/") or home == "/":
    sys.exit(1)
parts = rel.split("/")
if not parts or any(not p or p in (".", "..") or "/" in p or "\\" in p or "\x00" in p for p in parts):
    sys.exit(1)
if not filename or filename in (".", "..") or "/" in filename or "\\" in filename or "\x00" in filename:
    sys.exit(1)
if want_full and f"{home}/{rel}/{filename}" != want_full:
    sys.exit(1)
try:
    cur = os.open(home, os.O_RDONLY | os.O_DIRECTORY)
except OSError:
    sys.exit(1)
for part in parts:
    try:
        nxt = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=cur)
    except OSError:
        os.close(cur)
        sys.exit(1)
    os.close(cur)
    cur = nxt
try:
    fd = os.open(filename, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=cur)
except OSError:
    os.close(cur)
    sys.exit(1)
os.close(cur)
try:
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode):
        sys.exit(1)
    if want_sha:
        h = hashlib.sha256()
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            h.update(chunk)
        if h.hexdigest() != want_sha:
            sys.exit(1)
finally:
    os.close(fd)
sys.exit(0)
"#;
        let (rel, filename, want_full) = if kind == "claude" {
            (
                format!(
                    ".claude/projects/{}",
                    tempest_core::agents::claude_project_dir_name(remote_cwd)
                ),
                format!("{session_id}.jsonl"),
                String::new(),
            )
        } else {
            let Some(name) = std::path::Path::new(session_id).file_name().and_then(|s| s.to_str())
            else {
                return Ok(false);
            };
            (
                format!(
                    ".pi/agent/sessions/{}",
                    tempest_core::move_to_host::pi_project_dir_name(remote_cwd)
                ),
                name.to_owned(),
                session_id.to_owned(),
            )
        };
        let want_sha = expected_sha256.unwrap_or("");
        let argv = [
            "python3",
            "-c",
            STRICT_EXACT_PROBE_PY,
            rel.as_str(),
            filename.as_str(),
            want_full.as_str(),
            want_sha,
        ];
        let out = client
            .exec_argv(Some(machine), &argv, None, &BTreeMap::new(), None, FS_TIMEOUT)
            .map_err(|error| hc_error(machine, error))?;
        return if out.succeeded() {
            Ok(true)
        } else if !out.timed_out && out.code == Some(1) {
            Ok(false)
        } else {
            let detail = helper_stderr_detail(&out);
            Err(if out.timed_out {
                format!("Session check timed out on {machine}")
            } else if detail.is_empty() {
                format!("Session check failed on {machine} (exit {:?})", out.code)
            } else {
                detail
            })
        };
    }

    let (script, args): (&str, Vec<String>) = match kind {
        "claude" => (
            hosts::REMOTE_CLAUDE_SESSION_EXISTS_SCRIPT,
            vec![session_id.to_owned(), tempest_core::agents::claude_project_dir_name(remote_cwd)],
        ),
        "antigravity" => (hosts::REMOTE_AGY_SESSION_EXISTS_SCRIPT, vec![session_id.to_owned()]),
        "pi" => (hosts::REMOTE_FILE_EXISTS_SCRIPT, vec![session_id.to_owned()]),
        "codex" => (hosts::REMOTE_CODEX_SESSION_EXISTS_SCRIPT, vec![session_id.to_owned()]),
        "vibe" => (hosts::REMOTE_VIBE_SESSION_EXISTS_SCRIPT, vec![session_id.to_owned()]),
        _ => return Ok(false),
    };
    let mut argv = vec!["/bin/sh", "-c", script, "_"];
    for arg in &args {
        argv.push(arg.as_str());
    }
    let out = client
        .exec_argv(Some(machine), &argv, None, &BTreeMap::new(), None, FS_TIMEOUT)
        .map_err(|error| hc_error(machine, error))?;
    if out.succeeded() {
        Ok(true)
    } else if !out.timed_out && out.code == Some(1) {
        Ok(false)
    } else {
        let detail = helper_stderr_detail(&out);
        Err(if out.timed_out {
            format!("Session check timed out on {machine}")
        } else if detail.is_empty() {
            format!("Session check failed on {machine} (exit {:?})", out.code)
        } else {
            detail
        })
    }
}

fn probe_remote_codex_trust(
    client: &HcClient,
    machine: &str,
    hooks_toml: &str,
    remote_cwd: &str,
) -> Option<tempest_core::agents::CodexHookTrust> {
    let cache = CODEX_HOST_TRUST_CACHE.get_or_init(Default::default);
    let key = (machine.to_owned(), hooks_toml.to_owned());
    if let Some(found) = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&key) {
        return Some(found.clone());
    }
    let (carried, req) = hosts::codex_probe_inputs(hooks_toml, remote_cwd);
    let out = client
        .exec_argv(
            Some(machine),
            &["/bin/sh", "-c", hosts::REMOTE_CODEX_PROBE_SCRIPT, "_", remote_cwd, &carried, &req],
            None,
            &BTreeMap::new(),
            None,
            CODEX_PROBE_TIMEOUT,
        )
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let trust = stdout.lines().find_map(|line| {
        let message: serde_json::Value = serde_json::from_str(line).ok()?;
        (message["id"] == 2)
            .then(|| tempest_core::agents::parse_hooks_list_trust(&message))
            .flatten()
    })?;
    cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, trust.clone());
    Some(trust)
}

/// Build the remote agent environment and a separate non-secret Tempest context
/// snapshot (captured before Keychain secrets are inserted) safe to write into
/// Mistral Vibe's plugin `mcp.json`.
fn build_host_agent_env(
    req: &HostAgentLaunchRequest<'_>,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    use tempest_core::agents::{
        CHANGE_REVIEW_ENV, GIVEN_ENV_NAMES, HOST_AGENT_ARGS_ENV, HOST_FOLDER_ENV, HOST_MACHINE_ENV,
        HostAgentArgs, MCP_TOOLS_ENV, terminal_context_env,
    };
    use tempest_core::config::McpToolConfig;

    let mut env = terminal_context_env(req.terminal_id, req.worktree_path, None, None, req.kind);
    env.insert("TEMPEST_WORKTREE_NAME".to_owned(), req.folder_name.to_owned());
    env.insert("TEMPEST_WORKSPACE_NAME".to_owned(), req.folder_name.to_owned());
    env.insert(HOST_MACHINE_ENV.to_owned(), req.machine.to_owned());
    env.insert(HOST_FOLDER_ENV.to_owned(), req.remote_folder.to_owned());
    let resolved_mcp = McpToolConfig::resolved(req.config.mcp_tools.as_ref());
    if let Ok(text) = serde_json::to_string(&resolved_mcp) {
        env.insert(MCP_TOOLS_ENV.to_owned(), text);
    }
    if let Ok(text) = serde_json::to_string(&HostAgentArgs::from_config(req.config)) {
        env.insert(HOST_AGENT_ARGS_ENV.to_owned(), text);
    }
    let review = req.config.change_review.unwrap_or_default();
    env.insert(CHANGE_REVIEW_ENV.to_owned(), review.key().to_owned());
    // Snapshot Tempest's own context variables BEFORE any Keychain secrets are
    // inserted so a user-configured Keychain secret named `TEMPEST_*` can never
    // leak into Vibe's `mcp.json` or remote shell arguments.
    let vibe_mcp_env: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| k.starts_with("TEMPEST_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.extend([
        ("TERM".to_owned(), "xterm-256color".to_owned()),
        ("COLORTERM".to_owned(), "truecolor".to_owned()),
        ("TERM_PROGRAM".to_owned(), "tempest".to_owned()),
        ("TERM_PROGRAM_VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
    ]);

    // Forward Keychain variables ONLY when the user explicitly opted in for this host.
    if req.forward_keys
        && let Some(secrets) = req.secrets
    {
        let names = match req.kind {
            "claude" => req.config.claude_env_var_names.as_deref(),
            "codex" => req.config.codex_env_var_names.as_deref(),
            "pi" => req.config.pi_env_var_names.as_deref(),
            "antigravity" => req.config.antigravity_env_var_names.as_deref(),
            "vibe" => req.config.vibe_env_var_names.as_deref(),
            _ => None,
        };
        if let Some(names) = names {
            let mut sent = Vec::new();
            for name in names {
                if let Ok(Some(value)) = secrets.get(name) {
                    env.insert(name.clone(), value);
                    sent.push(name.as_str());
                }
            }
            if !sent.is_empty() {
                env.insert(GIVEN_ENV_NAMES.to_owned(), sent.join(","));
            }
        }
    }
    (env, vibe_mcp_env)
}

/// A prompt that is too long for a command line on Windows. The agent is told to
/// read it from a file in its folder, which is not there until [`Self::save`].
pub struct PromptToSave<'a> {
    client: &'a HcClient,
    machine: &'a str,
    /// See [`HostAgentOptions::approved_target`].
    approved_target: Option<&'a str>,
    folder: &'a str,
    /// What its own folder is called, which no other prompt's is.
    name: String,
    prompt: String,
}

/// A [`PromptToSave`] whose file is there.
pub struct SavedPrompt<'a>(PromptToSave<'a>);

impl SavedPrompt<'_> {
    /// Take the file away again, for an agent that is not started after all. It
    /// stays if the machine cannot be reached.
    pub fn remove(self) {
        let _ = self.0.run(windows_agent::REMOVE_PROMPT_FOLDER_SCRIPT);
    }
}

impl<'a> PromptToSave<'a> {
    /// Write the file, before the agent is started. If that fails, nothing of
    /// the prompt is left there.
    pub fn save(self) -> Result<SavedPrompt<'a>, String> {
        let machine = self.machine;
        if let Some(approved) = self.approved_target {
            let machines = self.client.machines().map_err(|error| hc_error(machine, error))?;
            if !machines.iter().any(|now| now.name == machine && now.target == approved) {
                return Err(format!(
                    "{machine} is another machine now, so the prompt was not sent"
                ));
            }
        }
        // Until this has made the folder, there is none of its own to take away.
        let made = self.run(windows_agent::MAKE_PROMPT_FOLDER_SCRIPT)?;
        if !made.succeeded() {
            let said = helper_stderr_detail(&made);
            return Err(if said.is_empty() {
                format!("The prompt could not be saved on {machine}.")
            } else {
                format!("The prompt could not be saved on {machine}: {said}")
            });
        }
        let path = format!("{}/{}", self.folder, windows_agent::saved_prompt_path(&self.name));
        let written = HostImageFolder { client: self.client, machine, worktree: self.folder }
            .write(std::path::Path::new(&path), self.prompt.as_bytes());
        let saved = SavedPrompt(self);
        if let Err(error) = written {
            saved.remove();
            return Err(format!("The prompt could not be saved: {error}"));
        }
        Ok(saved)
    }

    /// Run one of the scripts for a prompt's own folder.
    fn run(&self, script: &str) -> Result<ExecOutput, String> {
        let argv = ["/bin/sh", "-c", script, "_", self.folder, &self.name];
        self.client
            .exec_argv(
                Some(self.machine),
                &argv,
                None,
                &BTreeMap::new(),
                None,
                windows_agent::WITHIN,
            )
            .map_err(|error| hc_error(self.machine, error))
    }
}

/// What starts an agent in `folder` on `machine`, which runs Windows. A prompt
/// that does not fit on the command line has to be saved there first: the agent
/// is told where.
fn windows_command<'a>(
    client: &'a HcClient,
    machine: &'a str,
    approved_target: Option<&'a str>,
    folder: &'a str,
    spec: &hosts::HostAgentSpec<'_>,
) -> Result<(Vec<String>, Option<PromptToSave<'a>>), String> {
    let unsupported = || format!("Unsupported host agent kind: {}", spec.kind);
    let agent = AgentKind::parse(spec.kind).ok_or_else(unsupported)?;
    let find = hosts::host_agent_program(spec.kind).map(windows_agent::find_argv);
    let find = find.ok_or_else(unsupported)?;
    let find: Vec<&str> = find.iter().map(String::as_str).collect();
    let out = client
        .exec_argv(Some(machine), &find, None, &BTreeMap::new(), None, windows_agent::WITHIN)
        .map_err(|error| hc_error(machine, error))?;
    let code = out.code.filter(|_| !out.timed_out && !out.truncated);
    let program = windows_agent::read_found(machine, agent, code, &out.text())?
        .ok_or_else(|| format!("{} is not installed on {machine}", agent.default_label()))?;
    let asking = |prompt: Option<&str>| {
        let spec = hosts::HostAgentSpec { prompt, ..spec.clone() };
        let arguments = hosts::host_agent_arguments(&spec).ok_or_else(unsupported)?;
        Ok::<_, String>([program.clone(), arguments].concat())
    };
    let whole = asking(spec.prompt)?;
    if windows_agent::fits(&whole) {
        return Ok((whole, None));
    }
    let name = uuid::Uuid::new_v4().to_string();
    let instead = spec.prompt.map(|all| windows_agent::read_saved_prompt(&name, all, folder));
    let shorter = asking(instead.as_deref())?;
    let Some(prompt) = spec.prompt.filter(|_| windows_agent::fits(&shorter)) else {
        return Err(format!(
            "The arguments {} is started with are too long for Windows",
            agent.default_label()
        ));
    };
    let prompt = prompt.to_owned();
    Ok((shorter, Some(PromptToSave { client, machine, approved_target, folder, name, prompt })))
}

/// Prepare a coding agent launch on an SSH host: probe helpers if needed,
/// inject hooks and MCP config when matching helpers are installed, check
/// remote session existence for resume, and attach Keychain env vars *only*
/// when the user opted in for this host.
pub fn prepare_host_agent_launch(
    client: &HcClient,
    req: &HostAgentLaunchRequest<'_>,
) -> Result<PreparedHostAgent, String> {
    prepare_host_agent_launch_with(client, req, &HostAgentOptions::default())
}

/// Probe a connected SSH host for `omlx-cli` (or `omlx`) through its login
/// shell. Returns `Ok(Some(path))` when found, `Ok(None)` when not installed,
/// or `Err` on transport/timeout failure.
pub fn probe_remote_omlx(client: &HcClient, machine: &str) -> Result<Option<String>, String> {
    let argv_owned = hosts::remote_omlx_probe_argv();
    let argv: Vec<&str> = argv_owned.iter().map(String::as_str).collect();
    let out = client
        .exec_argv(Some(machine), &argv, None, &BTreeMap::new(), None, FS_TIMEOUT)
        .map_err(|error| hc_error(machine, error))?;
    if out.timed_out {
        return Err(format!("Checking oMLX on {machine} timed out."));
    }
    if !out.succeeded() {
        return Ok(None);
    }
    Ok(hosts::parse_remote_omlx_probe_output(&out.text()))
}

/// a tab opened in the app does.
#[derive(Clone, Debug, Default)]
pub struct HostAgentOptions<'a> {
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub plan_mode: bool,
    pub use_omlx: bool,
    /// How the machine was reached when the agent was asked for. A prompt that
    /// has to be saved there first is not sent to another one that has been
    /// given its name since.
    pub approved_target: Option<&'a str>,
}

/// [`prepare_host_agent_launch`], with a model, effort or plan mode.
pub fn prepare_host_agent_launch_with(
    client: &HcClient,
    req: &HostAgentLaunchRequest<'_>,
    options: &HostAgentOptions<'_>,
) -> Result<PreparedHostAgent, String> {
    let (prepared, prompt) = prepare_host_agent_launch_unsaved(client, req, options)?;
    if let Some(prompt) = prompt {
        prompt.save()?;
    }
    Ok(prepared)
}

/// [`prepare_host_agent_launch_with`], but a prompt that has to be saved in the
/// agent's folder is yet to be: for a caller that first makes sure what is in
/// that folder.
pub fn prepare_host_agent_launch_unsaved<'a>(
    client: &'a HcClient,
    req: &HostAgentLaunchRequest<'a>,
    options: &HostAgentOptions<'a>,
) -> Result<(PreparedHostAgent, Option<PromptToSave<'a>>), String> {
    use std::path::Path;
    use tempest_core::agents::{
        ANTIGRAVITY_MCP_ALLOW_RULE, AgentCommand, GIVEN_ENV_NAMES, PI_EXTENSION,
        antigravity_args_override_settings, antigravity_change_review_plugin_json,
        antigravity_change_review_skill_md, antigravity_hooks_json, claude_session_settings,
        codex_args_override_hooks, codex_hooks_toml, codex_host_mcp_server_toml, mcp_servers_json,
        pi_change_review_extension, pi_change_review_extension_name, short_hash,
        vibe_change_review_skill_md, vibe_hooks_toml, vibe_mcp_json, vibe_mcp_wrapper_script,
        vibe_plugin_json,
    };
    use tempest_core::config::{ChangeReviewMode, McpToolConfig};
    use tempest_core::host_helpers::{
        HostHelperPaths, HostHelpersStatus, validate_remote_session_id,
    };
    use tempest_core::hosts::{HostAgentInjection, HostAgentSpec, host_agent_command};

    let configured: &[String] = match req.kind {
        "claude" => &req.config.claude_args,
        "codex" => req.config.codex_args.as_deref().unwrap_or(&[]),
        "pi" => req.config.pi_args.as_deref().unwrap_or(&[]),
        "antigravity" => req.config.antigravity_args.as_deref().unwrap_or(&[]),
        "vibe" => req.config.vibe_args.as_deref().unwrap_or(&[]),
        other => return Err(format!("Unsupported host agent kind: {other}")),
    };

    let remote_omlx = if options.use_omlx {
        if !matches!(req.kind, "claude" | "codex" | "pi" | "vibe") {
            return Err(format!(
                "oMLX is not supported for {} on {} (supported: claude, codex, pi, vibe).",
                req.kind, req.machine
            ));
        }
        let Some(path) = probe_remote_omlx(client, req.machine)? else {
            return Err(format!("oMLX (omlx-cli) was not found on {}.", req.machine));
        };
        Some(path)
    } else {
        None
    };

    let mut probed_helpers = None;
    let helpers_status = match req.known_helpers.clone() {
        Some(status) => Some(status),
        None => match probe_host_helpers(client, req.machine, env!("CARGO_PKG_VERSION")) {
            Ok(status) => {
                probed_helpers = Some(status.clone());
                Some(status)
            }
            Err(_) => None,
        },
    };
    // There are no helpers for Windows, so a host that may have them is not asked.
    let on_windows = helpers_status.as_ref().is_none_or(|status| status.target().is_none())
        && client
            .windows_machine(req.machine)
            .map_err(|error| hc_error(req.machine, error))?
            .is_some();
    if on_windows && options.use_omlx {
        return Err(format!("oMLX does not run on Windows, which is what {} runs.", req.machine));
    }

    let (mut env, vibe_mcp_env) = build_host_agent_env(req);

    // Preserve exact-session vs generic-continue semantics:
    // - If a specific saved `session_id` was requested, verify it exists on the
    //   host; if confirmed missing (or invalid), start a fresh session rather
    //   than silently resuming a different conversation with `-c`/`--continue`.
    // - If checking the remote session fails due to a transient transport or
    //   probe error, surface that error instead of opening the wrong session.
    let (effective_resume, valid_session) = match req.session_id {
        Some(raw) => match validate_remote_session_id(req.kind, raw) {
            Some(id) => {
                if remote_session_exists(
                    client,
                    req.machine,
                    req.kind,
                    &id,
                    req.remote_cwd,
                    req.require_exact_session,
                    req.expected_session_sha256,
                )? {
                    (true, Some(id))
                } else if req.require_exact_session {
                    return Err(format!(
                        "Uploaded exact {} session was not found on {} at its expected path; refused to start a fresh session without a hand-off prompt.",
                        req.kind, req.machine
                    ));
                } else {
                    (false, None)
                }
            }
            None if req.require_exact_session => {
                return Err(format!(
                    "Invalid exact {} session identifier for {}; refused to start a fresh session.",
                    req.kind, req.machine
                ));
            }
            None => (false, None),
        },
        None if req.require_exact_session => {
            return Err(format!(
                "Missing exact {} session identifier for {}; refused to start a fresh session.",
                req.kind, req.machine
            ));
        }
        None => (req.resume, None),
    };

    // As for an agent here (`AgentLauncher`): Change Review alone is reason
    // enough for the server.
    let review_enabled = req.config.change_review != Some(ChangeReviewMode::Off);
    let mcp_enabled = McpToolConfig::any_enabled(req.config.mcp_tools.as_ref()) || review_enabled;
    let mut injection = HostAgentInjection::default();
    let mut hooks_active = false;
    let mut hooks_disabled_reason = None;
    let mut mcp_active = false;

    match helpers_status {
        Some(HostHelpersStatus::Ready { ref home, .. }) => {
            if let Some(paths) = HostHelperPaths::from_home(home) {
                let hook_bin = paths.tempest_hook();
                let tempest_bin = paths.tempest();
                let runtime_dir = paths.runtime_dir();
                injection.bin_dir = Some(paths.bin_dir());

                match req.kind {
                    "claude" => {
                        if mcp_enabled {
                            let mcp_text = mcp_servers_json(Path::new(&tempest_bin));
                            let mcp_name = format!("mcp-{}.json", &short_hash(&mcp_text)[..12]);
                            if let Ok(path) = write_remote_private_file(
                                client,
                                req.machine,
                                &runtime_dir,
                                &mcp_name,
                                &mcp_text,
                            ) {
                                injection.claude_mcp_config = Some(path);
                                mcp_active = true;
                            }
                        }
                        if let Some(mut settings_val) =
                            claude_session_settings(Some(Path::new(&hook_bin)), mcp_active, false)
                        {
                            if options.use_omlx
                                && let Some(map) = settings_val.as_object_mut()
                            {
                                map.insert(
                                    "useAutoModeDuringPlan".to_owned(),
                                    serde_json::Value::Bool(false),
                                );
                            }
                            let settings_text =
                                serde_json::to_string_pretty(&settings_val).unwrap_or_default();
                            let settings_name =
                                format!("settings-{}.json", &short_hash(&settings_text)[..12]);
                            match write_remote_private_file(
                                client,
                                req.machine,
                                &runtime_dir,
                                &settings_name,
                                &settings_text,
                            ) {
                                Ok(path) => {
                                    injection.claude_settings = Some(path);
                                    hooks_active = true;
                                }
                                Err(err) => {
                                    hooks_disabled_reason = Some(format!(
                                        "Failed to write Claude hooks on host: {err}"
                                    ));
                                }
                            }
                        }
                    }
                    "codex" => {
                        let untrusted_toml = codex_hooks_toml(Path::new(&hook_bin), None);
                        let trust = probe_remote_codex_trust(
                            client,
                            req.machine,
                            &untrusted_toml,
                            req.remote_cwd,
                        );
                        if trust.is_some() && mcp_enabled {
                            let given = env.get(GIVEN_ENV_NAMES).map_or("", String::as_str);
                            injection.codex_mcp_toml = Some(codex_host_mcp_server_toml(
                                Path::new(&tempest_bin),
                                given.split(','),
                            ));
                            mcp_active = true;
                        }
                        if codex_args_override_hooks(configured) {
                            hooks_disabled_reason =
                                Some("codexArgs overrides Codex hooks".to_owned());
                        } else if let Some(trust) = trust {
                            injection.codex_hooks_toml =
                                Some(codex_hooks_toml(Path::new(&hook_bin), Some(&trust)));
                            hooks_active = true;
                        } else {
                            hooks_disabled_reason = Some(
                                "Codex on host did not report hook trust hashes (older Codex CLI or hook probe failed)"
                                    .to_owned(),
                            );
                        }
                    }
                    "antigravity" => {
                        let canonical_cwd = client
                            .exec_argv(
                                Some(req.machine),
                                &[
                                    "/bin/sh",
                                    "-c",
                                    hosts::REMOTE_CANONICAL_DIR_SCRIPT,
                                    "_",
                                    req.remote_cwd,
                                ],
                                None,
                                &BTreeMap::new(),
                                None,
                                FS_TIMEOUT,
                            )
                            .ok()
                            .filter(|out| out.succeeded())
                            .map(|out| out.text())
                            .filter(|p| !p.is_empty())
                            .unwrap_or_else(|| req.remote_cwd.to_owned());

                        let hooks_json = antigravity_hooks_json(Path::new(&hook_bin));
                        let mcp_json = if mcp_enabled {
                            mcp_servers_json(Path::new(&tempest_bin))
                        } else {
                            r#"{"mcpServers":{}}"#.to_owned()
                        };
                        let (plugin, skill) = if review_enabled {
                            (
                                antigravity_change_review_plugin_json(),
                                antigravity_change_review_skill_md(),
                            )
                        } else {
                            Default::default()
                        };
                        match client.exec_argv(
                            Some(req.machine),
                            &[
                                "/bin/sh",
                                "-c",
                                hosts::REMOTE_AGY_INJECT_SCRIPT,
                                "_",
                                req.remote_cwd,
                                &canonical_cwd,
                                &hooks_json,
                                &mcp_json,
                                &plugin,
                                &skill,
                            ],
                            None,
                            &BTreeMap::new(),
                            None,
                            FS_TIMEOUT,
                        ) {
                            Ok(out) if out.succeeded() => {
                                let add_dir = out.text();
                                if add_dir.starts_with('/') {
                                    injection.antigravity_add_dir = Some(add_dir);
                                    hooks_active = true;
                                    mcp_active = mcp_enabled;
                                    if mcp_active && !antigravity_args_override_settings(configured)
                                    {
                                        // Build the private 0600 session settings file directly on
                                        // the host so remote settings never cross the network and
                                        // permission rules never appear in argv.
                                        let remote_settings_path =
                                            format!("{home}/.gemini/antigravity-cli/settings.json");
                                        let file_name = format!(
                                            "agy-settings-{}.json",
                                            uuid::Uuid::new_v4().simple()
                                        );
                                        let expected_path = format!(
                                            "{}/{file_name}",
                                            runtime_dir.trim_end_matches('/')
                                        );
                                        if let Ok(settings_out) = client.exec_argv(
                                            Some(req.machine),
                                            &[
                                                "python3",
                                                "-c",
                                                hosts::REMOTE_AGY_SETTINGS_PY,
                                                &remote_settings_path,
                                                &runtime_dir,
                                                &file_name,
                                                req.remote_cwd,
                                                ANTIGRAVITY_MCP_ALLOW_RULE,
                                            ],
                                            None,
                                            &BTreeMap::new(),
                                            None,
                                            FS_TIMEOUT,
                                        ) && settings_out.succeeded()
                                            && settings_out.text() == expected_path
                                        {
                                            injection.antigravity_settings = Some(expected_path);
                                        }
                                    }
                                } else {
                                    hooks_disabled_reason = Some(format!(
                                        "Unexpected Antigravity hook directory returned by {}",
                                        req.machine
                                    ));
                                }
                            }
                            Ok(out) if out.code == Some(43) => {
                                hooks_disabled_reason = Some(
                                    "Antigravity hook directory sorts before host folder; hooks were not injected"
                                        .to_owned(),
                                );
                            }
                            _ => {
                                hooks_disabled_reason = Some(format!(
                                    "Failed to write Antigravity hook directory on {}",
                                    req.machine
                                ));
                            }
                        }
                    }
                    "pi" => {
                        if let Ok(ext_path) = write_remote_private_file(
                            client,
                            req.machine,
                            &runtime_dir,
                            "pi-tempest-extension.ts",
                            PI_EXTENSION,
                        ) {
                            injection.pi_extension = Some(ext_path);
                            env.insert("TEMPEST_HOOK".to_owned(), hook_bin);
                        }
                        if review_enabled {
                            let source = pi_change_review_extension(Path::new(&tempest_bin));
                            injection.pi_review_extension = write_remote_private_file(
                                client,
                                req.machine,
                                &runtime_dir,
                                &pi_change_review_extension_name(&source),
                                &source,
                            )
                            .ok();
                        }
                    }
                    "vibe" => {
                        let manifest = vibe_plugin_json();
                        let hooks_toml = vibe_hooks_toml(Path::new(&hook_bin));
                        let (mcp_json, mcp_wrapper) = if mcp_enabled {
                            // Forward only the pre-Keychain Tempest context snapshot into
                            // Vibe's plugin `mcp.json` (never Keychain secrets).
                            (
                                vibe_mcp_json(&vibe_mcp_env),
                                vibe_mcp_wrapper_script(
                                    Path::new(&tempest_bin),
                                    Some(req.remote_cwd),
                                ),
                            )
                        } else {
                            (String::new(), String::new())
                        };
                        let skill = if review_enabled {
                            vibe_change_review_skill_md()
                        } else {
                            String::new()
                        };
                        let fingerprint =
                            format!("{manifest}\0{hooks_toml}\0{mcp_json}\0{mcp_wrapper}\0{skill}");
                        let dir_name = format!("tempest-{}", &short_hash(&fingerprint)[..12]);
                        match client.exec_argv(
                            Some(req.machine),
                            &[
                                "/bin/sh",
                                "-c",
                                hosts::REMOTE_VIBE_INJECT_SCRIPT,
                                "_",
                                &runtime_dir,
                                &dir_name,
                                &manifest,
                                &hooks_toml,
                                &mcp_json,
                                &mcp_wrapper,
                                &skill,
                            ],
                            None,
                            &BTreeMap::new(),
                            None,
                            FS_TIMEOUT,
                        ) {
                            Ok(out) if out.succeeded() => {
                                let add_dir = out.text();
                                if add_dir.starts_with('/') {
                                    injection.vibe_add_dir = Some(add_dir);
                                    hooks_active = true;
                                    mcp_active = mcp_enabled;
                                } else {
                                    hooks_disabled_reason = Some(format!(
                                        "Unexpected Mistral Vibe plugin directory returned by {}",
                                        req.machine
                                    ));
                                }
                            }
                            _ => {
                                hooks_disabled_reason = Some(format!(
                                    "Failed to write Mistral Vibe plugin directory on {}",
                                    req.machine
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(HostHelpersStatus::VersionMismatch { ref expected, .. }) => {
            let found = helpers_status
                .as_ref()
                .and_then(HostHelpersStatus::installed_summary)
                .unwrap_or_else(|| "unknown".to_owned());
            hooks_disabled_reason = Some(format!(
                "Tempest helpers on {} are {found} (this app is {expected})",
                req.machine
            ));
        }
        Some(HostHelpersStatus::Unsupported { ref os, ref arch, .. }) => {
            hooks_disabled_reason = Some(format!(
                "Tempest helpers are not available for {os}/{arch} on {}",
                req.machine
            ));
        }
        Some(HostHelpersStatus::Missing { .. }) | None => {
            hooks_disabled_reason =
                Some(format!("Tempest helpers are not installed on {}", req.machine));
        }
    }

    let has_injection = injection != HostAgentInjection::default();
    let remote_omlx_args: Vec<String> = if options.use_omlx {
        let raw = req.config.omlx_args.as_deref().unwrap_or(&[]);
        if req.forward_keys {
            raw.to_vec()
        } else {
            tempest_core::agents::strip_omlx_api_key_args(raw)
        }
    } else {
        Vec::new()
    };
    let spec = HostAgentSpec {
        kind: req.kind,
        resume: effective_resume,
        session_id: valid_session.as_deref(),
        plan_mode: options.plan_mode,
        configured,
        folder: Some(req.remote_cwd),
        model: options.model,
        effort: options.effort,
        prompt: req.prompt,
        injection: has_injection.then_some(&injection),
        omlx_binary: remote_omlx.as_deref(),
        omlx_config: options.use_omlx.then_some(req.config.omlx.as_ref()).flatten(),
        omlx_args: &remote_omlx_args,
    };
    let (command, prompt) = if on_windows {
        windows_command(client, req.machine, options.approved_target, req.remote_cwd, &spec)?
    } else {
        let command = host_agent_command(&spec)
            .ok_or_else(|| format!("Could not build host command for {}", req.kind))?;
        (command, None)
    };

    let prepared = PreparedHostAgent {
        command: AgentCommand { command, env, hooks_active, hooks_disabled_reason, mcp_active },
        probed_helpers,
    };
    Ok((prepared, prompt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempest_core::agents::{GIVEN_ENV_NAMES, HOST_FOLDER_ENV, HOST_MACHINE_ENV};
    use tempest_core::config::AppConfig;
    use tempest_core::secrets::{SecretError, SecretStore};

    struct MapSecrets(BTreeMap<String, String>);

    impl SecretStore for MapSecrets {
        fn set(&self, _name: &str, _value: &str) -> Result<(), SecretError> {
            Ok(())
        }

        fn get(&self, name: &str) -> Result<Option<String>, SecretError> {
            Ok(self.0.get(name).cloned())
        }

        fn delete(&self, _name: &str) -> Result<(), SecretError> {
            Ok(())
        }
    }

    #[test]
    fn vibe_host_mcp_env_excludes_tempest_prefixed_keychain_secrets() {
        let config = AppConfig {
            vibe_env_var_names: Some(vec![
                "TEMPEST_SERVICE_TOKEN".to_owned(),
                "TEMPEST_WORKTREE_NAME".to_owned(),
                "MISTRAL_API_KEY".to_owned(),
            ]),
            ..Default::default()
        };
        let secrets = MapSecrets(BTreeMap::from([
            ("TEMPEST_SERVICE_TOKEN".to_owned(), "top-secret-token".to_owned()),
            ("TEMPEST_WORKTREE_NAME".to_owned(), "secret-overwrite".to_owned()),
            ("MISTRAL_API_KEY".to_owned(), "mistral-secret".to_owned()),
        ]));

        let req = HostAgentLaunchRequest {
            machine: "box",
            remote_folder: "/srv/app",
            remote_cwd: "/srv/app",
            folder_name: "app",
            worktree_path: "ssh://box/srv/app",
            terminal_id: "term-1",
            kind: "vibe",
            resume: false,
            session_id: None,
            require_exact_session: false,
            expected_session_sha256: None,
            prompt: None,
            config: &config,
            secrets: Some(&secrets),
            forward_keys: true,
            known_helpers: None,
        };

        let (env, vibe_mcp_env) = build_host_agent_env(&req);

        // Agent process still receives forwarded Keychain secrets.
        assert_eq!(env.get("TEMPEST_SERVICE_TOKEN").map(String::as_str), Some("top-secret-token"));
        assert_eq!(env.get("MISTRAL_API_KEY").map(String::as_str), Some("mistral-secret"));

        // Vibe's plugin mcp.json snapshot never contains Keychain secrets or secret overrides.
        assert!(!vibe_mcp_env.contains_key("TEMPEST_SERVICE_TOKEN"));
        assert!(!vibe_mcp_env.contains_key("MISTRAL_API_KEY"));
        assert!(!vibe_mcp_env.contains_key(GIVEN_ENV_NAMES));
        assert_eq!(vibe_mcp_env.get("TEMPEST_WORKTREE_NAME").map(String::as_str), Some("app"));
        assert_eq!(vibe_mcp_env.get("TEMPEST_TERMINAL_ID").map(String::as_str), Some("term-1"));
        assert_eq!(vibe_mcp_env.get(HOST_MACHINE_ENV).map(String::as_str), Some("box"));
        assert_eq!(vibe_mcp_env.get(HOST_FOLDER_ENV).map(String::as_str), Some("/srv/app"));
    }

    #[test]
    fn truncated_helper_stderr_drops_incomplete_trailing_line() {
        let single_truncated = ExecOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"invalid credential 'orchid-41".to_vec(),
            timed_out: false,
            truncated: true,
        };
        assert_eq!(helper_stderr_detail(&single_truncated), "");

        let multi_truncated = ExecOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"helper failed\ninvalid credential 'orchid-41".to_vec(),
            timed_out: false,
            truncated: true,
        };
        assert_eq!(helper_stderr_detail(&multi_truncated), "helper failed");

        let complete = ExecOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"permission denied\n".to_vec(),
            timed_out: false,
            truncated: false,
        };
        assert_eq!(helper_stderr_detail(&complete), "permission denied");

        let with_secret = ExecOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"Authorization: Bearer demo-token-12345\n".to_vec(),
            timed_out: false,
            truncated: false,
        };
        assert_eq!(helper_stderr_detail(&with_secret), "Authorization: Bearer …");

        let with_path_secret = ExecOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"mkdir: /srv/Authorization=Basic dXNlcjpwYXNz: Permission denied\n".to_vec(),
            timed_out: false,
            truncated: false,
        };
        assert_eq!(
            helper_stderr_detail(&with_path_secret),
            "mkdir: /srv/Authorization=Basic … Permission denied"
        );
    }
}
