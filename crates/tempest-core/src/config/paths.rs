//! Where Tempest keeps its files.

use std::path::{Path, PathBuf};

/// Directory name under `~/.config` while tempest3 is developed alongside
/// tempest2, so a development run cannot touch the real installation's
/// config, sessions or daemons. Becomes `tempest` at cutover (Phase 10).
pub const DEFAULT_DIR_NAME: &str = "tempest3-dev";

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
            None => Self::new(home_dir().join(".config").join(DEFAULT_DIR_NAME)),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

paths! {
    config_file => "config.json";
    repos_file => "repos.json";
    repo_settings_file => "repo-settings.json";
    bookmarks_dir => "bookmarks";
    session_state_file => "session-state.json";
    ccusage_state_file => "ccusage-state.json";
    subscription_usage_file => "subscription-usage.json";
    history_cache_file => "history-cache.json";
    pi_history_cache_file => "pi-history-cache.json";
    codex_history_cache_file => "codex-history-cache.json";
    antigravity_history_cache_file => "antigravity-history-cache.json";
    hook_socket => "hook.sock";
    pr_channel_socket => "pr-channel.sock";
    webpage_previews_dir => "webpage-previews";
    mermaid_diagrams_dir => "mermaid-diagrams";
    markdown_previews_dir => "markdown-previews";
    /// Managed language servers.
    lsp_install_dir => "lsp";
    perf_log_file => "perf", "backend.jsonl";
    scrollback_dir => "scrollback";
}

/// The user's home directory.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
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
            paths.perf_log_file(),
        ] {
            assert!(path.starts_with("/data/tempest"), "{path:?}");
        }
        assert_eq!(
            paths.perf_log_file(),
            Path::new("/data/tempest/perf/backend.jsonl")
        );
    }
}
