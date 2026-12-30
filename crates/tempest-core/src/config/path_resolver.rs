//! Finding the external programs Tempest drives (`git`, `jj`, `gh`, the agents).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::home_dir;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ResolveError {
    #[error("Configured path '{0}' is not executable")]
    NotExecutable(String),
    #[error("'{0}' not found in PATH")]
    NotFound(String),
    #[error("{0}")]
    Unsupported(String),
    /// The agent would, or might, run without its permission checks, and
    /// whoever asked for it does not allow that.
    #[error("{0}")]
    Bypass(String),
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Append the places tools are commonly installed that a login shell may not list.
fn with_additional_paths(mut path: String, home: &Path) -> String {
    let additional = [
        home.join(".local/bin"),
        home.join(".cargo/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    for dir in additional {
        let dir = dir.to_string_lossy().into_owned();
        if !path.split(':').any(|existing| existing == dir) {
            path.push(':');
            path.push_str(&dir);
        }
    }
    path
}

fn capture_login_shell_path() -> String {
    let fallback = std::env::var("PATH")
        .ok()
        .filter(|path| !path.trim().is_empty())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_owned());
    // A login shell runs the user's start-up files, which can take as long
    // as they like, or wait for something. The first caller may be the
    // main thread: it is given a few seconds, then the usual places.
    // A shell that reads POSIX syntax: fish, say, would print its PATH
    // as a list.
    let shell = crate::shell::login_shell().to_owned();
    let command = [shell, "-l".to_owned(), "-c".to_owned(), "echo $PATH".to_owned()];
    let captured = crate::process::run_with_timeout(
        &command,
        None,
        None,
        None,
        std::time::Duration::from_secs(5),
    )
    .filter(|ran| !ran.timed_out && ran.exit_code == Some(0))
    // Start-up files may print things of their own first.
    .and_then(|ran| ran.stdout.lines().last().map(|line| line.trim().to_owned()))
    .filter(|path| !path.is_empty());
    with_additional_paths(captured.unwrap_or(fallback), &home_dir())
}

/// The login shell's `PATH` plus common install locations. A GUI app does not
/// inherit the shell's `PATH`, so this is captured once, on first use.
pub fn resolved_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(capture_login_shell_path)
}

/// Default macOS app bundle location for `omlx-cli`.
pub const OMLX_APP_CLI_PATH: &str = "/Applications/oMLX.app/Contents/MacOS/omlx-cli";

/// Locates binaries on a search path.
#[derive(Clone, Debug)]
pub struct PathResolver {
    search_path: String,
    /// Fallback absolute paths (such as macOS `.app` bundle CLIs) checked only
    /// by the default resolver, never by synthetic test search paths.
    omlx_fallbacks: Vec<PathBuf>,
}

impl Default for PathResolver {
    fn default() -> Self {
        let home = home_dir();
        Self {
            search_path: resolved_path().to_owned(),
            omlx_fallbacks: vec![
                home.join(".omlx/bin/omlx"),
                PathBuf::from(OMLX_APP_CLI_PATH),
                home.join("Applications/oMLX.app/Contents/MacOS/omlx-cli"),
            ],
        }
    }
}

impl PathResolver {
    pub fn with_search_path(search_path: impl Into<String>) -> Self {
        Self { search_path: search_path.into(), omlx_fallbacks: Vec::new() }
    }

    /// The `PATH` this resolver searches, for handing to child processes.
    pub fn search_path(&self) -> &str {
        &self.search_path
    }

    /// The path to `binary`: the configured path if one is given (it must be
    /// executable), otherwise the first match on the search path.
    pub fn resolve(&self, binary: &str, configured: Option<&str>) -> Result<PathBuf, ResolveError> {
        if let Some(configured) = configured.filter(|path| !path.is_empty()) {
            return if is_executable(Path::new(configured)) {
                Ok(PathBuf::from(configured))
            } else {
                Err(ResolveError::NotExecutable(configured.to_owned()))
            };
        }
        self.search_path
            .split(':')
            .filter(|dir| !dir.is_empty())
            .map(|dir| Path::new(dir).join(binary))
            .find(|candidate| is_executable(candidate))
            .ok_or_else(|| ResolveError::NotFound(binary.to_owned()))
    }

    /// Find `omlx-cli` (or `omlx`): the configured path if one is given,
    /// otherwise `omlx-cli` or `omlx` on the search path, otherwise standard
    /// macOS install locations (`~/.omlx/bin/omlx`, `/Applications/oMLX.app/...`).
    pub fn resolve_omlx(&self, configured: Option<&str>) -> Result<PathBuf, ResolveError> {
        if let Some(configured) = configured.map(str::trim).filter(|path| !path.is_empty()) {
            return if is_executable(Path::new(configured)) {
                Ok(PathBuf::from(configured))
            } else {
                Err(ResolveError::NotExecutable(configured.to_owned()))
            };
        }
        for name in ["omlx-cli", "omlx"] {
            if let Ok(found) = self.resolve(name, None) {
                return Ok(found);
            }
        }
        for fallback in &self.omlx_fallbacks {
            if is_executable(fallback) {
                return Ok(fallback.clone());
            }
        }
        Err(ResolveError::NotFound("omlx-cli".to_owned()))
    }
}

/// For tests whose agents are stand-ins in `bin`: a search path of `bin`
/// and a directory beside it holding links to only `tools` and the everyday
/// utilities stand-in scripts use, found on this process's `PATH`. A system
/// directory such as `/usr/bin` may hold the real `claude` or `codex` (as
/// Linux packages install them), which a test must never run.
#[cfg(test)]
pub(crate) fn stand_in_search_path(bin: &Path, tools: &[&str]) -> String {
    const EVERYDAY: &[&str] = &[
        "sh", "bash", "cat", "printf", "echo", "env", "sed", "grep", "head", "tail", "tr", "wc",
        "cut", "sort", "awk", "sleep", "mkdir", "rm", "cp", "mv", "touch", "ls", "chmod",
        "dirname", "basename", "mktemp", "date", "tee", "test", "true", "false",
    ];
    let tools_dir = bin.with_file_name("tools");
    std::fs::create_dir_all(&tools_dir).unwrap();
    let system = PathResolver::with_search_path(std::env::var("PATH").unwrap_or_default());
    for tool in EVERYDAY.iter().chain(tools) {
        if let Ok(found) = system.resolve(tool, None) {
            let _ = std::os::unix::fs::symlink(found, tools_dir.join(tool));
        }
    }
    format!("{}:{}", bin.display(), tools_dir.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn executable(dir: &Path, name: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn finds_the_first_executable_on_the_path() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        executable(first.path(), "tool", 0o644);
        let expected = executable(second.path(), "tool", 0o755);
        let resolver = PathResolver::with_search_path(format!(
            "{}:{}",
            first.path().display(),
            second.path().display()
        ));
        assert_eq!(resolver.resolve("tool", None), Ok(expected));
        assert_eq!(
            resolver.resolve("missing", None),
            Err(ResolveError::NotFound("missing".into()))
        );
    }

    #[test]
    fn a_configured_path_must_be_executable() {
        let dir = tempfile::tempdir().unwrap();
        let good = executable(dir.path(), "good", 0o755);
        let bad = executable(dir.path(), "bad", 0o644);
        let resolver = PathResolver::with_search_path("");
        assert_eq!(resolver.resolve("x", good.to_str()), Ok(good.clone()));
        assert_eq!(
            resolver.resolve("x", bad.to_str()),
            Err(ResolveError::NotExecutable(bad.to_string_lossy().into_owned()))
        );
    }

    #[test]
    fn additional_paths_are_appended_once() {
        let path =
            with_additional_paths("/usr/bin:/opt/homebrew/bin".into(), Path::new("/Users/me"));
        assert_eq!(
            path,
            "/usr/bin:/opt/homebrew/bin:/Users/me/.local/bin:/Users/me/.cargo/bin:/usr/local/bin"
        );
    }

    #[test]
    fn resolve_omlx_prefers_configured_then_omlx_cli_then_omlx() {
        let dir = tempfile::tempdir().unwrap();
        let omlx = executable(dir.path(), "omlx", 0o755);
        let resolver = PathResolver::with_search_path(dir.path().to_string_lossy());
        assert_eq!(resolver.resolve_omlx(None), Ok(omlx));

        let omlx_cli = executable(dir.path(), "omlx-cli", 0o755);
        assert_eq!(resolver.resolve_omlx(None), Ok(omlx_cli));

        let custom = executable(dir.path(), "custom-omlx", 0o755);
        let non_exec = executable(dir.path(), "non-exec", 0o644);
        assert_eq!(resolver.resolve_omlx(custom.to_str()), Ok(custom));
        assert_eq!(
            resolver.resolve_omlx(non_exec.to_str()),
            Err(ResolveError::NotExecutable(non_exec.to_string_lossy().into_owned()))
        );

        // Synthetic search paths must stay isolated from any host `/Applications/oMLX.app`.
        let empty = PathResolver::with_search_path("");
        assert_eq!(empty.resolve_omlx(None), Err(ResolveError::NotFound("omlx-cli".into())));
    }
}
