//! macOS `launchd` helpers shared by the phone daemon (`tempest-companion`)
//! and Scheduled Work.
//!
//! Channel separation is enforced at the label prefix: a released build uses
//! `com.tempest.app`, and a development build uses `com.tempest.app.dev`. A
//! development build never inspects, bootstraps, restarts or boots out a
//! released channel's jobs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{home_dir, is_release};

/// launchd label prefix for a released Tempest build (`CHANNEL=stable`).
pub const STABLE_LABEL_PREFIX: &str = "com.tempest.app";
/// launchd label prefix for a development Tempest build.
pub const DEV_LABEL_PREFIX: &str = "com.tempest.app.dev";

/// The launchd label prefix for this build's channel.
pub fn channel_label_prefix() -> &'static str {
    if is_release() { STABLE_LABEL_PREFIX } else { DEV_LABEL_PREFIX }
}

/// The current user's GUI launchd domain (`gui/<uid>`).
pub fn gui_domain() -> String {
    // SAFETY: getuid cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// The current user's LaunchAgents directory (`~/Library/LaunchAgents`).
pub fn user_agents_dir() -> PathBuf {
    home_dir().join("Library").join("LaunchAgents")
}

/// What `launchctl print` says about a job.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchdJob {
    pub state: Option<String>,
    pub pid: Option<u32>,
    pub runs: Option<u32>,
    /// As launchd words it: a number, or "(never exited)".
    pub last_exit: Option<String>,
    /// The program, relative to the bundle for a job `SMAppService`
    /// registered.
    pub program: Option<String>,
    /// The bundle that registered it.
    pub parent_bundle: Option<String>,
}

/// Query `launchctl print gui/<uid>/<label>`, distinguishing "not loaded"
/// (`Ok(None)`) from a real query failure (`Err(...)`) so callers mutating
/// launchd state can abort before `bootout` when prior registration is unknown.
pub fn inspect_job(label: &str) -> Result<Option<LaunchdJob>, String> {
    let output = Command::new("/bin/launchctl")
        .arg("print")
        .arg(format!("{}/{label}", gui_domain()))
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("Could not run launchctl print for {label}: {error}"))?;
    if output.status.success() {
        return Ok(Some(parse_launchctl_print(&String::from_utf8_lossy(&output.stdout))));
    }
    if is_not_loaded_error(&output) {
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    Err(format!("launchctl print failed for {label}: {detail}"))
}

/// The job launchd knows by `label` in this user's GUI domain, if any.
pub fn job(label: &str) -> Option<LaunchdJob> {
    inspect_job(label).ok().flatten()
}

/// Parse top-level fields of `launchctl print gui/<uid>/<label>`.
pub fn parse_launchctl_print(text: &str) -> LaunchdJob {
    let mut job = LaunchdJob::default();
    // Only the job's own top-level fields, one tab in: nested blocks (its
    // endpoints, its environment) have fields of the same names.
    for line in text.lines() {
        let Some(field) = line.strip_prefix('\t').filter(|rest| !rest.starts_with('\t')) else {
            continue;
        };
        let Some((key, value)) = field.split_once(" = ") else {
            continue;
        };
        let value = value.trim().to_owned();
        match key.trim() {
            "state" => job.state = Some(value),
            "pid" => job.pid = value.parse().ok(),
            "runs" => job.runs = value.parse().ok(),
            "last exit code" => job.last_exit = Some(value),
            "program identifier" => {
                job.program = Some(value.split(" (").next().unwrap_or(&value).to_owned())
            }
            "parent bundle identifier" => job.parent_bundle = Some(value),
            _ => {}
        }
    }
    job
}

/// Stop the job and start it again at once (`launchctl kickstart -k`),
/// which runs whatever binary is in the bundle now.
pub fn restart_job(label: &str) -> Result<(), String> {
    let output = Command::new("/bin/launchctl")
        .args(["kickstart", "-k", &format!("{}/{label}", gui_domain())])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// Load a per-user LaunchAgent plist into the current user's GUI domain.
pub fn bootstrap(plist_path: &Path) -> Result<(), String> {
    let domain = gui_domain();
    let output = Command::new("/bin/launchctl")
        .arg("bootstrap")
        .arg(&domain)
        .arg(plist_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("Could not run launchctl bootstrap: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(format!("launchctl bootstrap failed: {detail}"))
    }
}

/// Unload a per-user LaunchAgent from the current user's GUI domain.
/// Succeeds if the job is already unloaded.
pub fn bootout(label: &str, plist_path: Option<&Path>) -> Result<(), String> {
    let target = format!("{}/{label}", gui_domain());
    let output = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("Could not run launchctl bootout: {error}"))?;
    if output.status.success() || is_not_loaded_error(&output) {
        return Ok(());
    }
    // Fallback: some macOS versions prefer `bootout gui/<uid> <plist>` when a
    // label lookup fails.
    if let Some(path) = plist_path.filter(|p| p.exists()) {
        let fallback = Command::new("/bin/launchctl")
            .arg("bootout")
            .arg(gui_domain())
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("Could not run launchctl bootout: {error}"))?;
        if fallback.status.success() || is_not_loaded_error(&fallback) {
            return Ok(());
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    Err(format!("launchctl bootout failed for {label}: {detail}"))
}

fn is_not_loaded_error(output: &std::process::Output) -> bool {
    // launchctl returns ESRCH (3) or 113 ("Could not find specified service")
    // when the job is not currently loaded.
    if matches!(output.status.code(), Some(3 | 113)) {
        return true;
    }
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    stderr.contains("could not find service")
        || stderr.contains("could not find specified service")
        || stderr.contains("no such process")
}

/// One `StartCalendarInterval` dictionary in a launchd plist.
/// Only populated fields are emitted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CalendarDict {
    pub month: Option<u8>,
    pub day: Option<u8>,
    pub weekday: Option<u8>,
    pub hour: Option<u8>,
    pub minute: Option<u8>,
}

/// Parameters for generating a per-user LaunchAgent `.plist`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlistSpec {
    pub label: String,
    pub program_arguments: Vec<String>,
    pub start_calendar_intervals: Vec<CalendarDict>,
    /// Non-secret environment overrides (such as `TEMPEST_CONFIG_DIR` for
    /// non-default directories). Never place Keychain secrets here.
    pub environment_variables: BTreeMap<String, String>,
    pub standard_out_path: Option<PathBuf>,
    pub standard_error_path: Option<PathBuf>,
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn push_calendar_dict(out: &mut String, indent: &str, dict: &CalendarDict) {
    out.push_str(indent);
    out.push_str("<dict>\n");
    let entries = [
        ("Month", dict.month),
        ("Day", dict.day),
        ("Weekday", dict.weekday),
        ("Hour", dict.hour),
        ("Minute", dict.minute),
    ];
    for (key, value) in entries {
        if let Some(value) = value {
            out.push_str(&format!("{indent}    <key>{key}</key>\n"));
            out.push_str(&format!("{indent}    <integer>{value}</integer>\n"));
        }
    }
    out.push_str(indent);
    out.push_str("</dict>\n");
}

/// Render a launchd XML property list for a LaunchAgent.
pub fn render_plist(spec: &PlistSpec) -> String {
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str(
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
    );
    out.push_str("<plist version=\"1.0\">\n");
    out.push_str("<dict>\n");
    out.push_str("    <key>Label</key>\n");
    out.push_str(&format!("    <string>{}</string>\n", xml_escape(&spec.label)));

    out.push_str("    <key>ProgramArguments</key>\n");
    out.push_str("    <array>\n");
    for arg in &spec.program_arguments {
        out.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }
    out.push_str("    </array>\n");

    match spec.start_calendar_intervals.as_slice() {
        [] => {}
        [single] => {
            out.push_str("    <key>StartCalendarInterval</key>\n");
            push_calendar_dict(&mut out, "    ", single);
        }
        many => {
            out.push_str("    <key>StartCalendarInterval</key>\n");
            out.push_str("    <array>\n");
            for dict in many {
                push_calendar_dict(&mut out, "        ", dict);
            }
            out.push_str("    </array>\n");
        }
    }

    if !spec.environment_variables.is_empty() {
        out.push_str("    <key>EnvironmentVariables</key>\n");
        out.push_str("    <dict>\n");
        for (key, value) in &spec.environment_variables {
            out.push_str(&format!("        <key>{}</key>\n", xml_escape(key)));
            out.push_str(&format!("        <string>{}</string>\n", xml_escape(value)));
        }
        out.push_str("    </dict>\n");
    }

    if let Some(path) = &spec.standard_out_path {
        out.push_str("    <key>StandardOutPath</key>\n");
        out.push_str(&format!("    <string>{}</string>\n", xml_escape(&path.to_string_lossy())));
    }
    if let Some(path) = &spec.standard_error_path {
        out.push_str("    <key>StandardErrorPath</key>\n");
        out.push_str(&format!("    <string>{}</string>\n", xml_escape(&path.to_string_lossy())));
    }

    out.push_str("</dict>\n");
    out.push_str("</plist>\n");
    out
}

/// Atomically write a plist file with owner-only permissions (`0600`).
pub fn write_plist(path: &Path, xml: &str) -> std::io::Result<()> {
    write_plist_bytes(path, xml.as_bytes())
}

/// Atomically write exact plist bytes with owner-only permissions (`0600`).
pub fn write_plist_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("job.plist");
    let partial = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file =
        std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&partial)?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&partial);
        return Err(err);
    }
    drop(file);
    std::fs::rename(&partial, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_prefixes_are_distinct_and_tests_use_dev() {
        assert_ne!(STABLE_LABEL_PREFIX, DEV_LABEL_PREFIX);
        assert_eq!(channel_label_prefix(), DEV_LABEL_PREFIX);
    }

    #[test]
    fn launchctl_print_is_read_at_the_top_level_only() {
        let text = "gui/501/com.tempest.app.dev.companion = {\n\tactive count = 1\n\tstate = running\n\n\tprogram identifier = Contents/MacOS/tempest-companion (mode: 2)\n\tparent bundle identifier = com.tempest.app.dev\n\truns = 3\n\tpid = 98109\n\tlast exit code = (never exited)\n\tendpoints = {\n\t\tstate = active\n\t}\n}\n";
        let job = parse_launchctl_print(text);
        assert_eq!(job.state.as_deref(), Some("running"));
        assert_eq!(job.pid, Some(98109));
        assert_eq!(job.runs, Some(3));
        assert_eq!(job.last_exit.as_deref(), Some("(never exited)"));
        assert_eq!(job.program.as_deref(), Some("Contents/MacOS/tempest-companion"));
        assert_eq!(job.parent_bundle.as_deref(), Some("com.tempest.app.dev"));
    }

    #[test]
    fn plist_renders_single_and_multiple_intervals_and_escapes_xml() {
        let single = PlistSpec {
            label: "com.tempest.app.dev.schedule.abc".into(),
            program_arguments: vec![
                "/Applications/Tempest Dev.app/Contents/MacOS/tempest".into(),
                "schedule".into(),
                "run".into(),
                "abc".into(),
                "--scheduled".into(),
            ],
            start_calendar_intervals: vec![CalendarDict {
                hour: Some(9),
                minute: Some(30),
                ..Default::default()
            }],
            environment_variables: BTreeMap::from([(
                "TEMPEST_CONFIG_DIR".into(),
                "/tmp/a&b<c>\"'dir".into(),
            )]),
            standard_out_path: Some(PathBuf::from("/tmp/out.log")),
            standard_error_path: Some(PathBuf::from("/tmp/err.log")),
        };
        let xml = render_plist(&single);
        assert!(
            xml.contains("<key>Label</key>\n    <string>com.tempest.app.dev.schedule.abc</string>")
        );
        assert!(xml.contains("<key>StartCalendarInterval</key>\n    <dict>"));
        assert!(xml.contains("<key>Hour</key>\n        <integer>9</integer>"));
        assert!(xml.contains("<key>Minute</key>\n        <integer>30</integer>"));
        assert!(!xml.contains("<key>Weekday</key>"));
        assert!(xml.contains("/tmp/a&amp;b&lt;c&gt;&quot;&apos;dir"));
        assert!(xml.contains("<key>StandardOutPath</key>"));
        assert!(xml.contains("<key>StandardErrorPath</key>"));

        let multi = PlistSpec {
            start_calendar_intervals: vec![
                CalendarDict {
                    weekday: Some(1),
                    hour: Some(8),
                    minute: Some(0),
                    ..Default::default()
                },
                CalendarDict {
                    weekday: Some(5),
                    hour: Some(8),
                    minute: Some(0),
                    ..Default::default()
                },
            ],
            environment_variables: BTreeMap::new(),
            standard_out_path: None,
            standard_error_path: None,
            ..single
        };
        let xml = render_plist(&multi);
        assert!(xml.contains("<key>StartCalendarInterval</key>\n    <array>"));
        assert!(xml.contains("<key>Weekday</key>\n            <integer>1</integer>"));
        assert!(xml.contains("<key>Weekday</key>\n            <integer>5</integer>"));
        assert!(!xml.contains("<key>EnvironmentVariables</key>"));
    }

    #[test]
    fn write_plist_creates_private_file_atomically() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("LaunchAgents/com.tempest.app.dev.schedule.test.plist");
        let xml = "<plist version=\"1.0\"><dict/></plist>\n";
        write_plist(&path, xml).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), xml);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

/// Linux `systemd --user` helpers shared by Scheduled Work (timers + oneshot
/// services) and the phone daemon (`tempest-companion`, long-running service).
pub mod systemd {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use super::{CalendarDict, LaunchdJob};
    use crate::config::home_dir;

    /// The current user's systemd unit directory
    /// (`$XDG_CONFIG_HOME/systemd/user`, defaulting to `~/.config/systemd/user`).
    pub fn user_units_dir() -> PathBuf {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
            && xdg.is_absolute()
        {
            return xdg.join("systemd").join("user");
        }
        home_dir().join(".config").join("systemd").join("user")
    }

    fn validate_unit_value(text: &str, field: &str) -> Result<(), String> {
        if text.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
            return Err(format!("systemd {field} must not contain newline or NUL characters"));
        }
        Ok(())
    }

    fn escape_specifiers(text: &str, field: &str) -> Result<String, String> {
        validate_unit_value(text, field)?;
        Ok(text.replace('%', "%%"))
    }

    /// Quote a single argument for `ExecStart=` or `Environment=` following
    /// `systemd.syntax(7)` double-quoted word escaping.
    pub fn quote_systemd_word(word: &str, field: &str) -> Result<String, String> {
        validate_unit_value(word, field)?;
        let mut out = String::with_capacity(word.len() + 2);
        out.push('"');
        for ch in word.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '$' => out.push_str("$$"),
                '%' => out.push_str("%%"),
                other => out.push(other),
            }
        }
        out.push('"');
        Ok(out)
    }

    /// Parameters for rendering a `systemd --user` `.service` unit.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ServiceUnitSpec {
        pub description: String,
        pub service_type: &'static str,
        pub program_arguments: Vec<String>,
        /// Non-secret environment overrides only. Never place secrets here.
        pub environment_variables: BTreeMap<String, String>,
        pub log_path: Option<PathBuf>,
        pub restart_on_failure: bool,
        pub wanted_by: Option<&'static str>,
        /// Keep background child processes (such as `herdr-core` started by a
        /// scheduled run) alive after a `Type=oneshot` service finishes by
        /// emitting `KillMode=process`.
        pub keep_descendants: bool,
    }

    /// Render a `systemd --user` `.service` unit file.
    pub fn render_service_unit(spec: &ServiceUnitSpec) -> Result<String, String> {
        if spec.program_arguments.is_empty() {
            return Err("systemd service requires at least one program argument".into());
        }
        validate_unit_value(&spec.description, "Description")?;
        let mut quoted_args = Vec::with_capacity(spec.program_arguments.len());
        for arg in &spec.program_arguments {
            quoted_args.push(quote_systemd_word(arg, "ExecStart")?);
        }

        let mut out = String::new();
        out.push_str("[Unit]\n");
        out.push_str(&format!("Description={}\n", spec.description));
        out.push_str("\n[Service]\n");
        out.push_str(&format!("Type={}\n", spec.service_type));
        if spec.keep_descendants {
            out.push_str("KillMode=process\n");
        }
        out.push_str(&format!("ExecStart={}\n", quoted_args.join(" ")));
        for (key, value) in &spec.environment_variables {
            validate_unit_value(key, "Environment key")?;
            if key.is_empty() || key.contains('=') {
                return Err(format!("Invalid systemd Environment key '{key}'"));
            }
            let pair = format!("{key}={value}");
            out.push_str(&format!("Environment={}\n", quote_systemd_word(&pair, "Environment")?));
        }
        if let Some(log) = &spec.log_path {
            let escaped = escape_specifiers(&log.to_string_lossy(), "StandardOutput")?;
            out.push_str(&format!("StandardOutput=append:{escaped}\n"));
            out.push_str(&format!("StandardError=append:{escaped}\n"));
        }
        if spec.restart_on_failure {
            out.push_str("Restart=on-failure\n");
            out.push_str("RestartSec=5\n");
        }
        if let Some(target) = spec.wanted_by {
            out.push_str("\n[Install]\n");
            out.push_str(&format!("WantedBy={target}\n"));
        }
        Ok(out)
    }

    fn systemd_weekday(weekday: u8) -> Option<&'static str> {
        match weekday {
            0 | 7 => Some("Sun"),
            1 => Some("Mon"),
            2 => Some("Tue"),
            3 => Some("Wed"),
            4 => Some("Thu"),
            5 => Some("Fri"),
            6 => Some("Sat"),
            _ => None,
        }
    }

    fn format_on_calendar(
        weekday: Option<u8>,
        month: Option<u8>,
        day: Option<u8>,
        hour: Option<u8>,
        minute: Option<u8>,
    ) -> String {
        let mm = month.map_or_else(|| "*".to_owned(), |m| format!("{m:02}"));
        let dd = day.map_or_else(|| "*".to_owned(), |d| format!("{d:02}"));
        let hh = hour.map_or_else(|| "*".to_owned(), |h| format!("{h:02}"));
        let min = minute.map_or_else(|| "*".to_owned(), |m| format!("{m:02}"));
        if let Some(dow) = weekday.and_then(systemd_weekday) {
            format!("{dow} *-{mm}-{dd} {hh}:{min}:00")
        } else {
            format!("*-{mm}-{dd} {hh}:{min}:00")
        }
    }

    /// Convert a launchd-style [`CalendarDict`] into one or two `systemd.time(7)`
    /// `OnCalendar=` expressions, preserving launchd's OR semantics when both
    /// `day` and `weekday` are specified.
    pub fn calendar_dict_to_on_calendar(dict: &CalendarDict) -> Vec<String> {
        match (dict.day, dict.weekday) {
            (Some(day), Some(weekday)) => vec![
                format_on_calendar(None, dict.month, Some(day), dict.hour, dict.minute),
                format_on_calendar(Some(weekday), dict.month, None, dict.hour, dict.minute),
            ],
            _ => {
                vec![format_on_calendar(dict.weekday, dict.month, dict.day, dict.hour, dict.minute)]
            }
        }
    }

    /// Render a `systemd --user` `.timer` unit file.
    pub fn render_timer_unit(
        description: &str,
        service_unit: &str,
        intervals: &[CalendarDict],
    ) -> Result<String, String> {
        if intervals.is_empty() {
            return Err("Cannot render a systemd timer with no calendar intervals.".into());
        }
        validate_unit_value(description, "Description")?;
        validate_unit_value(service_unit, "Unit")?;
        let mut out = String::new();
        out.push_str("[Unit]\n");
        out.push_str(&format!("Description={description}\n"));
        out.push_str("\n[Timer]\n");
        for dict in intervals {
            for expr in calendar_dict_to_on_calendar(dict) {
                out.push_str(&format!("OnCalendar={expr}\n"));
            }
        }
        out.push_str("Persistent=true\n");
        out.push_str("AccuracySec=1min\n");
        out.push_str(&format!("Unit={service_unit}\n"));
        out.push_str("\n[Install]\n");
        out.push_str("WantedBy=timers.target\n");
        Ok(out)
    }

    /// Parsed fields from `systemctl --user show`.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct SystemdUnitInfo {
        pub load_state: Option<String>,
        pub active_state: Option<String>,
        pub sub_state: Option<String>,
        pub unit_file_state: Option<String>,
        pub main_pid: Option<u32>,
        pub exec_main_status: Option<i32>,
        pub n_restarts: Option<u32>,
    }

    impl SystemdUnitInfo {
        pub fn is_loaded(&self) -> bool {
            self.load_state.as_deref() == Some("loaded")
        }

        pub fn is_enabled_or_active(&self) -> bool {
            matches!(
                self.unit_file_state.as_deref(),
                Some("enabled" | "enabled-runtime" | "static")
            ) || matches!(self.active_state.as_deref(), Some("active" | "activating" | "reloading"))
        }

        pub fn to_launchd_job(&self) -> LaunchdJob {
            let state = match (self.active_state.as_deref(), self.sub_state.as_deref()) {
                (Some("active"), Some("running")) => Some("running".to_owned()),
                (Some("active"), Some(sub)) => Some(sub.to_owned()),
                (Some(active), _) => Some(active.to_owned()),
                _ => None,
            };
            LaunchdJob {
                state,
                pid: self.main_pid.filter(|&pid| pid > 0),
                runs: self.n_restarts,
                last_exit: self.exec_main_status.map(|code| code.to_string()),
                program: None,
                parent_bundle: None,
            }
        }
    }

    /// Parse `Key=Value` output of `systemctl --user show`.
    pub fn parse_systemctl_show(text: &str) -> SystemdUnitInfo {
        let mut info = SystemdUnitInfo::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            match key.trim() {
                "LoadState" => info.load_state = Some(value.to_owned()),
                "ActiveState" => info.active_state = Some(value.to_owned()),
                "SubState" => info.sub_state = Some(value.to_owned()),
                "UnitFileState" => info.unit_file_state = Some(value.to_owned()),
                "MainPID" => info.main_pid = value.parse().ok(),
                "ExecMainStatus" => info.exec_main_status = value.parse().ok(),
                "NRestarts" => info.n_restarts = value.parse().ok(),
                _ => {}
            }
        }
        info
    }

    fn systemctl_output(args: &[&str]) -> Result<std::process::Output, String> {
        Command::new("systemctl").arg("--user").args(args).stdin(Stdio::null()).output().map_err(
            |error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    "systemctl is not installed (systemd user manager required)".to_owned()
                } else {
                    format!("Could not run systemctl --user {}: {error}", args.join(" "))
                }
            },
        )
    }

    fn output_detail(output: &std::process::Output) -> String {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !stderr.is_empty() { stderr } else { stdout }
    }

    /// Classify `systemctl --user` diagnostics that specifically indicate the
    /// named unit does not exist (never misclassifying D-Bus / user-manager
    /// connection errors such as `Failed to connect to bus: No such file or directory`).
    pub(crate) fn is_not_found_unit(detail: &str) -> bool {
        let lower = detail.to_ascii_lowercase();
        if lower.contains("connect to bus")
            || lower.contains("connect to user scope bus")
            || lower.contains("dbus_session_bus_address")
        {
            return false;
        }
        lower.contains("does not exist")
            || lower.contains("not-found")
            || lower.contains("not loaded")
    }

    /// Reload the user's systemd manager configuration.
    pub fn daemon_reload() -> Result<(), String> {
        let output = systemctl_output(&["daemon-reload"])?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!("systemctl --user daemon-reload failed: {}", output_detail(&output)))
        }
    }

    /// Enable and immediately start a user unit (timer or service).
    pub fn enable_now(unit: &str) -> Result<(), String> {
        let output = systemctl_output(&["enable", "--now", unit])?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!("systemctl --user enable --now {unit} failed: {}", output_detail(&output)))
        }
    }

    /// Disable and stop a user unit. Idempotent when the unit does not exist.
    pub fn disable_now(unit: &str) -> Result<(), String> {
        let output = systemctl_output(&["disable", "--now", unit])?;
        if output.status.success() {
            return Ok(());
        }
        let detail = output_detail(&output);
        if is_not_found_unit(&detail) {
            return Ok(());
        }
        Err(format!("systemctl --user disable --now {unit} failed: {detail}"))
    }

    /// Restart a user unit immediately.
    pub fn restart_unit(unit: &str) -> Result<(), String> {
        let output = systemctl_output(&["restart", unit])?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!("systemctl --user restart {unit} failed: {}", output_detail(&output)))
        }
    }

    /// Query a user unit's state, returning `Ok(None)` when systemd reports the
    /// unit as `not-found` and `Err(...)` when systemd itself cannot be queried.
    pub fn inspect_unit(unit: &str) -> Result<Option<SystemdUnitInfo>, String> {
        let output = systemctl_output(&[
            "show",
            "--no-pager",
            "--property=LoadState,ActiveState,SubState,UnitFileState,MainPID,ExecMainStatus,NRestarts",
            unit,
        ])?;
        if !output.status.success() {
            let detail = output_detail(&output);
            if is_not_found_unit(&detail) {
                return Ok(None);
            }
            return Err(format!("systemctl --user show {unit} failed: {detail}"));
        }
        let info = parse_systemctl_show(&String::from_utf8_lossy(&output.stdout));
        if info.load_state.as_deref() == Some("not-found") {
            return Ok(None);
        }
        Ok(Some(info))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn calendar_dict_converts_to_systemd_on_calendar_preserving_day_or_weekday() {
            assert_eq!(
                calendar_dict_to_on_calendar(&CalendarDict {
                    hour: Some(9),
                    minute: Some(30),
                    ..Default::default()
                }),
                vec!["*-*-* 09:30:00"]
            );
            assert_eq!(
                calendar_dict_to_on_calendar(&CalendarDict {
                    weekday: Some(1),
                    hour: Some(8),
                    minute: Some(0),
                    ..Default::default()
                }),
                vec!["Mon *-*-* 08:00:00"]
            );
            assert_eq!(
                calendar_dict_to_on_calendar(&CalendarDict {
                    weekday: Some(7),
                    hour: Some(0),
                    minute: Some(15),
                    ..Default::default()
                }),
                vec!["Sun *-*-* 00:15:00"]
            );
            assert_eq!(
                calendar_dict_to_on_calendar(&CalendarDict {
                    month: Some(3),
                    day: Some(1),
                    weekday: Some(5),
                    hour: Some(10),
                    minute: Some(0),
                }),
                vec!["*-03-01 10:00:00", "Fri *-03-* 10:00:00"]
            );
        }

        #[test]
        fn service_and_timer_units_escape_special_characters_and_set_kill_mode() {
            let service = render_service_unit(&ServiceUnitSpec {
                description: "Tempest scheduled work: daily".into(),
                service_type: "oneshot",
                program_arguments: vec![
                    "/home/user/.local/bin/tempest".into(),
                    "schedule".into(),
                    "run".into(),
                    "daily".into(),
                    "--scheduled".into(),
                ],
                environment_variables: BTreeMap::from([(
                    "TEMPEST_CONFIG_DIR".into(),
                    "/tmp/100% $dir \"quoted\"".into(),
                )]),
                log_path: Some(PathBuf::from("/tmp/100%/daily.log")),
                restart_on_failure: false,
                wanted_by: None,
                keep_descendants: true,
            })
            .unwrap();
            assert!(service.contains("Type=oneshot\n"));
            assert!(service.contains("KillMode=process\n"));
            assert!(service.contains(
                "ExecStart=\"/home/user/.local/bin/tempest\" \"schedule\" \"run\" \"daily\" \"--scheduled\"\n"
            ));
            assert!(
                service.contains(
                    "Environment=\"TEMPEST_CONFIG_DIR=/tmp/100%% $$dir \\\"quoted\\\"\"\n"
                )
            );
            assert!(service.contains("StandardOutput=append:/tmp/100%%/daily.log\n"));
            assert!(service.contains("StandardError=append:/tmp/100%%/daily.log\n"));

            let bad = render_service_unit(&ServiceUnitSpec {
                description: "ok".into(),
                service_type: "oneshot",
                program_arguments: vec!["/bin/true\nExecStart=/bin/evil".into()],
                environment_variables: BTreeMap::new(),
                log_path: None,
                restart_on_failure: false,
                wanted_by: None,
                keep_descendants: false,
            });
            assert!(bad.is_err());
        }

        #[test]
        fn bus_connection_errors_are_never_classified_as_missing_units() {
            assert!(!is_not_found_unit("Failed to connect to bus: No such file or directory"));
            assert!(!is_not_found_unit(
                "Failed to connect to user scope bus via local transport: $DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not defined"
            ));
            assert!(is_not_found_unit("Unit foo.timer does not exist."));
            assert!(is_not_found_unit("Unit foo.timer not loaded."));
            assert!(is_not_found_unit(
                "Failed to disable unit: Unit file com.tempest.app.schedule.dbus-check.timer does not exist."
            ));
        }

        #[test]
        fn parse_systemctl_show_reads_properties() {
            let raw = "\
LoadState=loaded
ActiveState=active
SubState=running
UnitFileState=enabled
MainPID=4242
ExecMainStatus=0
NRestarts=2
";
            let info = parse_systemctl_show(raw);
            assert!(info.is_loaded());
            assert!(info.is_enabled_or_active());
            let job = info.to_launchd_job();
            assert_eq!(job.state.as_deref(), Some("running"));
            assert_eq!(job.pid, Some(4242));
            assert_eq!(job.runs, Some(2));
            assert_eq!(job.last_exit.as_deref(), Some("0"));
        }
    }
}
