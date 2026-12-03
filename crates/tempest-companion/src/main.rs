//! `tempest-companion [--port N] [--token T] [--session S] [--print-schema]`
//!
//! Serves the companion API on 127.0.0.1. Until pairing exists it takes a
//! development token: `--token`, `TEMPEST_COMPANION_TOKEN`, or one made on
//! first run and kept in `<data dir>/companion/dev-token`.
//!
//! Settings → Phone registers it with launchd, which starts it with no
//! arguments and none of Tempest's environment, so it then uses its
//! channel's port, data directory and hc session
//! (`tempest_core::companion`). It logs to `<data dir>/companion/companion.log`
//! and says how it started, or why it could not, in `state.json` beside it.

use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::Duration;

use tempest_companion::hub::{self, CoreAddress, Hub};
use tempest_companion::server::{self, Companion, HEARTBEAT};
use tempest_core::companion::{DaemonState, Files};
use tempest_core::config::Paths;

fn usage() -> ! {
    eprintln!("usage: tempest-companion [--port N] [--token T] [--session S] [--print-schema]");
    std::process::exit(2);
}

/// Say it on stderr and in the log.
fn log(files: &Files, line: &str) {
    eprintln!("tempest-companion: {line}");
    let _ = files.log_line(line);
}

fn main() {
    let mut port = tempest_core::companion::default_port();
    let mut token = std::env::var("TEMPEST_COMPANION_TOKEN").ok().filter(|t| !t.trim().is_empty());
    let mut session = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = args.next().and_then(|p| p.parse().ok()).unwrap_or_else(|| usage()),
            "--token" => token = Some(args.next().unwrap_or_else(|| usage())),
            "--session" => session = Some(args.next().unwrap_or_else(|| usage())),
            "--print-schema" => {
                print!("{}", tempest_companion::schema::v1_text());
                return;
            }
            "-h" | "--help" => usage(),
            _ => usage(),
        }
    }
    let paths = Paths::from_env();
    let files = Files::of(&paths);
    let started_at = tempest_core::time::now_ms();
    let mut state = DaemonState {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
        port,
        started_at,
        error: None,
    };
    // Could not start: say why where Settings → Phone and
    // `tempest companion status` will look, and exit. launchd tries again.
    let fail = |mut state: DaemonState, reason: String| -> ! {
        log(&files, &reason);
        state.error = Some(reason);
        let _ = files.write_state(&state);
        std::process::exit(1);
    };
    let token = match token {
        Some(token) => token.trim().to_owned(),
        None => match dev_token(&files) {
            Ok(token) => token,
            Err(error) => fail(state, format!("cannot keep a development token: {error}")),
        },
    };
    let session = session.unwrap_or_else(tempest_hc::session_name);
    let core = CoreAddress { socket: tempest_hc::socket_path(&session) };
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let runtime =
        match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => fail(state, format!("cannot start: {error}")),
        };
    let listener = match runtime.block_on(server::bind(address)) {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            fail(state, format!("port {port} is in use by another program"))
        }
        Err(error) => fail(state, format!("cannot listen on {address}: {error}")),
    };

    let hub = Hub::new();
    hub::follow_core(hub.clone(), core);
    hub::follow_worktrees(hub.clone(), paths.clone(), Duration::from_secs(10));
    watch_core(hub.clone(), files.clone(), session.clone());
    let companion = Arc::new(Companion { hub, token, heartbeat: HEARTBEAT });
    state.error = None;
    if let Err(error) = files.write_state(&state) {
        log(&files, &format!("cannot write {}: {error}", files.state().display()));
    }
    log(
        &files,
        &format!(
            "{} (pid {}) serving http://{address}/v1, hc session {session}, data {}",
            env!("CARGO_PKG_VERSION"),
            state.pid,
            paths.root().display()
        ),
    );
    let served = runtime.block_on(async move {
        let stop = async {
            use tokio::signal::unix::{SignalKind, signal};
            match (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) {
                (Ok(mut term), Ok(mut int)) => tokio::select! {
                    _ = term.recv() => "SIGTERM",
                    _ = int.recv() => "SIGINT",
                },
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            served = axum::serve(listener, server::router(companion)) => served.map(|()| None),
            signal = stop => Ok(Some(signal)),
        }
    });
    match served {
        Ok(Some(signal)) => log(&files, &format!("stopped by {signal}")),
        Ok(None) => log(&files, "stopped"),
        Err(error) => fail(state, format!("stopped serving: {error}")),
    }
}

/// Log when herdr-core comes and goes, which is most of what can go wrong.
fn watch_core(hub: Arc<Hub>, files: Files, session: String) {
    let _ = std::thread::Builder::new().name("companion-log".into()).spawn(move || {
        let mut connected = false;
        let mut said = false;
        loop {
            // A moment first, to give the first connection its chance.
            std::thread::sleep(Duration::from_secs(2));
            let now = hub.is_connected();
            if now != connected || !said {
                let line = if now {
                    format!("connected to herdr-core (session {session})")
                } else {
                    format!("herdr-core (session {session}) is not running; waiting for it")
                };
                log(&files, &line);
                connected = now;
                said = true;
            }
        }
    });
}

/// The token kept in the companion folder, made (readable by its owner
/// only) if missing.
fn dev_token(files: &Files) -> std::io::Result<String> {
    if let Some(token) = files.read_token() {
        return Ok(token);
    }
    files.ensure_dir()?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(files.token())?;
    std::io::Write::write_all(&mut out, format!("{token}\n").as_bytes())?;
    Ok(token)
}
