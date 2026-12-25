//! The pinned cua-driver, as a child of the app.
//!
//! It has to be the app's child: macOS gives a process the permissions of
//! the app that started it, and what an agent starts belongs to
//! herdr-core. It ends when its standard input closes, so it never outlives
//! Tempest, however Tempest ends.
//!
//! It is spoken to over its standard input and output, one end of a pair of
//! sockets that have no name. The driver can also listen on a socket in the
//! file system, but takes any process of the user's there: one could then
//! ask it for what Tempest refuses (`keys.rs`, `view.rs`) or go on after
//! Stop.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};
use tempest_core::config::Paths;

use crate::DRIVER_VERSION;
use crate::policy::Approved;

/// Another driver than the one beside the app, for a build without a bundle.
const DRIVER_ENV: &str = "TEMPEST_CUA_DRIVER";
const START_WITHIN: Duration = Duration::from_secs(10);
const ANSWER_WITHIN: Duration = Duration::from_secs(60);
/// The most one answer may be: a picture of a large window.
const MAX_ANSWER: u64 = 64 * 1024 * 1024;

pub struct Driver {
    child: Arc<Mutex<Child>>,
    line: BufReader<UnixStream>,
    asked: u64,
}

/// Ends the driver from another thread than the one that waits for its
/// answer, which then gets none.
pub struct Killer(Arc<Mutex<Child>>);

impl Killer {
    /// Does nothing to a driver that has ended: its pid may be another's.
    pub fn kill(&self) {
        let _ = self.0.lock().kill();
    }
}

impl Driver {
    pub fn start(paths: &Paths, approved: &Approved) -> Result<Driver, String> {
        Driver::start_from(&binary()?, &paths.root().join("computer-driver"), approved)
    }

    fn start_from(binary: &Path, home: &Path, approved: &Approved) -> Result<Driver, String> {
        let said = |what: &str, error: std::io::Error| format!("{what}: {error}");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(home)
            .map_err(|error| said("Could not make the driver's folder", error))?;
        let manifest = home.join("manifest.yaml");
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&manifest)
            .and_then(|mut file| file.write_all(approved.manifest().as_bytes()))
            .map_err(|error| said("Could not write the driver's limits", error))?;
        // Nothing of Tempest's environment, which may hold secrets, and a
        // home of its own, so that no settings of the user's change it.
        // `mcp` takes its limits from the environment alone.
        let mut command = Command::new(binary);
        command
            .args(["mcp", "--direct", "--embedded", "--legacy-mcp"])
            .env_clear()
            .env("CUA_DRIVER_CAPABILITY_MANIFEST_FILE", &manifest)
            .env("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED", "1")
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", home)
            .env("DO_NOT_TRACK", "1")
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
            .env("CUA_DRIVER_RS_UPDATE_CHECK", "0")
            .env("CUA_DRIVER_DISABLE_SCREENCAPTURE", "1")
            .stderr(Stdio::null());
        let mut driver =
            Driver::launch(command).map_err(|error| said("Could not start cua-driver", error))?;
        let hello = driver.ask(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "tempest", "version": env!("CARGO_PKG_VERSION") },
            }),
            START_WITHIN,
        )?;
        let version = hello["serverInfo"]["version"].as_str().unwrap_or("unknown");
        if version != DRIVER_VERSION {
            return Err(format!("cua-driver is {version}, not {DRIVER_VERSION}"));
        }
        Ok(driver)
    }

    /// Start `command` with its standard input and output on our line. The
    /// other end is closed on this side as `command` is dropped, so that the
    /// line ends with the child.
    fn launch(mut command: Command) -> std::io::Result<Driver> {
        let (ours, its) = UnixStream::pair()?;
        command.stdin(OwnedFd::from(its.try_clone()?)).stdout(OwnedFd::from(its));
        let child = Arc::new(Mutex::new(spawn_hearing_signals(&mut command)?));
        Ok(Driver { child, line: BufReader::new(ours), asked: 0 })
    }

    pub fn is_running(&self) -> bool {
        matches!(self.child.lock().try_wait(), Ok(None))
    }

    pub fn killer(&self) -> Killer {
        Killer(self.child.clone())
    }

    /// Call one of its tools. `caller` keeps what one agent has read apart
    /// from another's.
    pub fn call(&mut self, tool: &str, mut args: Value, caller: &str) -> Result<Value, String> {
        if tool != "check_permissions" {
            args["session"] = caller.into();
        }
        self.ask("tools/call", json!({ "name": tool, "arguments": args }), ANSWER_WITHIN)
    }

    fn ask(&mut self, method: &str, params: Value, within: Duration) -> Result<Value, String> {
        let answer = self.exchange(method, params, within);
        if answer.is_err() {
            // What it says next could be the answer to this. Start afresh.
            self.killer().kill();
        }
        let mut answer = answer.map_err(|error| format!("cua-driver did not answer: {error}"))?;
        match answer["error"]["message"].as_str() {
            Some(error) => Err(error.to_owned()),
            None => Ok(answer["result"].take()),
        }
    }

    fn exchange(
        &mut self,
        method: &str,
        params: Value,
        within: Duration,
    ) -> std::io::Result<Value> {
        self.asked += 1;
        let id = self.asked;
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let stream = self.line.get_mut();
        stream.set_write_timeout(Some(within))?;
        stream.set_read_timeout(Some(within))?;
        stream.write_all(format!("{request}\n").as_bytes())?;
        loop {
            let mut line = String::new();
            if self.line.by_ref().take(MAX_ANSWER).read_line(&mut line)? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let answer: Value = serde_json::from_str(&line)?;
            // It may also announce things, which have no id.
            if answer["id"] == id {
                return Ok(answer);
            }
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        // Its sign to end; what does not is ended.
        let _ = self.line.get_ref().shutdown(std::net::Shutdown::Both);
        let since = Instant::now();
        while self.is_running() && since.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut child = self.child.lock();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Start `command` with no signal blocked. A child has the signal mask of the
/// thread that starts it, and GCD's threads, which the app starts the driver
/// from, block SIGCHLD: the driver then waits forever for its own helpers.
///
/// The mask is this thread's for the moment, not set in the child by
/// `pre_exec`: that makes a plain `fork` of the start, and a fork of a process
/// that uses AppKit is now and then killed before it becomes the driver.
fn spawn_hearing_signals(command: &mut Command) -> std::io::Result<Child> {
    // SAFETY: changes the mask of this thread alone, and puts it back below.
    let before = unsafe {
        let mut none: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        match libc::pthread_sigmask(libc::SIG_SETMASK, &none, &mut before) {
            0 => before,
            error => return Err(std::io::Error::from_raw_os_error(error)),
        }
    };
    let child = command.spawn();
    // SAFETY: as above.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut()) };
    child
}

/// Whether this build of Tempest has the driver, and so computer use.
pub fn is_included() -> bool {
    binary().is_ok()
}

fn binary() -> Result<PathBuf, String> {
    let app = std::env::current_exe().map_err(|error| error.to_string())?;
    let named = std::env::var_os(DRIVER_ENV).filter(|path| !path.is_empty()).map(PathBuf::from);
    driver_of(&app, named)
        .filter(|path| path.is_file())
        .ok_or_else(|| "cua-driver is not in this build (scripts/fetch-cua-driver.sh)".to_owned())
}

/// A bundle has its own driver or none. The user gave the bundle permissions
/// that its driver shares, and any process can start it with an environment.
fn driver_of(app: &Path, named: Option<PathBuf>) -> Option<PathBuf> {
    let folder = app.parent()?;
    let beside = folder.join("cua-driver");
    if folder.ends_with("Contents/MacOS") { Some(beside) } else { named.or(Some(beside)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_driver_that_is_shipped_is_the_one_asked_for() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |path| std::fs::read_to_string(root.join(path)).unwrap();
        let line = format!("version={DRIVER_VERSION}");
        assert!(read("scripts/fetch-cua-driver.sh").lines().any(|it| it == line));
        let tag = format!("cua-driver-rs-v{DRIVER_VERSION}.");
        assert!(read("packaging/cua-driver-licenses.txt").contains(&tag));
    }

    #[test]
    fn a_bundle_takes_no_other_driver() {
        let other = || Some(PathBuf::from("/tmp/other"));
        let bundled = Path::new("/Applications/Tempest.app/Contents/MacOS/tempest-app");
        let own = Path::new("/Applications/Tempest.app/Contents/MacOS/cua-driver");
        assert_eq!(driver_of(bundled, other()).as_deref(), Some(own));
        let built = Path::new("/src/target/release/tempest-app");
        assert_eq!(driver_of(built, other()), other());
        assert_eq!(driver_of(built, None).unwrap(), Path::new("/src/target/release/cua-driver"));
    }

    /// Someone is waiting for the driver's answer when the user stops it.
    #[test]
    fn a_killed_driver_leaves_nobody_waiting() {
        // Says nothing, like a driver in a long action.
        let mut silent = Command::new("/bin/sleep");
        silent.arg("60");
        let mut driver = Driver::launch(silent).unwrap();
        let killer = driver.killer();
        let waiting = std::thread::spawn(move || driver.call("click", json!({}), "agent"));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiting.is_finished());
        let since = Instant::now();
        killer.kill();
        assert!(waiting.join().unwrap().is_err());
        assert!(since.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_driver_that_did_not_answer_is_not_asked_again() {
        let mut silent = Command::new("/bin/sleep");
        silent.arg("60");
        let mut driver = Driver::launch(silent).unwrap();
        assert!(driver.ask("initialize", json!({}), Duration::from_millis(20)).is_err());
        let since = Instant::now();
        while driver.is_running() {
            assert!(since.elapsed() < Duration::from_secs(5), "it is ended");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The pinned driver itself, where `scripts/fetch-cua-driver.sh` has put
    /// it: it keeps to its manifest, and nobody else can reach it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_pinned_driver_keeps_to_its_limits_and_has_no_door() {
        let binary = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../target/cua-driver/{DRIVER_VERSION}/cua-driver"));
        if !binary.is_file() {
            eprintln!("skipped: no {}", binary.display());
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let approved = Approved::of(&["org.example.never-installed"]);
        let mut driver = Driver::start_from(&binary, home.path(), &approved).unwrap();
        for (tool, args) in [
            ("kill_app", json!({ "pid": 1 })),
            ("launch_app", json!({ "bundle_id": "com.apple.TextEdit" })),
            ("clipboard_read", json!({})),
            ("get_window_state", json!({ "pid": 1, "window_id": 1 })),
        ] {
            let answer = driver.call(tool, args, "agent-1").unwrap();
            assert_eq!(answer["isError"], true, "{tool}: {answer}");
            assert!(answer.to_string().contains("outside the capability manifest"), "{answer}");
        }
        // A socket with a name shows as a path; ours shows as "->0x…".
        let pid = driver.child.lock().id().to_string();
        let open = Command::new("/usr/sbin/lsof").args(["-nP", "-a", "-p", &pid]).output().unwrap();
        let open = String::from_utf8_lossy(&open.stdout).into_owned();
        let sockets: Vec<&str> = open
            .lines()
            .filter(|line| [" unix ", " IPv4 ", " IPv6 "].iter().any(|kind| line.contains(kind)))
            // Another test's, open just as this child was started: macOS has no
            // way to open a socket that no child gets.
            .filter(|line| !line.ends_with("/computer.sock"))
            .collect();
        assert!(!sockets.is_empty(), "{open}");
        assert!(sockets.iter().all(|line| line.contains("->0x")), "{open}");
        let since = Instant::now();
        drop(driver);
        assert!(since.elapsed() < Duration::from_secs(1), "it ends when the line does");
    }

    /// Whether a child started from a thread that blocks a signal hears it.
    fn hears(spawn: fn(&mut Command) -> std::io::Result<Child>) -> bool {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "trap 'echo heard' USR1; kill -USR1 $$; :"]).stdout(Stdio::piped());
        let started = std::thread::spawn(move || {
            // SAFETY: changes the mask of this thread alone, which then ends.
            unsafe {
                let mut blocked: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut blocked);
                libc::sigaddset(&mut blocked, libc::SIGUSR1);
                libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, std::ptr::null_mut());
            }
            spawn(&mut command).unwrap().wait_with_output().unwrap()
        });
        started.join().unwrap().stdout == b"heard\n"
    }

    #[test]
    fn the_driver_hears_signals_that_the_starting_thread_blocks() {
        assert!(!hears(Command::spawn), "a child no longer inherits the mask");
        assert!(hears(spawn_hearing_signals));
    }
}
