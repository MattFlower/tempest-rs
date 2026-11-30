//! Launching coding agents: the command line for each, and the settings
//! that make them report to Tempest through `tempest-hook`.
//!
//! Only Claude is ported so far. Its integration is a `--settings` file
//! whose hooks run the helper; nothing is written to the user's own Claude
//! configuration.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{AppConfig, PathResolver, Paths, ResolveError, home_dir, write_atomic};

/// A command ready to run in a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCommand {
    pub command: Vec<String>,
    /// Whether the agent will report its activity through hooks.
    pub hooks_active: bool,
}

/// POSIX single-quote a string so a shell takes it as one word.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Quote only if the shell would otherwise reinterpret it.
fn shell_escape_if_needed(text: &str) -> String {
    let safe = !text.is_empty()
        && text.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe { text.to_owned() } else { shell_quote(text) }
}

/// Run a command through the user's login shell, so their profile is
/// sourced, replacing the shell with the program.
fn through_login_shell(parts: &[String]) -> Vec<String> {
    let quoted: Vec<String> = parts.iter().map(|part| shell_quote(part)).collect();
    vec!["/bin/zsh".to_owned(), "-lic".to_owned(), format!("exec {}", quoted.join(" "))]
}

/// The Claude settings that route its hook events to `tempest-hook`.
pub fn claude_hook_settings(hook_binary: &Path) -> Value {
    let binary = shell_escape_if_needed(&hook_binary.to_string_lossy());
    let entry = |event: &str, matcher: &str| json!({ "matcher": matcher, "hooks": [{ "type": "command", "command": format!("{binary} {event} claude") }] });
    json!({
        "hooks": {
            "SessionStart": [entry("session_start", "")],
            "SessionEnd": [entry("session_end", "")],
            "UserPromptSubmit": [entry("user_prompt", "")],
            "PreToolUse": [entry("pre_tool_use", "")],
            "Stop": [entry("stop", "")],
            "Notification": [
                entry("idle_prompt", "idle_prompt"),
                entry("permission_prompt", "permission_prompt"),
            ],
            "PermissionRequest": [entry("permission_request", "")],
        }
    })
}

/// Write settings to a file named after their contents, so identical
/// settings share one file. Returns its path.
fn write_settings_file(paths: &Paths, settings: &Value) -> std::io::Result<PathBuf> {
    let text = serde_json::to_string_pretty(settings).expect("settings serialize");
    let digest = Sha256::digest(text.as_bytes());
    let hash: String = digest.iter().take(6).map(|byte| format!("{byte:02x}")).collect();
    let path = paths.root().join(format!("settings-{hash}.json"));
    if !path.exists() {
        write_atomic(&path, text.as_bytes())?;
    }
    Ok(path)
}

/// Whether Claude still has a session, so `--resume` will not fail.
pub fn claude_session_exists(session_id: &str, workspace_path: &str) -> bool {
    claude_session_exists_in(&home_dir().join(".claude/projects"), session_id, workspace_path)
}

fn claude_session_exists_in(projects: &Path, session_id: &str, workspace_path: &str) -> bool {
    let file = format!("{session_id}.jsonl");
    // Claude names a project's directory after its path, with `/` as `-`.
    if projects.join(workspace_path.replace('/', "-")).join(&file).is_file() {
        return true;
    }
    // The workspace may have been renamed since; look in every project.
    std::fs::read_dir(projects)
        .map(|entries| entries.flatten().any(|entry| entry.path().join(&file).is_file()))
        .unwrap_or(false)
}

#[derive(Clone, Debug, Default)]
pub struct ClaudeParams {
    pub workspace_path: String,
    /// Continue a session: the one named by `session_id`, or the most recent.
    pub resume: bool,
    pub session_id: Option<String>,
    pub plan_mode: bool,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Builds agent command lines from the user's settings.
pub struct AgentLauncher<'a> {
    pub config: &'a AppConfig,
    pub resolver: &'a PathResolver,
    pub paths: &'a Paths,
    /// The `tempest-hook` binary. Without it agents run with no hooks, so
    /// Tempest cannot show what they are doing.
    pub hook_binary: Option<&'a Path>,
}

impl AgentLauncher<'_> {
    pub fn claude(&self, params: &ClaudeParams) -> Result<AgentCommand, ResolveError> {
        let claude = self.resolver.resolve("claude", self.config.claude_path.as_deref())?;
        let mut parts = vec![claude.to_string_lossy().into_owned()];

        match (&params.session_id, params.resume) {
            // A session that no longer exists would make `--resume` fail;
            // start afresh instead.
            (Some(id), true) if claude_session_exists(id, &params.workspace_path) => {
                parts.extend(["--resume".to_owned(), id.clone()]);
            }
            (Some(_), true) => {}
            (None, true) => parts.push("-c".to_owned()),
            (_, false) => {}
        }

        let settings = self
            .hook_binary
            .and_then(|hook| write_settings_file(self.paths, &claude_hook_settings(hook)).ok());
        if let Some(settings) = &settings {
            parts.extend(["--settings".to_owned(), settings.to_string_lossy().into_owned()]);
        }
        if params.plan_mode {
            parts.extend(["--permission-mode".to_owned(), "plan".to_owned()]);
        }
        parts.extend(self.config.claude_args.iter().cloned());
        if let Some(model) = &params.model {
            parts.extend(["--model".to_owned(), model.clone()]);
        }
        if let Some(effort) = &params.effort {
            parts.extend(["--effort".to_owned(), effort.clone()]);
        }
        if let Some(prompt) = params.prompt.as_ref().filter(|prompt| !prompt.is_empty()) {
            parts.extend(["--".to_owned(), prompt.clone()]);
        }
        Ok(AgentCommand { command: through_login_shell(&parts), hooks_active: settings.is_some() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        dir: tempfile::TempDir,
        config: AppConfig,
        resolver: PathResolver,
        paths: Paths,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let claude = bin.join("claude");
            std::fs::write(&claude, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                resolver: PathResolver::with_search_path(bin.to_string_lossy()),
                paths: Paths::new(dir.path().join("data")),
                config: AppConfig::default(),
                dir,
            }
        }

        fn launcher<'a>(&'a self, hook: Option<&'a Path>) -> AgentLauncher<'a> {
            AgentLauncher {
                config: &self.config,
                resolver: &self.resolver,
                paths: &self.paths,
                hook_binary: hook,
            }
        }

        fn claude_path(&self) -> String {
            self.dir.path().join("bin/claude").to_string_lossy().into_owned()
        }
    }

    /// The command line as the login shell will see it.
    fn shell_line(command: &AgentCommand) -> &str {
        assert_eq!(&command.command[..2], ["/bin/zsh", "-lic"]);
        &command.command[2]
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("it's here"), "'it'\\''s here'");
        assert_eq!(
            shell_escape_if_needed("/usr/local/bin/tempest-hook"),
            "/usr/local/bin/tempest-hook"
        );
        assert_eq!(shell_escape_if_needed("/Apps/My Tempest/hook"), "'/Apps/My Tempest/hook'");
    }

    #[test]
    fn a_plain_launch_uses_the_configured_arguments() {
        let fixture = Fixture::new();
        let command = fixture.launcher(None).claude(&ClaudeParams::default()).unwrap();
        assert_eq!(
            shell_line(&command),
            format!("exec '{}' '--dangerously-skip-permissions'", fixture.claude_path())
        );
        assert!(!command.hooks_active);
    }

    #[test]
    fn hooks_go_in_a_settings_file_named_after_its_contents() {
        let fixture = Fixture::new();
        let hook = Path::new("/opt/tempest/tempest-hook");
        let command = fixture.launcher(Some(hook)).claude(&ClaudeParams::default()).unwrap();
        assert!(command.hooks_active);
        let line = shell_line(&command);
        let settings_path =
            line.split("'--settings' '").nth(1).unwrap().split('\'').next().unwrap();
        assert!(settings_path.starts_with(fixture.paths.root().to_str().unwrap()));

        let settings: Value =
            serde_json::from_slice(&std::fs::read(settings_path).unwrap()).unwrap();
        let hooks = &settings["hooks"];
        assert_eq!(
            hooks["Stop"][0]["hooks"][0]["command"],
            "/opt/tempest/tempest-hook stop claude"
        );
        assert_eq!(
            hooks["UserPromptSubmit"][0]["hooks"][0]["command"],
            "/opt/tempest/tempest-hook user_prompt claude"
        );
        assert_eq!(hooks["Notification"][1]["matcher"], "permission_prompt");
        assert_eq!(hooks.as_object().unwrap().len(), 7);

        // The same settings again reuse the file.
        let again = fixture.launcher(Some(hook)).claude(&ClaudeParams::default()).unwrap();
        assert_eq!(again, command);
        let files = std::fs::read_dir(fixture.paths.root()).unwrap().count();
        assert_eq!(files, 1);
    }

    #[test]
    fn options_follow_the_configured_arguments_and_the_prompt_comes_last() {
        let mut fixture = Fixture::new();
        fixture.config.claude_args = vec!["--verbose".into()];
        let params = ClaudeParams {
            plan_mode: true,
            model: Some("opus".into()),
            effort: Some("high".into()),
            prompt: Some("fix the user's bug".into()),
            resume: true,
            ..Default::default()
        };
        let command = fixture.launcher(None).claude(&params).unwrap();
        assert_eq!(
            shell_line(&command),
            format!(
                "exec '{}' '-c' '--permission-mode' 'plan' '--verbose' '--model' 'opus' '--effort' 'high' '--' 'fix the user'\\''s bug'",
                fixture.claude_path()
            )
        );
    }

    #[test]
    fn a_session_is_resumed_only_if_it_still_exists() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path();
        std::fs::create_dir_all(projects.join("-ws-app")).unwrap();
        std::fs::write(projects.join("-ws-app/here.jsonl"), "").unwrap();
        std::fs::create_dir_all(projects.join("-ws-renamed")).unwrap();
        std::fs::write(projects.join("-ws-renamed/moved.jsonl"), "").unwrap();

        assert!(claude_session_exists_in(projects, "here", "/ws/app"));
        assert!(
            claude_session_exists_in(projects, "moved", "/ws/app"),
            "found under another project"
        );
        assert!(!claude_session_exists_in(projects, "gone", "/ws/app"));
        assert!(!claude_session_exists_in(&projects.join("missing"), "here", "/ws/app"));

        // A session that is gone is not passed to --resume.
        let fixture = Fixture::new();
        let params = ClaudeParams {
            resume: true,
            session_id: Some("certainly-not-a-session".into()),
            ..Default::default()
        };
        let command = fixture.launcher(None).claude(&params).unwrap();
        assert!(!shell_line(&command).contains("--resume"));
    }

    #[test]
    fn a_missing_binary_is_an_error() {
        let fixture = Fixture::new();
        let nowhere = PathResolver::with_search_path("");
        let launcher = AgentLauncher { resolver: &nowhere, ..fixture.launcher(None) };
        assert_eq!(
            launcher.claude(&ClaudeParams::default()),
            Err(ResolveError::NotFound("claude".into()))
        );
    }
}
