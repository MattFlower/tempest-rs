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
/// runs in, if it runs in one, else the session Tempest uses.
fn connect_core() -> Result<HcClient, ControlError> {
    let unavailable = |error: tempest_hc::HcError| {
        ControlError::new(
            503,
            "tempest_not_running",
            format!("Could not reach herdr-core: {error}"),
        )
    };
    if let Some(socket) = std::env::var_os("HC_TERMINAL_SOCKET").filter(|socket| !socket.is_empty())
    {
        return HcClient::connect_socket(Path::new(&socket)).map_err(unavailable);
    }
    let hc = PathResolver::default().resolve("hc", None).map_err(|_| {
        ControlError::new(
            503,
            "tempest_not_running",
            "herdr-core (`hc`) is not installed, so there are no sessions to control.",
        )
    })?;
    HcClient::connect(&tempest_hc::session_name(), &hc).map_err(unavailable)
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
        let caller = Caller::from_env(&|name| std::env::var(name).ok(), cwd.clone());
        let mut control = Control::new(connect_core()?, Paths::from_env(), caller);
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
