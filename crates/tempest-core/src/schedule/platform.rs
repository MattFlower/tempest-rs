//! Platform scheduler abstraction (PLAN.md decision 5): macOS `launchd`
//! today, with a small trait so Linux (`systemd --user` timers) can plug in
//! later without touching the schedule model, CLI, or UI.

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

/// Channel-scoped prefix for Scheduled Work launchd labels:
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

/// Build the environment map written into a LaunchAgent plist.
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

/// Low-level `launchctl` operations, replaceable in tests to inject failures
/// at `bootout`, `write`, or `bootstrap` and verify rollback behavior.
pub trait LaunchctlOps: Send + Sync {
    fn bootstrap(&self, plist_path: &Path) -> Result<(), String>;
    fn bootout(&self, label: &str, plist_path: Option<&Path>) -> Result<(), String>;
    fn job(&self, label: &str) -> Option<LaunchdJob>;
}

struct RealLaunchctl;

impl LaunchctlOps for RealLaunchctl {
    fn bootstrap(&self, plist_path: &Path) -> Result<(), String> {
        launchd::bootstrap(plist_path)
    }

    fn bootout(&self, label: &str, plist_path: Option<&Path>) -> Result<(), String> {
        launchd::bootout(label, plist_path)
    }

    fn job(&self, label: &str) -> Option<LaunchdJob> {
        launchd::job(label)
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

        // Snapshot prior plist so we can roll back if write or bootstrap fails.
        let prior_plist = std::fs::read_to_string(&plist_path).ok();
        let was_loaded = self.ops.as_ref().is_some_and(|ops| ops.job(&spec.label).is_some());

        // Boot out any existing job first, propagating real errors (not-loaded is Ok).
        if let Some(ops) = &self.ops {
            ops.bootout(&spec.label, Some(&plist_path))?;
        }

        if let Err(err) = launchd::write_plist(&plist_path, &xml) {
            // Re-bootstrap the old service if we had booted it out before writing.
            if was_loaded
                && let Some(ops) = &self.ops
                && plist_path.is_file()
            {
                let _ = ops.bootstrap(&plist_path);
            }
            return Err(format!(
                "Could not write LaunchAgent plist {}: {err}",
                plist_path.display()
            ));
        }

        if let Some(ops) = &self.ops
            && let Err(err) = ops.bootstrap(&plist_path)
        {
            // Roll back plist & registration so a failed edit restores the prior
            // working job and a failed add leaves no stray plist for next login.
            match prior_plist {
                Some(old_xml) => {
                    if launchd::write_plist(&plist_path, &old_xml).is_ok() && was_loaded {
                        let _ = ops.bootstrap(&plist_path);
                    }
                }
                None => {
                    let _ = std::fs::remove_file(&plist_path);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    fn uninstall(&self, schedule_id: &str) -> Result<(), String> {
        let label = self.label_for(schedule_id);
        self.ensure_owned_label(&label)?;
        let plist_path = self.plist_path(&label);
        if let Some(ops) = &self.ops {
            ops.bootout(&label, Some(&plist_path))?;
        }
        if plist_path.exists() {
            std::fs::remove_file(&plist_path).map_err(|err| {
                format!("Could not remove LaunchAgent plist {}: {err}", plist_path.display())
            })?;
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
        let job = ops.job(&label)?;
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

/// No-op scheduler backend for non-macOS builds or UI harness tests (`live = false`).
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
    #[cfg(not(target_os = "macos"))]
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
        fail_next_bootstrap: Mutex<bool>,
        bootstrap_calls: Mutex<usize>,
    }

    impl FakeOps {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                loaded: Mutex::new(false),
                fail_bootout: Mutex::new(false),
                fail_next_bootstrap: Mutex::new(false),
                bootstrap_calls: Mutex::new(0),
            })
        }
    }

    impl LaunchctlOps for FakeOps {
        fn bootstrap(&self, _plist_path: &Path) -> Result<(), String> {
            *self.bootstrap_calls.lock().unwrap() += 1;
            let mut fail = self.fail_next_bootstrap.lock().unwrap();
            if *fail {
                *fail = false;
                return Err("injected bootstrap error".into());
            }
            *self.loaded.lock().unwrap() = true;
            Ok(())
        }

        fn bootout(&self, _label: &str, _plist_path: Option<&Path>) -> Result<(), String> {
            if *self.fail_bootout.lock().unwrap() {
                return Err("injected bootout error".into());
            }
            *self.loaded.lock().unwrap() = false;
            Ok(())
        }

        fn job(&self, _label: &str) -> Option<LaunchdJob> {
            (*self.loaded.lock().unwrap())
                .then(|| LaunchdJob { state: Some("running".into()), ..Default::default() })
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
        *ops.fail_next_bootstrap.lock().unwrap() = true;
        assert!(backend.install(&spec1).is_err());
        assert!(!plist_path.exists(), "failed add must remove newly written plist");
        assert!(!*ops.loaded.lock().unwrap());

        // 2. Successful add installs hour=9.
        backend.install(&spec1).unwrap();
        let original_xml = std::fs::read_to_string(&plist_path).unwrap();
        assert!(original_xml.contains("<integer>9</integer>"));
        assert!(*ops.loaded.lock().unwrap());

        // 3. Bootout error is propagated without clobbering the plist.
        let spec2 = build_job_spec(
            &backend,
            "s-rollback",
            Path::new("/usr/local/bin/tempest"),
            &paths,
            vec![CalendarDict { hour: Some(15), minute: Some(30), ..Default::default() }],
            None,
        );
        *ops.fail_bootout.lock().unwrap() = true;
        assert!(backend.install(&spec2).is_err());
        assert_eq!(std::fs::read_to_string(&plist_path).unwrap(), original_xml);
        *ops.fail_bootout.lock().unwrap() = false;

        // 4. Failed bootstrap during edit restores the previous plist AND re-bootstraps it!
        *ops.fail_next_bootstrap.lock().unwrap() = true;
        assert!(backend.install(&spec2).is_err());
        assert_eq!(std::fs::read_to_string(&plist_path).unwrap(), original_xml);
        assert!(*ops.loaded.lock().unwrap(), "prior service must be re-bootstrapped on rollback");
    }
}
