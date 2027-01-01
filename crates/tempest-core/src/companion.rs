//! What the app, the `tempest` command line and the daemon itself agree on
//! about running `tempest-companion` (docs/companion-api.md, "Running it"):
//! its port and launchd label for this build's channel, the files it keeps,
//! and how to ask it, from outside, whether it is up.
//!
//! The app has no channel into the daemon (docs/companion-exception.md).
//! It learns the daemon's state from launchd, from the files here, and from
//! `GET /v1/hello` on loopback, and nothing else.

pub mod store;
pub mod tls;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{Paths, home_dir, is_release};
pub use crate::launchd::LaunchdJob;

/// The port a released Tempest's daemon listens on.
pub const STABLE_PORT: u16 = 7419;
/// The port a development build's daemon listens on, so that the two can
/// run side by side.
pub const DEV_PORT: u16 = 7420;

/// launchd's name for a released Tempest's daemon.
pub const STABLE_LABEL: &str = "com.tempest.app.companion";
/// launchd's name for a development build's daemon. A development build
/// only ever registers, restarts or asks after this one.
pub const DEV_LABEL: &str = "com.tempest.app.dev.companion";

/// How large the log grows before it is moved to `companion.log.1`, as
/// `perf/backend.jsonl` is.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// The port for this build's channel.
pub fn default_port() -> u16 {
    if is_release() { STABLE_PORT } else { DEV_PORT }
}

/// The launchd label for this build's channel.
pub fn launchd_label() -> &'static str {
    if is_release() { STABLE_LABEL } else { DEV_LABEL }
}

/// Where the daemon is in Tempest's bundle, from `Contents`: in a small app
/// of its own, which can carry the provisioning profile iCloud needs
/// (`scripts/bundle.sh`).
pub const IN_BUNDLE: &str = "Helpers/TempestCompanion.app/Contents/MacOS/tempest-companion";

/// The daemon that goes with the Tempest at `exe`: in its bundle, or beside
/// it in a build folder. Whether it is there is not looked at.
pub fn daemon_of(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let contents = dir.parent().filter(|contents| is_contents_of_an_app(contents, dir));
    Some(match contents {
        Some(contents) => contents.join(IN_BUNDLE),
        None => dir.join("tempest-companion"),
    })
}

/// Where Tempest's other programs are (`tempest`, `tempest-hook`) for the
/// daemon at `daemon`: the folder of the Tempest it is inside, or its own.
pub fn programs_of(daemon: &Path) -> Option<PathBuf> {
    let inside = daemon
        .ancestors()
        .nth(Path::new(IN_BUNDLE).components().count())
        .filter(|contents| contents.join(IN_BUNDLE) == daemon)
        .map(|contents| contents.join("MacOS"));
    inside.or_else(|| daemon.parent().map(Path::to_path_buf))
}

fn is_contents_of_an_app(contents: &Path, dir: &Path) -> bool {
    dir.ends_with("Contents/MacOS")
        && contents.parent().is_some_and(|app| app.extension().is_some_and(|ext| ext == "app"))
}

/// The file in `Contents/Library/LaunchAgents` that `SMAppService` is
/// given (`scripts/bundle.sh` writes it under the same name).
pub fn plist_name() -> String {
    format!("{}.plist", launchd_label())
}

/// The data directory the registered daemon uses. launchd starts it
/// without Tempest's environment, so it always uses the channel's own
/// directory, whatever `TEMPEST_CONFIG_DIR` the app was started with.
pub fn launchd_paths() -> Paths {
    Paths::new(home_dir().join(".config").join(crate::config::default_dir_name()))
}

/// The daemon's files inside a data directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Files {
    dir: PathBuf,
}

impl Files {
    pub fn of(paths: &Paths) -> Self {
        Self { dir: paths.root().join("companion") }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Make the folder, readable by its owner only: the TLS key and the
    /// paired phones are in it.
    pub fn ensure_dir(&self) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&self.dir)?;
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))
    }

    /// Where the development token was kept before phones could be
    /// paired. The daemon deletes it; nothing reads it.
    pub fn old_token(&self) -> PathBuf {
        self.dir.join("dev-token")
    }

    /// What the daemon says about itself when it starts, and why it last
    /// failed to.
    pub fn state(&self) -> PathBuf {
        self.dir.join("state.json")
    }

    pub fn log(&self) -> PathBuf {
        self.dir.join("companion.log")
    }

    /// There while the app is registering a daemon again that was turned
    /// on, and after that only if it was cut short.
    pub fn register_again(&self) -> PathBuf {
        self.dir.join("register-again")
    }

    pub fn forget_register_again(&self) {
        let _ = std::fs::remove_file(self.register_again());
    }

    pub fn read_state(&self) -> Option<DaemonState> {
        serde_json::from_slice(&std::fs::read(self.state()).ok()?).ok()
    }

    /// Replace the state file in one step, so a reader never sees half.
    pub fn write_state(&self, state: &DaemonState) -> std::io::Result<()> {
        self.ensure_dir()?;
        let text = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
        store::write_private(&self.state(), &text)
    }

    /// Add a line to the log, with the time in front, moving the log
    /// aside first if it has grown too large.
    pub fn log_line(&self, line: &str) -> std::io::Result<()> {
        let stamped = format!("{} {line}\n", crate::time::iso8601(crate::time::now_ms()));
        if !self.dir.is_dir() {
            self.ensure_dir()?;
        }
        append_with_rotation(&self.log(), &stamped, MAX_LOG_BYTES)
    }

    /// The last `count` lines of the log.
    pub fn log_tail(&self, count: usize) -> Vec<String> {
        let Ok(text) = std::fs::read_to_string(self.log()) else {
            return Vec::new();
        };
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(count)..].iter().map(|line| (*line).to_owned()).collect()
    }
}

fn append_with_rotation(log: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = std::fs::metadata(log)
        && meta.len().saturating_add(line.len() as u64) >= max_bytes
    {
        let mut rotated = log.as_os_str().to_owned();
        rotated.push(".1");
        let _ = std::fs::rename(log, rotated);
    }
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(log)?;
    file.write_all(line.as_bytes())
}

/// `state.json`: written by the daemon when it is listening, and again
/// when it cannot start, so that the app can say why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonState {
    pub pid: u32,
    pub version: String,
    pub port: u16,
    /// When this run of the daemon started, in ms since 1970.
    pub started_at: u64,
    /// Set when this run could not start serving, with the reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The fingerprint of the certificate it serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The addresses it listens on, as `address:port`.
    #[serde(default)]
    pub listening: Vec<String>,
    /// Chosen addresses it could not listen on, with the reason.
    #[serde(default)]
    pub listen_errors: Vec<String>,
    /// The pairing in progress, or the last one and how it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing: Option<store::PairingState>,
    /// When each paired phone last did something, in ms since 1970.
    #[serde(default)]
    pub seen: store::Seen,
    /// How the phone's notifications are doing, in a few words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notifications: Option<String>,
}

/// What `GET /v1/hello` said.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub name: String,
    /// Empty when the daemon keeps it to itself; never so on loopback.
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub api_versions: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
}

/// Ask whatever listens on `127.0.0.1:port` for `/v1/hello`, over TLS
/// pinned to the certificate in `files`: an answer is this channel's
/// daemon and nothing else. HTTP/1.1 by hand, so that nothing here needs
/// an HTTP client.
pub fn probe_hello(files: &Files, port: u16, timeout: Duration) -> Result<Hello, String> {
    let fingerprint = files
        .read_fingerprint()
        .ok_or_else(|| "the daemon has not made its certificate yet".to_owned())?;
    let request = format!(
        "GET /v1/hello HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    let reply = tls::exchange(port, &fingerprint, request.as_bytes(), timeout)?;
    parse_hello_reply(&reply, port)
}

fn parse_hello_reply(reply: &[u8], port: u16) -> Result<Hello, String> {
    let other = || format!("something other than this Tempest's phone daemon is on port {port}");
    let text = String::from_utf8_lossy(reply);
    let (head, body) = text.split_once("\r\n\r\n").ok_or_else(other)?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(other());
    }
    let hello: Hello = serde_json::from_str(body.trim()).map_err(|_| other())?;
    if hello.name != "tempest-companion" {
        return Err(other());
    }
    Ok(hello)
}

/// The job launchd knows by `label` in this user's GUI domain, if any.
pub fn launchd_job(label: &str) -> Option<LaunchdJob> {
    crate::launchd::job(label)
}

/// Stop the job and start it again at once (`launchctl kickstart -k`),
/// which runs whatever binary is in the bundle now.
pub fn restart_job(label: &str) -> Result<(), String> {
    crate::launchd::restart_job(label)
}

/// Whether a running daemon should be restarted to pick up a new build:
/// it reports another version than this Tempest's, or its binary was
/// replaced after it started (a rebuilt development bundle keeps the
/// version number).
pub fn needs_restart(
    hello: &Hello,
    state: Option<&DaemonState>,
    binary_modified_ms: Option<u64>,
    our_version: &str,
) -> bool {
    if hello.version != our_version {
        return true;
    }
    match (state, binary_modified_ms) {
        (Some(state), Some(modified)) => state.error.is_none() && modified > state.started_at,
        _ => false,
    }
}

/// What Tempest does about the registered daemon when it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatchUp {
    Nothing,
    /// It runs an older build: start the one in the bundle.
    Restart,
    /// launchd cannot start the one in the bundle until it is registered
    /// again. It starts only what was registered: a program at that place,
    /// signed under that name. Both changed when the daemon got an app of
    /// its own.
    RegisterAgain,
}

/// Work that out for a daemon that is registered and allowed.
/// `binary_modified_ms` is the bundled daemon's.
pub fn catch_up(
    job: Option<&LaunchdJob>,
    hello: &Result<Hello, String>,
    state: Option<&DaemonState>,
    binary_modified_ms: Option<u64>,
    our_version: &str,
) -> CatchUp {
    let here = format!("Contents/{IN_BUNDLE}");
    let Some(job) = job.filter(|job| job.program.as_deref() == Some(&here)) else {
        return CatchUp::RegisterAgain;
    };
    match hello {
        Ok(hello) if needs_restart(hello, state, binary_modified_ms, our_version) => {
            CatchUp::Restart
        }
        Ok(_) => CatchUp::Nothing,
        Err(_) if job.pid.is_none() && job.job_state.as_deref() == Some("spawn failed") => {
            CatchUp::RegisterAgain
        }
        Err(_) => CatchUp::Nothing,
    }
}

/// How the app registers the daemon, so that [`register_again`] can be
/// tried without launchd.
pub trait Registrar {
    fn unregister(&self) -> Result<(), String>;
    fn register(&self) -> Result<Registration, String>;
    /// Whether the daemon answers before `within` is over.
    fn answers(&self, within: Duration) -> bool;
    fn pause(&self, time: Duration);
}

/// How long a newly registered daemon has before it is registered once
/// more. macOS keeps the name the last one was signed under even when it
/// is unregistered, and lets go of it only once launchd has failed to start
/// the new one twice, ten seconds apart (tried on macOS 27.3). Registering
/// after that works.
pub const ANSWERS_WITHIN: Duration = Duration::from_secs(13);
/// How often it is registered before giving up until Tempest starts again.
const REGISTER_TIMES: usize = 3;

/// Register the daemon again, for someone who has it turned on. Should this
/// be cut short, a file says to go on with it when Tempest next starts, so
/// that an update never leaves the switch off.
pub fn register_again(files: &Files, with: &dyn Registrar) -> Result<(), String> {
    let _ = files.ensure_dir();
    let noted = store::write_private(&files.register_again(), b"");
    noted.map_err(|error| format!("could not note that it is being registered: {error}"))?;
    for _ in 0..REGISTER_TIMES {
        with.unregister()?;
        // Until the old one has stopped, macOS may refuse.
        let mut registered = with.register();
        for _ in 0..20 {
            if registered.is_ok() {
                break;
            }
            with.pause(Duration::from_secs(1));
            registered = with.register();
        }
        if registered? == Registration::RequiresApproval {
            // The user's to allow, as Settings → Phone says.
            files.forget_register_again();
            return Ok(());
        }
        if with.answers(ANSWERS_WITHIN) {
            files.forget_register_again();
            return Ok(());
        }
    }
    // It is registered, so the switch is on; launchd's word says the rest.
    files.forget_register_again();
    Err("it was registered again, and still does not answer".to_owned())
}

/// A file's modification time in ms since 1970.
pub fn modified_ms(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// Where the daemon stands, as Settings → Phone shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not registered: nothing of it runs.
    Off,
    /// Registered, but macOS waits for the user to allow it in System
    /// Settings → General → Login Items.
    NeedsApproval,
    /// Registered and not answering yet, shortly after being turned on.
    Starting,
    Running {
        port: u16,
        version: String,
    },
    Failed {
        reason: String,
    },
}

/// How macOS's `SMAppService` sees the daemon's registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registration {
    NotRegistered,
    Enabled,
    RequiresApproval,
    /// The bundle has no such agent: the app is not running from a bundle
    /// that holds the daemon.
    NotFound,
}

/// How long a newly turned-on daemon may take to answer before it counts
/// as failed. launchd waits ten seconds between attempts to start a job
/// that ended at once, so this allows for one retry.
pub const START_GRACE: Duration = Duration::from_secs(15);

/// Work out the status from what can be seen from outside the daemon.
/// `enabled_for` is how long the registration has been seen as enabled.
pub fn status(
    registration: Registration,
    hello: &Result<Hello, String>,
    state: Option<&DaemonState>,
    job: Option<&LaunchdJob>,
    enabled_for: Duration,
    now_ms: u64,
    port: u16,
) -> Status {
    match registration {
        Registration::NotRegistered | Registration::NotFound => return Status::Off,
        Registration::RequiresApproval => return Status::NeedsApproval,
        Registration::Enabled => {}
    }
    let error = match hello {
        Ok(hello) => {
            return Status::Running { port, version: hello.version.clone() };
        }
        Err(error) => error,
    };
    // The daemon's own word on why it stopped, if it is from the last
    // little while (an old one may be from before it was last turned on).
    let recent = enabled_for.as_millis() as u64 + START_GRACE.as_millis() as u64;
    if let Some(state) = state
        && let Some(reason) = &state.error
        && now_ms.saturating_sub(state.started_at) <= recent
    {
        return Status::Failed { reason: reason.clone() };
    }
    if enabled_for < START_GRACE {
        return Status::Starting;
    }
    let exited = job
        .and_then(|job| job.last_exit.as_deref())
        .filter(|code| *code != "0" && !code.starts_with('('))
        .map(|code| format!(" Its last run ended with {code}."))
        .unwrap_or_default();
    Status::Failed { reason: format!("It is not answering: {error}.{exited}") }
}

/// What `tempest companion status` prints: everything that can be learnt
/// about this channel's daemon without Tempest running.
#[derive(Clone, Debug)]
pub struct Report {
    pub channel: &'static str,
    pub label: &'static str,
    pub port: u16,
    pub data_dir: PathBuf,
    pub job: Option<LaunchdJob>,
    pub hello: Result<Hello, String>,
    /// How many phones are paired; `None` when `phones.json` cannot be read.
    pub phones: Option<usize>,
    pub state: Option<DaemonState>,
    pub log: PathBuf,
    pub log_tail: Vec<String>,
}

impl Report {
    /// Look now. `paths` is the data directory the daemon uses.
    pub fn gather(paths: &Paths) -> Self {
        let files = Files::of(paths);
        let port = files.read_settings().port;
        Self {
            channel: crate::config::CHANNEL,
            label: launchd_label(),
            port,
            data_dir: files.dir().to_path_buf(),
            job: launchd_job(launchd_label()),
            hello: probe_hello(&files, port, Duration::from_secs(2)),
            phones: files.read_phones().map(|phones| phones.len()).ok(),
            state: files.read_state(),
            log: files.log(),
            log_tail: files.log_tail(5),
        }
    }

    pub fn answering(&self) -> bool {
        self.hello.is_ok()
    }

    pub fn text(&self) -> String {
        let mut out = format!("tempest-companion ({} channel)\n", self.channel);
        let launchd = match &self.job {
            None => "not registered (Settings → Phone turns it on)".to_owned(),
            Some(job) => {
                let mut words = job.state.clone().unwrap_or_else(|| "registered".into());
                if let Some(pid) = job.pid {
                    words.push_str(&format!(", pid {pid}"));
                }
                if let Some(runs) = job.runs {
                    words.push_str(&format!(
                        ", started {runs} time{}",
                        if runs == 1 { "" } else { "s" }
                    ));
                }
                if let Some(code) = &job.last_exit {
                    words.push_str(&format!(", last exit {code}"));
                }
                words
            }
        };
        out.push_str(&format!("launchd:  {} — {launchd}\n", self.label));
        out.push_str(&format!("address:  https://127.0.0.1:{}/v1\n", self.port));
        match &self.hello {
            Ok(hello) => out.push_str(&format!(
                "hello:    {} {} (api {}; {})\n",
                hello.name,
                hello.version,
                hello.api_versions.join(", "),
                hello.features.join(", ")
            )),
            Err(error) => out.push_str(&format!("hello:    no answer: {error}\n")),
        }
        if let Some(state) = &self.state {
            out.push_str(&format!(
                "last run: {} pid {} at {}{}\n",
                state.version,
                state.pid,
                crate::time::iso8601(state.started_at),
                state.error.as_ref().map(|error| format!(", failed: {error}")).unwrap_or_default()
            ));
        }
        if let Some(state) = self.state.as_ref().filter(|state| state.error.is_none()) {
            if !state.listening.is_empty() {
                out.push_str(&format!("listens:  {}\n", state.listening.join(", ")));
            }
            for error in &state.listen_errors {
                out.push_str(&format!("          not on {error}\n"));
            }
            if let Some(fingerprint) = &state.fingerprint {
                out.push_str(&format!("cert:     sha256 {fingerprint}\n"));
            }
            if let Some(notifications) = &state.notifications {
                out.push_str(&format!("notifies: {notifications}\n"));
            }
        }
        match self.phones {
            Some(count) => out.push_str(&format!("phones:   {count} paired\n")),
            None => out.push_str("phones:   phones.json cannot be read, so none is let in\n"),
        }
        out.push_str(&format!("data:     {}\n", self.data_dir.display()));
        out.push_str(&format!("log:      {}\n", self.log.display()));
        for line in &self.log_tail {
            out.push_str(&format!("  {line}\n"));
        }
        out
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "channel": self.channel,
            "label": self.label,
            "port": self.port,
            "registered": self.job.is_some(),
            "launchd": self.job.as_ref().map(|job| serde_json::json!({
                "state": job.state,
                "pid": job.pid,
                "runs": job.runs,
                "lastExit": job.last_exit,
            })),
            "answering": self.answering(),
            "phones": self.phones,
            "version": self.hello.as_ref().ok().map(|hello| hello.version.clone()),
            "error": self.hello.as_ref().err(),
            "state": self.state,
            "dataDir": self.data_dir,
            "log": self.log,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_channels_never_share_a_port_or_label() {
        assert_ne!(STABLE_PORT, DEV_PORT);
        assert_ne!(STABLE_LABEL, DEV_LABEL);
        // Tests are a development build.
        assert_eq!(default_port(), DEV_PORT);
        assert_eq!(launchd_label(), DEV_LABEL);
        assert_eq!(plist_name(), "com.tempest.app.dev.companion.plist");
        assert!(launchd_paths().root().ends_with(".config/tempest3-dev"));
        // The bundle's plist is named and labelled as SMAppService is asked.
        let bundle = include_str!("../../../scripts/bundle.sh");
        assert!(bundle.contains(&format!("companion_label=\"{STABLE_LABEL}\"")));
        assert!(bundle.contains(&format!("companion_label=\"{DEV_LABEL}\"")));
        // And it puts the daemon where it is looked for.
        assert!(bundle.contains(&format!("<string>Contents/{IN_BUNDLE}</string>")));
    }

    #[test]
    fn the_daemon_and_tempests_programs_find_each_other() {
        let macos = "/Applications/Tempest.app/Contents/MacOS";
        let daemon = Path::new("/Applications/Tempest.app/Contents").join(IN_BUNDLE);
        assert_eq!(daemon_of(&Path::new(macos).join("tempest-app")), Some(daemon.clone()));
        assert_eq!(programs_of(&daemon), Some(PathBuf::from(macos)));
        // A build folder has everything side by side.
        let built = Path::new("/src/target/release");
        assert_eq!(daemon_of(&built.join("tempest-app")), Some(built.join("tempest-companion")));
        assert_eq!(programs_of(&built.join("tempest-companion")), Some(built.to_path_buf()));
        // So did the bundles before the daemon had an app of its own.
        let old = Path::new(macos).join("tempest-companion");
        assert_eq!(programs_of(&old), Some(PathBuf::from(macos)));
        // The daemon's app by itself is not inside a Tempest.
        let alone = Path::new("/x/TempestCompanion.app/Contents/MacOS");
        assert_eq!(programs_of(&alone.join("tempest-companion")), Some(alone.to_path_buf()));
    }

    #[test]
    fn a_report_says_what_it_found() {
        let dir = tempfile::tempdir().unwrap();
        let report = Report {
            channel: "dev",
            label: DEV_LABEL,
            port: DEV_PORT,
            data_dir: dir.path().join("companion"),
            job: Some(LaunchdJob {
                state: Some("running".into()),
                pid: Some(42),
                runs: Some(2),
                last_exit: Some("(never exited)".into()),
                ..Default::default()
            }),
            hello: Err("nothing is listening on 127.0.0.1:7420".into()),
            phones: Some(2),
            state: None,
            log: dir.path().join("companion/companion.log"),
            log_tail: vec!["a line".into()],
        };
        let text = report.text();
        assert!(text.contains("running, pid 42, started 2 times"), "{text}");
        assert!(text.contains("no answer: nothing is listening"), "{text}");
        assert!(text.contains("  a line"), "{text}");
        assert!(text.contains("phones:   2 paired"), "{text}");
        assert_eq!(report.json()["registered"], true);
        assert_eq!(report.json()["answering"], false);
    }

    #[test]
    fn the_log_rotates_and_tails() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("companion/companion.log");
        append_with_rotation(&log, "one\n", 10).unwrap();
        append_with_rotation(&log, "two\n", 10).unwrap();
        append_with_rotation(&log, "three\n", 10).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "three\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("companion/companion.log.1")).unwrap(),
            "one\ntwo\n"
        );
        let files = Files::of(&Paths::new(dir.path()));
        files.log_line("four").unwrap();
        let tail = files.log_tail(1);
        assert!(tail[0].ends_with(" four"), "{tail:?}");
    }

    #[test]
    fn state_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        assert_eq!(files.read_state(), None);
        let state = DaemonState {
            pid: 7,
            version: "1.0.0".into(),
            port: 7420,
            started_at: 5,
            error: Some("port taken".into()),
            fingerprint: Some("ab".into()),
            listening: vec!["127.0.0.1:7420".into()],
            ..Default::default()
        };
        files.write_state(&state).unwrap();
        assert_eq!(files.read_state(), Some(state));
    }

    #[test]
    fn hello_replies_are_checked() {
        let ok = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n{\"name\":\"tempest-companion\",\"version\":\"0.29.0\",\"apiVersions\":[\"v1\"],\"features\":[]}";
        assert_eq!(parse_hello_reply(ok, 1).unwrap().version, "0.29.0");
        let other = b"HTTP/1.1 200 OK\r\n\r\n{\"name\":\"something\",\"version\":\"1\"}";
        assert!(parse_hello_reply(other, 1).unwrap_err().contains("something other"));
        assert!(parse_hello_reply(b"HTTP/1.1 404 Not Found\r\n\r\n{}", 1).is_err());
        assert!(parse_hello_reply(b"garbage", 1).is_err());
    }

    #[test]
    fn nothing_listening_is_said_plainly() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        // The discard port, which the system never hands out. A port that was
        // bound and dropped may answer still: another program can be given it,
        // and a child that another test starts holds the socket until it execs.
        let port = 9;
        // With no certificate there is no daemon to know.
        let error = probe_hello(&files, port, Duration::from_millis(300)).unwrap_err();
        assert!(error.contains("certificate"), "{error}");
        files.ensure_dir().unwrap();
        std::fs::write(files.tls_certificate(), b"a certificate").unwrap();
        let error = probe_hello(&files, port, Duration::from_millis(300)).unwrap_err();
        assert!(error.contains("nothing is listening"), "{error}");
    }

    #[test]
    fn a_stranger_on_the_port_is_not_taken_for_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        files.ensure_dir().unwrap();
        std::fs::write(files.tls_certificate(), b"a certificate").unwrap();
        // Something that answers in plain HTTP, as the daemon once did.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\n\r\n{\"name\":\"tempest-companion\",\"version\":\"1\"}",
                );
            }
        });
        let error = probe_hello(&files, port, Duration::from_millis(500)).unwrap_err();
        assert!(error.contains("something other"), "{error}");
    }

    #[test]
    fn launchctl_print_is_read_at_the_top_level_only() {
        let text = "gui/501/com.tempest.app.dev.companion = {\n\tactive count = 1\n\tstate = running\n\n\tprogram identifier = Contents/MacOS/tempest-companion (mode: 2)\n\tparent bundle identifier = com.tempest.app.dev\n\truns = 3\n\tpid = 98109\n\tlast exit code = (never exited)\n\tendpoints = {\n\t\tstate = active\n\t}\n}\n";
        let job = crate::launchd::parse_launchctl_print(text);
        assert_eq!(job.state.as_deref(), Some("running"));
        assert_eq!(job.pid, Some(98109));
        assert_eq!(job.runs, Some(3));
        assert_eq!(job.last_exit.as_deref(), Some("(never exited)"));
        assert_eq!(job.program.as_deref(), Some("Contents/MacOS/tempest-companion"));
        assert_eq!(job.parent_bundle.as_deref(), Some("com.tempest.app.dev"));
    }

    fn hello(version: &str) -> Hello {
        Hello {
            name: "tempest-companion".into(),
            version: version.into(),
            api_versions: vec![],
            features: vec![],
        }
    }

    #[test]
    fn a_new_build_restarts_the_daemon() {
        let state = DaemonState {
            pid: 1,
            version: "1.0.0".into(),
            port: 7420,
            started_at: 1_000,
            ..Default::default()
        };
        assert!(needs_restart(&hello("0.9.0"), Some(&state), Some(500), "1.0.0"));
        assert!(!needs_restart(&hello("1.0.0"), Some(&state), Some(500), "1.0.0"));
        // Same version, binary replaced after it started.
        assert!(needs_restart(&hello("1.0.0"), Some(&state), Some(2_000), "1.0.0"));
        assert!(!needs_restart(&hello("1.0.0"), None, Some(2_000), "1.0.0"));
    }

    #[test]
    fn a_daemon_launchd_cannot_start_is_registered_again() {
        let job = |program: &str, pid, job_state: &str| LaunchdJob {
            program: Some(program.into()),
            pid,
            job_state: Some(job_state.into()),
            ..Default::default()
        };
        let here = format!("Contents/{IN_BUNDLE}");
        let (old, new) = (Ok(hello("0.63.0")), Ok(hello("0.64.0")));
        let silent = Err("nothing is listening".to_owned());
        let see = |job: Option<&LaunchdJob>, hello| catch_up(job, hello, None, None, "0.64.0");
        // The old place, whether the old daemon still answers or has gone.
        let before = job("Contents/MacOS/tempest-companion", Some(7), "running");
        assert_eq!(see(Some(&before), &old), CatchUp::RegisterAgain);
        let gone = job("Contents/MacOS/tempest-companion", None, "spawn failed");
        assert_eq!(see(Some(&gone), &silent), CatchUp::RegisterAgain);
        // The new place, under a name launchd does not expect.
        assert_eq!(see(Some(&job(&here, None, "spawn failed")), &silent), CatchUp::RegisterAgain);
        // Registered, and launchd has no such job.
        assert_eq!(see(None, &silent), CatchUp::RegisterAgain);
        // Every update after that, and none at all.
        let running = job(&here, Some(7), "running");
        assert_eq!(see(Some(&running), &old), CatchUp::Restart);
        assert_eq!(see(Some(&running), &new), CatchUp::Nothing);
        // It may only be slow to start.
        assert_eq!(see(Some(&running), &silent), CatchUp::Nothing);
    }

    /// macOS as it was seen to behave: it starts a daemon under a new name
    /// only when registered after two failed starts.
    struct Mac {
        calls: std::cell::RefCell<Vec<&'static str>>,
        answers_at: usize,
        refuses: std::cell::Cell<usize>,
    }

    impl Registrar for Mac {
        fn unregister(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("unregister");
            Ok(())
        }
        fn register(&self) -> Result<Registration, String> {
            if self.refuses.get() > 0 {
                self.refuses.set(self.refuses.get() - 1);
                return Err("Operation not permitted".into());
            }
            self.calls.borrow_mut().push("register");
            Ok(Registration::Enabled)
        }
        fn answers(&self, _within: Duration) -> bool {
            let times = self.calls.borrow().iter().filter(|call| **call == "register").count();
            times >= self.answers_at
        }
        fn pause(&self, _time: Duration) {}
    }

    #[test]
    fn registering_again_goes_on_until_it_answers() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        let mac = |answers_at, refuses| Mac {
            calls: Default::default(),
            answers_at,
            refuses: std::cell::Cell::new(refuses),
        };
        let twice = mac(2, 3);
        assert_eq!(register_again(&files, &twice), Ok(()));
        assert_eq!(*twice.calls.borrow(), ["unregister", "register", "unregister", "register"]);
        assert!(!files.register_again().exists());
        // Never answering is said, and leaves it registered.
        let never = mac(usize::MAX, 0);
        assert!(register_again(&files, &never).is_err());
        assert_eq!(never.calls.borrow().last(), Some(&"register"));
        // Never registered: the next start of Tempest goes on with it.
        assert!(register_again(&files, &mac(1, usize::MAX)).is_err());
        assert!(files.register_again().exists());
    }

    #[test]
    fn status_from_what_is_seen() {
        let refused: Result<Hello, String> = Err("nothing is listening on 127.0.0.1:7420".into());
        let now = 100_000;
        let short = Duration::from_secs(2);
        let long = Duration::from_secs(60);
        assert_eq!(
            status(Registration::NotRegistered, &refused, None, None, long, now, DEV_PORT),
            Status::Off
        );
        assert_eq!(
            status(Registration::NotFound, &refused, None, None, long, now, DEV_PORT),
            Status::Off
        );
        assert_eq!(
            status(Registration::RequiresApproval, &refused, None, None, long, now, DEV_PORT),
            Status::NeedsApproval
        );
        assert_eq!(
            status(Registration::Enabled, &refused, None, None, short, now, DEV_PORT),
            Status::Starting
        );
        assert_eq!(
            status(Registration::Enabled, &Ok(hello("1.0.0")), None, None, short, now, DEV_PORT),
            Status::Running { port: DEV_PORT, version: "1.0.0".into() }
        );
        // The daemon's own reason, when it is recent.
        let failed = DaemonState {
            pid: 1,
            version: "1.0.0".into(),
            port: 7420,
            started_at: now - 1_000,
            error: Some("port 7420 is in use".into()),
            ..Default::default()
        };
        assert_eq!(
            status(Registration::Enabled, &refused, Some(&failed), None, short, now, DEV_PORT),
            Status::Failed { reason: "port 7420 is in use".into() }
        );
        // An old reason is not trusted; launchd's word is added.
        let old = DaemonState { started_at: 0, ..failed };
        let job = LaunchdJob { last_exit: Some("1".into()), ..Default::default() };
        let Status::Failed { reason } =
            status(Registration::Enabled, &refused, Some(&old), Some(&job), long, now, DEV_PORT)
        else {
            panic!("failed")
        };
        assert!(reason.contains("not answering") && reason.contains("ended with 1"), "{reason}");
    }
}
