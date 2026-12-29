//! Running a command to its end or to a time limit, whichever comes
//! first, without ever waiting longer than the limit: not for the
//! command, not for something it started that outlives it and holds its
//! output open, and not for a pipe that fills.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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
    pub cancelled: bool,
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
    run_with_timeout_cancel(command, env, cwd, stdin, timeout, None)
}

/// Run a command with an optional cancellation flag. When `cancel` becomes
/// `true`, the child's entire process group is killed promptly and `Ran::cancelled`
/// is set to `true`.
pub fn run_with_timeout_cancel(
    command: &[String],
    env: Option<&BTreeMap<String, String>>,
    cwd: Option<&Path>,
    stdin: Option<&str>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Option<Ran> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Some(Ran { cancelled: true, ..Default::default() });
    }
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

    let mut pipes_done = 0usize;
    let mut step = Duration::from_millis(1);
    let (exit_code, timed_out, cancelled) = loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            kill_group(&mut child);
            break (None, false, true);
        }
        match child.try_wait() {
            Ok(Some(status)) => break (status.code(), false, false),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_group(&mut child);
                    break (None, true, false);
                }
                let wait = step.min(deadline.saturating_duration_since(now));
                // Most commands close stdout and stderr as they exit; waiting
                // on the reader channel wakes as soon as a pipe closes instead
                // of paying a fixed polling delay on every short command.
                if pipes_done < 2 {
                    if done.recv_timeout(wait).is_ok() {
                        pipes_done += 1;
                        step = Duration::from_millis(1);
                        continue;
                    }
                } else {
                    std::thread::sleep(wait);
                }
                step = (step * 2).min(Duration::from_millis(20));
            }
            Err(_) => {
                kill_group(&mut child);
                break (None, true, false);
            }
        }
    };
    // Both streams normally end with the command. If something it left
    // running holds them open, what has been read is what there is.
    if !timed_out && !cancelled && pipes_done < 2 {
        let patience = Instant::now() + DRAIN_GRACE;
        for _ in pipes_done..2 {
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
    Some(Ran { stdout: text(&out), stderr: text(&err), exit_code, timed_out, cancelled })
}

/// Start `command` with no descriptors but its standard input, output and
/// error, whatever else this process has open when it starts.
///
/// For a program that runs long (a language server, its installer, an SSH
/// port forward). On macOS the standard library makes a pipe and only then
/// marks it close-on-exec, so a pipe that another thread is making for a
/// short command, `git` say, can be inherited by a program started at that
/// moment; whoever reads that command's output then waits for an end of file
/// that comes only when the long-running program exits.
///
/// Everything above standard error is marked close-on-exec in the child just
/// before it execs, which leaves the standard library's own pipe for
/// reporting a failed exec working.
/// Encode a filesystem path as a `file://` URI suitable for D-Bus
/// `org.freedesktop.FileManager1.ShowItems`.
#[cfg(any(not(target_os = "macos"), test))]
fn file_uri_for_dbus(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|cwd| cwd.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    let mut uri = String::from("file://");
    for &byte in abs.as_os_str().as_bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The command that opens `path` in the app the desktop gives its kind
/// (`open` on macOS, `xdg-open` elsewhere), or with `reveal` shows it in
/// the file manager: selected in Finder, or its folder opened elsewhere.
pub fn system_open(path: &Path, reveal: bool) -> Command {
    if cfg!(target_os = "macos") {
        let mut command = Command::new("/usr/bin/open");
        if reveal {
            command.arg("-R");
        }
        command.arg(path);
        command
    } else {
        let mut command = Command::new("xdg-open");
        let folder = if reveal { path.parent().unwrap_or(path) } else { path };
        command.arg(folder);
        command
    }
}

/// Open `path` in the desktop's default application, or with `reveal` show it
/// in the file manager. On Linux, `reveal` first asks
/// `org.freedesktop.FileManager1.ShowItems` over the session bus so file
/// managers highlight the item, falling back to `xdg-open` on its parent
/// folder when D-Bus or no FileManager1 service is available.
pub fn open_or_reveal(path: &Path, reveal: bool) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(not(target_os = "macos"))]
    if reveal {
        let uri = file_uri_for_dbus(path);
        let dbus = Command::new("dbus-send")
            .args([
                "--session",
                "--dest=org.freedesktop.FileManager1",
                "--type=method_call",
                "--print-reply",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
                &format!("array:string:{uri}"),
                "string:",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Ok(status) = dbus
            && status.success()
        {
            return Ok(status);
        }
    }
    system_open(path, reveal)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

#[cfg(unix)]
pub fn keep_only_standard_descriptors(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: the hook runs between fork and exec, and makes only
    // async-signal-safe system calls, on memory of its own stack.
    unsafe {
        command.pre_exec(|| {
            close_on_exec_above_stderr();
            Ok(())
        });
    }
}

#[cfg(unix)]
fn close_on_exec_above_stderr() {
    fn mark(fd: libc::c_int) {
        // SAFETY: `fcntl` on a descriptor that may not be open only fails.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
    // The open descriptors, when they fit; otherwise every possible one.
    #[cfg(target_os = "macos")]
    {
        const MOST: usize = 2048;
        const ONE: usize = std::mem::size_of::<libc::proc_fdinfo>();
        // SAFETY: `proc_fdinfo` is plain data, and `proc_pidinfo` writes
        // at most the size it is given.
        let mut open: [libc::proc_fdinfo; MOST] = unsafe { std::mem::zeroed() };
        let size = (MOST * ONE) as libc::c_int;
        let filled = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                open.as_mut_ptr().cast(),
                size,
            )
        };
        if filled > 0 && filled < size {
            for info in &open[..filled as usize / ONE] {
                if info.proc_fd > 2 {
                    mark(info.proc_fd);
                }
            }
            return;
        }
    }
    // SAFETY: a plain system call.
    let most = unsafe { libc::getdtablesize() };
    for fd in 3..most {
        mark(fd);
    }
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
                timed_out: false,
                cancelled: false,
            }
        );
    }

    #[test]
    fn dbus_file_uri_percent_encodes_spaces_and_special_bytes() {
        assert_eq!(
            file_uri_for_dbus(Path::new("/home/user/my file#1 100%.txt")),
            "file:///home/user/my%20file%231%20100%25.txt"
        );
    }

    #[test]
    fn large_output_does_not_deadlock() {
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
        let ran = sh("echo first; sleep 30", None, Duration::from_millis(150));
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
        let ran = sh("sleep 30", Some(&"x".repeat(1_000_000)), Duration::from_millis(150));
        assert!(ran.timed_out);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn what_the_command_started_ends_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("alive");
        // A child that would write a file after the limit has passed.
        let script = format!("(sleep 0.35; touch '{}') & sleep 30", mark.display());
        let ran = sh(&script, None, Duration::from_millis(120));
        assert!(ran.timed_out);
        std::thread::sleep(Duration::from_millis(550));
        assert!(!mark.exists(), "the child outlived its parent");
    }
}

#[cfg(all(test, unix))]
mod descriptor_tests {
    use super::keep_only_standard_descriptors;
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    #[test]
    fn a_long_running_child_keeps_no_inherited_pipe() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;
        let (mut reader, writer) = std::io::pipe().unwrap();
        let held = writer.as_raw_fd();
        let mut command = Command::new("sleep");
        command.arg("10").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // In this child only, the pipe is not close-on-exec, as a pipe being
        // made on another thread is for a moment on macOS. Only here, so
        // that no other test's child can take it.
        // SAFETY: one `fcntl` between fork and exec.
        unsafe {
            command.pre_exec(move || {
                libc::fcntl(held, libc::F_SETFD, 0);
                Ok(())
            });
        }
        keep_only_standard_descriptors(&mut command);
        let mut child = command.spawn().unwrap();
        drop(writer);
        let (sender, read) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(reader.read(&mut [0u8; 1]).ok());
        });
        let ended = read.recv_timeout(Duration::from_secs(5));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(ended, Ok(Some(0)), "the child held the pipe open");
    }

    #[test]
    fn a_program_that_cannot_be_started_still_fails_to_spawn() {
        let mut command = Command::new("/nonexistent/tempest-no-such-program");
        keep_only_standard_descriptors(&mut command);
        assert!(command.spawn().is_err());
    }
}
