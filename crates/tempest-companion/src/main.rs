//! `tempest-companion [--port N] [--session S] [--print-schema]`
//!
//! Serves the companion API over TLS to paired phones
//! (docs/companion-api.md): on 127.0.0.1 always, and on the local network
//! and Tailscale only when Settings → Phone chose them. There is no token
//! to give it: a caller pairs, or gets `hello` and refusals.
//!
//! Settings → Phone registers it with launchd, which starts it with no
//! arguments and none of Tempest's environment, so it then uses its
//! channel's data directory and hc session (`tempest_core::companion`).
//! It logs to `<data dir>/companion/companion.log` and says what it is
//! doing, or why it could not start, in `state.json` beside it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tempest_companion::agents::Agents;
use tempest_companion::auth::{Auth, Limits};
use tempest_companion::hub::{self, CoreAddress, Hub};
use tempest_companion::listen::{Listeners, Serving};
use tempest_companion::notify::{self, Notifier};
use tempest_companion::once::Once;
use tempest_companion::server::{Companion, HEARTBEAT};
use tempest_companion::start::{self, Programs, Starts};
use tempest_companion::stream::{self, Streams};
use tempest_companion::{net, tls};
use tempest_core::companion::store::MIN_PORT;
use tempest_core::companion::{DaemonState, Files};
use tempest_core::config::Paths;

/// How often the files the app writes are looked at.
const TICK: Duration = Duration::from_millis(500);
/// How often the network interfaces are looked at.
const LOOK_AT_NETWORK: Duration = Duration::from_secs(3);
/// How long what a phone started may take once the daemon is told to stop.
/// launchd gives it 20 seconds in all.
const FINISHES_WITHIN: Duration = Duration::from_secs(15);

fn usage() -> ! {
    eprintln!("usage: tempest-companion [--port N] [--session S] [--print-schema]");
    std::process::exit(2);
}

/// Say it on stderr and in the log.
fn log(files: &Files, line: &str) {
    eprintln!("tempest-companion: {line}");
    let _ = files.log_line(line);
}

fn main() {
    let mut port: Option<u16> = None;
    let mut session = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                port = Some(
                    args.next()
                        .and_then(|p| p.parse().ok())
                        .filter(|p| *p >= MIN_PORT)
                        .unwrap_or_else(|| usage()),
                )
            }
            "--session" => session = Some(args.next().unwrap_or_else(|| usage())),
            "--print-schema" => {
                print!("{}", tempest_companion::schema::v1_text());
                return;
            }
            _ => usage(),
        }
    }
    let paths = Paths::from_env();
    let files = Files::of(&paths);
    // A run by hand may name its port; otherwise Settings does.
    let settings = move |files: &Files| {
        let mut settings = files.read_settings();
        if let Some(port) = port {
            settings.port = port;
        }
        settings
    };
    let mut state = DaemonState {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
        port: settings(&files).port,
        started_at: tempest_core::time::now_ms(),
        ..Default::default()
    };
    // Could not start: say why where Settings → Phone and
    // `tempest companion status` will look, and exit. launchd tries again.
    let fail = |mut state: DaemonState, reason: String| -> ! {
        log(&files, &reason);
        state.error = Some(reason);
        let _ = files.write_state(&state);
        std::process::exit(1);
    };
    if let Err(error) = files.ensure_dir() {
        fail(state, format!("cannot make {}: {error}", files.dir().display()));
    }
    // The token of the builds before phones could be paired opens nothing
    // now, and is not left lying about.
    let _ = std::fs::remove_file(files.old_token());
    let identity = match tls::load_or_make(&files) {
        Ok(identity) => identity,
        Err(error) => fail(state, error),
    };
    state.fingerprint = Some(identity.fingerprint.clone());
    let session = session.unwrap_or_else(tempest_hc::session_name);
    let core = CoreAddress { socket: tempest_hc::socket_path(&session) };
    let runtime =
        match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => fail(state, format!("cannot start: {error}")),
        };

    let hub = Hub::new();
    let auth = Arc::new(Auth::new(files.clone(), identity.fingerprint.clone(), Limits::default()));
    let agents = Agents::new(hub.clone(), core.clone(), paths.clone());
    let programs = std::env::current_exe().map(|exe| Programs::of(&exe)).unwrap_or_default();
    let starts = Starts::new(
        hub.clone(),
        agents.clone(),
        paths.clone(),
        programs,
        session.clone(),
        start::WAIT,
    );
    let notifier = Notifier::new(
        hub.clone(),
        paths.clone(),
        notify::deliverer(),
        Box::new(notify::presence::used_at),
    );
    let companion = Arc::new(Companion {
        hub: hub.clone(),
        auth: auth.clone(),
        streams: Streams::new(agents.clone(), core.clone(), stream::Limits::default()),
        agents,
        asked: Once::default(),
        starts: starts.clone(),
        notifier: notifier.clone(),
        heartbeat: HEARTBEAT,
    });
    let serving = Serving::new(companion, identity.config, runtime.handle().clone());
    let mut listeners = Listeners::new(serving);
    let mut chosen = settings(&files);
    let report = listeners.follow(&chosen, &net::interfaces());
    if !listeners.has_loopback() {
        let why = report.errors.first().cloned().unwrap_or_else(|| "no reason given".into());
        fail(state, format!("cannot listen on {why}"));
    }
    state.listening = report.listening;
    state.listen_errors = report.errors;
    state.notifications = Some(notifier.status());

    hub::follow_core(hub.clone(), core);
    hub::follow_worktrees(hub.clone(), paths.clone(), Duration::from_secs(10));
    hub::follow_saved(hub.clone(), paths.clone(), Duration::from_millis(250));
    watch_core(hub, files.clone(), session.clone());
    if let Err(error) = notifier.start() {
        log(&files, &format!("cannot start notifications: {error}"));
    }
    if let Err(error) = files.write_state(&state) {
        log(&files, &format!("cannot write {}: {error}", files.state().display()));
    }
    log(
        &files,
        &format!(
            "{} (pid {}) serving https://{}/v1, certificate sha256 {}, hc session {session}, data {}",
            env!("CARGO_PKG_VERSION"),
            state.pid,
            state.listening.join(", "),
            identity.fingerprint,
            paths.root().display()
        ),
    );

    // Housekeeping, on a thread of its own because it reads files: follow
    // what the app writes (settings, pairing, removed phones), keep the
    // listeners to what is chosen, and say how things stand.
    let keeper = {
        let files = files.clone();
        std::thread::Builder::new().name("companion-keeper".into()).spawn(move || {
            let mut looked = Instant::now();
            loop {
                std::thread::sleep(TICK);
                auth.tick();
                let now = settings(&files);
                if now != chosen || looked.elapsed() >= LOOK_AT_NETWORK {
                    looked = Instant::now();
                    let report = listeners.follow(&now, &net::interfaces());
                    if now != chosen || report.listening != state.listening {
                        log(
                            &files,
                            &format!(
                                "listening on {} ({} advertised by Bonjour)",
                                report.listening.join(", "),
                                listeners.advertised()
                            ),
                        );
                    }
                    for error in &report.errors {
                        if !state.listen_errors.contains(error) {
                            log(&files, &format!("cannot listen on {error}"));
                        }
                    }
                    chosen = now;
                    state.port = chosen.port;
                    state.listening = report.listening;
                    state.listen_errors = report.errors;
                }
                let (pairing, seen) = auth.report();
                if let (Some(was), Some(is)) = (&state.pairing, &pairing)
                    && was.id == is.id
                    && was.outcome != is.outcome
                    && let Some(outcome) = &is.outcome
                {
                    log(&files, &format!("pairing code {}: {outcome}", is.id));
                }
                let notifications = Some(notifier.status());
                let before =
                    (state.pairing.clone(), state.seen.clone(), state.notifications.clone());
                state.pairing = pairing;
                state.seen = seen;
                state.notifications = notifications;
                let now = (state.pairing.clone(), state.seen.clone(), state.notifications.clone());
                let unchanged = before == now && files.read_state().as_ref() == Some(&state);
                if !unchanged {
                    let _ = files.write_state(&state);
                }
            }
        })
    };
    if let Err(error) = keeper {
        log(&files, &format!("cannot start housekeeping: {error}"));
        std::process::exit(1);
    }

    let signal = runtime.block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        match (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) {
            (Ok(mut term), Ok(mut int)) => tokio::select! {
                _ = term.recv() => "SIGTERM",
                _ = int.recv() => "SIGINT",
            },
            _ => std::future::pending().await,
        }
    });
    starts.finish(FINISHES_WITHIN);
    log(&files, &format!("stopped by {signal}"));
    // Not waiting for what is still under way.
    runtime.shutdown_background();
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
