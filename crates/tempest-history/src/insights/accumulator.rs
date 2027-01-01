//! Transcript accumulator shared by every agent's insights ingester.

use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};

use super::shell;

/// What takes up room in a context window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContextKey {
    System,
    Attachments,
    User,
    Assistant,
    ToolCalls,
    ToolResults,
}

impl ContextKey {
    pub const ALL: [ContextKey; 6] = [
        ContextKey::System,
        ContextKey::Attachments,
        ContextKey::User,
        ContextKey::Assistant,
        ContextKey::ToolCalls,
        ContextKey::ToolResults,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ContextKey::System => "System prompt & tools",
            ContextKey::Attachments => "Memory & reminders",
            ContextKey::User => "User messages",
            ContextKey::Assistant => "Assistant messages",
            ContextKey::ToolCalls => "Tool calls",
            ContextKey::ToolResults => "Tool results",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub edits: u32,
    pub added: u32,
    pub removed: u32,
    pub last_at: Option<String>,
}

/// A plan file written for this session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    pub path: String,
    pub title: String,
    pub last_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtifactKind {
    /// Tempest's `show_webpage`, `show_markdown` and `show_mermaid_diagram`.
    Webpage,
    Markdown,
    Mermaid,
    /// Claude Code's Artifact tool, or the claude-artifacts MCP server's
    /// `publish_version`, `publish_files`, `edit_version` and
    /// `create_from_type`.
    Published,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    /// The page, diagram or markdown id, once known.
    pub id: Option<String>,
    pub kind: ArtifactKind,
    pub title: String,
    /// The rendered file (shown) or the local source (published).
    pub file_path: Option<String>,
    /// Where a published artifact is.
    pub url: Option<String>,
    pub updates: u32,
    pub last_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    pub url: String,
    pub repo: String,
    pub number: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Fetch,
    Search,
}

/// Something the session looked up: a page it fetched or a search it ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub target: String,
    pub kind: SourceKind,
    pub count: u32,
    pub last_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceEdit {
    pub old_text: String,
    pub new_text: String,
    pub all: bool,
}

/// One change a session made to a file, kept so that the file as it was
/// before the session can be worked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileEditOp {
    Replace(Vec<ReplaceEdit>),
    /// The whole file was written. Whether that created it is learned
    /// from the tool's result.
    Write {
        created: Option<bool>,
    },
    Create,
    /// A change that cannot be undone from the transcript.
    Opaque,
}

/// The oldest backup Claude kept of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBackup {
    pub version: u64,
    /// `None` when the file did not exist.
    pub backup_file_name: Option<String>,
}

/// A tool call whose result has not been seen yet.
pub(super) struct PendingCall {
    artifact_key: Option<String>,
    /// The file and the op among its edits that a Write made.
    write_op: Option<(String, usize)>,
    creates_prs: usize,
}

/// An Antigravity `PLANNER_RESPONSE` tool call awaiting its `GENERIC` step.
pub(crate) struct AntigravityCall {
    pub id: String,
    pub is_run_command: bool,
    pub expected_step_index: Option<u64>,
    pub status_task_id: Option<String>,
}

static PR_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://github\.com/([\w.-]+/[\w.-]+)/pull/(\d+)").unwrap());
static HTTP_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s"'`<>\\)\]}]+"#).unwrap());
static ARTIFACT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:page_id|diagram_id|markdown_id)\W+([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})").unwrap()
});
static PUBLISHED_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://claude\.ai/(?:code/)?artifact/[\w-]+").unwrap());
/// The `"title"` of a publish result's JSON, still escaped.
static PUBLISHED_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""title"\s*:\s*("(?:[^"\\]|\\.)*")"#).unwrap());
static PATCH_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\*\*\* (Add|Update|Delete) File: (.+)$").unwrap());
static WEB_RUN_QUERY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bq\\?"?\s*:\s*\\?"((?:[^"\\]|\\.)*)\\?""#).unwrap());
static BROWSES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"navigate|fetch|browse|open_url|open_page|goto").unwrap());

/// Everything gathered from a transcript, record by record.
#[derive(Default)]
pub struct Accumulator {
    /// What `~` is where the session runs; this Mac's home if not said.
    pub home: Option<PathBuf>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub is_worktree: Option<bool>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub used_tokens: Option<u64>,
    pub window_tokens: Option<u64>,
    pub compactions: u32,
    pub turns: u32,
    pub tool_calls: u32,
    pub additional_dirs: Vec<String>,
    pub slugs: Vec<String>,
    pub files: IndexMap<String, ChangedFile>,
    /// Additional plan file paths observed outside `files` (shell redirections
    /// and `apply_patch` move destinations), mapped to their latest timestamp.
    pub plan_candidates: IndexMap<String, Option<String>>,
    pub artifacts: IndexMap<String, Artifact>,
    pub pull_requests: IndexMap<String, PullRequest>,
    pub sources: IndexMap<String, Source>,
    pub edit_ops: IndexMap<String, Vec<FileEditOp>>,
    pub file_backups: IndexMap<String, FileBackup>,
    pub(super) chars: [u64; 6],
    pub(super) pending: IndexMap<String, PendingCall>,
    /// Positional queue of Antigravity `PLANNER_RESPONSE` tool calls awaiting
    /// their following `GENERIC` steps.
    pub(super) antigravity_pending: VecDeque<AntigravityCall>,
    pub(super) antigravity_call_seq: u64,
    /// Background Antigravity task/command IDs started by `run_command` with
    /// `creates_prs > 0`, mapped to their expected PR creation count until the
    /// task completes via `SYSTEM_MESSAGE`, `command_status`, or `manage_task`.
    pub(crate) antigravity_bg_creates: HashMap<String, usize>,
    /// For a forked/branched Pi session (`parentSession` in its header), the
    /// fork timestamp in epoch milliseconds: copied parent records from before
    /// this cutoff are not attributed as PRs opened by the child session.
    pub(crate) pi_parent_cutoff_ms: Option<i64>,
    pub(super) provisional_artifacts: u32,
}

impl Accumulator {
    pub fn chars(&self, key: ContextKey) -> u64 {
        self.chars[key as usize]
    }

    pub fn add_chars(&mut self, key: ContextKey, count: usize) {
        self.chars[key as usize] += count as u64;
    }

    /// The conversation was summarized: only the system prompt remains.
    pub fn compacted(&mut self) {
        self.compactions += 1;
        let system = self.chars(ContextKey::System);
        self.chars = [0; 6];
        self.chars[ContextKey::System as usize] = system;
    }

    pub fn add_directory(&mut self, dir: &str) {
        // `/add-dir ~/x` and the environment's `/Users/me/x` are one directory.
        let expanded = match dir.trim().strip_prefix("~/") {
            Some(rest) => {
                let home = self.home.clone().unwrap_or_else(tempest_core::config::home_dir);
                home.join(rest).to_string_lossy().into_owned()
            }
            None => dir.trim().to_owned(),
        };
        let dir = expanded.as_str();
        if dir.is_empty()
            || self.cwd.as_deref() == Some(dir)
            || self.additional_dirs.iter().any(|d| d == dir)
        {
            return;
        }
        self.additional_dirs.push(dir.to_owned());
    }

    pub fn add_slug(&mut self, slug: &str) {
        let slug = slug.trim();
        if slug.is_empty()
            || slug.contains(['/', '\\', '\0'])
            || slug.starts_with('.')
            || self.slugs.iter().any(|existing| existing == slug)
        {
            return;
        }
        self.slugs.push(slug.to_owned());
    }

    /// A tool was called. `input` is its arguments: an object, or text.
    pub fn tool_call(
        &mut self,
        id: Option<&str>,
        name: &str,
        input: &Value,
        timestamp: Option<&str>,
    ) {
        self.tool_calls += 1;
        let object = as_object(input);
        let lower = name.to_lowercase();
        let command = command_text(input);
        let text = command.clone().or_else(|| input.as_str().map(str::to_owned));
        let write_op = self.record_file_edits(&lower, object.as_ref(), text.as_deref(), timestamp);
        if let Some(command) = command.as_deref() {
            for target in extract_shell_markdown_targets(command) {
                self.record_plan_candidate(&target, timestamp);
            }
        }
        self.record_sources(name, &lower, input, object.as_ref(), timestamp);
        let artifact_key = self.record_artifact(&lower, object.as_ref(), id, timestamp);
        let creates_prs = if is_create_pull_request_tool(&lower) {
            1
        } else if let Some(words) = command_words(input) {
            shell::words_create_prs(&words)
        } else {
            command.as_deref().map_or(0, shell::creates_prs)
        };
        if let Some(id) = id {
            self.pending.insert(id.to_owned(), PendingCall { artifact_key, write_op, creates_prs });
        }
    }

    /// Register an Antigravity `PLANNER_RESPONSE` tool call in positional order.
    pub(crate) fn push_antigravity_call(
        &mut self,
        is_run_command: bool,
        expected_step_index: Option<u64>,
        status_task_id: Option<String>,
    ) -> String {
        let id = format!("agy:{}", self.antigravity_call_seq);
        self.antigravity_call_seq += 1;
        self.antigravity_pending.push_back(AntigravityCall {
            id: id.clone(),
            is_run_command,
            expected_step_index,
            status_task_id,
        });
        id
    }

    /// Pop the Antigravity call matching `actual_step_index`, discarding any
    /// earlier calls whose `GENERIC` steps were skipped (for example because
    /// they exceeded the line size budget).
    pub(crate) fn pop_antigravity_call_for_step(
        &mut self,
        actual_step_index: Option<u64>,
    ) -> Option<AntigravityCall> {
        if let Some(actual) = actual_step_index {
            while let Some(front) = self.antigravity_pending.front() {
                match front.expected_step_index {
                    Some(expected) if expected < actual => {
                        if let Some(dropped) = self.antigravity_pending.pop_front() {
                            self.pending.shift_remove(&dropped.id);
                        }
                    }
                    Some(expected) if expected > actual => return None,
                    _ => break,
                }
            }
        }
        self.antigravity_pending.pop_front()
    }

    /// Move a still-running Antigravity `run_command` call's `creates_prs`
    /// allowance into `antigravity_bg_creates` under `task_id` so its PR URL
    /// can be credited once the background task finishes.
    pub(crate) fn park_antigravity_bg_call(&mut self, call_id: &str, task_id: Option<String>) {
        let Some(call) = self.pending.shift_remove(call_id) else {
            return;
        };
        if call.creates_prs > 0
            && let Some(task_id) = task_id
        {
            self.antigravity_bg_creates.insert(task_id, call.creates_prs);
        }
    }

    /// Credit PR URLs found in `text` when there are at most `creates_prs`
    /// distinct URLs. When a single PR creation returns a JSON PR object (or a
    /// wrapped MCP/Codex envelope containing one), only its primary `html_url`
    /// or `url` is credited so PR links embedded in `body` are never credited.
    pub(crate) fn credit_opened_prs(&mut self, text: &str, creates_prs: usize) {
        if creates_prs == 0 {
            return;
        }
        if creates_prs == 1 {
            match lookup_json_pr_url(text) {
                JsonPrLookup::Found(primary) => {
                    self.scan_pull_requests(&primary);
                    return;
                }
                JsonPrLookup::Reject => return,
                JsonPrLookup::NotJsonPr => {}
            }
        }
        let urls: std::collections::HashSet<&str> =
            PR_URL.find_iter(text).map(|url| url.as_str()).collect();
        if urls.len() <= creates_prs {
            self.scan_pull_requests(text);
        }
    }

    /// Clear any unmatched Antigravity positional tool calls when a new turn
    /// or non-result step arrives (or an oversized line is skipped) so later
    /// `GENERIC` steps cannot misalign.
    pub(crate) fn clear_antigravity_pending(&mut self) {
        while let Some(call) = self.antigravity_pending.pop_front() {
            self.pending.shift_remove(&call.id);
        }
    }

    /// A tool call's result arrived.
    pub fn tool_result(&mut self, id: Option<&str>, text: &str) {
        self.tool_result_with_error(id, text, false);
    }

    /// A tool call's result arrived, with an optional error flag. Failed tool
    /// calls do not credit any pull request URLs printed in their error output.
    pub fn tool_result_with_error(&mut self, id: Option<&str>, text: &str, is_error: bool) {
        let Some(call) = id.and_then(|id| self.pending.shift_remove(id)) else {
            return;
        };
        // More of them than it opened: it does not say which those are.
        if !is_error {
            self.credit_opened_prs(text, call.creates_prs);
        }
        if let Some((path, index)) = &call.write_op
            && let Some(FileEditOp::Write { created }) =
                self.edit_ops.get_mut(path).and_then(|ops| ops.get_mut(*index))
        {
            if text.starts_with("File created successfully") {
                *created = Some(true);
            } else if text.contains("has been updated") || text.contains("has been overwritten") {
                *created = Some(false);
            }
        }
        let Some(key) = call.artifact_key else {
            return;
        };
        let Some(artifact) = self.artifacts.get(&key).cloned() else {
            return;
        };
        if artifact.kind == ArtifactKind::Published {
            self.artifacts.shift_remove(&key);
            // No link in the result: publishing failed or was refused.
            let Some(url) = PUBLISHED_URL.find(text).map(|found| found.as_str().to_owned()) else {
                return;
            };
            // The claude-artifacts server answers with the artifact's title,
            // which a republish does not pass.
            let title = PUBLISHED_TITLE
                .captures(text)
                .and_then(|found| serde_json::from_str::<String>(&found[1]).ok())
                .filter(|title| !title.is_empty());
            let artifact = Artifact { title: title.unwrap_or(artifact.title), ..artifact };
            match self.artifacts.get_mut(&url) {
                Some(existing) => {
                    existing.updates += 1;
                    existing.title = artifact.title;
                    existing.last_at = artifact.last_at.or(existing.last_at.take());
                    existing.file_path = artifact.file_path.or(existing.file_path.take());
                }
                None => {
                    self.artifacts.insert(url.clone(), Artifact { url: Some(url), ..artifact });
                }
            }
        } else if artifact.id.is_none()
            && let Some(found) = ARTIFACT_ID.captures(text)
        {
            let real_id = found[1].to_lowercase();
            self.artifacts.shift_remove(&key);
            match self.artifacts.get_mut(&real_id) {
                Some(existing) => {
                    existing.updates += 1;
                    existing.title = artifact.title;
                    existing.last_at = artifact.last_at.or(existing.last_at.take());
                }
                None => {
                    self.artifacts
                        .insert(real_id.clone(), Artifact { id: Some(real_id), ..artifact });
                }
            }
        }
    }

    pub fn scan_pull_requests(&mut self, text: &str) {
        for found in PR_URL.captures_iter(text) {
            let url = found[0].to_owned();
            self.pull_requests.entry(url.clone()).or_insert_with(|| PullRequest {
                url,
                repo: found[1].to_owned(),
                number: found[2].parse().unwrap_or(0),
            });
        }
    }

    /// A path as an absolute one, taking it as relative to where the
    /// session runs.
    fn resolve_path(&self, path: &str) -> String {
        match &self.cwd {
            Some(cwd) if !Path::new(path).is_absolute() => {
                let mut resolved = PathBuf::new();
                for part in Path::new(cwd).join(path).components() {
                    match part {
                        Component::ParentDir => {
                            resolved.pop();
                        }
                        Component::CurDir => {}
                        other => resolved.push(other),
                    }
                }
                resolved.to_string_lossy().into_owned()
            }
            _ => path.to_owned(),
        }
    }

    /// Count a change to a file. Returns its path and where the op is
    /// among its edits.
    fn touch_file(
        &mut self,
        path: &str,
        added: u32,
        removed: u32,
        timestamp: Option<&str>,
        op: FileEditOp,
    ) -> (String, usize) {
        let path = self.resolve_path(path.trim());
        let file = self.files.entry(path.clone()).or_insert_with(|| ChangedFile {
            path: path.clone(),
            edits: 0,
            added: 0,
            removed: 0,
            last_at: None,
        });
        file.edits += 1;
        file.added += added;
        file.removed += removed;
        if let Some(timestamp) = timestamp {
            file.last_at = Some(timestamp.to_owned());
        }
        let ops = self.edit_ops.entry(path.clone()).or_default();
        ops.push(op);
        (path, ops.len() - 1)
    }

    fn record_plan_candidate(&mut self, path: &str, timestamp: Option<&str>) {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return;
        }
        let resolved = self.resolve_path(trimmed);
        let entry = self.plan_candidates.entry(resolved).or_insert(None);
        if let Some(timestamp) = timestamp {
            *entry = Some(timestamp.to_owned());
        }
    }

    /// Note a backup Claude made of a file; the oldest is the one kept.
    pub fn record_file_backup(
        &mut self,
        path: &str,
        version: u64,
        backup_file_name: Option<String>,
    ) {
        let path = self.resolve_path(path);
        if self.file_backups.get(&path).is_none_or(|existing| version < existing.version) {
            self.file_backups.insert(path, FileBackup { version, backup_file_name });
        }
    }

    fn record_file_edits(
        &mut self,
        lower: &str,
        object: Option<&Map<String, Value>>,
        text: Option<&str>,
        timestamp: Option<&str>,
    ) -> Option<(String, usize)> {
        let path =
            object.and_then(|object| string_field(object, &["file_path", "path", "notebook_path"]));
        if let (Some(path), Some(object)) = (path, object) {
            let text_of = |keys: &[&str]| {
                keys.iter()
                    .find_map(|key| object.get(*key))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            match lower {
                "edit" | "str_replace" | "str_replace_based_edit_tool" => {
                    let old_text = text_of(&["old_string", "old_str"]);
                    let new_text = text_of(&["new_string", "new_str"]);
                    let all = object.get("replace_all") == Some(&Value::Bool(true));
                    let (added, removed) = (line_count(&new_text), line_count(&old_text));
                    let op = FileEditOp::Replace(vec![ReplaceEdit { old_text, new_text, all }]);
                    self.touch_file(path, added, removed, timestamp, op);
                    return None;
                }
                "multiedit" if object.get("edits").is_some_and(Value::is_array) => {
                    let (mut added, mut removed, mut edits) = (0, 0, Vec::new());
                    for edit in
                        object["edits"].as_array().into_iter().flatten().filter_map(as_object)
                    {
                        let field = |key: &str| {
                            edit.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
                        };
                        let (old_text, new_text) = (field("old_string"), field("new_string"));
                        added += line_count(&new_text);
                        removed += line_count(&old_text);
                        let all = edit.get("replace_all") == Some(&Value::Bool(true));
                        edits.push(ReplaceEdit { old_text, new_text, all });
                    }
                    self.touch_file(path, added, removed, timestamp, FileEditOp::Replace(edits));
                    return None;
                }
                "write" | "create" => {
                    let added = line_count(&text_of(&["content", "file_text"]));
                    return Some(self.touch_file(
                        path,
                        added,
                        0,
                        timestamp,
                        FileEditOp::Write { created: None },
                    ));
                }
                "notebookedit" => {
                    let added = line_count(&text_of(&["new_source"]));
                    self.touch_file(path, added, 0, timestamp, FileEditOp::Opaque);
                    return None;
                }
                _ => {}
            }
        }
        let patch = match (lower, text) {
            ("apply_patch", None) => {
                object.and_then(|object| string_field(object, &["input", "patch"]))
            }
            (_, text) => text,
        };
        if let Some(patch) = patch.filter(|patch| patch.contains("*** Begin Patch")) {
            self.record_patch(patch, timestamp);
        }
        None
    }

    /// Count what an apply_patch did to each file it names.
    fn record_patch(&mut self, patch: &str, timestamp: Option<&str>) {
        struct Section {
            path: String,
            move_to: Option<String>,
            action: String,
            added: u32,
            removed: u32,
            hunks: Vec<ReplaceEdit>,
            old_lines: Vec<String>,
            new_lines: Vec<String>,
        }
        impl Section {
            fn end_hunk(&mut self) {
                if !self.old_lines.is_empty() || !self.new_lines.is_empty() {
                    self.hunks.push(ReplaceEdit {
                        old_text: self.old_lines.join("\n"),
                        new_text: self.new_lines.join("\n"),
                        all: false,
                    });
                }
                self.old_lines.clear();
                self.new_lines.clear();
            }
        }
        let finish = |this: &mut Self, section: Option<Section>| {
            let Some(mut section) = section else {
                return;
            };
            section.end_hunk();
            let op = match section.action.as_str() {
                "Add" => FileEditOp::Create,
                "Delete" => FileEditOp::Opaque,
                _ => FileEditOp::Replace(section.hunks),
            };
            this.touch_file(&section.path, section.added, section.removed, timestamp, op);
            if let Some(dest) = &section.move_to {
                this.record_plan_candidate(dest, timestamp);
            }
        };
        let mut current: Option<Section> = None;
        for line in patch.split('\n') {
            if let Some(header) = PATCH_FILE.captures(line) {
                finish(self, current.take());
                current = Some(Section {
                    action: header[1].to_owned(),
                    path: header[2].to_owned(),
                    move_to: None,
                    added: 0,
                    removed: 0,
                    hunks: Vec::new(),
                    old_lines: Vec::new(),
                    new_lines: Vec::new(),
                });
                continue;
            }
            let Some(section) = &mut current else {
                continue;
            };
            if line.starts_with("*** End of File") {
                continue;
            }
            if line.starts_with("*** ") {
                // A moved file's hunks no longer describe this path.
                if let Some(dest) = line.strip_prefix("*** Move to:") {
                    section.hunks.clear();
                    let dest = dest.trim();
                    if !dest.is_empty() {
                        section.move_to = Some(dest.to_owned());
                    }
                }
                continue;
            }
            if line.starts_with("@@") {
                section.end_hunk();
            } else if let Some(added) = line.strip_prefix('+') {
                section.added += 1;
                section.new_lines.push(added.to_owned());
            } else if let Some(removed) = line.strip_prefix('-') {
                section.removed += 1;
                section.old_lines.push(removed.to_owned());
            } else {
                let context = line.strip_prefix(' ').unwrap_or(line);
                section.old_lines.push(context.to_owned());
                section.new_lines.push(context.to_owned());
            }
        }
        finish(self, current);
    }

    fn add_source(&mut self, target: &str, kind: SourceKind, timestamp: Option<&str>) {
        let cleaned = match kind {
            SourceKind::Fetch => target.trim_end_matches(['.', ',', ';', ':']),
            SourceKind::Search => target.trim(),
        };
        if cleaned.is_empty() {
            return;
        }
        let key =
            format!("{}:{cleaned}", if kind == SourceKind::Fetch { "fetch" } else { "search" });
        let source = self.sources.entry(key).or_insert_with(|| Source {
            target: cleaned.to_owned(),
            kind,
            count: 0,
            last_at: None,
        });
        source.count += 1;
        if let Some(timestamp) = timestamp {
            source.last_at = Some(timestamp.to_owned());
        }
    }

    fn record_sources(
        &mut self,
        name: &str,
        lower: &str,
        input: &Value,
        object: Option<&Map<String, Value>>,
        timestamp: Option<&str>,
    ) {
        let field =
            |keys: &[&str]| object.and_then(|object| string_field(object, keys)).map(str::to_owned);
        if name == "WebSearch" || lower == "web_search" || lower == "google_web_search" {
            if let Some(query) = field(&["query", "q"]) {
                self.add_source(&query, SourceKind::Search, timestamp);
            }
            return;
        }
        if name == "WebFetch" || lower == "web_fetch" {
            if let Some(url) = field(&["url"]) {
                self.add_source(&url, SourceKind::Fetch, timestamp);
            }
            return;
        }
        // Codex runs its web tool through a script: read the queries and
        // addresses out of the text.
        if let Some(raw) =
            input.as_str().filter(|raw| raw.contains("web__run") || raw.contains("web.run"))
        {
            for found in WEB_RUN_QUERY.captures_iter(raw) {
                let query = serde_json::from_str::<String>(&format!("\"{}\"", &found[1]))
                    .unwrap_or_else(|_| found[1].to_owned());
                self.add_source(&query, SourceKind::Search, timestamp);
            }
            for found in HTTP_URL.find_iter(raw) {
                self.add_source(found.as_str(), SourceKind::Fetch, timestamp);
            }
            return;
        }
        if BROWSES.is_match(lower)
            && let Some(url) = field(&["url", "uri"])
            && (url.starts_with("http://") || url.starts_with("https://"))
        {
            self.add_source(&url, SourceKind::Fetch, timestamp);
        }
    }

    /// Note a page shown or published. Returns the key to finish it
    /// under when the call's result says what it became.
    fn record_artifact(
        &mut self,
        lower: &str,
        object: Option<&Map<String, Value>>,
        call_id: Option<&str>,
        timestamp: Option<&str>,
    ) -> Option<String> {
        let field =
            |keys: &[&str]| object.and_then(|object| string_field(object, keys)).map(str::to_owned);
        let last_at = timestamp.map(str::to_owned);
        let provisional_key = |this: &mut Self| match call_id {
            Some(id) => format!("call:{id}"),
            None => {
                this.provisional_artifacts += 1;
                format!("call:{}", this.provisional_artifacts - 1)
            }
        };
        if lower == "artifact" {
            let object = object?;
            let file_path = field(&["file_path"])?;
            let publishes = field(&["action"]).is_none_or(|action| action == "publish");
            if !publishes || object.get("asset") == Some(&Value::Bool(true)) {
                return None;
            }
            let title = field(&["title"]).unwrap_or_else(|| {
                let name = file_path.rsplit('/').next().unwrap_or(&file_path);
                name.rsplit_once('.').map_or(name, |(stem, _)| stem).to_owned()
            });
            let key = provisional_key(self);
            self.artifacts.insert(
                key.clone(),
                Artifact {
                    id: None,
                    kind: ArtifactKind::Published,
                    title,
                    file_path: Some(file_path),
                    url: None,
                    updates: 1,
                    last_at,
                },
            );
            return call_id.map(|_| key);
        }
        if is_claude_artifacts_publish(lower) {
            // The title is the result's when the call leaves it out.
            let title = field(&["title"]).unwrap_or_else(|| "Artifact".to_owned());
            let file_path = object
                .and_then(|object| object.get("files")?.as_array())
                .and_then(|files| {
                    files
                        .iter()
                        .find(|file| file.get("as").and_then(Value::as_str) == Some("index.html"))
                })
                .and_then(|file| file.get("path")?.as_str())
                .map(str::to_owned);
            let key = provisional_key(self);
            self.artifacts.insert(
                key.clone(),
                Artifact {
                    id: None,
                    kind: ArtifactKind::Published,
                    title,
                    file_path,
                    url: None,
                    updates: 1,
                    last_at,
                },
            );
            return call_id.map(|_| key);
        }
        let kind = if lower.ends_with("show_webpage") {
            ArtifactKind::Webpage
        } else if lower.ends_with("show_markdown") {
            ArtifactKind::Markdown
        } else if lower.ends_with("show_mermaid_diagram") {
            ArtifactKind::Mermaid
        } else {
            return None;
        };
        let title = field(&["title"]).unwrap_or_else(|| {
            match kind {
                ArtifactKind::Webpage => "Webpage",
                ArtifactKind::Mermaid => "Diagram",
                _ => "Document",
            }
            .to_owned()
        });
        // An update names the page it replaces.
        if let Some(id) =
            field(&["page_id", "diagram_id", "markdown_id"]).map(|id| id.to_lowercase())
        {
            match self.artifacts.get_mut(&id) {
                Some(existing) => {
                    existing.updates += 1;
                    existing.title = title;
                    if last_at.is_some() {
                        existing.last_at = last_at;
                    }
                }
                None => {
                    self.artifacts.insert(
                        id.clone(),
                        Artifact {
                            id: Some(id),
                            kind,
                            title,
                            file_path: None,
                            url: None,
                            updates: 1,
                            last_at,
                        },
                    );
                }
            }
            return None;
        }
        let key = provisional_key(self);
        self.artifacts.insert(
            key.clone(),
            Artifact { id: None, kind, title, file_path: None, url: None, updates: 1, last_at },
        );
        Some(key)
    }
}

/// A claude-artifacts MCP call that publishes a version of an artifact
/// (`mcp__claude-artifacts__publish_version` from Claude Code; other agents
/// join the server and tool names differently).
fn is_claude_artifacts_publish(lower: &str) -> bool {
    let Some(server) = lower.find("claude-artifacts").or_else(|| lower.find("claude_artifacts"))
    else {
        return false;
    };
    let tool = &lower[server + "claude-artifacts".len()..];
    ["publish_version", "publish_files", "edit_version", "create_from_type"]
        .iter()
        .any(|name| tool.ends_with(name))
}

/// A value as an object: it is one, or it is text holding one.
pub(crate) fn as_object(value: &Value) -> Option<Map<String, Value>> {
    match value {
        Value::Object(object) => Some(object.clone()),
        Value::String(text) if text.starts_with('{') => match serde_json::from_str(text) {
            Ok(Value::Object(object)) => Some(object),
            _ => None,
        },
        _ => None,
    }
}

/// The first of these keys that holds a string with something in it.
fn string_field<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| object.get(*key)?.as_str().filter(|text| !text.is_empty()))
}

/// The command as its words, where a transcript has it as a list.
fn command_words(input: &Value) -> Option<Vec<String>> {
    let object = as_object(input)?;
    let words = object.get("command").or_else(|| object.get("cmd"))?.as_array()?;
    Some(words.iter().filter_map(Value::as_str).map(str::to_owned).collect())
}

/// The command a shell tool was given: a string, or its words.
pub(crate) fn command_text(input: &Value) -> Option<String> {
    let object = as_object(input)?;
    match object.get("command").or_else(|| object.get("cmd"))? {
        Value::String(command) => Some(command.clone()),
        Value::Array(words) => {
            Some(words.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
        }
        _ => None,
    }
}

fn line_count(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let lines = text.split('\n').count();
    (if text.ends_with('\n') { lines - 1 } else { lines }) as u32
}

/// The text in a value, wherever transcripts put it: a string, a list
/// of parts, or an object with `text`, `content` or `output`.
pub(crate) fn flatten_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().map(flatten_text).collect::<Vec<_>>().join("\n"),
        Value::Object(object) => match object.get("text") {
            Some(Value::String(text)) => text.clone(),
            _ => object
                .get("content")
                .or_else(|| object.get("output"))
                .map(flatten_text)
                .unwrap_or_default(),
        },
        _ => String::new(),
    }
}

/// The length JavaScript gives a string, which is what token estimates
/// were tuned on.
pub(crate) fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Extract literal `.md`/`.markdown` output paths written by shell redirections
/// (`>`, `>>`, `>|`, `1>`, `&>`) or `tee`, skipping heredoc bodies.
fn extract_shell_markdown_targets(command: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut heredoc_end: Option<(String, bool)> = None;

    for raw_line in command.lines() {
        if let Some((ref delimiter, strip_tabs)) = heredoc_end {
            let candidate = if strip_tabs { raw_line.trim_start_matches('\t') } else { raw_line };
            if candidate == delimiter {
                heredoc_end = None;
            }
            continue;
        }
        let tokens = tokenize_shell_line(raw_line);
        let mut idx = 0;
        let mut expecting_redir_target = false;
        let mut in_tee = false;
        let mut tee_after_double_dash = false;
        while idx < tokens.len() {
            let token = &tokens[idx];
            idx += 1;
            if token == "|" || token == "||" || token == "&&" || token == ";" || token == "&" {
                expecting_redir_target = false;
                in_tee = false;
                tee_after_double_dash = false;
                continue;
            }
            if expecting_redir_target {
                expecting_redir_target = false;
                if is_literal_markdown_target(token) {
                    targets.push(token.clone());
                }
                continue;
            }
            if let Some(delim) = parse_heredoc_token(token, tokens.get(idx).map(String::as_str)) {
                if token == "<<" || token == "<<-" {
                    idx += 1;
                }
                if heredoc_end.is_none() {
                    heredoc_end = Some(delim);
                }
                continue;
            }
            if is_output_redir_operator(token) {
                expecting_redir_target = true;
                continue;
            }
            if let Some(attached) = strip_output_redir_prefix(token) {
                if is_literal_markdown_target(attached) {
                    targets.push(attached.to_owned());
                }
                continue;
            }
            if in_tee {
                if !tee_after_double_dash && token == "--" {
                    tee_after_double_dash = true;
                } else if !tee_after_double_dash && token.starts_with('-') {
                    continue;
                } else if is_literal_markdown_target(token) {
                    targets.push(token.clone());
                }
                continue;
            }
            if token == "tee" || token.ends_with("/tee") {
                in_tee = true;
                tee_after_double_dash = false;
            }
        }
    }
    targets
}

fn tokenize_shell_line(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;

    let flush = |tokens: &mut Vec<String>, current: &mut String, has_token: &mut bool| {
        if *has_token {
            tokens.push(std::mem::take(current));
            *has_token = false;
        }
    };

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                current.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(c);
            }
            continue;
        }
        match c {
            '#' if !has_token => break,
            ' ' | '\t' => flush(&mut tokens, &mut current, &mut has_token),
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    has_token = true;
                }
            }
            '|' | ';' => {
                flush(&mut tokens, &mut current, &mut has_token);
                if c == '|' && chars.peek() == Some(&'|') {
                    chars.next();
                    tokens.push("||".to_owned());
                } else {
                    tokens.push(c.to_string());
                }
            }
            '&' => {
                flush(&mut tokens, &mut current, &mut has_token);
                if chars.peek() == Some(&'&') {
                    chars.next();
                    tokens.push("&&".to_owned());
                } else if chars.peek() == Some(&'>') {
                    chars.next();
                    current.push_str("&>");
                    if chars.peek() == Some(&'>') {
                        chars.next();
                        current.push('>');
                    }
                    has_token = true;
                } else {
                    tokens.push("&".to_owned());
                }
            }
            '>' => {
                // Keep `1>` / `2>` attached to the redirection operator, but
                // flush any preceding command/argument word first.
                if has_token && !matches!(current.as_str(), "1" | "2") {
                    flush(&mut tokens, &mut current, &mut has_token);
                }
                current.push('>');
                if matches!(chars.peek(), Some('>' | '|')) {
                    current.push(chars.next().unwrap());
                }
                has_token = true;
            }
            _ => {
                current.push(c);
                has_token = true;
            }
        }
    }
    flush(&mut tokens, &mut current, &mut has_token);
    tokens
}

fn parse_heredoc_token(token: &str, next: Option<&str>) -> Option<(String, bool)> {
    let (strip_tabs, rest) = if let Some(rest) = token.strip_prefix("<<-") {
        (true, rest)
    } else {
        let rest = token.strip_prefix("<<")?;
        // Ignore `<<<` here-strings.
        if rest.starts_with('<') {
            return None;
        }
        (false, rest)
    };
    let delim = if rest.is_empty() { next? } else { rest };
    let clean = delim.trim_matches(|c| c == '\'' || c == '"' || c == '\\');
    (!clean.is_empty()).then(|| (clean.to_owned(), strip_tabs))
}

fn is_output_redir_operator(token: &str) -> bool {
    matches!(token, ">" | ">>" | ">|" | "1>" | "1>>" | "1>|" | "&>" | "&>>")
}

fn strip_output_redir_prefix(token: &str) -> Option<&str> {
    for prefix in ["1>>", "1>|", "1>", "&>>", "&>", ">>", ">|", ">"] {
        if let Some(rest) = token.strip_prefix(prefix) {
            if !rest.is_empty() && !rest.starts_with('&') {
                return Some(rest);
            }
            return None;
        }
    }
    None
}

fn is_literal_markdown_target(token: &str) -> bool {
    if token.is_empty()
        || token.starts_with('-')
        || token.contains(['$', '`', '*', '?', '\0'])
        || token == "/dev/null"
    {
        return false;
    }
    Path::new(token)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

/// Whether a lowercased tool name is a pull-request creation MCP tool
/// (`create_pull_request` or namespaced `...__create_pull_request`), excluding
/// unrelated tools such as `create_pull_request_review`.
fn is_create_pull_request_tool(lower: &str) -> bool {
    lower == "create_pull_request"
        || lower
            .strip_suffix("create_pull_request")
            .is_some_and(|prefix| prefix.ends_with(['_', '/', ':', '.', '-']))
}

static API_PR_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://api\.github\.com/repos/([^/\s]+/[^/\s]+)/pulls/(\d+)/?$").unwrap()
});

enum JsonPrLookup {
    Found(String),
    /// Parsed as a JSON PR payload without a single unambiguous primary PR URL
    /// (e.g. body-only object, multiple distinct PRs in an array, or depth
    /// limit exceeded) — fail closed rather than falling back to scanning raw
    /// JSON text / `body`.
    Reject,
    NotJsonPr,
}

fn normalize_pr_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(found) = PR_URL.find(trimmed)
        && found.start() == 0
    {
        let rest = &trimmed[found.end()..];
        if rest.is_empty() || rest == "/" || rest.starts_with(['?', '#']) {
            return Some(found.as_str().to_owned());
        }
    }
    if let Some(caps) = API_PR_URL.captures(trimmed) {
        return Some(format!("https://github.com/{}/pull/{}", &caps[1], &caps[2]));
    }
    None
}

fn merge_lookup(acc: JsonPrLookup, next: JsonPrLookup) -> JsonPrLookup {
    match (acc, next) {
        (JsonPrLookup::Reject, _) | (_, JsonPrLookup::Reject) => JsonPrLookup::Reject,
        (JsonPrLookup::Found(a), JsonPrLookup::Found(b)) => {
            if a == b {
                JsonPrLookup::Found(a)
            } else {
                JsonPrLookup::Reject
            }
        }
        (JsonPrLookup::Found(url), JsonPrLookup::NotJsonPr)
        | (JsonPrLookup::NotJsonPr, JsonPrLookup::Found(url)) => JsonPrLookup::Found(url),
        (JsonPrLookup::NotJsonPr, JsonPrLookup::NotJsonPr) => JsonPrLookup::NotJsonPr,
    }
}

fn lookup_json_pr_value(value: &Value, depth: usize) -> JsonPrLookup {
    if depth > 6 {
        return JsonPrLookup::Reject;
    }
    match value {
        Value::String(inner) => serde_json::from_str::<Value>(inner.trim())
            .ok()
            .map_or(JsonPrLookup::NotJsonPr, |parsed| lookup_json_pr_value(&parsed, depth + 1)),
        Value::Array(items) => {
            let mut result = JsonPrLookup::NotJsonPr;
            for item in items {
                result = merge_lookup(result, lookup_json_pr_value(item, depth + 1));
                if matches!(result, JsonPrLookup::Reject) {
                    return JsonPrLookup::Reject;
                }
            }
            result
        }
        Value::Object(obj) => {
            for key in ["html_url", "url", "pr_url"] {
                if let Some(raw) = obj.get(key).and_then(Value::as_str)
                    && let Some(url) = normalize_pr_url(raw)
                {
                    return JsonPrLookup::Found(url);
                }
            }
            let has_body = obj.contains_key("body");
            let mut result = JsonPrLookup::NotJsonPr;
            for key in ["pull_request", "data", "result", "content", "text", "output"] {
                if let Some(child) = obj.get(key) {
                    result = merge_lookup(result, lookup_json_pr_value(child, depth + 1));
                    if matches!(result, JsonPrLookup::Reject) {
                        return JsonPrLookup::Reject;
                    }
                }
            }
            match result {
                JsonPrLookup::Found(url) => JsonPrLookup::Found(url),
                JsonPrLookup::Reject => JsonPrLookup::Reject,
                JsonPrLookup::NotJsonPr if has_body => JsonPrLookup::Reject,
                JsonPrLookup::NotJsonPr => JsonPrLookup::NotJsonPr,
            }
        }
        _ => JsonPrLookup::NotJsonPr,
    }
}

/// If `text` is a JSON PR object (directly or wrapped inside an MCP content
/// array or Codex output envelope), return its primary `html_url`/`url` so PR
/// links inside `body` are never credited as separately opened PRs.
fn lookup_json_pr_url(text: &str) -> JsonPrLookup {
    let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
        return JsonPrLookup::NotJsonPr;
    };
    lookup_json_pr_value(&value, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mcp_create_pull_request_credits_only_primary_url_and_excludes_reviews() {
        let mut acc = Accumulator::default();
        acc.tool_call(Some("c1"), "mcp__github__create_pull_request", &json!({}), None);
        acc.tool_result_with_error(
            Some("c1"),
            r#"{"url":"https://api.github.com/repos/o/r/pulls/12","html_url":"https://github.com/o/r/pull/12","body":"Follow-up to https://github.com/o/r/pull/8"}"#,
            false,
        );
        // `create_pull_request_review` must NOT match `create_pull_request`.
        acc.tool_call(Some("c2"), "mcp__github__create_pull_request_review", &json!({}), None);
        acc.tool_result_with_error(
            Some("c2"),
            r#"{"html_url":"https://github.com/o/r/pull/9"}"#,
            false,
        );
        // API-only URL must normalize to #13 and NOT fall back to crediting #8 in body.
        acc.tool_call(Some("c3"), "create_pull_request", &json!({}), None);
        acc.tool_result_with_error(
            Some("c3"),
            r#"{"url":"https://api.github.com/repos/o/r/pulls/13","body":"Follows https://github.com/o/r/pull/8"}"#,
            false,
        );
        // Wrapped MCP content array with stringified JSON text block.
        acc.tool_call(Some("c4"), "create_pull_request", &json!({}), None);
        acc.tool_result_with_error(
            Some("c4"),
            r#"[{"type":"text","text":"{\"html_url\":\"https://github.com/o/r/pull/14\",\"body\":\"See https://github.com/o/r/pull/8\"}"}]"#,
            false,
        );
        // Stringified Codex output envelope wrapping JSON PR payload.
        acc.tool_call(Some("c5"), "create_pull_request", &json!({}), None);
        acc.tool_result_with_error(
            Some("c5"),
            r#"{"output":"{\"html_url\":\"https://github.com/o/r/pull/15\",\"body\":\"See https://github.com/o/r/pull/8\"}","metadata":{"exit_code":0}}"#,
            false,
        );
        // JSON PR object with no valid primary URL (including body-only objects) must NOT credit body links.
        acc.tool_call(Some("c6"), "create_pull_request", &json!({}), None);
        acc.tool_result_with_error(
            Some("c6"),
            r#"{"id":123,"body":"Follows https://github.com/o/r/pull/8"}"#,
            false,
        );
        // Array containing two distinct PRs is ambiguous and must NOT credit either.
        acc.tool_call(Some("c7"), "create_pull_request", &json!({}), None);
        acc.tool_result_with_error(
            Some("c7"),
            r#"[{"html_url":"https://github.com/o/r/pull/11"},{"html_url":"https://github.com/o/r/pull/24"}]"#,
            false,
        );
        // Review API URL must NOT match as a PR URL; nested `pull_request.html_url` wins.
        acc.tool_call(Some("c8"), "create_pull_request", &json!({}), None);
        acc.tool_result_with_error(
            Some("c8"),
            r#"{"url":"https://api.github.com/repos/o/r/pulls/11/reviews/42","pull_request":{"html_url":"https://github.com/o/r/pull/25"}}"#,
            false,
        );
        // Deeply nested wrapper exceeding depth limit must fail closed (not scan `body`).
        acc.tool_call(Some("c9"), "create_pull_request", &json!({}), None);
        acc.tool_result_with_error(
            Some("c9"),
            r#"{"result":{"data":{"result":{"data":{"result":{"data":{"pull_request":{"number":26,"body":"Related to https://github.com/o/r/pull/11"}}}}}}}}"#,
            false,
        );

        let urls: Vec<&str> = acc.pull_requests.keys().map(String::as_str).collect();
        assert_eq!(
            urls,
            [
                "https://github.com/o/r/pull/12",
                "https://github.com/o/r/pull/13",
                "https://github.com/o/r/pull/14",
                "https://github.com/o/r/pull/15",
                "https://github.com/o/r/pull/25",
            ]
        );
    }
}
