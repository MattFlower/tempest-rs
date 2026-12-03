//! `tempest`: control coding agents and worktrees from a terminal.
//! Everything it does is in `tempest-control`; this finds herdr-core and
//! hands over.

use std::path::{Path, PathBuf};

use tempest_control::cli::{self, Io};
use tempest_control::service::{Caller, Control};
use tempest_control::types::ControlError;
use tempest_core::agents::{HOST_AGENT_ARGS_ENV, HOST_MACHINE_ENV, HostAgentArgs, MCP_TOOLS_ENV};
use tempest_core::config::{McpToolConfig, PathResolver, Paths, home_dir};
use tempest_core::host_helpers::REMOTE_DATA_REL;
use tempest_core::hosts;
use tempest_hc::HcClient;

/// Reach the core that hosts Tempest's terminals: the one this terminal
/// runs in, if it runs in one, unless a session or data directory named
/// here says otherwise; else the session Tempest uses.
///
/// Returns whether the core is the caller's own, so that `HC_TERMINAL_ID`
/// (an address in that core) is not taken to mean a terminal in another.
fn connect_core() -> Result<(HcClient, bool), ControlError> {
    let unavailable = |error: tempest_hc::HcError| {
        ControlError::new(
            503,
            "tempest_not_running",
            format!("Could not reach herdr-core: {error}"),
        )
    };
    let terminal_socket = std::env::var_os("HC_TERMINAL_SOCKET")
        .filter(|socket| !socket.is_empty())
        .map(PathBuf::from);
    let named = ["TEMPEST_HC_SESSION", "TEMPEST_CONFIG_DIR"]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()));
    let session = tempest_hc::session_name();
    if let Some(socket) = own_core(terminal_socket.as_deref(), named.then_some(session.as_str())) {
        return HcClient::connect_socket(socket).map(|hc| (hc, true)).map_err(unavailable);
    }
    let hc = PathResolver::default().resolve("hc", None).map_err(|_| {
        ControlError::new(
            503,
            "tempest_not_running",
            "herdr-core (`hc`) is not installed, so there are no sessions to control.",
        )
    })?;
    HcClient::connect(&session, &hc).map(|hc| (hc, false)).map_err(unavailable)
}

/// The caller's own core, if that is the one to reach. A Tempest terminal
/// names its session too, and the two agree; when they do not (a scratch
/// session or data directory set for a test run, say), the session named
/// wins, so that what is done there never reaches the terminals the caller
/// itself is running among.
fn own_core<'a>(
    terminal_socket: Option<&'a Path>,
    named_session: Option<&str>,
) -> Option<&'a Path> {
    let socket = terminal_socket?;
    match named_session {
        None => Some(socket),
        Some(session) => (same_place(socket, &tempest_hc::socket_path(session))).then_some(socket),
    }
}

fn same_place(a: &Path, b: &Path) -> bool {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    real(a) == real(b)
}

/// `tempest-hook`, which is installed beside this program.
fn hook_binary() -> Option<PathBuf> {
    let beside = std::env::current_exe().ok()?.parent()?.join("tempest-hook");
    beside.is_file().then_some(beside)
}

/// Data directory for this invocation. On an SSH host (`TEMPEST_HOST_MACHINE`
/// is set), everything always lives under the protocol-defined
/// `~/.local/share/tempest` directory beside the helper binaries, regardless of
/// `TEMPEST_CONFIG_DIR`, so host `tempest mcp` (`show_*`) and the Mac consumer
/// always agree on the exact remote `mcp-pages` location.
fn resolved_paths(on_host: bool) -> Paths {
    if on_host {
        return Paths::new(home_dir().join(REMOTE_DATA_REL));
    }
    Paths::from_env()
}

fn parse_host_mcp_tools(raw: Option<&str>) -> McpToolConfig {
    match raw {
        Some(text) => serde_json::from_str(text).unwrap_or_else(|_| McpToolConfig::all_disabled()),
        None => McpToolConfig::all_disabled(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let host_machine = std::env::var(HOST_MACHINE_ENV)
        .ok()
        .map(|m| m.trim().to_owned())
        .filter(|m| hosts::host_path(m, "/").is_some());
    let paths = resolved_paths(host_machine.is_some());
    // Which build this is and where it keeps things; nothing is contacted.
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("tempest {} ({})", env!("CARGO_PKG_VERSION"), tempest_core::config::CHANNEL);
        println!("data: {}", paths.root().display());
        println!("session: {}", tempest_hc::session_name());
        return;
    }
    // Run by an agent, this inherits the keys Tempest gave that agent. They
    // are the agent's alone: what this starts (a prepare script, git, jj)
    // must not see them. An agent launched from here is given its own,
    // from the Keychain.
    let config = tempest_core::config::AppConfig::load(&paths);
    let given =
        [&config.pi_env_var_names, &config.codex_env_var_names, &config.antigravity_env_var_names];
    // Those the settings name now, and those the agent was started with,
    // which the settings may since have stopped naming.
    let started_with = std::env::var(tempest_core::agents::GIVEN_ENV_NAMES).unwrap_or_default();
    let names = given
        .into_iter()
        .flatten()
        .flatten()
        .map(String::as_str)
        .chain(started_with.split(','))
        // Only what can be a variable's name: anything else in a settings
        // file is not ours to act on (and would stop the program).
        .filter(|name| tempest_core::secrets::is_valid_env_var_name(name));
    for name in names {
        // SAFETY: nothing else is running yet; this is the first thing
        // the program does, before any thread is started.
        unsafe { std::env::remove_var(name) };
    }
    let mcp_tools_override: Option<McpToolConfig> = host_machine
        .as_ref()
        .map(|_| parse_host_mcp_tools(std::env::var(MCP_TOOLS_ENV).ok().as_deref()));
    let host_agent_args: Option<HostAgentArgs> = host_machine
        .as_ref()
        .and_then(|_| std::env::var(HOST_AGENT_ARGS_ENV).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok());
    let cwd =
        std::env::current_dir().map(|cwd| cwd.to_string_lossy().into_owned()).unwrap_or_default();
    let connect_paths = paths.clone();
    let connect_mcp_tools = mcp_tools_override.clone();
    let connect_host_args = host_agent_args.clone();
    let mut connect = || {
        let (hc, own) = connect_core()?;
        // The caller's own terminal is an address in its own core alone.
        let caller = Caller::from_env(
            &|name| std::env::var(name).ok().filter(|_| own || name != "HC_TERMINAL_ID"),
            cwd.clone(),
        );
        let mut control = Control::new(hc, connect_paths.clone(), caller);
        control.hook_binary = hook_binary();
        // Agents this launches run this same program as their MCP server.
        control.mcp_binary = std::env::current_exe().ok();
        control.mcp_hint = control.mcp_binary.is_some();
        control.mcp_tools_override = connect_mcp_tools.clone();
        control.host_agent_args = connect_host_args.clone();
        Ok(control)
    };
    // `tempest mcp`: serve Tempest's tools to the agent that started this.
    if args.first().map(String::as_str) == Some("mcp") {
        let mcp_config = if host_machine.is_some() { mcp_tools_override } else { config.mcp_tools };
        let pages = paths.root().join("mcp-pages");
        let mut server = tempest_control::mcp::Server {
            config: mcp_config,
            pages: &pages,
            host_machine,
            connect: &mut connect,
        };
        let served = server.serve(std::io::stdin().lock(), std::io::stdout().lock());
        std::process::exit(if served.is_ok() { 0 } else { 1 });
    }
    let (stdout, stderr, stdin) = (std::io::stdout(), std::io::stderr(), std::io::stdin());
    let mut io = Io { out: &mut stdout.lock(), err: &mut stderr.lock(), stdin: &mut stdin.lock() };
    let code = cli::run(&args, &mut io, &mut connect);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_core_is_used_unless_another_session_is_named() {
        let own = tempest_hc::socket_path("tempest");
        // Nothing named: the core the terminal runs in.
        assert_eq!(own_core(Some(&own), None), Some(own.as_path()));
        // Named, and the same: still that core.
        assert_eq!(own_core(Some(&own), Some("tempest")), Some(own.as_path()));
        // Named, and another: not this terminal's core.
        assert_eq!(own_core(Some(&own), Some("tempest3-smoke")), None);
        // Not in a terminal at all.
        assert_eq!(own_core(None, Some("tempest")), None);
    }

    #[test]
    fn host_mode_uses_protocol_data_dir_and_fails_closed_on_missing_or_bad_mcp_policy() {
        // Host mode always uses $HOME/.local/share/tempest regardless of TEMPEST_CONFIG_DIR.
        let expected = home_dir().join(REMOTE_DATA_REL);
        assert_eq!(resolved_paths(true).root(), expected.as_path());

        // Missing or malformed TEMPEST_MCP_TOOLS fails closed (all tools off).
        assert_eq!(parse_host_mcp_tools(None), McpToolConfig::all_disabled());
        assert_eq!(parse_host_mcp_tools(Some("{not json")), McpToolConfig::all_disabled());

        // Explicit propagated policy is preserved.
        let parsed = parse_host_mcp_tools(Some(
            r#"{"showWebpage":true,"showMermaidDiagram":false,"showMarkdown":true,"agentControl":false}"#,
        ));
        assert_eq!(parsed.show_webpage, Some(true));
        assert_eq!(parsed.show_mermaid_diagram, Some(false));
        assert_eq!(parsed.show_markdown, Some(true));
        assert_eq!(parsed.agent_control, Some(false));
    }
}
