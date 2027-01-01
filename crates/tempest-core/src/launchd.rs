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
use std::time::{Duration, Instant};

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
    /// How its last start went: `running`, `exited`, `spawn failed`.
    pub job_state: Option<String>,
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
            "job state" => job.job_state = Some(value),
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

/// How long `launchctl kickstart` may take. It waits for the job to start,
/// which for one that cannot is for ever.
const KICKSTART_WITHIN: Duration = Duration::from_secs(15);

/// Stop the job and start it again at once (`launchctl kickstart -k`),
/// which runs whatever binary is in the bundle now.
pub fn restart_job(label: &str) -> Result<(), String> {
    let mut child = Command::new("/bin/launchctl")
        .args(["kickstart", "-k", &format!("{}/{label}", gui_domain())])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let started = Instant::now();
    while child.try_wait().map_err(|error| error.to_string())?.is_none() {
        if started.elapsed() > KICKSTART_WITHIN {
            let _ = child.kill();
            let _ = child.wait();
            return Err("launchd did not start it".to_owned());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().map_err(|error| error.to_string())?;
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
