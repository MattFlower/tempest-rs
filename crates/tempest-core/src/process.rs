//! Running a command to its end or to a time limit, whichever comes
//! first, without ever waiting longer than the limit: not for the
//! command, not for something it started that outlives it and holds its
//! output open, and not for a pipe that fills.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How long output is waited for once the command itself has ended. Only
/// something the command left running can make this matter.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// What a command printed and how it ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ran {
    pub stdout: String,
    pub stderr: String,
    /// `None` when it was killed.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, signal: i32) -> i32;
}

/// End a command and everything it started.
fn kill_group(child: &mut std::process::Child) {
    // SAFETY: `kill` with a negative pid signals a process group. The
    // child was started as the leader of its own group, and has not been
    // waited for, so the id cannot have passed to another process.
    #[cfg(unix)]
    unsafe {
        const SIGKILL: i32 = 9;
        libc_kill(-(child.id() as i32), SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Run a command. `env`, when given, is its whole environment. `None`
/// only if it could not be started.
pub fn run_with_timeout(
    command: &[String],
    env: Option<&BTreeMap<String, String>>,
    cwd: Option<&Path>,
    stdin: Option<&str>,
    timeout: Duration,
) -> Option<Ran> {
    let (program, arguments) = command.split_first()?;
    let mut building = Command::new(program);
    building
        .args(arguments)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env) = env {
        building.env_clear().envs(env);
    }
    if let Some(cwd) = cwd {
        building.current_dir(cwd);
    }
    // A group of its own, so that what it starts can be ended with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut building, 0);
    let deadline = Instant::now() + timeout;
    let mut child = building.spawn().ok()?;

    // Input is written on its own thread: a command that does not read
    // must not hold this one up.
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let text = text.to_owned();
        std::thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    // Output is gathered as it comes, where it can be taken at any time.
    let (finished, done) = mpsc::channel::<()>();
    let gather = |pipe: Option<Box<dyn Read + Send>>| {
        let gathered = Arc::new(Mutex::new(Vec::<u8>::new()));
        if let Some(mut pipe) = pipe {
            let (into, finished) = (gathered.clone(), finished.clone());
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                while let Ok(count @ 1..) = pipe.read(&mut chunk) {
                    if let Ok(mut gathered) = into.lock() {
                        gathered.extend_from_slice(&chunk[..count]);
                    }
                }
                let _ = finished.send(());
            });
        } else {
            let _ = finished.send(());
        }
        gathered
    };
    let out = gather(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let err = gather(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));

    let (exit_code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code(), false),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                kill_group(&mut child);
                break (None, true);
            }
        }
    };
    // Both streams normally end with the command. If something it left
    // running holds them open, what has been read is what there is.
    if !timed_out {
        let patience = Instant::now() + DRAIN_GRACE;
        for _ in 0..2 {
            let left = patience.saturating_duration_since(Instant::now());
            if done.recv_timeout(left).is_err() {
                break;
            }
        }
    }
    let text = |gathered: &Arc<Mutex<Vec<u8>>>| {
        gathered
            .lock()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    };
    Some(Ran { stdout: text(&out), stderr: text(&err), exit_code, timed_out })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, stdin: Option<&str>, timeout: Duration) -> Ran {
        let command = ["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()];
        run_with_timeout(&command, None, None, stdin, timeout).unwrap()
    }

    #[test]
    fn output_and_the_exit_code_come_back() {
        let ran = sh("cat; echo err >&2; exit 3", Some("typed"), Duration::from_secs(10));
        assert_eq!(
            ran,
            Ran {
                stdout: "typed".into(),
                stderr: "err\n".into(),
                exit_code: Some(3),
                timed_out: false
            }
        );
        // More than a pipe holds, on both streams at once.
        let ran = sh(
            "head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2",
            None,
            Duration::from_secs(10),
        );
        assert_eq!((ran.stdout.len(), ran.stderr.len()), (300_000, 300_000));
        let missing = ["/nonexistent/program".to_owned()];
        assert!(run_with_timeout(&missing, None, None, None, Duration::from_secs(1)).is_none());
    }

    #[test]
    fn the_limit_holds_whatever_the_command_does() {
        // It runs on: ended, with what it had printed.
        let started = Instant::now();
        let ran = sh("echo first; sleep 30", None, Duration::from_millis(300));
        assert!(ran.timed_out && ran.exit_code.is_none());
        assert_eq!(ran.stdout, "first\n");
        assert!(started.elapsed() < Duration::from_secs(5));

        // It ends, but leaves something holding its output open.
        let started = Instant::now();
        let ran = sh("echo done; sleep 30 &", None, Duration::from_secs(10));
        assert_eq!((ran.stdout.as_str(), ran.exit_code, ran.timed_out), ("done\n", Some(0), false));
        assert!(started.elapsed() < Duration::from_secs(5));

        // It never reads what it is given, and there is a lot of it.
        let started = Instant::now();
        let ran = sh("sleep 30", Some(&"x".repeat(1_000_000)), Duration::from_millis(300));
        assert!(ran.timed_out);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn what_the_command_started_ends_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("alive");
        // A child that would write a file after the limit has passed.
        let script = format!("(sleep 1; touch '{}') & sleep 30", mark.display());
        let ran = sh(&script, None, Duration::from_millis(200));
        assert!(ran.timed_out);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!mark.exists(), "the child outlived its parent");
    }
}
