//! Where Tempest keeps its files.

use std::path::{Path, PathBuf};

/// The channel this build belongs to: `stable` when it was bundled for a
/// release (`CHANNEL=stable scripts/bundle.sh` sets `TEMPEST_CHANNEL` for
/// the compiler), `dev` otherwise. All the binaries of one build agree.
pub const CHANNEL: &str = match option_env!("TEMPEST_CHANNEL") {
    Some(channel) => channel,
    None => "dev",
};

/// Whether this is a released build, which owns the user's real data.
pub fn is_release() -> bool {
    CHANNEL == "stable"
}

/// The app's identifier: its bundle's on macOS (`scripts/bundle.sh`); on
/// Linux its windows' app id, which the desktop matches to a `.desktop`
/// file of the same name for the icon and name it shows.
pub fn app_id() -> &'static str {
    if is_release() { "com.tempest.app" } else { "com.tempest.app.dev" }
}

/// The app's name as the desktop shows it.
pub fn app_name() -> &'static str {
    if is_release() { "Tempest" } else { "Tempest Dev" }
}

/// Directory name under `~/.config`. A released build uses `tempest`, the
/// directory every Tempest before it used; a development build keeps to
/// its own so that it cannot touch the real installation's config,
/// sessions or daemons.
pub fn default_dir_name() -> &'static str {
    if is_release() { "tempest" } else { "tempest3-dev" }
}

/// Environment variable that moves the whole data directory.
pub const CONFIG_DIR_ENV: &str = "TEMPEST_CONFIG_DIR";

/// The Tempest data directory and the well-known files inside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    root: PathBuf,
}

macro_rules! paths {
    ($($(#[$doc:meta])* $name:ident => $($part:literal),+;)*) => {
        impl Paths {
            $($(#[$doc])* pub fn $name(&self) -> PathBuf {
                let mut path = self.root.clone();
                $(path.push($part);)+
                path
            })*
        }
    };
}

impl Paths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$TEMPEST_CONFIG_DIR`, or the default directory under `~/.config`.
    pub fn from_env() -> Self {
        match std::env::var_os(CONFIG_DIR_ENV).filter(|dir| !dir.is_empty()) {
            Some(dir) => Self::new(dir),
            None => Self::new(home_dir().join(".config").join(default_dir_name())),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Unix domain socket for agent-to-browser RPC (`browser.sock`, `0600`).
    ///
    /// macOS limits `sockaddr_un.sun_path` to 104 bytes. When `<root>/browser.sock`
    /// exceeds 96 bytes (common in scratch test directories), falls back to a
    /// deterministic per-user directory under `/tmp/tempest-b-<uid>/<hash>.sock`.
    pub fn browser_socket(&self) -> PathBuf {
        self.bounded_socket("browser.sock", "b")
    }

    /// Unix domain socket for the PR review comment channel (`pr-channel.sock`, `0600`).
    ///
    /// Falls back to `/tmp/tempest-p-<uid>/<hash>.sock` when `<root>/pr-channel.sock`
    /// exceeds 96 bytes so `sockaddr_un.sun_path` fits on macOS even in deep test paths.
    pub fn pr_channel_socket(&self) -> PathBuf {
        self.bounded_socket("pr-channel.sock", "p")
    }

    /// Unix domain socket for agents' computer use (`computer.sock`, `0600`),
    /// there only while the user has it on (`docs/computer-use.md`).
    pub fn computer_socket(&self) -> PathBuf {
        self.bounded_socket("computer.sock", "c")
    }

    fn bounded_socket(&self, filename: &str, tag: &str) -> PathBuf {
        let direct = self.root.join(filename);
        if direct.as_os_str().len() <= 96 {
            return direct;
        }
        let canonical = std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let hash = fnv1a_64(canonical.to_string_lossy().as_bytes());
        #[cfg(unix)]
        let uid = unsafe { libc::geteuid() };
        #[cfg(not(unix))]
        let uid = 0u32;
        PathBuf::from(format!("/tmp/tempest-{tag}-{uid}/{hash:016x}.sock"))
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

paths! {
    config_file => "config.json";
    repos_file => "repos.json";
    /// The titles worktrees have been given, by path.
    worktree_titles_file => "worktree-titles.json";
    repo_settings_file => "repo-settings.json";
    bookmarks_dir => "bookmarks";
    session_state_file => "session-state.json";
    /// Links from worktree paths to the issues they were started from.
    issue_links_file => "issue-links.json";
    /// Links from worktree paths to the pull requests they were checked out from.
    pr_checkouts_file => "pr-checkouts.json";
    ccusage_state_file => "ccusage-state.json";
    subscription_usage_file => "subscription-usage.json";
    history_cache_file => "history-cache.json";
    pi_history_cache_file => "pi-history-cache.json";
    codex_history_cache_file => "codex-history-cache.json";
    antigravity_history_cache_file => "antigravity-history-cache.json";
    vibe_history_cache_file => "vibe-history-cache.json";
    hook_socket => "hook.sock";
    webpage_previews_dir => "webpage-previews";
    /// Screenshots and full captures of what was picked in a browser pane.
    browser_captures_dir => "browser-captures";
    mermaid_diagrams_dir => "mermaid-diagrams";
    markdown_previews_dir => "markdown-previews";
    /// Managed language servers.
    lsp_install_dir => "lsp";
    perf_log_file => "perf", "backend.jsonl";
    scrollback_dir => "scrollback";
    /// Pending and sent local diff review comments, keyed by worktree.
    diff_comments_file => "diff-comments.json";
    /// Persistent per-PR review state (viewed hunk hashes, interdiff snapshots).
    review_state_dir => "review-state";
    /// Which agent session PR Review started for each pull request.
    review_sessions_file => "review-sessions.json";
    /// Coding-agent sessions launched through oMLX, so Chat History resumes them through oMLX.
    omlx_sessions_file => "omlx-sessions.json";
    /// Cached verified PR understanding guides keyed by commit range.
    review_cache_dir => "review-cache";
    /// Cached PR Triage classifications keyed by commit and triage setup hash.
    pr_triage_cache_dir => "pr-triage-cache";
    /// Local-only opt-in statistics for PR Review and Change Review.
    review_telemetry_file => "review-telemetry.jsonl";
    /// Local-only opt-in shadow trial metrics for Change Review second opinion.
    change_review_second_opinion_file => "change-review-second-opinion.jsonl";
    /// Redacted review-statistics bundles exported for sharing or Tempest sessions.
    review_telemetry_exports_dir => "review-stats-exports";
    /// Reverse patches saved before discarding hunks or lines in the Git view.
    discard_backups_dir => "discard-backups";
    /// Original file snapshots saved before Replace in Files for one-click Undo.
    replace_backups_dir => "replace-backups";
    /// Multi-agent fan-out runs.
    fan_out_runs_file => "fan-out-runs.json";
    /// Scheduled Work definitions (Tempest 3's own file, separate from tempest2).
    schedules_file => "schedules.json";
    /// Scheduled Work runtime directory (history, locks, launchd logs).
    schedules_dir => "schedules";
    schedule_history_file => "schedules", "history.jsonl";
    schedule_locks_dir => "schedules", "locks";
    schedule_logs_dir => "schedules", "logs";
}

/// The user's home directory.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_path_is_under_the_root() {
        let paths = Paths::new("/data/tempest");
        for path in [
            paths.config_file(),
            paths.repos_file(),
            paths.repo_settings_file(),
            paths.bookmarks_dir(),
            paths.session_state_file(),
            paths.ccusage_state_file(),
            paths.subscription_usage_file(),
            paths.history_cache_file(),
            paths.hook_socket(),
            paths.pr_channel_socket(),
            paths.webpage_previews_dir(),
            paths.browser_captures_dir(),
            paths.perf_log_file(),
            paths.change_review_second_opinion_file(),
        ] {
            assert!(path.starts_with("/data/tempest"), "{path:?}");
        }
        assert_eq!(paths.perf_log_file(), Path::new("/data/tempest/perf/backend.jsonl"));
        assert_eq!(paths.browser_socket(), Path::new("/data/tempest/browser.sock"));
    }

    #[test]
    fn browser_socket_falls_back_when_root_is_long() {
        let long = "/tmp/".to_owned() + &"a".repeat(110);
        let paths = Paths::new(&long);
        let sock = paths.browser_socket();
        assert!(sock.as_os_str().len() <= 96, "fallback socket too long: {sock:?}");
        assert_eq!(sock, Paths::new(&long).browser_socket());
        assert_ne!(sock, Paths::new(format!("{long}-other")).browser_socket());
    }

    #[test]
    fn pr_channel_socket_falls_back_when_root_is_long() {
        let long = "/tmp/".to_owned() + &"a".repeat(110);
        let paths = Paths::new(&long);
        let sock = paths.pr_channel_socket();
        assert!(sock.as_os_str().len() <= 96, "fallback socket too long: {sock:?}");
        assert_eq!(sock, Paths::new(&long).pr_channel_socket());
        assert_ne!(sock, Paths::new(format!("{long}-other")).pr_channel_socket());
        assert_ne!(sock, paths.browser_socket());
    }
}
