//! `tempest`: control coding agents and workspaces from a terminal.
//! Everything it does is in `tempest-control`; this finds herdr-core and
//! hands over.

use std::path::{Path, PathBuf};

use tempest_control::cli::{self, Io};
use tempest_control::service::{Caller, Control};
use tempest_control::types::ControlError;
use tempest_core::config::{PathResolver, Paths};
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Which build this is and where it keeps things; nothing is contacted.
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("tempest {} ({})", env!("CARGO_PKG_VERSION"), tempest_core::config::CHANNEL);
        println!("data: {}", Paths::from_env().root().display());
        println!("session: {}", tempest_hc::session_name());
        return;
    }
    // Run by an agent, this inherits the keys Tempest gave that agent. They
    // are the agent's alone: what this starts (a prepare script, git, jj)
    // must not see them. An agent launched from here is given its own,
    // from the Keychain.
    let config = tempest_core::config::AppConfig::load(&Paths::from_env());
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
    let cwd =
        std::env::current_dir().map(|cwd| cwd.to_string_lossy().into_owned()).unwrap_or_default();
    let mut connect = || {
        let (hc, own) = connect_core()?;
        // The caller's own terminal is an address in its own core alone.
        let caller = Caller::from_env(
            &|name| std::env::var(name).ok().filter(|_| own || name != "HC_TERMINAL_ID"),
            cwd.clone(),
        );
        let mut control = Control::new(hc, Paths::from_env(), caller);
        control.hook_binary = hook_binary();
        // Agents this launches run this same program as their MCP server.
        control.mcp_binary = std::env::current_exe().ok();
        control.mcp_hint = control.mcp_binary.is_some();
        Ok(control)
    };
    // `tempest mcp`: serve Tempest's tools to the agent that started this.
    if args.first().map(String::as_str) == Some("mcp") {
        let paths = Paths::from_env();
        let config = tempest_core::config::AppConfig::load(&paths).mcp_tools;
        let pages = paths.root().join("mcp-pages");
        let mut server =
            tempest_control::mcp::Server { config, pages: &pages, connect: &mut connect };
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
}
