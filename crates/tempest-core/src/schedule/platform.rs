//! Platform scheduler abstraction (PLAN.md decision 5): macOS `launchd`
//! today, with a small trait so Linux (`systemd --user` timers) can plug in
//! later without touching the schedule model, CLI, or UI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::{CONFIG_DIR_ENV, Paths, default_dir_name, home_dir};
use crate::launchd::{self, CalendarDict, PlistSpec};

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

/// macOS `launchd` implementation using per-user LaunchAgent plists in
/// `~/Library/LaunchAgents`.
#[derive(Clone, Debug)]
pub struct LaunchdScheduler {
    agents_dir: PathBuf,
    label_prefix: String,
    /// When false, writes/deletes plists on disk without calling `/bin/launchctl`.
    /// Used in unit tests so tests never touch the live launchd session.
    call_launchctl: bool,
}

impl LaunchdScheduler {
    /// The real per-user LaunchAgents backend for this build's channel.
    pub fn for_channel() -> Self {
        Self {
            agents_dir: launchd::user_agents_dir(),
            label_prefix: channel_schedule_prefix(),
            call_launchctl: cfg!(target_os = "macos"),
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
        Self { agents_dir: agents_dir.into(), label_prefix: label_prefix.into(), call_launchctl }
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
        // Reject path separators or traversal in labels.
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

        // Boot out any existing version of this job before rewriting and bootstrapping.
        if self.call_launchctl {
            let _ = launchd::bootout(&spec.label, Some(&plist_path));
        }
        launchd::write_plist(&plist_path, &xml).map_err(|err| {
            format!("Could not write LaunchAgent plist {}: {err}", plist_path.display())
        })?;
        if self.call_launchctl {
            launchd::bootstrap(&plist_path)?;
        }
        Ok(())
    }

    fn uninstall(&self, schedule_id: &str) -> Result<(), String> {
        let label = self.label_for(schedule_id);
        self.ensure_owned_label(&label)?;
        let plist_path = self.plist_path(&label);
        if self.call_launchctl {
            launchd::bootout(&label, Some(&plist_path))?;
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
        if !self.call_launchctl {
            let exists = self.plist_path(&label).is_file();
            return exists.then(|| ScheduledJobStatus {
                loaded: true,
                state: Some("installed".into()),
                ..Default::default()
            });
        }
        let job = launchd::job(&label)?;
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
    use super::*;

    #[test]
    fn dev_build_never_touches_released_channel_labels() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LaunchdScheduler::custom(dir.path(), channel_schedule_prefix(), false);
        assert_eq!(backend.label_prefix(), "com.tempest.app.dev.schedule.");

        // Attempt to install a released-channel label fails outright.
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

        // Path traversal is rejected too.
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
        // Verify no secret-like keys are inserted.
        assert!(!xml.contains("API_KEY"));
        assert!(!xml.contains("TOKEN"));

        assert_eq!(backend.list_installed(), vec!["daily-check"]);
        assert!(backend.status("daily-check").is_some_and(|s| s.loaded));

        backend.uninstall("daily-check").unwrap();
        assert!(!plist_path.exists());
        assert!(backend.list_installed().is_empty());
    }
}
