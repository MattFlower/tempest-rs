//! Platform scheduler abstraction (PLAN.md decision 5): macOS `launchd`
//! here, Linux `systemd --user` timers in [`super::systemd`], behind one small
//! trait so neither touches the schedule model, CLI, or UI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{CONFIG_DIR_ENV, Paths, default_dir_name, home_dir};
use crate::launchd::{self, CalendarDict, LaunchdJob, PlistSpec};

/// What a platform scheduler needs in order to register one schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledJobSpec {
    pub schedule_id: String,
    /// Full platform label (e.g. `com.tempest.app.dev.schedule.<id>`).
    pub label: String,
    /// Full argv executed when the schedule fires (e.g. `["/path/to/tempest", "schedule", "run", "<id>", "--scheduled"]`).
    pub program_arguments: Vec<String>,
    pub calendar_intervals: Vec<CalendarDict>,
    /// Non-secret environment overrides only (never Keychain values).
    pub environment_variables: BTreeMap<String, String>,
    pub log_path: PathBuf,
}

/// Snapshot of a job as reported by the platform scheduler.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScheduledJobStatus {
    pub loaded: bool,
    pub state: Option<String>,
    pub runs: Option<u32>,
    pub last_exit: Option<String>,
}

/// Platform scheduler interface.
pub trait SchedulerBackend: Send + Sync {
    /// Channel label prefix owned by this backend (e.g. `com.tempest.app.dev.schedule.`).
    fn label_prefix(&self) -> &str;

    /// Build the full platform label for `schedule_id`.
    fn label_for(&self, schedule_id: &str) -> String {
        format!("{}{schedule_id}", self.label_prefix())
    }

    /// Install or update the job so the OS scheduler fires it.
    fn install(&self, spec: &ScheduledJobSpec) -> Result<(), String>;

    /// Unload and delete the job if present. Idempotent when already absent.
    fn uninstall(&self, schedule_id: &str) -> Result<(), String>;

    /// Query the OS scheduler for this job's status.
    fn status(&self, schedule_id: &str) -> Option<ScheduledJobStatus>;

    /// List schedule IDs currently installed under this backend's channel prefix.
    fn list_installed(&self) -> Vec<String>;
}

/// The OS scheduler this build registers schedules with, as named to users.
pub const SCHEDULER_NAME: &str = if cfg!(target_os = "linux") { "systemd" } else { "launchd" };

/// Channel-scoped prefix for Scheduled Work launchd labels (and systemd unit names):
/// - stable: `com.tempest.app.schedule.`
/// - dev:    `com.tempest.app.dev.schedule.`
pub fn channel_schedule_prefix() -> String {
    format!("{}.schedule.", launchd::channel_label_prefix())
}

/// Shared helper reading an explicit `TEMPEST_HC_SESSION` override from the
/// environment, used by both the CLI and the app UI so editing a schedule in
/// the UI preserves the exact same herdr-core session routing as the CLI.
pub fn hc_session_override_from_env() -> Option<String> {
    std::env::var("TEMPEST_HC_SESSION").ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Build the environment map written into a LaunchAgent plist (or a systemd
/// service unit on Linux).
///
/// Only non-secret routing overrides are included, and only when they differ
/// from the channel's defaults (for example, a scratch data directory or
/// explicit `TEMPEST_HC_SESSION`). Keychain secrets are NEVER placed in a
/// plist — `tempest schedule run` resolves them at launch time the same way
/// `tempest agent launch` does.
pub fn plist_environment(
    paths: &Paths,
    hc_session_override: Option<&str>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let default_root = home_dir().join(".config").join(default_dir_name());
    if paths.root() != default_root {
        env.insert(CONFIG_DIR_ENV.to_owned(), paths.root().to_string_lossy().into_owned());
    }
    if let Some(session) = hc_session_override.filter(|s| !s.trim().is_empty()) {
        env.insert("TEMPEST_HC_SESSION".to_owned(), session.trim().to_owned());
    }
    env
}

/// Build a [`ScheduledJobSpec`] for a schedule.
pub fn build_job_spec(
    backend: &dyn SchedulerBackend,
    schedule_id: &str,
    tempest_binary: &Path,
    paths: &Paths,
    calendar_intervals: Vec<CalendarDict>,
    hc_session_override: Option<&str>,
) -> ScheduledJobSpec {
    ScheduledJobSpec {
        schedule_id: schedule_id.to_owned(),
        label: backend.label_for(schedule_id),
        program_arguments: vec![
            tempest_binary.to_string_lossy().into_owned(),
            "schedule".to_owned(),
            "run".to_owned(),
            schedule_id.to_owned(),
            "--scheduled".to_owned(),
        ],
        calendar_intervals,
        environment_variables: plist_environment(paths, hc_session_override),
        log_path: paths.schedule_logs_dir().join(format!("{schedule_id}.log")),
    }
}

/// Low-level `launchctl` and plist file operations, replaceable in tests to
/// inject failures at `read`, `bootout`, `write`, `unlink`, or `bootstrap`
/// (including rollback bootstrap) and verify full rollback behavior.
pub trait LaunchctlOps: Send + Sync {
    fn bootstrap(&self, plist_path: &Path) -> Result<(), String>;
    fn bootout(&self, label: &str, plist_path: Option<&Path>) -> Result<(), String>;
    fn job(&self, label: &str) -> Result<Option<LaunchdJob>, String>;

    fn read_plist(&self, plist_path: &Path) -> std::io::Result<Vec<u8>> {
        std::fs::read(plist_path)
    }

    fn write_plist(&self, plist_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        launchd::write_plist_bytes(plist_path, bytes)
    }

    fn remove_plist(&self, plist_path: &Path) -> std::io::Result<()> {
        std::fs::remove_file(plist_path)
    }
}

struct RealLaunchctl;

impl LaunchctlOps for RealLaunchctl {
    fn bootstrap(&self, plist_path: &Path) -> Result<(), String> {
        launchd::bootstrap(plist_path)
    }

    fn bootout(&self, label: &str, plist_path: Option<&Path>) -> Result<(), String> {
        launchd::bootout(label, plist_path)
    }

    fn job(&self, label: &str) -> Result<Option<LaunchdJob>, String> {
        launchd::inspect_job(label)
    }
}

/// macOS `launchd` implementation using per-user LaunchAgent plists in
/// `~/Library/LaunchAgents`.
#[derive(Clone)]
pub struct LaunchdScheduler {
    agents_dir: PathBuf,
    label_prefix: String,
    /// When `None`, writes/deletes plists on disk without calling `launchctl`.
    ops: Option<Arc<dyn LaunchctlOps>>,
}

impl std::fmt::Debug for LaunchdScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchdScheduler")
            .field("agents_dir", &self.agents_dir)
            .field("label_prefix", &self.label_prefix)
            .field("call_launchctl", &self.ops.is_some())
            .finish()
    }
}

impl LaunchdScheduler {
    /// The real per-user LaunchAgents backend for this build's channel.
    pub fn for_channel() -> Self {
        Self {
            agents_dir: launchd::user_agents_dir(),
            label_prefix: channel_schedule_prefix(),
            ops: cfg!(target_os = "macos")
                .then(|| Arc::new(RealLaunchctl) as Arc<dyn LaunchctlOps>),
        }
    }

    /// Custom directory and prefix — used for tests and isolated scratch runs.
    /// `call_launchctl` controls whether `launchctl bootstrap/bootout/print`
    /// are actually invoked.
    pub fn custom(
        agents_dir: impl Into<PathBuf>,
        label_prefix: impl Into<String>,
        call_launchctl: bool,
    ) -> Self {
        Self {
            agents_dir: agents_dir.into(),
            label_prefix: label_prefix.into(),
            ops: call_launchctl.then(|| Arc::new(RealLaunchctl) as Arc<dyn LaunchctlOps>),
        }
    }

    /// Custom directory, prefix, and injected `launchctl` operations (for
    /// failure-injection unit tests).
    pub fn with_ops(
        agents_dir: impl Into<PathBuf>,
        label_prefix: impl Into<String>,
        ops: Arc<dyn LaunchctlOps>,
    ) -> Self {
        Self { agents_dir: agents_dir.into(), label_prefix: label_prefix.into(), ops: Some(ops) }
    }

    pub fn agents_dir(&self) -> &Path {
        &self.agents_dir
    }

    pub fn plist_path(&self, label: &str) -> PathBuf {
        self.agents_dir.join(format!("{label}.plist"))
    }

    fn ensure_owned_label(&self, label: &str) -> Result<(), String> {
        if !label.starts_with(&self.label_prefix) {
            return Err(format!(
                "Refusing to touch launchd label '{label}' outside channel prefix '{}'.",
                self.label_prefix
            ));
        }
        let suffix = &label[self.label_prefix.len()..];
        if suffix.is_empty()
            || !suffix.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            || suffix.contains("..")
        {
            return Err(format!("Invalid launchd label '{label}'."));
        }
        Ok(())
    }
}

impl SchedulerBackend for LaunchdScheduler {
    fn label_prefix(&self) -> &str {
        &self.label_prefix
    }

    fn install(&self, spec: &ScheduledJobSpec) -> Result<(), String> {
        self.ensure_owned_label(&spec.label)?;
        if spec.calendar_intervals.is_empty() {
            return Err("Cannot install a launchd schedule with no calendar intervals.".into());
        }
        let plist_path = self.plist_path(&spec.label);
        let plist = PlistSpec {
            label: spec.label.clone(),
            program_arguments: spec.program_arguments.clone(),
            start_calendar_intervals: spec.calendar_intervals.clone(),
            environment_variables: spec.environment_variables.clone(),
            standard_out_path: Some(spec.log_path.clone()),
            standard_error_path: Some(spec.log_path.clone()),
        };
        let xml = launchd::render_plist(&plist);

        if let Some(log_parent) = spec.log_path.parent() {
            let _ = std::fs::create_dir_all(log_parent);
        }

        // Strictly snapshot any prior plist bytes: distinguish NotFound (new
        // add) from real read errors so an unreadable plist is never deleted or
        // overwritten as if it did not exist.
        let read_result = match &self.ops {
            Some(ops) => ops.read_plist(&plist_path),
            None => std::fs::read(&plist_path),
        };
        let prior_plist: Option<Vec<u8>> = match read_result {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(format!(
                    "Could not read existing LaunchAgent plist {}: {err}",
                    plist_path.display()
                ));
            }
        };
        // Strictly inspect prior launchd registration BEFORE bootout: abort
        // without touching the existing service or plist if state is unknown.
        let was_loaded = match &self.ops {
            Some(ops) => ops.job(&spec.label)?.is_some(),
            None => false,
        };

        // Boot out any existing job first, propagating real errors (not-loaded is Ok).
        if let Some(ops) = &self.ops {
            ops.bootout(&spec.label, Some(&plist_path))?;
        }

        let write_result = match &self.ops {
            Some(ops) => ops.write_plist(&plist_path, xml.as_bytes()),
            None => launchd::write_plist_bytes(&plist_path, xml.as_bytes()),
        };
        if let Err(err) = write_result {
            let primary =
                format!("Could not write LaunchAgent plist {}: {err}", plist_path.display());
            // Re-bootstrap the old service if we had booted it out before writing.
            if was_loaded
                && prior_plist.is_some()
                && let Some(ops) = &self.ops
                && let Err(rb_err) = ops.bootstrap(&plist_path)
            {
                return Err(format!("{primary}; rollback bootstrap also failed: {rb_err}"));
            }
            return Err(primary);
        }

        if let Some(ops) = &self.ops
            && let Err(primary) = ops.bootstrap(&plist_path)
        {
            // Roll back exact prior bytes & registration so a failed edit
            // restores the prior working job and a failed add leaves no stray
            // plist for next login; surface any rollback failures alongside the
            // primary bootstrap error.
            let mut rollback_errs = Vec::new();
            match prior_plist {
                Some(old_bytes) => {
                    if let Err(write_err) = ops.write_plist(&plist_path, &old_bytes) {
                        rollback_errs.push(format!("restore prior plist failed: {write_err}"));
                    } else if was_loaded && let Err(rb_boot) = ops.bootstrap(&plist_path) {
                        rollback_errs.push(format!("re-bootstrap prior service failed: {rb_boot}"));
                    }
                }
                None => {
                    if let Err(rm_err) = ops.remove_plist(&plist_path)
                        && rm_err.kind() != std::io::ErrorKind::NotFound
                    {
                        rollback_errs.push(format!("remove new plist failed: {rm_err}"));
                    }
                }
            }
            if rollback_errs.is_empty() {
                return Err(primary);
            }
            return Err(format!("{primary}; rollback also failed: {}", rollback_errs.join("; ")));
        }
        Ok(())
    }

    fn uninstall(&self, schedule_id: &str) -> Result<(), String> {
        let label = self.label_for(schedule_id);
        self.ensure_owned_label(&label)?;
        let plist_path = self.plist_path(&label);

        let read_result = match &self.ops {
            Some(ops) => ops.read_plist(&plist_path),
            None => std::fs::read(&plist_path),
        };
        let prior_exists = match read_result {
            Ok(_) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                return Err(format!(
                    "Could not read existing LaunchAgent plist {}: {err}",
                    plist_path.display()
                ));
            }
        };
        // Strictly inspect prior launchd registration BEFORE bootout: abort
        // without touching the existing service or plist if state is unknown.
        let was_loaded = match &self.ops {
            Some(ops) => ops.job(&label)?.is_some(),
            None => false,
        };

        if let Some(ops) = &self.ops {
            ops.bootout(&label, Some(&plist_path))?;
        }
        if prior_exists {
            let remove_result = match &self.ops {
                Some(ops) => ops.remove_plist(&plist_path),
                None => std::fs::remove_file(&plist_path),
            };
            if let Err(err) = remove_result
                && err.kind() != std::io::ErrorKind::NotFound
            {
                let primary =
                    format!("Could not remove LaunchAgent plist {}: {err}", plist_path.display());
                // Restore the service we just booted out so JSON and launchd stay consistent.
                if was_loaded
                    && let Some(ops) = &self.ops
                    && let Err(rb_err) = ops.bootstrap(&plist_path)
                {
                    return Err(format!("{primary}; rollback bootstrap also failed: {rb_err}"));
                }
                return Err(primary);
            }
        }
        Ok(())
    }

    fn status(&self, schedule_id: &str) -> Option<ScheduledJobStatus> {
        let label = self.label_for(schedule_id);
        self.ensure_owned_label(&label).ok()?;
        let Some(ops) = &self.ops else {
            let exists = self.plist_path(&label).is_file();
            return exists.then(|| ScheduledJobStatus {
                loaded: true,
                state: Some("installed".into()),
                ..Default::default()
            });
        };
        let job = ops.job(&label).ok().flatten()?;
        Some(ScheduledJobStatus {
            loaded: true,
            state: job.state,
            runs: job.runs,
            last_exit: job.last_exit,
        })
    }

    fn list_installed(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.agents_dir) else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".plist")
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

/// No-op scheduler backend for platforms without a scheduler or UI harness tests (`live = false`).
#[derive(Clone, Debug)]
pub struct NoopScheduler {
    label_prefix: String,
}

impl Default for NoopScheduler {
    fn default() -> Self {
        Self { label_prefix: channel_schedule_prefix() }
    }
}

impl SchedulerBackend for NoopScheduler {
    fn label_prefix(&self) -> &str {
        &self.label_prefix
    }

    fn install(&self, _spec: &ScheduledJobSpec) -> Result<(), String> {
        Ok(())
    }

    fn uninstall(&self, _schedule_id: &str) -> Result<(), String> {
        Ok(())
    }

    fn status(&self, _schedule_id: &str) -> Option<ScheduledJobStatus> {
        None
    }

    fn list_installed(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Default platform scheduler for this build.
pub fn default_scheduler() -> Box<dyn SchedulerBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(LaunchdScheduler::for_channel())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(super::systemd::SystemdScheduler::for_channel())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Box::new(NoopScheduler::default())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct FakeOps {
        loaded: Mutex<bool>,
        fail_bootout: Mutex<bool>,
        /// Number of upcoming `bootstrap` calls to fail (`0` = succeed).
        fail_bootstrap_remaining: Mutex<usize>,
        fail_job_query: Mutex<bool>,
        fail_read: Mutex<bool>,
        fail_remove: Mutex<bool>,
        bootstrap_calls: Mutex<usize>,
        bootout_calls: Mutex<usize>,
    }

    impl FakeOps {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                loaded: Mutex::new(false),
                fail_bootout: Mutex::new(false),
                fail_bootstrap_remaining: Mutex::new(0),
                fail_job_query: Mutex::new(false),
                fail_read: Mutex::new(false),
                fail_remove: Mutex::new(false),
                bootstrap_calls: Mutex::new(0),
                bootout_calls: Mutex::new(0),
            })
        }
    }

    impl LaunchctlOps for FakeOps {
        fn bootstrap(&self, _plist_path: &Path) -> Result<(), String> {
            *self.bootstrap_calls.lock().unwrap() += 1;
            let mut rem = self.fail_bootstrap_remaining.lock().unwrap();
            if *rem > 0 {
                *rem -= 1;
                return Err("injected bootstrap error".into());
            }
            *self.loaded.lock().unwrap() = true;
            Ok(())
        }

        fn bootout(&self, _label: &str, _plist_path: Option<&Path>) -> Result<(), String> {
            *self.bootout_calls.lock().unwrap() += 1;
            if *self.fail_bootout.lock().unwrap() {
                return Err("injected bootout error".into());
            }
            *self.loaded.lock().unwrap() = false;
            Ok(())
        }

        fn job(&self, _label: &str) -> Result<Option<LaunchdJob>, String> {
            if *self.fail_job_query.lock().unwrap() {
                return Err("injected launchctl print error".into());
            }
            Ok((*self.loaded.lock().unwrap())
                .then(|| LaunchdJob { state: Some("running".into()), ..Default::default() }))
        }

        fn read_plist(&self, plist_path: &Path) -> std::io::Result<Vec<u8>> {
            if *self.fail_read.lock().unwrap() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected read error",
                ));
            }
            std::fs::read(plist_path)
        }

        fn remove_plist(&self, plist_path: &Path) -> std::io::Result<()> {
            if *self.fail_remove.lock().unwrap() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected unlink error",
                ));
            }
            std::fs::remove_file(plist_path)
        }
    }

    #[test]
    fn dev_build_never_touches_released_channel_labels() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LaunchdScheduler::custom(dir.path(), channel_schedule_prefix(), false);
        assert_eq!(backend.label_prefix(), "com.tempest.app.dev.schedule.");

        let bad = ScheduledJobSpec {
            schedule_id: "s1".into(),
            label: "com.tempest.app.schedule.s1".into(),
            program_arguments: vec!["/usr/local/bin/tempest".into()],
            calendar_intervals: vec![CalendarDict {
                hour: Some(9),
                minute: Some(0),
                ..Default::default()
            }],
            environment_variables: BTreeMap::new(),
            log_path: dir.path().join("s1.log"),
        };
        assert!(backend.install(&bad).is_err());
        assert!(backend.uninstall("../escape").is_err());
    }

    #[test]
    fn install_writes_plist_without_secrets_and_uninstall_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let agents_dir = dir.path().join("LaunchAgents");
        let paths = Paths::new(&data_dir);
        let backend = LaunchdScheduler::custom(&agents_dir, channel_schedule_prefix(), false);

        let spec = build_job_spec(
            &backend,
            "daily-check",
            Path::new("/Applications/Tempest Dev.app/Contents/MacOS/tempest"),
            &paths,
            vec![CalendarDict { hour: Some(9), minute: Some(15), ..Default::default() }],
            Some("tempest3-scratch"),
        );
        backend.install(&spec).unwrap();

        let plist_path = agents_dir.join("com.tempest.app.dev.schedule.daily-check.plist");
        assert!(plist_path.is_file());
        let xml = std::fs::read_to_string(&plist_path).unwrap();
        assert!(xml.contains("com.tempest.app.dev.schedule.daily-check"));
        assert!(xml.contains("<string>--scheduled</string>"));
        assert!(xml.contains("TEMPEST_CONFIG_DIR"));
        assert!(xml.contains("TEMPEST_HC_SESSION"));
        assert!(!xml.contains("API_KEY"));
        assert!(!xml.contains("TOKEN"));

        assert_eq!(backend.list_installed(), vec!["daily-check"]);
        assert!(backend.status("daily-check").is_some_and(|s| s.loaded));

        backend.uninstall("daily-check").unwrap();
        assert!(!plist_path.exists());
        assert!(backend.list_installed().is_empty());
    }

    #[test]
    fn failed_bootstrap_rolls_back_new_add_and_restores_prior_working_edit() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let agents_dir = dir.path().join("LaunchAgents");
        let paths = Paths::new(&data_dir);
        let ops = FakeOps::new();
        let backend =
            LaunchdScheduler::with_ops(&agents_dir, channel_schedule_prefix(), ops.clone());

        let spec1 = build_job_spec(
            &backend,
            "s-rollback",
            Path::new("/usr/local/bin/tempest"),
            &paths,
            vec![CalendarDict { hour: Some(9), minute: Some(0), ..Default::default() }],
            None,
        );
        let plist_path = backend.plist_path(&spec1.label);

        // 1. Failed add removes the newly written plist so nothing lingers for next login.
        *ops.fail_bootstrap_remaining.lock().unwrap() = 1;
        assert!(backend.install(&spec1).is_err());
        assert!(!plist_path.exists(), "failed add must remove newly written plist");
        assert!(!*ops.loaded.lock().unwrap());

        // 2. Successful add installs hour=9.
        backend.install(&spec1).unwrap();
        let original_xml = std::fs::read_to_string(&plist_path).unwrap();
        assert!(original_xml.contains("<integer>9</integer>"));
        assert!(*ops.loaded.lock().unwrap());

        // 3. Unreadable prior plist aborts without modifying or removing it.
        let spec2 = build_job_spec(
            &backend,
            "s-rollback",
            Path::new("/usr/local/bin/tempest"),
            &paths,
            vec![CalendarDict { hour: Some(15), minute: Some(30), ..Default::default() }],
            None,
        );
        *ops.fail_read.lock().unwrap() = true;
        let read_err = backend.install(&spec2).unwrap_err();
        assert!(read_err.contains("injected read error"), "{read_err}");
        assert_eq!(std::fs::read_to_string(&plist_path).unwrap(), original_xml);
        assert!(*ops.loaded.lock().unwrap());
        *ops.fail_read.lock().unwrap() = false;

        // 4. Bootout error is propagated without clobbering the plist.
        *ops.fail_bootout.lock().unwrap() = true;
        assert!(backend.install(&spec2).is_err());
        assert_eq!(std::fs::read_to_string(&plist_path).unwrap(), original_xml);
        *ops.fail_bootout.lock().unwrap() = false;

        // 5. Failed bootstrap during edit restores the previous plist AND re-bootstraps it!
        *ops.fail_bootstrap_remaining.lock().unwrap() = 1;
        assert!(backend.install(&spec2).is_err());
        assert_eq!(std::fs::read_to_string(&plist_path).unwrap(), original_xml);
        assert!(*ops.loaded.lock().unwrap(), "prior service must be re-bootstrapped on rollback");

        // 6. When BOTH primary bootstrap AND rollback bootstrap fail, BOTH errors are reported.
        *ops.fail_bootstrap_remaining.lock().unwrap() = 2;
        let both_err = backend.install(&spec2).unwrap_err();
        assert!(both_err.contains("injected bootstrap error"), "{both_err}");
        assert!(both_err.contains("rollback also failed"), "{both_err}");
        assert_eq!(std::fs::read_to_string(&plist_path).unwrap(), original_xml);
        // Re-load for uninstall test.
        backend.install(&spec1).unwrap();
        assert!(*ops.loaded.lock().unwrap());

        // 7. Partial uninstall (unlink fails) restores the prior service via rollback bootstrap.
        *ops.fail_remove.lock().unwrap() = true;
        let unlink_err = backend.uninstall("s-rollback").unwrap_err();
        assert!(unlink_err.contains("injected unlink error"), "{unlink_err}");
        assert!(plist_path.is_file());
        assert!(*ops.loaded.lock().unwrap(), "failed unlink must re-bootstrap service");

        // 8. When unlink AND rollback bootstrap both fail, BOTH errors are reported.
        *ops.fail_bootstrap_remaining.lock().unwrap() = 1;
        let unlink_and_rb = backend.uninstall("s-rollback").unwrap_err();
        assert!(unlink_and_rb.contains("injected unlink error"), "{unlink_and_rb}");
        assert!(unlink_and_rb.contains("rollback bootstrap also failed"), "{unlink_and_rb}");
        // 9. Status-read (`launchctl print`) failure aborts BEFORE bootout on both
        //    install and uninstall, leaving the existing service and plist untouched.
        backend.install(&spec1).unwrap();
        assert!(*ops.loaded.lock().unwrap());
        let bootouts_before = *ops.bootout_calls.lock().unwrap();
        *ops.fail_job_query.lock().unwrap() = true;
        let q_install_err = backend.install(&spec2).unwrap_err();
        assert!(q_install_err.contains("injected launchctl print error"), "{q_install_err}");
        let q_uninstall_err = backend.uninstall("s-rollback").unwrap_err();
        assert!(q_uninstall_err.contains("injected launchctl print error"), "{q_uninstall_err}");
        assert_eq!(
            *ops.bootout_calls.lock().unwrap(),
            bootouts_before,
            "unknown launchd state must abort before calling bootout"
        );
        assert!(*ops.loaded.lock().unwrap(), "existing service must remain untouched");
        assert_eq!(std::fs::read_to_string(&plist_path).unwrap(), original_xml);
        *ops.fail_job_query.lock().unwrap() = false;
    }
}
