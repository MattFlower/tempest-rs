//! `repo-settings.json`: per-repository settings, keyed by repository path.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    EditorSaveActionsConfig, FormattingConfig, Paths, normalize_editor_save_actions,
    normalize_formatting, read_json, to_pretty_json, write_atomic,
};
use crate::types::{AgentKind, ScriptOutputBehavior, ScriptRunMode};

/// A tracker Tempest can take a repository's tickets from. ptrack is
/// self-hosted and answers Linear's GraphQL API, so the two share the shape of
/// their settings and most of their code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueTracker {
    #[default]
    Linear,
    Ptrack,
}

impl IssueTracker {
    pub const ALL: [Self; 2] = [Self::Linear, Self::Ptrack];

    /// What it is called, to people.
    pub fn name(self) -> &'static str {
        match self {
            Self::Linear => "Linear",
            Self::Ptrack => "ptrack",
        }
    }

    /// Its key on disk, and the prefix that names it in `ptrack:TEM-9`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Ptrack => "ptrack",
        }
    }
}

impl std::fmt::Display for IssueTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Something kept for each tracker, by tracker: `kept[tracker]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PerTracker<T> {
    pub linear: T,
    pub ptrack: T,
}

impl<T> std::ops::Index<IssueTracker> for PerTracker<T> {
    type Output = T;

    fn index(&self, tracker: IssueTracker) -> &T {
        match tracker {
            IssueTracker::Linear => &self.linear,
            IssueTracker::Ptrack => &self.ptrack,
        }
    }
}

impl<T> std::ops::IndexMut<IssueTracker> for PerTracker<T> {
    fn index_mut(&mut self, tracker: IssueTracker) -> &mut T {
        match tracker {
            IssueTracker::Linear => &mut self.linear,
            IssueTracker::Ptrack => &mut self.ptrack,
        }
    }
}

/// Which tickets automatic pickup considers for a repository.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinearTicketScope {
    /// Any ticket matching the repository's filters.
    #[default]
    Any,
    /// Unassigned tickets or tickets assigned to the signed-in person.
    UnassignedOrMine,
    /// Only tickets assigned to the signed-in person.
    AssignedToMe,
}

impl LinearTicketScope {
    pub const ALL: [Self; 3] = [Self::Any, Self::UnassignedOrMine, Self::AssignedToMe];

    pub fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::UnassignedOrMine => "Unassigned or mine",
            Self::AssignedToMe => "Assigned to me",
        }
    }
}

/// Per-repository workflow status mapping and automatic ticket pickup, for
/// Linear or for ptrack (a repository keeps one of these for each).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinearRepoConfig {
    /// Continually pick up "Available" tickets up to `max_concurrent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_pickup: Option<bool>,
    /// Maximum number of active ticket worktrees for this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<usize>,
    /// Team key (e.g. `TEM`) to restrict automatic pickup to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_key: Option<String>,
    /// Optional label name required for automatic pickup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Whose tickets automatic pickup considers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<LinearTicketScope>,
    /// Workflow state name for tickets eligible for automatic pickup (default: `"Todo"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_status: Option<String>,
    /// Workflow state name set when a worktree is created (default: `"In Progress"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_progress_status: Option<String>,
    /// Workflow state name set when a worktree is archived (default: `"Done"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_status: Option<String>,
    /// Transition the ticket to `in_progress_status` when a worktree is created (default: `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_to_in_progress: Option<bool>,
    /// Transition the ticket to `done_status` when its worktree is archived (default: `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_to_done: Option<bool>,
    /// Agent to launch for automatically picked-up tickets (`None` uses Tempest's default agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentKind>,
    /// Ask the agent to push its branch and open a pull request once its work is complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_pr: Option<bool>,
    /// Extra instructions appended to the prompt of automatically picked-up tickets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_prompt: Option<String>,
}

impl LinearRepoConfig {
    pub const DEFAULT_AVAILABLE_STATUS: &'static str = "Todo";
    pub const DEFAULT_IN_PROGRESS_STATUS: &'static str = "In Progress";
    pub const DEFAULT_DONE_STATUS: &'static str = "Done";
    pub const DEFAULT_MAX_CONCURRENT: usize = 1;
    pub const MAX_CONCURRENT_CAP: usize = 10;

    pub fn is_auto_pickup_enabled(&self) -> bool {
        self.auto_pickup == Some(true)
    }

    /// Whether automatic ticket pickup has been configured for this
    /// repository: currently enabled, explicitly disabled after setup, or
    /// carrying auto-pickup-only options from an earlier configuration.
    pub fn is_auto_pickup_configured(&self) -> bool {
        self.auto_pickup.is_some()
            || self.max_concurrent.is_some()
            || self.effective_label().is_some()
            || self.scope.is_some()
            || self.available_status.as_deref().is_some_and(|s| !s.trim().is_empty())
            || self.agent.is_some()
            || self.should_request_pr()
            || self.extra_prompt.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    pub fn effective_max_concurrent(&self) -> usize {
        self.max_concurrent
            .unwrap_or(Self::DEFAULT_MAX_CONCURRENT)
            .clamp(1, Self::MAX_CONCURRENT_CAP)
    }

    pub fn effective_team_key(&self) -> Option<&str> {
        self.team_key.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn effective_label(&self) -> Option<&str> {
        self.label.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn effective_scope(&self) -> LinearTicketScope {
        self.scope.unwrap_or_default()
    }

    pub fn effective_available_status(&self) -> &str {
        self.available_status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(Self::DEFAULT_AVAILABLE_STATUS)
    }

    pub fn effective_in_progress_status(&self) -> &str {
        self.in_progress_status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(Self::DEFAULT_IN_PROGRESS_STATUS)
    }

    pub fn effective_done_status(&self) -> &str {
        self.done_status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(Self::DEFAULT_DONE_STATUS)
    }

    pub fn should_move_to_in_progress(&self) -> bool {
        self.move_to_in_progress != Some(false)
    }

    pub fn should_move_to_done(&self) -> bool {
        self.move_to_done != Some(false)
    }

    pub fn should_request_pr(&self) -> bool {
        self.request_pr == Some(true)
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Normalize empty strings and default flags so `repo-settings.json` stays tidy.
    pub fn normalized(mut self) -> Option<Self> {
        let trim_opt =
            |opt: Option<String>| opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        self.team_key = trim_opt(self.team_key).map(|s| s.to_ascii_uppercase());
        self.label = trim_opt(self.label);
        self.available_status = trim_opt(self.available_status);
        self.in_progress_status = trim_opt(self.in_progress_status);
        self.done_status = trim_opt(self.done_status);
        self.extra_prompt = trim_opt(self.extra_prompt);
        self.max_concurrent = self.max_concurrent.map(|n| n.clamp(1, Self::MAX_CONCURRENT_CAP));
        // Preserve `auto_pickup: Some(false)` so the sidebar toggle can tell
        // "configured and disabled" apart from "never configured" (`None`).
        if self.request_pr == Some(false) {
            self.request_pr = None;
        }
        if self.move_to_in_progress == Some(true) {
            self.move_to_in_progress = None;
        }
        if self.move_to_done == Some(true) {
            self.move_to_done = None;
        }
        if self.scope == Some(LinearTicketScope::Any) {
            self.scope = None;
        }
        (!self.is_empty()).then_some(self)
    }

    /// Check for configuration contradictions before saving or polling.
    pub fn validate(&self) -> Result<(), String> {
        if self.is_auto_pickup_enabled()
            && self.should_move_to_in_progress()
            && self.effective_available_status().to_lowercase()
                == self.effective_in_progress_status().to_lowercase()
        {
            return Err(
                "Available and In Progress statuses must be different when automatic pickup moves tickets to In Progress."
                    .to_owned(),
            );
        }
        Ok(())
    }
}

/// Which SSH hosts Tempest may choose by itself for a repository's work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomaticHostsMode {
    /// Every host that takes new worktrees.
    #[default]
    Any,
    /// Only those of them that are named.
    Selected,
    /// None: the work stays on this Mac.
    ThisMac,
}

impl AutomaticHostsMode {
    pub const ALL: [Self; 3] = [Self::Any, Self::Selected, Self::ThisMac];

    pub fn label(self) -> &'static str {
        match self {
            Self::Any => "Any host",
            Self::Selected => "Only selected hosts",
            Self::ThisMac => "This Mac only",
        }
    }
}

/// The SSH hosts automatic placement may use for a repository: for tickets
/// picked up automatically, for worktrees whose place is Automatic, and for the
/// contestants of fan-out runs. It narrows the hosts that take new worktrees
/// (`takesWork` in `hosts.json`) and never adds one. A host asked for by name is
/// used whatever this says.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutomaticHosts {
    pub mode: AutomaticHostsMode,
    /// The hosts selected, by herdr-core's machine name as in `hosts.json`. One
    /// can be out of reach, or removed since.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

impl AutomaticHosts {
    /// Whether automatic placement may use `machine`.
    pub fn allows(&self, machine: &str) -> bool {
        match self.mode {
            AutomaticHostsMode::Any => true,
            AutomaticHostsMode::Selected => self.is_selected(machine),
            AutomaticHostsMode::ThisMac => false,
        }
    }

    pub fn is_selected(&self, machine: &str) -> bool {
        self.hosts.iter().any(|host| host == machine)
    }

    pub fn select(&mut self, machine: &str, selected: bool) {
        self.hosts.retain(|host| host != machine);
        if selected {
            self.hosts.push(machine.to_owned());
        }
    }

    /// As it is saved: nothing for any host, and no names that do not count.
    pub fn normalized(mut self) -> Option<Self> {
        match self.mode {
            AutomaticHostsMode::Any => return None,
            AutomaticHostsMode::Selected => {
                self.hosts.sort();
                self.hosts.dedup();
            }
            AutomaticHostsMode::ThisMac => self.hosts.clear(),
        }
        Some(self)
    }
}

/// A value a custom script asks for before it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptParameter {
    /// Environment variable name, e.g. `BRANCH_NAME`.
    pub name: String,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomScript {
    pub id: String,
    pub name: String,
    /// Inline script text. Empty when `script_path` is used.
    #[serde(default)]
    pub script: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Vec<ScriptParameter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_output: Option<bool>,
    /// Defaults to modal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_mode: Option<ScriptRunMode>,
    /// How the Run pane behaves when this script runs and completes.
    /// Omitted when default (`KeepOpen`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_behavior: Option<ScriptOutputBehavior>,
}

impl CustomScript {
    pub fn effective_output_behavior(&self) -> ScriptOutputBehavior {
        self.output_behavior.unwrap_or_default()
    }
}

type RunModes = Option<BTreeMap<String, ScriptRunMode>>;

/// Settings for one repository.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoSettings {
    /// Runs in a new worktree after it is created.
    #[serde(default)]
    pub prepare_script: String,
    /// Runs in a worktree before it is archived.
    #[serde(default)]
    pub archive_script: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_scripts: Option<Vec<CustomScript>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_package_scripts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_package_scripts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_script_run_mode: RunModes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_maven_scripts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_maven_scripts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maven_script_run_mode: RunModes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_gradle_scripts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_gradle_scripts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gradle_script_run_mode: RunModes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_just_scripts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_just_scripts: Option<Vec<String>>,
    /// No language servers for worktrees of this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_lsp: Option<bool>,
    /// Do not copy `.worktreeinclude` files into new worktrees of this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_worktree_include: Option<bool>,
    /// The SSH hosts automatic placement may use for this repository; any when
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_hosts: Option<AutomaticHosts>,
    /// The tracker this repository's tickets are in: the one automatic pickup
    /// takes them from, and what an ID alone (`TEM-9`) means.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_tracker: Option<IssueTracker>,
    /// Linear status transitions and automatic ticket pickup for this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear: Option<LinearRepoConfig>,
    /// The same for ptrack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ptrack: Option<LinearRepoConfig>,
    /// Overrides merged over the global formatting settings.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub formatting: Option<FormattingConfig>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub editor_save_actions: Option<EditorSaveActionsConfig>,
    /// Keys this version does not interpret, written back as read.
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl RepoSettings {
    /// The tracker chosen for this repository. Settings made for Linear before
    /// there was a choice are one.
    pub fn chosen_tracker(&self) -> Option<IssueTracker> {
        self.issue_tracker.or(self.linear.as_ref().map(|_| IssueTracker::Linear))
    }

    /// The tracker this repository's tickets are in; Linear when none was chosen.
    pub fn tracker(&self) -> IssueTracker {
        self.chosen_tracker().unwrap_or_default()
    }

    /// What is configured for issues in `tracker`. Status moves go by the
    /// tracker an issue is in, whichever one the repository has chosen.
    pub fn tracker_config(&self, tracker: IssueTracker) -> Option<&LinearRepoConfig> {
        match tracker {
            IssueTracker::Linear => self.linear.as_ref(),
            IssueTracker::Ptrack => self.ptrack.as_ref(),
        }
    }

    pub fn tracker_config_mut(&mut self, tracker: IssueTracker) -> &mut Option<LinearRepoConfig> {
        match tracker {
            IssueTracker::Linear => &mut self.linear,
            IssueTracker::Ptrack => &mut self.ptrack,
        }
    }

    /// The settings kept for `tracker`, made if there are none, to change.
    pub fn edit_tracker_config(&mut self, tracker: IssueTracker) -> &mut LinearRepoConfig {
        self.tracker_config_mut(tracker).get_or_insert_with(Default::default)
    }

    /// Choose the tracker this repository's tickets are in. Automatic pickup
    /// is turned off in the other one, whose settings are otherwise kept.
    pub fn choose_tracker(&mut self, tracker: IssueTracker) {
        for other in IssueTracker::ALL.into_iter().filter(|other| *other != tracker) {
            if let Some(config) = self.tracker_config_mut(other)
                && config.is_auto_pickup_enabled()
            {
                config.auto_pickup = Some(false);
            }
        }
        if self.chosen_tracker() != Some(tracker) {
            self.issue_tracker = Some(tracker);
        }
    }

    /// The chosen tracker with its settings, when automatic pickup is on
    /// there. A repository picks up from one tracker, never both: the other's
    /// settings are kept for when it is chosen again.
    pub fn auto_pickup(&self) -> Option<(IssueTracker, &LinearRepoConfig)> {
        let tracker = self.tracker();
        let config = self.tracker_config(tracker)?;
        config.is_auto_pickup_enabled().then_some((tracker, config))
    }

    /// Take what Manage Scripts edits from `from`: the scripts Run Script
    /// offers and how they run. Everything else stays as it is here.
    pub fn take_scripts_from(&mut self, from: &RepoSettings) {
        self.custom_scripts = from.custom_scripts.clone();
        self.disable_package_scripts = from.disable_package_scripts;
        self.hidden_package_scripts = from.hidden_package_scripts.clone();
        self.package_script_run_mode = from.package_script_run_mode.clone();
        self.disable_maven_scripts = from.disable_maven_scripts;
        self.hidden_maven_scripts = from.hidden_maven_scripts.clone();
        self.maven_script_run_mode = from.maven_script_run_mode.clone();
        self.disable_gradle_scripts = from.disable_gradle_scripts;
        self.hidden_gradle_scripts = from.hidden_gradle_scripts.clone();
        self.gradle_script_run_mode = from.gradle_script_run_mode.clone();
        self.disable_just_scripts = from.disable_just_scripts;
        self.hidden_just_scripts = from.hidden_just_scripts.clone();
    }

    /// Take what Repository Settings edits from `from`: the worktree
    /// scripts, worktree setup, SSH hosts, language servers and issue
    /// trackers. Everything else stays as it is here.
    pub fn take_general_from(&mut self, from: &RepoSettings) {
        self.prepare_script = from.prepare_script.clone();
        self.archive_script = from.archive_script.clone();
        self.disable_worktree_include = from.disable_worktree_include;
        self.disable_lsp = from.disable_lsp;
        self.automatic_hosts = from.automatic_hosts.clone();
        self.issue_tracker = from.issue_tracker;
        self.linear = from.linear.clone();
        self.ptrack = from.ptrack.clone();
    }

    /// Read one repository's entry. An entry that cannot be read as a whole
    /// yields `None`; the caller's copy on disk is left alone until it saves.
    fn from_value(raw: &Value) -> Option<RepoSettings> {
        let mut settings: RepoSettings = serde_json::from_value(raw.clone()).ok()?;
        // These two are read leniently, like their global counterparts.
        settings.formatting =
            settings.unknown.remove("formatting").as_ref().and_then(normalize_formatting);
        settings.editor_save_actions = settings
            .unknown
            .remove("editorSaveActions")
            .as_ref()
            .and_then(normalize_editor_save_actions);
        Some(settings)
    }
}

/// Every repository's settings. Entries are kept as raw JSON so that saving
/// one repository cannot damage another's entry, even one this version
/// cannot parse.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RepoSettingsStore {
    entries: Map<String, Value>,
}

impl RepoSettingsStore {
    pub fn load(paths: &Paths) -> Self {
        let entries = match read_json(&paths.repo_settings_file()) {
            Some(Value::Object(entries)) => entries,
            _ => Map::new(),
        };
        Self { entries }
    }

    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        write_atomic(&paths.repo_settings_file(), &to_pretty_json(&self.entries))
    }

    /// Settings for a repository; defaults if it has none or they are unreadable.
    pub fn get(&self, repo_path: &str) -> RepoSettings {
        self.entries.get(repo_path).and_then(RepoSettings::from_value).unwrap_or_default()
    }

    pub fn set(&mut self, repo_path: &str, settings: &RepoSettings) {
        let value = serde_json::to_value(settings).expect("repo settings serialize to JSON");
        self.entries.insert(repo_path.to_owned(), value);
    }

    pub fn remove(&mut self, repo_path: &str) {
        self.entries.remove(repo_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_dialog_takes_only_its_own_settings() {
        let latest = RepoSettings {
            prepare_script: "make deps".into(),
            custom_scripts: Some(vec![]),
            disable_lsp: Some(true),
            ..Default::default()
        };
        let edited = RepoSettings {
            prepare_script: "stale".into(),
            disable_package_scripts: Some(true),
            hidden_maven_scripts: Some(vec!["clean".into()]),
            hidden_just_scripts: Some(vec!["deploy".into()]),
            ..Default::default()
        };

        let mut scripts = latest.clone();
        scripts.take_scripts_from(&edited);
        assert_eq!(scripts.prepare_script, "make deps");
        assert_eq!(scripts.disable_lsp, Some(true));
        assert_eq!(scripts.disable_package_scripts, Some(true));
        assert_eq!(scripts.hidden_maven_scripts, Some(vec!["clean".to_owned()]));
        assert_eq!(scripts.hidden_just_scripts, Some(vec!["deploy".to_owned()]));
        assert_eq!(scripts.custom_scripts, None);

        let mut general = latest.clone();
        general.take_general_from(&edited);
        assert_eq!(general.prepare_script, "stale");
        assert_eq!(general.disable_lsp, None);
        assert_eq!(general.custom_scripts, Some(vec![]));
        assert_eq!(general.disable_package_scripts, None);
    }

    #[test]
    fn reads_a_tempest2_entry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let file = json!({
            "/repo/a": {
                "prepareScript": "bun install",
                "archiveScript": "",
                "customScripts": [{
                    "id": "1", "name": "Deploy", "script": "./deploy.sh",
                    "parameters": [{ "name": "ENV", "displayName": "Environment" }],
                    "runMode": "bottomPane",
                }],
                "packageScriptRunMode": { "dev": "bottomPane", "test": "modal" },
                "disableLsp": true,
                "formatting": { "formatOnSave": true, "timeoutMs": "soon" },
                "fromTheFuture": { "x": 1 },
            },
            "/repo/broken": { "prepareScript": 42 },
        });
        std::fs::write(paths.repo_settings_file(), file.to_string()).unwrap();

        let mut store = RepoSettingsStore::load(&paths);
        let a = store.get("/repo/a");
        assert_eq!(a.prepare_script, "bun install");
        let script = &a.custom_scripts.as_ref().unwrap()[0];
        assert_eq!(script.run_mode, Some(ScriptRunMode::BottomPane));
        assert_eq!(script.parameters.as_ref().unwrap()[0].display_name, "Environment");
        assert_eq!(a.package_script_run_mode.as_ref().unwrap()["dev"], ScriptRunMode::BottomPane);
        assert_eq!(a.disable_lsp, Some(true));
        assert_eq!(a.formatting.as_ref().unwrap().format_on_save, Some(true));
        assert_eq!(a.formatting.as_ref().unwrap().timeout_ms, None);
        assert_eq!(a.unknown["fromTheFuture"], json!({ "x": 1 }));

        assert_eq!(store.get("/repo/broken"), RepoSettings::default());
        assert_eq!(store.get("/repo/unknown"), RepoSettings::default());

        // Saving one entry keeps the others byte-for-byte, readable or not.
        let mut changed = a.clone();
        changed.archive_script = "cleanup".into();
        store.set("/repo/a", &changed);
        store.save(&paths).unwrap();
        let reloaded = RepoSettingsStore::load(&paths);
        assert_eq!(reloaded.get("/repo/a"), changed);
        let on_disk = read_json(&paths.repo_settings_file()).unwrap();
        assert_eq!(on_disk["/repo/broken"], json!({ "prepareScript": 42 }));
        assert_eq!(on_disk["/repo/a"]["fromTheFuture"], json!({ "x": 1 }));
        assert_eq!(on_disk["/repo/a"]["formatting"], json!({ "formatOnSave": true }));
    }

    #[test]
    fn automatic_hosts_narrow_where_work_goes_and_keep_the_names_of_lost_hosts() {
        let names = |hosts: &[&str]| hosts.iter().map(|host| (*host).to_owned()).collect();
        let hosts = |mode, hosts: &[&str]| AutomaticHosts { mode, hosts: names(hosts) };

        // Any host unless something is said, and nothing is written for it.
        let unset: RepoSettings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(unset.automatic_hosts, None);
        assert!(AutomaticHosts::default().allows("box"));
        assert_eq!(hosts(AutomaticHostsMode::Any, &["box"]).normalized(), None);

        // Only those selected; none selected is none allowed.
        let mut selected = hosts(AutomaticHostsMode::Selected, &["vps", "box", "vps"]);
        assert!(selected.allows("box") && selected.allows("vps"));
        assert!(!selected.allows("mini") && !selected.allows("Box"));
        assert!(!hosts(AutomaticHostsMode::Selected, &[]).allows("box"));
        assert_eq!(
            selected.clone().normalized(),
            Some(hosts(AutomaticHostsMode::Selected, &["box", "vps"]))
        );
        selected.select("vps", false);
        selected.select("mini", true);
        assert_eq!(selected, hosts(AutomaticHostsMode::Selected, &["box", "mini"]));

        // None at all, whatever was selected before.
        let here = hosts(AutomaticHostsMode::ThisMac, &["box"]);
        assert!(!here.allows("box"));
        assert_eq!(here.normalized(), Some(hosts(AutomaticHostsMode::ThisMac, &[])));

        // Names are kept through a save, whether or not such a host is known.
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let file = json!({ "/repo": {
            "prepareScript": "", "archiveScript": "",
            "automaticHosts": { "mode": "selected", "hosts": ["gone", "box"] },
        }});
        std::fs::write(paths.repo_settings_file(), file.to_string()).unwrap();
        let mut store = RepoSettingsStore::load(&paths);
        let mut settings = store.get("/repo");
        assert!(settings.automatic_hosts.as_ref().unwrap().is_selected("gone"));
        settings.prepare_script = "make".into();
        store.set("/repo", &settings);
        store.save(&paths).unwrap();
        let on_disk = read_json(&paths.repo_settings_file()).unwrap();
        assert_eq!(on_disk["/repo"]["automaticHosts"], file["/repo"]["automaticHosts"]);

        // Repository Settings edits it; Manage Scripts leaves it alone.
        let mut target = RepoSettings::default();
        target.take_scripts_from(&settings);
        assert_eq!(target.automatic_hosts, None);
        target.take_general_from(&settings);
        assert_eq!(target.automatic_hosts, settings.automatic_hosts);
    }

    #[test]
    fn a_missing_file_is_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = RepoSettingsStore::load(&Paths::new(dir.path()));
        assert_eq!(store, RepoSettingsStore::default());
    }

    #[test]
    fn linear_repo_config_round_trips_defaults_and_validation() {
        let defaults = LinearRepoConfig::default();
        assert!(!defaults.is_auto_pickup_enabled());
        assert!(!defaults.should_request_pr());
        assert_eq!(defaults.effective_max_concurrent(), 1);
        assert_eq!(defaults.effective_available_status(), "Todo");
        assert_eq!(defaults.effective_in_progress_status(), "In Progress");
        assert_eq!(defaults.effective_done_status(), "Done");
        assert!(defaults.should_move_to_in_progress());
        assert!(defaults.should_move_to_done());
        assert_eq!(defaults.effective_scope(), LinearTicketScope::Any);
        assert!(defaults.validate().is_ok());

        let same_status = LinearRepoConfig {
            auto_pickup: Some(true),
            available_status: Some("Todo".into()),
            in_progress_status: Some("todo".into()),
            ..Default::default()
        };
        assert!(same_status.validate().is_err());

        // Unicode case variants resolve to the same Linear workflow state and must collide too.
        for (avail, in_prog) in [
            ("Équipe", "équipe"),
            (" Équipe ", "équipe"),
            ("Prüfung", "prüfung"),
            ("В работе", "в работе"),
            ("Groß", "GROẞ"),
        ] {
            let unicode_same = LinearRepoConfig {
                auto_pickup: Some(true),
                available_status: Some(avail.into()),
                in_progress_status: Some(in_prog.into()),
                ..Default::default()
            };
            assert!(
                unicode_same.validate().is_err(),
                "expected Unicode case variants {avail:?} and {in_prog:?} to collide"
            );

            let disabled_move =
                LinearRepoConfig { move_to_in_progress: Some(false), ..unicode_same.clone() };
            assert!(disabled_move.validate().is_ok());

            let disabled_pickup = LinearRepoConfig { auto_pickup: Some(false), ..unicode_same };
            assert!(disabled_pickup.validate().is_ok());
        }

        let distinct_unicode = LinearRepoConfig {
            auto_pickup: Some(true),
            available_status: Some("À faire".into()),
            in_progress_status: Some("En cours".into()),
            ..Default::default()
        };
        assert!(distinct_unicode.validate().is_ok());

        // Same status is allowed when moving to In Progress is disabled.
        let disabled_move =
            LinearRepoConfig { move_to_in_progress: Some(false), ..same_status.clone() };
        assert!(disabled_move.validate().is_ok());

        let normalized = LinearRepoConfig {
            auto_pickup: Some(true),
            max_concurrent: Some(99),
            team_key: Some(" tem ".into()),
            label: Some("  ".into()),
            available_status: Some(" Ready ".into()),
            in_progress_status: Some(" Working ".into()),
            done_status: Some(" Shipped ".into()),
            move_to_in_progress: Some(true),
            move_to_done: Some(false),
            scope: Some(LinearTicketScope::UnassignedOrMine),
            agent: Some(AgentKind::Codex),
            request_pr: Some(true),
            extra_prompt: Some(" Run tests ".into()),
        }
        .normalized()
        .unwrap();
        assert_eq!(normalized.team_key.as_deref(), Some("TEM"));
        assert_eq!(normalized.label, None);
        assert_eq!(normalized.max_concurrent, Some(LinearRepoConfig::MAX_CONCURRENT_CAP));
        assert_eq!(normalized.move_to_in_progress, None);
        assert_eq!(normalized.move_to_done, Some(false));
        assert_eq!(normalized.request_pr, Some(true));
        assert!(normalized.should_request_pr());
        assert_eq!(serde_json::to_value(&normalized).unwrap()["requestPr"], true);

        let pr_off = LinearRepoConfig {
            auto_pickup: Some(true),
            request_pr: Some(false),
            ..Default::default()
        }
        .normalized()
        .unwrap();
        assert_eq!(pr_off.request_pr, None);
        assert!(!pr_off.should_request_pr());
        assert!(serde_json::to_value(&pr_off).unwrap().get("requestPr").is_none());

        let mut target = RepoSettings::default();
        let source = RepoSettings { linear: Some(normalized.clone()), ..Default::default() };
        target.take_general_from(&source);
        assert_eq!(target.linear, Some(normalized));
    }

    #[test]
    fn a_repository_picks_up_from_one_tracker_and_keeps_both_settings() {
        // Written before there was a choice: Linear, and written back as it was.
        let before = serde_json::json!({ "linear": { "autoPickup": true, "teamKey": "TEM" } });
        let mut settings: RepoSettings = serde_json::from_value(before).unwrap();
        assert_eq!(settings.chosen_tracker(), Some(IssueTracker::Linear));
        let (tracker, config) = settings.auto_pickup().unwrap();
        assert_eq!((tracker, config.team_key.as_deref()), (IssueTracker::Linear, Some("TEM")));
        let kept = serde_json::to_value(&settings).unwrap();
        assert!(kept.get("issueTracker").is_none() && kept.get("ptrack").is_none(), "{kept}");

        settings.choose_tracker(IssueTracker::Linear);
        assert_eq!(serde_json::to_value(&settings).unwrap(), kept, "chosen already");

        // Choosing ptrack takes nothing over from Linear, and starts nothing.
        settings.choose_tracker(IssueTracker::Ptrack);
        assert_eq!(settings.auto_pickup(), None);
        assert_eq!(settings.tracker_config(IssueTracker::Ptrack), None);
        let linear = settings.linear.as_ref().unwrap();
        assert_eq!((linear.auto_pickup, linear.team_key.as_deref()), (Some(false), Some("TEM")));

        // Were pickup on in both on disk, only the chosen one's would count.
        settings.linear.as_mut().unwrap().auto_pickup = Some(true);
        *settings.tracker_config_mut(IssueTracker::Ptrack) = Some(LinearRepoConfig {
            auto_pickup: Some(true),
            team_key: Some("PT".into()),
            ..Default::default()
        });
        let (tracker, config) = settings.auto_pickup().unwrap();
        assert_eq!((tracker, config.team_key.as_deref()), (IssueTracker::Ptrack, Some("PT")));
        let kept = serde_json::to_value(&settings).unwrap();
        assert_eq!(kept["issueTracker"], "ptrack");
        assert_eq!(serde_json::from_value::<RepoSettings>(kept).unwrap(), settings);
        settings.issue_tracker = Some(IssueTracker::Linear);
        assert_eq!(settings.auto_pickup().unwrap().1.team_key.as_deref(), Some("TEM"));

        let mut target = RepoSettings::default();
        target.take_general_from(&settings);
        assert_eq!(target, settings);

        let unset = RepoSettings::default();
        assert_eq!((unset.chosen_tracker(), unset.tracker()), (None, IssueTracker::Linear));
    }

    #[test]
    fn linear_auto_pickup_configured_distinguishes_unconfigured_disabled_and_enabled() {
        let defaults = LinearRepoConfig::default();
        assert!(!defaults.is_auto_pickup_configured());
        assert!(!defaults.is_auto_pickup_enabled());

        // Workflow-only settings (team key and manual status transitions) do not
        // count as configuring automatic ticket pickup.
        let workflow_only = LinearRepoConfig {
            team_key: Some("TEM".into()),
            in_progress_status: Some("Working".into()),
            done_status: Some("Completed".into()),
            move_to_in_progress: Some(false),
            move_to_done: Some(false),
            ..Default::default()
        };
        assert!(!workflow_only.is_auto_pickup_configured());
        assert!(!workflow_only.is_auto_pickup_enabled());

        // Explicitly disabled auto-pickup is preserved through `normalized()` and JSON.
        let disabled = LinearRepoConfig { auto_pickup: Some(false), ..Default::default() }
            .normalized()
            .expect("explicitly disabled auto-pickup stays serialized");
        assert!(disabled.is_auto_pickup_configured());
        assert!(!disabled.is_auto_pickup_enabled());
        let json = serde_json::to_value(&disabled).unwrap();
        assert_eq!(json["autoPickup"], false);
        let round_trip: LinearRepoConfig = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip, disabled);

        // Enabled auto-pickup.
        let enabled = LinearRepoConfig { auto_pickup: Some(true), ..Default::default() }
            .normalized()
            .unwrap();
        assert!(enabled.is_auto_pickup_configured());
        assert!(enabled.is_auto_pickup_enabled());

        // Legacy configs where `auto_pickup: Some(false)` was previously stripped to `None`
        // still count as configured when auto-pickup-only fields are present.
        for legacy in [
            LinearRepoConfig { max_concurrent: Some(2), ..Default::default() },
            LinearRepoConfig { label: Some("agent".into()), ..Default::default() },
            LinearRepoConfig { scope: Some(LinearTicketScope::AssignedToMe), ..Default::default() },
            LinearRepoConfig { available_status: Some("Ready".into()), ..Default::default() },
            LinearRepoConfig { agent: Some(AgentKind::Claude), ..Default::default() },
            LinearRepoConfig { request_pr: Some(true), ..Default::default() },
            LinearRepoConfig { extra_prompt: Some("Run tests.".into()), ..Default::default() },
        ] {
            assert!(
                legacy.is_auto_pickup_configured(),
                "expected legacy config to count as configured: {legacy:?}"
            );
            assert!(!legacy.is_auto_pickup_enabled());
        }
    }

    #[test]
    fn custom_script_output_behavior_round_trips_and_defaults_to_keep_open() {
        let legacy: CustomScript = serde_json::from_value(json!({
            "id": "1",
            "name": "Build",
            "script": "cargo build"
        }))
        .unwrap();
        assert_eq!(legacy.output_behavior, None);
        assert_eq!(legacy.effective_output_behavior(), ScriptOutputBehavior::KeepOpen);
        let serialized = serde_json::to_value(&legacy).unwrap();
        assert!(serialized.get("outputBehavior").is_none());

        let close: CustomScript = serde_json::from_value(json!({
            "id": "2",
            "name": "Format",
            "script": "cargo fmt",
            "outputBehavior": "closeOnComplete"
        }))
        .unwrap();
        assert_eq!(close.effective_output_behavior(), ScriptOutputBehavior::CloseOnComplete);
        assert_eq!(serde_json::to_value(&close).unwrap()["outputBehavior"], "closeOnComplete");

        let notify: CustomScript = serde_json::from_value(json!({
            "id": "3",
            "name": "Sync",
            "script": "./sync.sh",
            "outputBehavior": "notifyOnly"
        }))
        .unwrap();
        assert_eq!(notify.effective_output_behavior(), ScriptOutputBehavior::NotifyOnly);
        assert_eq!(serde_json::to_value(&notify).unwrap()["outputBehavior"], "notifyOnly");
    }
}
