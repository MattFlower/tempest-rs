//! Entry point for tempest-ptyd.
//!
//! ```text
//! tempest-ptyd --dir <daemon dir> --build <build id> [--idle-ms <n>]
//! ```
//!
//! Started detached by the Tempest app, with stdout and stderr already
//! redirected to the daemon's log file.

use std::time::Duration;

use tempest_ptyd::server::{DEFAULT_IDLE_EXIT, Daemon, DaemonOptions};

fn arg(name: &str) -> Option<String> {
    let flag = format!("--{name}");
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|arg| *arg == flag)
        .and_then(|index| args.get(index + 1).cloned())
}

fn main() {
    let (Some(dir), Some(build)) = (arg("dir"), arg("build")) else {
        eprintln!("usage: tempest-ptyd --dir <dir> --build <build> [--idle-ms <n>]");
        std::process::exit(2);
    };
    let idle_exit = arg("idle-ms")
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_IDLE_EXIT);

    // Signals are taken by this thread alone, with sigwait below. Children
    // do not inherit the mask: the PTY layer resets it before exec.
    // SAFETY: plain libc signal-set calls on a set we own.
    let signals = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };

    let options = DaemonOptions {
        dir: dir.into(),
        build,
        idle_exit,
        on_stopped: Some(Box::new(|| std::process::exit(0))),
    };
    let daemon = match Daemon::new(options) {
        Ok(daemon) => daemon,
        Err(error) => {
            eprintln!("[ptyd] cannot start: {error}");
            std::process::exit(1);
        }
    };
    match daemon.start() {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("[ptyd] another daemon already serves this build; exiting");
            std::process::exit(0);
        }
        Err(error) => {
            eprintln!("[ptyd] cannot start: {error}");
            std::process::exit(1);
        }
    }

    loop {
        let mut signal = 0;
        // SAFETY: `signals` is a valid set and `signal` a valid out-pointer.
        if unsafe { libc::sigwait(&signals, &mut signal) } != 0 {
            continue;
        }
        match signal {
            // The daemon has no controlling terminal; a stray SIGHUP must not end it.
            libc::SIGHUP => {}
            _ => daemon.terminate(),
        }
    }
}
