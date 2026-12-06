//! `repo-settings.json`: per-repository settings, keyed by repository path.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    EditorSaveActionsConfig, FormattingConfig, Paths, normalize_editor_save_actions,
    normalize_formatting, read_json, to_pretty_json, write_atomic,
};
use crate::types::ScriptRunMode;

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
    /// No language servers for worktrees of this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_lsp: Option<bool>,
    /// Do not copy `.worktreeinclude` files into new worktrees of this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_worktree_include: Option<bool>,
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
    }

    /// Take what Repository Settings edits from `from`: the worktree
    /// scripts, worktree setup and language servers. Everything else stays
    /// as it is here.
    pub fn take_general_from(&mut self, from: &RepoSettings) {
        self.prepare_script = from.prepare_script.clone();
        self.archive_script = from.archive_script.clone();
        self.disable_worktree_include = from.disable_worktree_include;
        self.disable_lsp = from.disable_lsp;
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
            ..Default::default()
        };

        let mut scripts = latest.clone();
        scripts.take_scripts_from(&edited);
        assert_eq!(scripts.prepare_script, "make deps");
        assert_eq!(scripts.disable_lsp, Some(true));
        assert_eq!(scripts.disable_package_scripts, Some(true));
        assert_eq!(scripts.hidden_maven_scripts, Some(vec!["clean".to_owned()]));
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
    fn a_missing_file_is_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = RepoSettingsStore::load(&Paths::new(dir.path()));
        assert_eq!(store, RepoSettingsStore::default());
    }
}
