//! Linux Scheduled Work backend: per-user `systemd` timers.
//!
//! Each enabled schedule is a pair of unit files in the user's unit directory
//! (`~/.config/systemd/user`), named after the same channel-scoped label the
//! macOS backend uses for its LaunchAgent:
//!
//! - `<label>.service`: a `Type=oneshot` service running
//!   `<tempest> schedule run <id> --scheduled`, appending to the schedule log.
//! - `<label>.timer`: one `OnCalendar=` line per calendar interval, with
//!   `Persistent=true` so a slot missed while the machine was off fires once
//!   at the next login (the same catch-up launchd gives on wake).
//!
//! `systemctl --user daemon-reload`, `enable --now` and `disable --now` put
//! them in force. Like the launchd backend, every step that changes the
//! system snapshots what was there first and puts it back if a later step
//! fails, and a build never touches labels outside its own channel prefix.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use super::platform::{
    ScheduledJobSpec, ScheduledJobStatus, SchedulerBackend, channel_schedule_prefix,
};
use crate::config::home_dir;
use crate::launchd::{self, CalendarDict};

/// The user's systemd unit directory: `$XDG_CONFIG_HOME/systemd/user`, or
/// `~/.config/systemd/user`.
pub fn user_units_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("systemd").join("user")
}

/// Where the user manager keeps a `Persistent=true` timer's last-trigger
/// stamp: `$XDG_DATA_HOME/systemd/timers/stamp-<timer>`.
fn timer_stamp_path(timer_unit: &str) -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share")
        .join("systemd")
        .join("timers")
        .join(format!("stamp-{timer_unit}"))
}

fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(fallback))
}

/// What `systemctl --user show` reports about a unit, as `Key=Value` pairs.
pub type UnitProperties = BTreeMap<String, String>;

/// Low-level `systemctl --user` and unit file operations, replaceable in tests
/// to inject failures at any step and check the rollback.
pub trait SystemctlOps: Send + Sync {
    fn daemon_reload(&self) -> Result<(), String>;
    fn enable_now(&self, unit: &str) -> Result<(), String>;
    fn disable_now(&self, unit: &str) -> Result<(), String>;
    fn show(&self, unit: &str) -> Result<UnitProperties, String>;

    /// Forget when a `Persistent=true` timer last fired, so starting it again
    /// does not fire it at once for slots that passed while it was stopped
    /// (a paused schedule being resumed, or an edit moving its time).
    fn forget_last_trigger(&self, timer_unit: &str) -> Result<(), String> {
        match std::fs::remove_file(timer_stamp_path(timer_unit)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("Could not remove the timer's last-run stamp: {err}"))
            }
            _ => Ok(()),
        }
    }

    fn read_unit(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn write_unit(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        launchd::write_plist_bytes(path, bytes)
    }

    fn remove_unit(&self, path: &Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }
}

struct RealSystemctl;

fn systemctl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("Could not run systemctl: {err}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(format!(
        "systemctl --user {} failed: {}",
        args.join(" "),
        if detail.is_empty() { output.status.to_string() } else { detail }
    ))
}

impl SystemctlOps for RealSystemctl {
    fn daemon_reload(&self) -> Result<(), String> {
        systemctl(&["daemon-reload"]).map(drop)
    }

    fn enable_now(&self, unit: &str) -> Result<(), String> {
        systemctl(&["enable", "--now", unit]).map(drop)
    }

    fn disable_now(&self, unit: &str) -> Result<(), String> {
        systemctl(&["disable", "--now", unit]).map(drop)
    }

    fn show(&self, unit: &str) -> Result<UnitProperties, String> {
        systemctl(&[
            "show",
            unit,
            "--property=LoadState,ActiveState,SubState,UnitFileState,Result,ExecMainStatus,ExecMainExitTimestamp",
        ])
        .map(|out| parse_show(&out))
    }
}

/// Parse `systemctl show` output (`Key=Value` per line).
pub fn parse_show(text: &str) -> UnitProperties {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

/// Whether `show` describes a timer that is set to fire: enabled, or running
/// right now.
fn timer_in_force(props: &UnitProperties) -> bool {
    props.get("UnitFileState").is_some_and(|s| s == "enabled")
        || props.get("ActiveState").is_some_and(|s| s == "active" || s == "activating")
}

/// Quote one argument for `ExecStart=`. Double quotes keep spaces together;
/// `\` and `"` are escaped, `%` (specifiers) and `$` (variable expansion)
/// are doubled so they reach the program as written.
pub fn quote_exec_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Quote one `KEY=value` assignment for `Environment=` (no `$` expansion
/// happens there, but specifiers do).
fn quote_environment(key: &str, value: &str) -> String {
    let mut out = String::from("\"");
    for c in key.chars().chain(std::iter::once('=')).chain(value.chars()) {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

const WEEKDAY_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

fn calendar_field(value: Option<u8>, width: usize) -> String {
    value.map_or_else(|| "*".to_owned(), |v| format!("{v:0width$}"))
}

/// `OnCalendar=` expressions for one launchd calendar dictionary.
///
/// A missing field means "every", as in launchd. When both a day of the month
/// and a weekday are given, launchd fires when *either* matches, while one
/// systemd expression would need both, so that case becomes two expressions.
pub fn on_calendar(dict: &CalendarDict) -> Vec<String> {
    let time = format!("{}:{}:00", calendar_field(dict.hour, 2), calendar_field(dict.minute, 2));
    let date =
        |day: Option<u8>| format!("*-{}-{}", calendar_field(dict.month, 2), calendar_field(day, 2));
    let weekday = dict.weekday.map(|w| WEEKDAY_NAMES[usize::from(w % 7)]);
    match (dict.day, weekday) {
        (Some(_), Some(weekday)) => {
            vec![format!("{} {time}", date(dict.day)), format!("{weekday} {} {time}", date(None))]
        }
        (_, Some(weekday)) => vec![format!("{weekday} {} {time}", date(None))],
        (day, None) => vec![format!("{} {time}", date(day))],
    }
}

const HEADER: &str =
    "# Written by Tempest (Scheduled Work). Edit the schedule in Tempest, not here.\n";

/// Render the `.service` unit for a schedule.
pub fn render_service(spec: &ScheduledJobSpec) -> Result<String, String> {
    let log = spec.log_path.to_string_lossy();
    if log.contains('\n') {
        return Err("The schedule's log path contains a line break.".into());
    }
    if spec.program_arguments.is_empty() {
        return Err("Cannot install a schedule with no program to run.".into());
    }
    let exec: Vec<String> = spec.program_arguments.iter().map(|a| quote_exec_arg(a)).collect();
    let mut out = String::from(HEADER);
    out.push_str("[Unit]\n");
    out.push_str(&format!("Description=Tempest scheduled work {}\n", spec.schedule_id));
    out.push_str("\n[Service]\n");
    out.push_str("Type=oneshot\n");
    out.push_str(&format!("ExecStart={}\n", exec.join(" ")));
    for (key, value) in &spec.environment_variables {
        out.push_str(&format!("Environment={}\n", quote_environment(key, value)));
    }
    let log = log.replace('%', "%%");
    out.push_str(&format!("StandardOutput=append:{log}\n"));
    out.push_str(&format!("StandardError=append:{log}\n"));
    // A run may start herdr-core, which then hosts the agent's terminal and
    // must outlive this short-lived service. herdr-core moves its server into
    // a unit of its own, but anything a run starts that stays in this
    // service's cgroup would be killed when the run ends without this.
    out.push_str("KillMode=process\n");
    Ok(out)
}

/// Render the `.timer` unit for a schedule.
pub fn render_timer(spec: &ScheduledJobSpec) -> String {
    let mut out = String::from(HEADER);
    out.push_str("[Unit]\n");
    out.push_str(&format!("Description=Tempest scheduled work {}\n", spec.schedule_id));
    out.push_str("\n[Timer]\n");
    out.push_str(&format!("Unit={}.service\n", spec.label));
    for dict in &spec.calendar_intervals {
        for expr in on_calendar(dict) {
            out.push_str(&format!("OnCalendar={expr}\n"));
        }
    }
    out.push_str("Persistent=true\n");
    out.push_str("AccuracySec=1s\n");
    out.push_str("\n[Install]\nWantedBy=timers.target\n");
    out
}

/// Linux implementation using per-user systemd timers in
/// `~/.config/systemd/user`.
#[derive(Clone)]
pub struct SystemdScheduler {
    units_dir: PathBuf,
    label_prefix: String,
    /// When `None`, writes/deletes unit files without calling `systemctl`.
    ops: Option<Arc<dyn SystemctlOps>>,
}

impl std::fmt::Debug for SystemdScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemdScheduler")
            .field("units_dir", &self.units_dir)
            .field("label_prefix", &self.label_prefix)
            .field("call_systemctl", &self.ops.is_some())
            .finish()
    }
}

/// A snapshot of one unit file: its bytes, or `None` when it did not exist.
type Snapshot = Option<Vec<u8>>;

impl SystemdScheduler {
    /// The real per-user units backend for this build's channel.
    pub fn for_channel() -> Self {
        Self {
            units_dir: user_units_dir(),
            label_prefix: channel_schedule_prefix(),
            ops: cfg!(target_os = "linux")
                .then(|| Arc::new(RealSystemctl) as Arc<dyn SystemctlOps>),
        }
    }

    /// Custom directory and prefix, for tests and scratch runs.
    /// `call_systemctl` controls whether `systemctl --user` is actually run.
    pub fn custom(
        units_dir: impl Into<PathBuf>,
        label_prefix: impl Into<String>,
        call_systemctl: bool,
    ) -> Self {
        Self {
            units_dir: units_dir.into(),
            label_prefix: label_prefix.into(),
            ops: call_systemctl.then(|| Arc::new(RealSystemctl) as Arc<dyn SystemctlOps>),
        }
    }

    /// Custom directory, prefix and injected `systemctl` operations (for
    /// failure-injection tests).
    pub fn with_ops(
        units_dir: impl Into<PathBuf>,
        label_prefix: impl Into<String>,
        ops: Arc<dyn SystemctlOps>,
    ) -> Self {
        Self { units_dir: units_dir.into(), label_prefix: label_prefix.into(), ops: Some(ops) }
    }

    pub fn units_dir(&self) -> &Path {
        &self.units_dir
    }

    pub fn service_path(&self, label: &str) -> PathBuf {
        self.units_dir.join(format!("{label}.service"))
    }

    pub fn timer_path(&self, label: &str) -> PathBuf {
        self.units_dir.join(format!("{label}.timer"))
    }

    fn ensure_owned_label(&self, label: &str) -> Result<(), String> {
        if !label.starts_with(&self.label_prefix) {
            return Err(format!(
                "Refusing to touch systemd unit '{label}' outside channel prefix '{}'.",
                self.label_prefix
            ));
        }
        let suffix = &label[self.label_prefix.len()..];
        if suffix.is_empty()
            || !suffix.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            || suffix.contains("..")
        {
            return Err(format!("Invalid systemd unit name '{label}'."));
        }
        Ok(())
    }

    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        match &self.ops {
            Some(ops) => ops.read_unit(path),
            None => std::fs::read(path),
        }
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        match &self.ops {
            Some(ops) => ops.write_unit(path, bytes),
            None => launchd::write_plist_bytes(path, bytes),
        }
    }

    fn remove(&self, path: &Path) -> std::io::Result<()> {
        let result = match &self.ops {
            Some(ops) => ops.remove_unit(path),
            None => std::fs::remove_file(path),
        };
        match result {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    /// Read a unit file strictly: a missing file is `None`, any other error
    /// aborts so an unreadable unit is never overwritten as if it were absent.
    fn snapshot(&self, path: &Path) -> Result<Snapshot, String> {
        match self.read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("Could not read systemd unit {}: {err}", path.display())),
        }
    }

    /// Put unit files back as they were (`None` = absent).
    fn restore(&self, files: &[(&Path, &Snapshot)]) -> Vec<String> {
        let mut errs = Vec::new();
        for (path, prior) in files {
            let result = match prior {
                Some(bytes) => self.write(path, bytes),
                None => self.remove(path),
            };
            if let Err(err) = result {
                errs.push(format!("restore {} failed: {err}", path.display()));
            }
        }
        errs
    }

    /// Whether the timer is set to fire. Strict: an unknown state aborts
    /// before anything is changed.
    fn timer_was_in_force(&self, timer_unit: &str) -> Result<bool, String> {
        match &self.ops {
            Some(ops) => ops.show(timer_unit).map(|props| timer_in_force(&props)),
            None => Ok(false),
        }
    }

    /// After a failure: put the files back, reload, and restart the old timer
    /// if it was in force. Returns `primary` with any rollback failures.
    fn roll_back(
        &self,
        primary: String,
        files: &[(&Path, &Snapshot)],
        timer_unit: &str,
        was_in_force: bool,
    ) -> String {
        let mut errs = self.restore(files);
        if let Some(ops) = &self.ops {
            if let Err(err) = ops.daemon_reload() {
                errs.push(format!("daemon-reload failed: {err}"));
            } else if was_in_force && let Err(err) = ops.enable_now(timer_unit) {
                errs.push(format!("re-enable prior timer failed: {err}"));
            }
        }
        if errs.is_empty() {
            primary
        } else {
            format!("{primary}; rollback also failed: {}", errs.join("; "))
        }
    }
}

impl SchedulerBackend for SystemdScheduler {
    fn label_prefix(&self) -> &str {
        &self.label_prefix
    }

    fn install(&self, spec: &ScheduledJobSpec) -> Result<(), String> {
        self.ensure_owned_label(&spec.label)?;
        if spec.calendar_intervals.is_empty() {
            return Err("Cannot install a systemd timer with no calendar intervals.".into());
        }
        let service = render_service(spec)?;
        let timer = render_timer(spec);
        let service_path = self.service_path(&spec.label);
        let timer_path = self.timer_path(&spec.label);
        let timer_unit = format!("{}.timer", spec.label);

        if let Some(log_parent) = spec.log_path.parent() {
            let _ = std::fs::create_dir_all(log_parent);
        }

        let prior_service = self.snapshot(&service_path)?;
        let prior_timer = self.snapshot(&timer_path)?;
        let was_in_force = self.timer_was_in_force(&timer_unit)?;
        let files =
            [(service_path.as_path(), &prior_service), (timer_path.as_path(), &prior_timer)];

        // Stop the old timer first (propagating real errors), as the launchd
        // backend boots out the old job before writing the new plist.
        if was_in_force && let Some(ops) = &self.ops {
            ops.disable_now(&timer_unit)?;
        }

        for (path, bytes) in [(&service_path, service.as_bytes()), (&timer_path, timer.as_bytes())]
        {
            if let Err(err) = self.write(path, bytes) {
                let primary = format!("Could not write systemd unit {}: {err}", path.display());
                return Err(self.roll_back(primary, &files, &timer_unit, was_in_force));
            }
        }

        let Some(ops) = &self.ops else {
            return Ok(());
        };
        if let Err(primary) = ops.daemon_reload() {
            return Err(self.roll_back(primary, &files, &timer_unit, was_in_force));
        }
        // Best effort: without this, a timer resumed after a pause (or edited
        // to a new time) fires at once for the slots it was stopped through.
        let _ = ops.forget_last_trigger(&timer_unit);
        if let Err(primary) = ops.enable_now(&timer_unit) {
            return Err(self.roll_back(primary, &files, &timer_unit, was_in_force));
        }
        Ok(())
    }

    fn uninstall(&self, schedule_id: &str) -> Result<(), String> {
        let label = self.label_for(schedule_id);
        self.ensure_owned_label(&label)?;
        let service_path = self.service_path(&label);
        let timer_path = self.timer_path(&label);
        let timer_unit = format!("{label}.timer");

        let prior_service = self.snapshot(&service_path)?;
        let prior_timer = self.snapshot(&timer_path)?;
        let was_in_force = self.timer_was_in_force(&timer_unit)?;

        if was_in_force && let Some(ops) = &self.ops {
            ops.disable_now(&timer_unit)?;
        }
        if prior_service.is_none() && prior_timer.is_none() {
            return Ok(());
        }

        for path in [&timer_path, &service_path] {
            if let Err(err) = self.remove(path) {
                let primary = format!("Could not remove systemd unit {}: {err}", path.display());
                let files = [
                    (service_path.as_path(), &prior_service),
                    (timer_path.as_path(), &prior_timer),
                ];
                // Restore the timer we just stopped so the store and systemd agree.
                return Err(self.roll_back(primary, &files, &timer_unit, was_in_force));
            }
        }
        if let Some(ops) = &self.ops {
            // The timer is already stopped and its files gone; a failed reload
            // only leaves systemd's cache stale until its next reload.
            let _ = ops.daemon_reload();
            let _ = ops.forget_last_trigger(&timer_unit);
        }
        Ok(())
    }

    fn status(&self, schedule_id: &str) -> Option<ScheduledJobStatus> {
        let label = self.label_for(schedule_id);
        self.ensure_owned_label(&label).ok()?;
        let Some(ops) = &self.ops else {
            return self.timer_path(&label).is_file().then(|| ScheduledJobStatus {
                loaded: true,
                state: Some("installed".into()),
                ..Default::default()
            });
        };
        let timer = ops.show(&format!("{label}.timer")).ok()?;
        if timer.get("LoadState").is_none_or(|s| s == "not-found") {
            return None;
        }
        let service = ops.show(&format!("{label}.service")).unwrap_or_default();
        let running =
            service.get("ActiveState").is_some_and(|s| s == "activating" || s == "active");
        let state = if running {
            Some("running".to_owned())
        } else {
            timer.get("SubState").filter(|s| !s.is_empty()).cloned()
        };
        let has_run = service.get("ExecMainExitTimestamp").is_some_and(|s| !s.is_empty());
        Some(ScheduledJobStatus {
            loaded: timer_in_force(&timer),
            state,
            runs: None,
            last_exit: has_run.then(|| service.get("ExecMainStatus").cloned()).flatten(),
        })
    }

    fn list_installed(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.units_dir) else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".timer")
                && let Some(id) = stem.strip_prefix(&self.label_prefix)
                && !id.is_empty()
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort();
        ids
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::config::Paths;
    use crate::schedule::platform::build_job_spec;

    #[derive(Default)]
    struct FakeState {
        /// Timer units enabled and started.
        in_force: Vec<String>,
        calls: Vec<String>,
        fail_show: bool,
        fail_disable: bool,
        fail_reload: usize,
        fail_enable: usize,
        fail_read: bool,
        fail_remove: bool,
    }

    #[derive(Default)]
    struct FakeOps(Mutex<FakeState>);

    impl FakeOps {
        fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
            self.0.lock().unwrap()
        }
    }

    fn take(n: &mut usize) -> bool {
        if *n > 0 {
            *n -= 1;
            true
        } else {
            false
        }
    }

    impl SystemctlOps for FakeOps {
        fn daemon_reload(&self) -> Result<(), String> {
            let mut s = self.state();
            s.calls.push("daemon-reload".into());
            if take(&mut s.fail_reload) {
                return Err("injected daemon-reload error".into());
            }
            Ok(())
        }

        fn enable_now(&self, unit: &str) -> Result<(), String> {
            let mut s = self.state();
            s.calls.push(format!("enable {unit}"));
            if take(&mut s.fail_enable) {
                return Err("injected enable error".into());
            }
            s.in_force.push(unit.to_owned());
            Ok(())
        }

        fn disable_now(&self, unit: &str) -> Result<(), String> {
            let mut s = self.state();
            s.calls.push(format!("disable {unit}"));
            if s.fail_disable {
                return Err("injected disable error".into());
            }
            s.in_force.retain(|u| u != unit);
            Ok(())
        }

        fn show(&self, unit: &str) -> Result<UnitProperties, String> {
            let s = self.state();
            if s.fail_show {
                return Err("injected show error".into());
            }
            let on = s.in_force.iter().any(|u| u == unit);
            Ok(parse_show(if on {
                "LoadState=loaded\nActiveState=active\nSubState=waiting\nUnitFileState=enabled\n"
            } else {
                "LoadState=not-found\nActiveState=inactive\nSubState=dead\nUnitFileState=\n"
            }))
        }

        fn forget_last_trigger(&self, timer_unit: &str) -> Result<(), String> {
            self.state().calls.push(format!("forget {timer_unit}"));
            Ok(())
        }

        fn read_unit(&self, path: &Path) -> std::io::Result<Vec<u8>> {
            if self.state().fail_read {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected read error",
                ));
            }
            std::fs::read(path)
        }

        fn remove_unit(&self, path: &Path) -> std::io::Result<()> {
            if self.state().fail_remove {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected unlink error",
                ));
            }
            std::fs::remove_file(path)
        }
    }

    fn daily(hour: u8, minute: u8) -> Vec<CalendarDict> {
        vec![CalendarDict { hour: Some(hour), minute: Some(minute), ..Default::default() }]
    }

    #[test]
    fn calendar_dicts_become_on_calendar_expressions() {
        assert_eq!(
            on_calendar(&CalendarDict { minute: Some(15), ..Default::default() }),
            vec!["*-*-* *:15:00"]
        );
        assert_eq!(on_calendar(&daily(9, 5)[0]), vec!["*-*-* 09:05:00"]);
        assert_eq!(
            on_calendar(&CalendarDict {
                weekday: Some(7),
                hour: Some(18),
                minute: Some(45),
                ..Default::default()
            }),
            vec!["Sun *-*-* 18:45:00"]
        );
        assert_eq!(
            on_calendar(&CalendarDict {
                weekday: Some(0),
                hour: Some(8),
                minute: Some(0),
                ..Default::default()
            }),
            vec!["Sun *-*-* 08:00:00"]
        );
        assert_eq!(
            on_calendar(&CalendarDict {
                month: Some(2),
                day: Some(29),
                hour: Some(3),
                minute: Some(0),
                ..Default::default()
            }),
            vec!["*-02-29 03:00:00"]
        );
        // launchd fires when Day OR Weekday matches: two expressions.
        assert_eq!(
            on_calendar(&CalendarDict {
                day: Some(1),
                weekday: Some(1),
                hour: Some(9),
                minute: Some(0),
                ..Default::default()
            }),
            vec!["*-*-01 09:00:00", "Mon *-*-* 09:00:00"]
        );
        assert_eq!(on_calendar(&CalendarDict::default()), vec!["*-*-* *:*:00"]);
    }

    #[test]
    fn exec_arguments_survive_systemd_quoting() {
        assert_eq!(quote_exec_arg("/opt/Tempest Dev/tempest"), "\"/opt/Tempest Dev/tempest\"");
        assert_eq!(quote_exec_arg(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(quote_exec_arg("100%$HOME"), "\"100%%$$HOME\"");
    }

    #[test]
    fn dev_build_never_touches_released_channel_units() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SystemdScheduler::custom(dir.path(), channel_schedule_prefix(), false);
        assert_eq!(backend.label_prefix(), "com.tempest.app.dev.schedule.");
        let bad = ScheduledJobSpec {
            schedule_id: "s1".into(),
            label: "com.tempest.app.schedule.s1".into(),
            program_arguments: vec!["/usr/local/bin/tempest".into()],
            calendar_intervals: daily(9, 0),
            environment_variables: BTreeMap::new(),
            log_path: dir.path().join("s1.log"),
        };
        assert!(backend.install(&bad).is_err());
        assert!(backend.uninstall("../escape").is_err());
        assert!(backend.status("../escape").is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn install_writes_units_without_secrets_and_uninstall_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("data"));
        let units = dir.path().join("systemd-user");
        let backend = SystemdScheduler::custom(&units, channel_schedule_prefix(), false);
        let spec = build_job_spec(
            &backend,
            "daily-check",
            Path::new("/opt/Tempest Dev/tempest"),
            &paths,
            daily(9, 15),
            Some("tempest3-scratch"),
        );
        backend.install(&spec).unwrap();

        let service_path = units.join("com.tempest.app.dev.schedule.daily-check.service");
        let timer_path = units.join("com.tempest.app.dev.schedule.daily-check.timer");
        let service = std::fs::read_to_string(&service_path).unwrap();
        let timer = std::fs::read_to_string(&timer_path).unwrap();
        assert!(
            service.contains(
                "ExecStart=\"/opt/Tempest Dev/tempest\" \"schedule\" \"run\" \"daily-check\" \"--scheduled\""
            ),
            "{service}"
        );
        assert!(service.contains("Type=oneshot"));
        assert!(service.contains("KillMode=process"));
        assert!(service.contains("Environment=\"TEMPEST_CONFIG_DIR="));
        assert!(service.contains("Environment=\"TEMPEST_HC_SESSION=tempest3-scratch\""));
        assert!(service.contains(&format!(
            "StandardOutput=append:{}",
            paths.schedule_logs_dir().join("daily-check.log").display()
        )));
        for text in [&service, &timer] {
            assert!(!text.contains("API_KEY") && !text.contains("TOKEN"));
        }
        assert!(timer.contains("Unit=com.tempest.app.dev.schedule.daily-check.service"));
        assert!(timer.contains("OnCalendar=*-*-* 09:15:00"));
        assert!(timer.contains("Persistent=true"));
        assert!(timer.contains("WantedBy=timers.target"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&service_path).unwrap().permissions().mode() & 0o777, 0o600);

        assert_eq!(backend.list_installed(), vec!["daily-check"]);
        assert!(backend.status("daily-check").is_some_and(|s| s.loaded));

        backend.uninstall("daily-check").unwrap();
        assert!(!service_path.exists() && !timer_path.exists());
        assert!(backend.list_installed().is_empty());
        assert!(backend.status("daily-check").is_none());
        // Uninstalling what is not there is fine.
        backend.uninstall("daily-check").unwrap();
    }

    #[test]
    fn systemctl_steps_run_in_order_and_failures_roll_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("data"));
        let units = dir.path().join("systemd-user");
        let ops = Arc::new(FakeOps::default());
        let backend = SystemdScheduler::with_ops(&units, channel_schedule_prefix(), ops.clone());
        let tempest = Path::new("/usr/bin/tempest");
        let spec9 = build_job_spec(&backend, "s-rb", tempest, &paths, daily(9, 0), None);
        let spec15 = build_job_spec(&backend, "s-rb", tempest, &paths, daily(15, 30), None);
        let timer_unit = "com.tempest.app.dev.schedule.s-rb.timer";
        let timer_path = backend.timer_path(&spec9.label);
        let service_path = backend.service_path(&spec9.label);
        let in_force = |ops: &FakeOps| ops.state().in_force.iter().any(|u| u == timer_unit);

        // 1. A failed add leaves no unit files behind.
        ops.state().fail_enable = 1;
        assert!(backend.install(&spec9).unwrap_err().contains("injected enable error"));
        assert!(!timer_path.exists() && !service_path.exists());
        assert!(!in_force(&ops));

        // 2. A good add: reload, forget the stale stamp, enable.
        ops.state().calls.clear();
        backend.install(&spec9).unwrap();
        assert_eq!(
            ops.state().calls,
            vec![
                "daemon-reload".to_owned(),
                format!("forget {timer_unit}"),
                format!("enable {timer_unit}"),
            ]
        );
        let original = std::fs::read_to_string(&timer_path).unwrap();
        assert!(original.contains("09:00:00"));
        assert!(in_force(&ops));
        assert_eq!(backend.status("s-rb").unwrap().state.as_deref(), Some("waiting"));

        // 3. Unknown state (show fails) aborts before anything changes.
        ops.state().fail_show = true;
        assert!(backend.install(&spec15).unwrap_err().contains("injected show error"));
        assert!(backend.uninstall("s-rb").unwrap_err().contains("injected show error"));
        assert!(!ops.state().calls.iter().any(|c| c.starts_with("disable")));
        ops.state().fail_show = false;

        // 4. Unreadable unit aborts without touching it.
        ops.state().fail_read = true;
        assert!(backend.install(&spec15).unwrap_err().contains("injected read error"));
        ops.state().fail_read = false;
        assert_eq!(std::fs::read_to_string(&timer_path).unwrap(), original);

        // 5. A disable error is reported and the units stay as they were.
        ops.state().fail_disable = true;
        assert!(backend.install(&spec15).unwrap_err().contains("injected disable error"));
        ops.state().fail_disable = false;
        assert_eq!(std::fs::read_to_string(&timer_path).unwrap(), original);
        assert!(in_force(&ops));

        // 6. A failed edit restores the old units and restarts the old timer.
        ops.state().fail_enable = 1;
        let err = backend.install(&spec15).unwrap_err();
        assert!(err.contains("injected enable error") && !err.contains("rollback"), "{err}");
        assert_eq!(std::fs::read_to_string(&timer_path).unwrap(), original);
        assert!(in_force(&ops), "prior timer must be re-enabled on rollback");

        // 7. When the rollback fails too, both errors are reported.
        ops.state().fail_enable = 2;
        let err = backend.install(&spec15).unwrap_err();
        assert!(err.contains("injected enable error") && err.contains("rollback also failed"));
        assert_eq!(std::fs::read_to_string(&timer_path).unwrap(), original);
        backend.install(&spec9).unwrap();

        // 8. A failed daemon-reload during an edit also rolls back.
        ops.state().fail_reload = 1;
        assert!(backend.install(&spec15).unwrap_err().contains("injected daemon-reload error"));
        assert_eq!(std::fs::read_to_string(&timer_path).unwrap(), original);
        assert!(in_force(&ops));

        // 9. A successful edit replaces the calendar.
        backend.install(&spec15).unwrap();
        assert!(std::fs::read_to_string(&timer_path).unwrap().contains("15:30:00"));

        // 10. A failed unlink on uninstall restores the timer.
        ops.state().fail_remove = true;
        assert!(backend.uninstall("s-rb").unwrap_err().contains("injected unlink error"));
        ops.state().fail_remove = false;
        assert!(timer_path.is_file() && service_path.is_file());
        assert!(in_force(&ops));

        // 11. A good uninstall disables, removes, reloads.
        ops.state().calls.clear();
        backend.uninstall("s-rb").unwrap();
        assert!(!timer_path.exists() && !service_path.exists());
        assert!(!in_force(&ops));
        assert_eq!(ops.state().calls[0], format!("disable {timer_unit}"));
        assert!(ops.state().calls.contains(&"daemon-reload".to_owned()));
    }

    /// Installs a real user timer that fires every minute, waits for it to
    /// run, and removes it. Opt in with `TEMPEST_TEST_SYSTEMD=1` (it calls
    /// the real `systemctl --user` and writes to `~/.config/systemd/user`).
    #[test]
    fn real_user_timer_fires_when_opted_in() {
        if std::env::var("TEMPEST_TEST_SYSTEMD").ok().as_deref() != Some("1") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("fired");
        let id = format!("test-{}", uuid::Uuid::new_v4().simple());
        let backend = SystemdScheduler::custom(user_units_dir(), channel_schedule_prefix(), true);
        let spec = ScheduledJobSpec {
            schedule_id: id.clone(),
            label: backend.label_for(&id),
            program_arguments: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("echo \"$MARK\" >> '{}'", marker.display()),
            ],
            // Every minute.
            calendar_intervals: vec![CalendarDict::default()],
            environment_variables: BTreeMap::from([("MARK".to_owned(), "fired 100%".to_owned())]),
            log_path: dir.path().join("log"),
        };
        backend.install(&spec).unwrap();
        let status = backend.status(&id).unwrap();
        let fired = (0..75).any(|_| {
            std::thread::sleep(std::time::Duration::from_secs(1));
            marker.is_file()
        });
        // Let the run finish so systemd has its exit status.
        std::thread::sleep(std::time::Duration::from_secs(2));
        let after = backend.status(&id);
        backend.uninstall(&id).unwrap();
        assert!(status.loaded, "{status:?}");
        assert!(
            fired,
            "timer never fired; log: {:?}",
            std::fs::read_to_string(dir.path().join("log"))
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "fired 100%");
        assert!(after.is_some_and(|s| s.last_exit.as_deref() == Some("0")));
        assert!(backend.status(&id).is_none());
        assert!(!backend.list_installed().contains(&id));
    }
}
