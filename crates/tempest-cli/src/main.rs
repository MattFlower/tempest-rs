//! `tempest`: control coding agents and worktrees from a terminal.
//! Everything it does is in `tempest-control`; this finds herdr-core and
//! hands over.

use std::path::{Path, PathBuf};

use tempest_control::cli::{self, Io};
use tempest_control::review::{HostKeys, Reviews};
use tempest_control::schedule::{ScheduleEnv, SystemFailureNotifier};
use tempest_control::service::{Caller, Control};
use tempest_control::types::ControlError;
use tempest_core::agents::{
    CHANGE_REVIEW_ENV, HOST_AGENT_ARGS_ENV, HOST_MACHINE_ENV, HostAgentArgs, MCP_TOOLS_ENV,
    host_change_review,
};
use tempest_core::config::{McpToolConfig, PathResolver, Paths, home_dir};
use tempest_core::host_helpers::REMOTE_DATA_REL;
use tempest_core::hosts;
use tempest_core::schedule::default_scheduler;
use tempest_hc::HcClient;

/// Reach the core that hosts Tempest's terminals: the one this terminal
/// runs in, if it runs in one, unless a session or data directory named
/// here says otherwise; else the session Tempest uses.
///
/// Returns whether the core is the caller's own, so that `HC_TERMINAL_ID`
/// (an address in that core) is not taken to mean a terminal in another.
fn connect_core(on_host: bool) -> Result<(HcClient, bool), ControlError> {
    let default_session = tempest_hc::session_name();
    connect_core_for_session(on_host, Some(&default_session), false, true)
        .map(|(hc, own)| (hc.expect("started"), own))
}

fn core_unavailable_error(error: tempest_hc::HcError) -> ControlError {
    let reason = tempest_core::redact::without_secrets_in_plain_output(&error.to_string());
    ControlError::new(503, "tempest_not_running", format!("Could not reach herdr-core: {reason}"))
}

fn connect_core_for_session(
    on_host: bool,
    explicit_session: Option<&str>,
    is_explicit_override: bool,
    start_if_stopped: bool,
) -> Result<(Option<HcClient>, bool), ControlError> {
    let unavailable = core_unavailable_error;
    let explicit = explicit_session.map(str::trim).filter(|s| !s.is_empty());
    let session = explicit.map(str::to_owned).unwrap_or_else(tempest_hc::session_name);
    if !start_if_stopped {
        let socket = tempest_hc::socket_path(&session);
        if !socket.exists() {
            return Ok((None, false));
        }
        return HcClient::connect_socket(&socket).map(|hc| (Some(hc), false)).map_err(unavailable);
    }
    let terminal_socket = std::env::var_os("HC_TERMINAL_SOCKET")
        .filter(|socket| !socket.is_empty())
        .map(PathBuf::from);
    let named =
        is_explicit_override || named_session_override(on_host, &|name| std::env::var(name).ok());
    if let Some(socket) = own_core(terminal_socket.as_deref(), named.then_some(session.as_str())) {
        return HcClient::connect_socket(socket).map(|hc| (Some(hc), true)).map_err(unavailable);
    }
    let hc = PathResolver::default().resolve("hc", None).map_err(|_| {
        ControlError::new(
            503,
            "tempest_not_running",
            "herdr-core (`hc`) is not installed, so there are no sessions to control.",
        )
    })?;
    HcClient::connect(&session, &hc).map(|hc| (Some(hc), false)).map_err(unavailable)
}

/// Whether environment overrides ask to ignore `HC_TERMINAL_SOCKET` when its
/// session differs. In host mode, `TEMPEST_CONFIG_DIR` never diverts agent
/// control away from the host's own terminal core (`HC_TERMINAL_SOCKET`).
fn named_session_override(on_host: bool, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let vars: &[&str] = if on_host {
        &["TEMPEST_HC_SESSION"]
    } else {
        &["TEMPEST_HC_SESSION", "TEMPEST_CONFIG_DIR"]
    };
    vars.iter().any(|name| env(name).is_some_and(|value| !value.trim().is_empty()))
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
        Some(text) => McpToolConfig::parse_strict_host_policy(text)
            .unwrap_or_else(McpToolConfig::all_disabled),
        None => McpToolConfig::all_disabled(),
    }
}

/// Read `$HOME/.local/share/tempest/mcp-pages/<uuid>.html` using directory-relative
/// `openat(..., O_NOFOLLOW)` on every Tempest-managed component and validating
/// `fstat` + reading with an 8 MiB cap on the exact same open file descriptor.
#[cfg(unix)]
fn read_remote_page_nofollow(home: &Path, uuid: &str) -> Result<Vec<u8>, i32> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};

    const MAX_BYTES: usize = 8 * 1024 * 1024;
    if !tempest_core::host_helpers::is_strict_uuid(uuid) {
        return Err(22);
    }
    let c_home = CString::new(home.as_os_str().as_encoded_bytes()).map_err(|_| 22)?;
    let map_errno = || {
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(1);
        if code == libc::ELOOP || code == libc::ENOTDIR {
            18
        } else if code == libc::ENOENT {
            2
        } else {
            1
        }
    };
    // SAFETY: `c_home` is NUL-terminated; returned fd is immediately wrapped in `OwnedFd`.
    let raw_home = unsafe { libc::open(c_home.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    if raw_home < 0 {
        return Err(map_errno());
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(raw_home) };
    for component in [".local", "share", "tempest", "mcp-pages"] {
        let c_part = CString::new(component).map_err(|_| 22)?;
        use std::os::fd::AsRawFd;
        // SAFETY: `dir_fd` is a valid open directory descriptor and `c_part` is NUL-terminated.
        let next = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_part.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
        };
        if next < 0 {
            return Err(map_errno());
        }
        dir_fd = unsafe { OwnedFd::from_raw_fd(next) };
    }
    let filename = CString::new(format!("{uuid}.html")).map_err(|_| 22)?;
    use std::os::fd::AsRawFd;
    // SAFETY: `dir_fd` is the verified `mcp-pages` directory; `O_NOFOLLOW`
    // rejects symlinks and `O_NONBLOCK` prevents blocking on a FIFO before `fstat`.
    let raw_file = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            filename.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if raw_file < 0 {
        return Err(map_errno());
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(raw_file) };
    let meta = file.metadata().map_err(|_| 1)?;
    if !meta.file_type().is_file() {
        return Err(18);
    }
    if meta.len() > MAX_BYTES as u64 {
        return Err(27);
    }
    let mut buf = Vec::new();
    let mut limited = (&mut file).take((MAX_BYTES + 1) as u64);
    limited.read_to_end(&mut buf).map_err(|_| 1)?;
    if buf.len() > MAX_BYTES {
        return Err(27);
    }
    Ok(buf)
}

#[cfg(not(unix))]
fn read_remote_page_nofollow(_home: &Path, _uuid: &str) -> Result<Vec<u8>, i32> {
    Err(1)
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
    // Internal helper invoked by the Mac over herdr-core to read a remote
    // `show_*` HTML page via `openat(O_NOFOLLOW)` + `fstat` on the same fd.
    if args.first().map(String::as_str) == Some("read-remote-page") {
        if args.get(1).map(String::as_str) == Some("--probe") {
            println!("TEMPEST_READ_PAGE_V1");
            return;
        }
        let Some(uuid) = args.get(1).map(String::as_str) else {
            std::process::exit(22);
        };
        match read_remote_page_nofollow(&home_dir(), uuid) {
            Ok(bytes) => {
                use std::io::Write;
                if std::io::stdout().write_all(&bytes).is_err() {
                    std::process::exit(1);
                }
                return;
            }
            Err(code) => std::process::exit(code),
        }
    }
    // `tempest companion status`: the phone daemon, for debugging; it
    // works with Tempest closed and touches nothing.
    if args.first().map(String::as_str) == Some("companion") {
        std::process::exit(companion(&args[1..]));
    }
    let on_host = host_machine.is_some();
    // A review on a host gives them to its own runs of that agent.
    if on_host {
        HostKeys::from_env(&|name| std::env::var(name).ok()).keep();
    }
    // Run by an agent, this inherits the keys Tempest gave that agent. They
    // are the agent's alone: what this starts (a prepare script, git, jj)
    // must not see them. An agent launched from here is given its own,
    // from the Keychain.
    let config = tempest_core::config::AppConfig::load(&paths);
    let given = [
        &config.claude_env_var_names,
        &config.pi_env_var_names,
        &config.codex_env_var_names,
        &config.antigravity_env_var_names,
        &config.vibe_env_var_names,
    ];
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
    let change_review = match on_host {
        true => host_change_review(std::env::var(CHANGE_REVIEW_ENV).ok().as_deref()),
        false => config.change_review.unwrap_or_default(),
    };
    let cwd =
        std::env::current_dir().map(|cwd| cwd.to_string_lossy().into_owned()).unwrap_or_default();
    let connect_paths = paths.clone();
    let connect_mcp_tools = mcp_tools_override.clone();
    let connect_host_args = host_agent_args.clone();
    let mut connect = || {
        let (hc, own) = connect_core(on_host)?;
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
        control.host_change_review = change_review;
        Ok(control)
    };
    // `tempest pr-channel`: MCP channel server bridging `pr-channel.sock` SSE
    // review comments and `submit_draft` for Claude Code.
    if args.first().map(String::as_str) == Some("pr-channel") {
        let (socket_path, workspace) = tempest_core::pr::channel::resolve_env(&paths);
        let served = tempest_core::pr::channel::serve(
            std::io::stdin().lock(),
            std::io::stdout(),
            socket_path,
            workspace,
            tempest_core::pr::channel::DEFAULT_RECONNECT_DELAY,
        );
        std::process::exit(if served.is_ok() { 0 } else { 1 });
    }
    // `tempest mcp`: serve Tempest's tools to the agent that started this.
    if args.first().map(String::as_str) == Some("mcp") {
        let mcp_config = if on_host { mcp_tools_override } else { config.mcp_tools };
        let pages = paths.root().join("mcp-pages");
        let browser = tempest_control::browser::BrowserClient::from_env(&paths, on_host, true);
        // Run by the agents of this machine, where the repository is.
        let folder = PathBuf::from(&cwd);
        let reviews = match host_machine.clone() {
            Some(machine) => {
                Reviews::on_host(change_review, paths.clone(), folder, machine, HostKeys::kept())
            }
            None => Reviews::with_installed_agents(change_review, paths.clone(), folder),
        };
        let mut server = tempest_control::mcp::Server {
            config: mcp_config,
            pages: &pages,
            host_machine,
            browser: Some(browser),
            reviews: Some(reviews),
            connect: &mut connect,
        };
        let served = server.serve(std::io::stdin().lock(), std::io::stdout().lock());
        std::process::exit(if served.is_ok() { 0 } else { 1 });
    }
    let (stdout, stderr, stdin) = (std::io::stdout(), std::io::stderr(), std::io::stdin());
    let mut io = Io { out: &mut stdout.lock(), err: &mut stderr.lock(), stdin: &mut stdin.lock() };
    let backend = default_scheduler();
    let notifier = SystemFailureNotifier;
    let current_exe = std::env::current_exe().ok();
    let hc_override = tempest_core::schedule::hc_session_override_from_env();
    let session_paths = paths.clone();
    let session_cwd = cwd.clone();
    let session_mcp_tools = mcp_tools_override.clone();
    let session_host_args = host_agent_args.clone();
    let connect_session = |session_override: Option<&str>,
                           start_if_stopped: bool|
     -> Result<Option<Control>, ControlError> {
        let resolved = session_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| tempest_hc::session_name_for_config_dir(session_paths.root()));
        let (Some(hc), own) =
            connect_core_for_session(on_host, Some(&resolved), true, start_if_stopped)?
        else {
            return Ok(None);
        };
        let caller = Caller::from_env(
            &|name| std::env::var(name).ok().filter(|_| own || name != "HC_TERMINAL_ID"),
            session_cwd.clone(),
        );
        let mut control = Control::new(hc, session_paths.clone(), caller);
        control.hook_binary = hook_binary();
        control.mcp_binary = std::env::current_exe().ok();
        control.mcp_hint = control.mcp_binary.is_some();
        control.mcp_tools_override = session_mcp_tools.clone();
        control.host_agent_args = session_host_args.clone();
        control.host_change_review = change_review;
        Ok(Some(control))
    };
    let schedule_env = ScheduleEnv {
        paths: &paths,
        backend: backend.as_ref(),
        tempest_binary: current_exe.as_deref(),
        hc_session_override: hc_override.as_deref(),
        connect_session: Some(&connect_session),
        notifier: &notifier,
        on_host,
        cwd: &cwd,
    };
    let browser = tempest_control::browser::BrowserClient::from_env(&paths, on_host, false);
    let code = cli::run_with_schedule_and_browser(
        &args,
        &mut io,
        &schedule_env,
        &mut connect,
        Some(browser),
    );
    std::process::exit(code);
}

/// `tempest companion status [--json]`. Exits 0 when the daemon answers.
fn companion(args: &[String]) -> i32 {
    let json = args.iter().any(|arg| arg == "--json");
    let rest: Vec<&str> = args.iter().map(String::as_str).filter(|arg| *arg != "--json").collect();
    if rest != ["status"] {
        eprintln!("usage: tempest companion status [--json]");
        return 2;
    }
    // The daemon launchd runs always uses its channel's own data directory,
    // whatever TEMPEST_CONFIG_DIR says (Tempest sets it in its terminals).
    let report = tempest_core::companion::Report::gather(&tempest_core::companion::launchd_paths());
    if json {
        println!("{}", cli::terminal_json(&report.json()));
    } else {
        print!("{}", report.text());
    }
    if report.answering() { 0 } else { 1 }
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

        // Host mode ignores TEMPEST_CONFIG_DIR when deciding whether to use HC_TERMINAL_SOCKET.
        assert!(!named_session_override(true, &|name| {
            (name == "TEMPEST_CONFIG_DIR").then(|| "/tmp/other".to_owned())
        }));
        assert!(named_session_override(true, &|name| {
            (name == "TEMPEST_HC_SESSION").then(|| "other-session".to_owned())
        }));
        assert!(named_session_override(false, &|name| {
            (name == "TEMPEST_CONFIG_DIR").then(|| "/tmp/other".to_owned())
        }));

        // Missing, malformed, empty, incomplete, null-valued, or misspelled
        // TEMPEST_MCP_TOOLS all fail closed (all tools off).
        for bad in [
            None,
            Some("{not json"),
            Some("{}"),
            Some(r#"{"showWebpage":true}"#),
            Some(
                r#"{"showWebpage":null,"showMermaidDiagram":true,"showMarkdown":true,"agentControl":true}"#,
            ),
            Some(
                r#"{"showWebpage":true,"showMermaidDiagram":true,"showMarkdown":true,"agent_control":false}"#,
            ),
        ] {
            assert_eq!(parse_host_mcp_tools(bad), McpToolConfig::all_disabled(), "input={bad:?}");
        }

        // Explicit propagated policy with all four booleans is preserved.
        let parsed = parse_host_mcp_tools(Some(
            r#"{"showWebpage":true,"showMermaidDiagram":false,"showMarkdown":true,"agentControl":false}"#,
        ));
        assert_eq!(parsed.show_webpage, Some(true));
        assert_eq!(parsed.show_mermaid_diagram, Some(false));
        assert_eq!(parsed.show_markdown, Some(true));
        assert_eq!(parsed.agent_control, Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn read_remote_page_nofollow_rejects_symlinks_and_oversized_pages() {
        use std::os::unix::fs::symlink;
        let tmp = std::env::temp_dir().join(format!("t-rrp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let pages = tmp.join(".local/share/tempest/mcp-pages");
        std::fs::create_dir_all(&pages).unwrap();
        let valid_id = "11111111-2222-3333-4444-555555555555";
        std::fs::write(pages.join(format!("{valid_id}.html")), "<h1>ok</h1>").unwrap();
        assert_eq!(read_remote_page_nofollow(&tmp, valid_id).unwrap(), b"<h1>ok</h1>");

        // Symlinked file is refused with ELOOP/18.
        let secret = tmp.join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        let link_id = "22222222-3333-4444-5555-666666666666";
        symlink(&secret, pages.join(format!("{link_id}.html"))).unwrap();
        assert_eq!(read_remote_page_nofollow(&tmp, link_id), Err(18));

        // Named FIFO is rejected immediately (non-blocking) with 18.
        let fifo_id = "33333333-4444-5555-6666-777777777777";
        let fifo_path = pages.join(format!("{fifo_id}.html"));
        let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_fifo` is NUL-terminated; creates a test FIFO in our tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(read_remote_page_nofollow(&tmp, fifo_id), Err(18));

        // Symlinked mcp-pages directory is refused with ELOOP/18.
        let moved = tmp.join("real-pages");
        std::fs::rename(&pages, &moved).unwrap();
        symlink(&moved, &pages).unwrap();
        assert_eq!(read_remote_page_nofollow(&tmp, valid_id), Err(18));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn core_unavailable_error_redacts_credentials_and_escape_sequences() {
        let err = core_unavailable_error(tempest_hc::HcError::Unavailable(
            "hc server start failed: https://build:demo-pass@forge.test/app.git?token=q-sec\x1b]0;evil"
                .into(),
        ));
        assert_eq!(err.code, "tempest_not_running");
        assert!(!err.message.contains("demo-pass"), "{}", err.message);
        assert!(!err.message.contains("q-sec"), "{}", err.message);
        assert!(!err.message.contains('\x1b'), "{:?}", err.message);
        assert!(err.message.contains("https://…@forge.test/app.git?…"), "{}", err.message);
    }
}
