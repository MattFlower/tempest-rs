//! What the editor asks of a file's language server that the editor
//! component has no provider for: where a name is used, renaming it, the
//! signature of the call being typed, and the file's symbols.
//!
//! Every request runs on the background executor; so does everything read
//! from or written to disk for a rename that reaches other files.

use std::path::{Path, PathBuf};

use gpui_kit::component::input::{Input, InputEvent, InputState, RopeExt};
use gpui_kit::{
    Anchor, AnyElement, App, AsyncWindowContext, Bounds, Context, Entity, Global, KeyDownEvent,
    Pixels, ScrollHandle, SharedString, Subscription, WeakEntity, Window, anchored, deferred, div,
    prelude::*, px,
};
use serde_json::{Value, json};
use tempest_core::fuzzy::fuzzy_match;
use tempest_host_fs::{HostFs, RemoteStamp};
use tempest_lsp::edits::position_offset;
use tempest_lsp::features::{self, DocumentEdits, Place, Symbol};

use super::{Content, EditorView, EditorViewEvent, FileStore, read};
use crate::workspace_edit::{self, Failed, Located, word_at};
use tempest_ui::lsp::uri_path;
use tempest_ui::theme;

/// The editors that are open, so that a change to several files can be
/// made in those that are and on disk for the rest.
#[derive(Default)]
struct OpenEditors(Vec<WeakEntity<EditorView>>);

impl Global for OpenEditors {}

/// Note that an editor has its file open.
pub(super) fn register(editor: WeakEntity<EditorView>, cx: &mut App) {
    let open = cx.default_global::<OpenEditors>();
    open.0.retain(|known| known.upgrade().is_some() && *known != editor);
    open.0.push(editor);
}

fn open_editors(cx: &App) -> Vec<Entity<EditorView>> {
    cx.try_global::<OpenEditors>()
        .map(|open| open.0.iter().filter_map(WeakEntity::upgrade).collect())
        .unwrap_or_default()
}

/// How many rows of a list are drawn; the rest are reached by typing.
const MAX_ROWS: usize = 200;

/// How much of a line is shown beside a reference to it.
const MAX_PREVIEW: usize = 160;

/// Where choosing a row of a list leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// A place in this file, as the server counts.
    Here { line: u64, character: u64 },
    /// A line (from 1) of another file.
    File { path: String, line: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Row {
    pub label: String,
    pub detail: String,
    /// How far in the row is set: a symbol inside another.
    pub depth: usize,
    pub target: Target,
}

/// A list over the text, with a field to narrow it by typing.
pub(super) struct Picker {
    input: Entity<InputState>,
    pub rows: Vec<Row>,
    /// Whether what is typed puts the best match first (symbols), or only
    /// leaves out what does not match (references, which stay in order).
    ranked: bool,
    pub selected: usize,
    scroll: ScrollHandle,
    _events: Subscription,
}

/// The rows a query leaves, as places in the whole list.
pub(super) fn matching(rows: &[Row], query: &str, ranked: bool) -> Vec<usize> {
    let query = query.trim();
    if query.is_empty() {
        return (0..rows.len()).collect();
    }
    let mut found: Vec<(i32, usize)> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let name = fuzzy_match(query, &row.label).map(|found| found.score);
            // What is beside the name counts too, but for less.
            let beside = fuzzy_match(query, &row.detail).map(|found| found.score / 2);
            Some((name.max(beside)?, index))
        })
        .collect();
    if ranked {
        found.sort_by_key(|(score, index)| (std::cmp::Reverse(*score), *index));
    }
    found.into_iter().map(|(_, index)| index).collect()
}

/// A path as it is shown: from the workspace down, where it is in it.
fn shown_path(path: &str, workspace: &str) -> String {
    match path.strip_prefix(workspace).and_then(|inside| inside.strip_prefix('/')) {
        Some(inside) if !workspace.is_empty() => inside.to_owned(),
        _ => path.to_owned(),
    }
}

/// The rows for the places a name is used. `text_of` gives a file's text,
/// for the line shown beside each place.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn reference_rows(
    places: &[Place],
    own_uri: &str,
    workspace: &str,
    text_of: &mut dyn FnMut(&str) -> Option<String>,
) -> Vec<Row> {
    reference_rows_for(places, own_uri, workspace, None, text_of)
}

/// Like [`reference_rows`], re-qualifying cross-file targets with
/// `ssh://<machine>` when `remote_machine` is `Some`.
pub(super) fn reference_rows_for(
    places: &[Place],
    own_uri: &str,
    workspace: &str,
    remote_machine: Option<&str>,
    text_of: &mut dyn FnMut(&str) -> Option<String>,
) -> Vec<Row> {
    let mut texts: Vec<(String, Option<String>)> = Vec::new();
    places
        .iter()
        .filter_map(|place| {
            let path = uri_path(&place.uri)?;
            if !texts.iter().any(|(uri, _)| *uri == place.uri) {
                texts.push((place.uri.clone(), text_of(&place.uri)));
            }
            let text = texts.iter().find(|(uri, _)| *uri == place.uri)?.1.as_deref();
            let line = text
                .and_then(|text| text.split('\n').nth(place.start.line as usize))
                .map(|line| line.trim().chars().take(MAX_PREVIEW).collect::<String>())
                .unwrap_or_default();
            let target = if place.uri == own_uri {
                Target::Here { line: place.start.line, character: place.start.character }
            } else {
                let open_path = match remote_machine {
                    Some(machine) => tempest_core::hosts::host_path(machine, &path)?,
                    None => path.clone(),
                };
                Target::File { path: open_path, line: place.start.line as u32 + 1 }
            };
            Some(Row {
                label: format!("{}:{}", shown_path(&path, workspace), place.start.line + 1),
                detail: line,
                depth: 0,
                target,
            })
        })
        .collect()
}

/// The rows for a file's symbols.
pub(super) fn symbol_rows(symbols: &[Symbol]) -> Vec<Row> {
    symbols
        .iter()
        .map(|symbol| {
            let kind = features::symbol_kind_name(symbol.kind);
            Row {
                label: symbol.name.clone(),
                detail: match &symbol.detail {
                    Some(detail) => format!("{kind}  {detail}"),
                    None => kind.to_owned(),
                },
                depth: symbol.depth,
                target: Target::Here { line: symbol.at.line, character: symbol.at.character },
            }
        })
        .collect()
}

/// The new name being asked for.
pub(super) struct RenameAsk {
    pub input: Entity<InputState>,
    /// The name as it is.
    pub old: String,
    /// A byte of the text inside the name, and the text it is a byte of.
    offset: usize,
    text: String,
    _events: Subscription,
}

/// How the open editors stood when a server was asked for a change. Its
/// answer names places in those texts, so it is made only where they
/// still stand so: in every file it reaches, not just the one asked from.
pub(super) struct Asked {
    /// The workspace of the editor that asked. Nothing outside it is changed.
    workspace: PathBuf,
    /// Present when renaming inside an SSH host worktree: `(host, remote_workspace)`.
    remote: Option<(HostFs, String)>,
    editors: Vec<AskedEditor>,
}

impl Asked {
    fn remote_machine(&self) -> Option<&str> {
        self.remote.as_ref().map(|(host, _)| host.machine())
    }
}

struct RemoteDiskChange {
    path: PathBuf,
    before: String,
    after: String,
    before_stamp: RemoteStamp,
    after_stamp: Option<RemoteStamp>,
}

fn locate_remote(
    documents: Vec<DocumentEdits>,
    host: &HostFs,
    remote_workspace: &str,
) -> Result<(PathBuf, Vec<Located>), String> {
    let mut raw_paths: Vec<String> = Vec::with_capacity(documents.len());
    for doc in &documents {
        let given = uri_path(&doc.uri).ok_or_else(|| format!("{} is not a file", doc.uri))?;
        raw_paths.push(given);
    }
    let (canonical_root, resolved) = host.canonicalize_paths(remote_workspace, &raw_paths)?;
    let root = PathBuf::from(&canonical_root);
    let mut found: Vec<Located> = Vec::new();
    for ((document, given), canonical) in documents.into_iter().zip(raw_paths).zip(resolved) {
        let given_pb = PathBuf::from(&given);
        let path = canonical
            .map(PathBuf::from)
            .ok_or_else(|| format!("{} is not there", file_name(&given_pb)))?;
        if !path.starts_with(&root) || path == root {
            return Err(if path == given_pb {
                format!("{} is outside the worktree", path.display())
            } else {
                format!("{} leads to {}, outside the worktree", given_pb.display(), path.display())
            });
        }
        let Value::Array(edits) = document.edits else {
            return Err(format!(
                "the language server's edits to {} are not a list",
                file_name(&path)
            ));
        };
        let at = match found.iter().position(|located| located.path == path) {
            Some(at) => at,
            None => {
                found.push(Located {
                    path,
                    edits: Value::Array(Vec::new()),
                    versions: Vec::new(),
                    named: Vec::new(),
                });
                found.len() - 1
            }
        };
        if !found[at].named.contains(&given) {
            found[at].named.push(given);
        }
        if let Value::Array(list) = &mut found[at].edits {
            list.extend(edits);
        }
        if let Some(version) = document.version.filter(|v| !found[at].versions.contains(v)) {
            found[at].versions.push(version);
        }
    }
    Ok((root, found))
}

fn plan_and_write_remote(
    host: &HostFs,
    files: &[(PathBuf, Value)],
) -> Result<Vec<RemoteDiskChange>, Failed> {
    let mut changes: Vec<RemoteDiskChange> = Vec::with_capacity(files.len());
    for (path, edits) in files {
        let remote_path = path.to_string_lossy();
        let (before, stamp) = host.read_file(&remote_path).map_err(|error| {
            Failed::from(
                format!("{} cannot be changed: {error}", file_name(path))
                    .trim_end_matches('.')
                    .to_owned(),
            )
        })?;
        let after = workspace_edit::edited(path, &before, edits)?;
        changes.push(RemoteDiskChange {
            path: path.clone(),
            before,
            after,
            before_stamp: stamp,
            after_stamp: None,
        });
    }
    for done in 0..changes.len() {
        let remote_path = changes[done].path.to_string_lossy().into_owned();
        let res = host.write_file_checked(
            &remote_path,
            changes[done].after.as_bytes(),
            Some(&changes[done].before_stamp.cksum),
        );
        match res {
            Ok(stamp) => changes[done].after_stamp = Some(stamp),
            Err(err) => {
                let why = match err {
                    tempest_host_fs::RemoteWriteError::ChangedOnDisk => {
                        format!("{} was changed on disk meanwhile", file_name(&changes[done].path))
                    }
                    tempest_host_fs::RemoteWriteError::MissingOnDisk => {
                        format!("{} is not there any more", file_name(&changes[done].path))
                    }
                    tempest_host_fs::RemoteWriteError::PermissionDenied => {
                        format!(
                            "{} could not be written: Permission denied",
                            file_name(&changes[done].path)
                        )
                    }
                    tempest_host_fs::RemoteWriteError::Other(msg) => {
                        format!("{} could not be written: {msg}", file_name(&changes[done].path))
                    }
                };
                let left_changed = restore_remote(host, &changes[..done]);
                return Err(Failed { why, left_changed });
            }
        }
    }
    Ok(changes)
}

fn restore_remote(host: &HostFs, changes: &[RemoteDiskChange]) -> Vec<PathBuf> {
    let mut left = Vec::new();
    for change in changes {
        let Some(after_stamp) = &change.after_stamp else {
            continue;
        };
        let remote_path = change.path.to_string_lossy();
        if host
            .write_file_checked(&remote_path, change.before.as_bytes(), Some(&after_stamp.cksum))
            .is_err()
        {
            left.push(change.path.clone());
        }
    }
    left
}

struct AskedEditor {
    editor: WeakEntity<EditorView>,
    /// Where its file really is, links followed.
    path: PathBuf,
    text: String,
    /// The version of that text its server had been told, if its server
    /// is the one that was asked.
    version: Option<i64>,
}

/// An open file a change reaches: the editors on it, and what they hold.
struct OpenTarget {
    path: PathBuf,
    editors: Vec<Entity<EditorView>>,
    text: String,
    edits: Value,
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// What is said of a rename that was not made; and, if files it had
/// already changed could not be put back, exactly which.
fn not_renamed(failed: &Failed, workspace: &str) -> String {
    if failed.left_changed.is_empty() {
        return format!("Not renamed: {}.", failed.why);
    }
    let left: Vec<String> = failed
        .left_changed
        .iter()
        .map(|path| shown_path(&path.to_string_lossy(), workspace))
        .collect();
    format!(
        "Renamed only in part: {}. Already changed on disk, and not put back: {}.",
        failed.why,
        left.join(", ")
    )
}

fn gone() -> String {
    "the editor was closed".to_owned()
}

/// The files a change reaches: those that are open, and those to be
/// changed on disk, each with its edits.
type Reached = (Vec<OpenTarget>, Vec<(PathBuf, Value)>);

/// Which of the files a change reaches are open, and which are only on
/// disk. Refused unless every open one is as it was when the server was
/// asked: the same editors on it, with the same text, of which the server
/// has been told nothing since.
fn open_and_on_disk(
    own: &WeakEntity<EditorView>,
    located: Vec<Located>,
    asked: &Asked,
    cx: &App,
) -> Result<Reached, String> {
    let own = own.upgrade().ok_or_else(gone)?;
    let server = own.read(cx).sync.as_ref().and_then(|sync| sync.server_id());
    let editors = open_editors(cx);
    let (mut open, mut disk) = (Vec::new(), Vec::new());
    for Located { path, edits, versions, .. } in located {
        let name = file_name(&path);
        let was_open: Vec<&AskedEditor> =
            asked.editors.iter().filter(|was| was.path == path).collect();
        let on_file: Vec<Entity<EditorView>> = editors
            .iter()
            .filter(|editor| {
                let view = editor.read(cx);
                matches!(view.content, Content::Ready(_))
                    && view.store.remote_machine() == asked.remote_machine()
                    && view.canonical.as_ref() == Some(&path)
            })
            .cloned()
            .collect();
        // Closed since: the server answered for the text it had, which
        // may never have reached the disk.
        let still_open = |was: &&AskedEditor| {
            on_file.iter().any(|editor| editor.entity_id() == was.editor.entity_id())
        };
        if !was_open.iter().all(still_open) {
            return Err(format!("{name} was closed meanwhile"));
        }
        if on_file.is_empty() {
            disk.push((path, edits));
            continue;
        }
        let changed = || format!("{name} was changed meanwhile");
        for editor in &on_file {
            let view = editor.read(cx);
            // Opened since the server was asked, or typed in: the places
            // are in another text than this.
            let was = was_open
                .iter()
                .find(|was| was.editor.entity_id() == editor.entity_id())
                .ok_or_else(changed)?;
            let same = match &view.content {
                Content::Ready(state) => state.read(cx).value().as_ref() == was.text,
                _ => false,
            };
            // Told of another text since, even one that has been typed
            // back: the server may have answered for that one.
            let told = view.sync.as_ref().and_then(|sync| sync.told_version());
            if !same || (was.version.is_some() && told != was.version) {
                return Err(changed());
            }
            if view.dirty && view.sync.as_ref().and_then(|sync| sync.server_id()) != server {
                // Its server knows the file only as it is on disk.
                return Err(format!("{name} has unsaved changes the language server has not seen"));
            }
        }
        let text = was_open[0].text.clone();
        if was_open.iter().any(|was| was.text != text) {
            return Err(format!("{name} is open twice, with different text"));
        }
        // The server's own word on what its edits are of, where it gives it.
        let known: Vec<i64> = was_open.iter().filter_map(|was| was.version).collect();
        if !known.is_empty() && versions.iter().any(|version| !known.contains(version)) {
            return Err(format!("{name} is not at the version the language server answered for"));
        }
        open.push(OpenTarget { path, editors: on_file, text, edits });
    }
    Ok((open, disk))
}

/// Make a workspace edit in every file it names, or in none: in the
/// editors of those that are open, and on disk for the rest. Returns how
/// many places were changed, in how many files, and how many of those
/// files were written to disk.
async fn make_workspace_edit(
    own: WeakEntity<EditorView>,
    edit: Value,
    asked: Asked,
    cx: &mut AsyncWindowContext,
) -> Result<(usize, usize, usize), Failed> {
    let documents = features::workspace_edit(&edit)?;
    let places =
        documents.iter().map(|document| document.edits.as_array().map_or(0, Vec::len)).sum();

    // Where each document really is, links followed: inside the
    // workspace, or nothing is done. Two that are one file become one.
    let workspace = asked.workspace.clone();
    let remote = asked.remote.clone();
    let (root, located) = cx
        .background_executor()
        .spawn(async move {
            match remote {
                Some((host, remote_workspace)) => {
                    locate_remote(documents, &host, &remote_workspace)
                }
                None => {
                    let root = workspace_edit::root_of(&workspace)?;
                    let located = workspace_edit::locate(documents, &root)?;
                    Ok((root, located))
                }
            }
        })
        .await?;

    // The names the server gave each file, for telling it of those
    // changed on disk: it knows them by those, not by where links lead.
    let named: Vec<(PathBuf, Vec<String>)> =
        located.iter().map(|found| (found.path.clone(), found.named.clone())).collect();
    let announce = |changed: &[PathBuf], cx: &mut AsyncWindowContext| {
        let names: Vec<String> = changed
            .iter()
            .flat_map(|path| named.iter().filter(move |(found, _)| found == path))
            .flat_map(|(_, names)| names.iter().cloned())
            .collect();
        // Whatever else happens: a file left changed has changed.
        let _ = cx.update(|_, cx| {
            if let Some(sync) = own.upgrade().and_then(|own| own.read(cx).sync.clone()) {
                sync.files_changed(names, cx);
            }
        });
    };

    // Which of them are open, and whether they are as the server knows them.
    let (open, disk) =
        cx.update(|_, cx| open_and_on_disk(&own, located, &asked, cx)).map_err(|_| gone())??;

    enum WrittenDisk {
        Local(Vec<workspace_edit::FileChange>),
        Remote(HostFs, Vec<RemoteDiskChange>),
    }
    impl WrittenDisk {
        fn len(&self) -> usize {
            match self {
                WrittenDisk::Local(v) => v.len(),
                WrittenDisk::Remote(_, v) => v.len(),
            }
        }
        fn paths(&self) -> Vec<PathBuf> {
            match self {
                WrittenDisk::Local(v) => v.iter().map(|c| c.path.clone()).collect(),
                WrittenDisk::Remote(_, v) => v.iter().map(|c| c.path.clone()).collect(),
            }
        }
    }

    // Every new text is worked out before anything is changed; then the
    // files no editor has open are written.
    let texts: Vec<(PathBuf, String, Value)> = open
        .iter()
        .map(|target| (target.path.clone(), target.text.clone(), target.edits.clone()))
        .collect();
    let within = root.clone();
    let remote = asked.remote.clone();
    let prepared = cx
        .background_executor()
        .spawn(async move {
            let afters = texts
                .iter()
                .map(|(path, text, edits)| workspace_edit::edited(path, text, edits))
                .collect::<Result<Vec<String>, String>>()?;
            let written = match remote {
                Some((host, _)) => {
                    let changes = plan_and_write_remote(&host, &disk)?;
                    WrittenDisk::Remote(host, changes)
                }
                None => {
                    let changes = workspace_edit::plan(&disk)?;
                    workspace_edit::write(&changes, &within)?;
                    WrittenDisk::Local(changes)
                }
            };
            Ok::<_, Failed>((afters, written))
        })
        .await;
    let (afters, written) = match prepared {
        Ok(prepared) => prepared,
        Err(failed) => {
            announce(&failed.left_changed, cx);
            return Err(failed);
        }
    };

    // Then the open ones, if they are still as they were. They cannot fail
    // half way; if one has moved on, the files written are put back.
    let done = cx.update(|window, cx| {
        let moved = open.iter().find(|target| {
            target.editors.iter().any(|editor| match &editor.read(cx).content {
                Content::Ready(state) => state.read(cx).value().as_ref() != target.text,
                _ => true,
            })
        });
        if let Some(moved) = moved {
            return Err(format!("{} was changed meanwhile", file_name(&moved.path)));
        }
        for (target, after) in open.iter().zip(&afters) {
            for editor in &target.editors {
                editor.update(cx, |editor, cx| editor.apply_server_text(after, window, cx));
            }
        }
        Ok(())
    });
    let files = (open.len() + written.len(), written.len());
    match done {
        Ok(Ok(())) => {
            // The server hears of the files changed on disk, which it may
            // otherwise see only when it next reads them.
            let paths = written.paths();
            announce(&paths, cx);
            Ok((places, files.0, files.1))
        }
        failed => {
            let why = failed.map_or_else(|_| gone(), |inner| inner.unwrap_err());
            // Any that cannot be put back is said, not passed over.
            let left_changed = cx
                .background_executor()
                .spawn(async move {
                    match written {
                        WrittenDisk::Local(changes) => workspace_edit::restore(&changes, &root),
                        WrittenDisk::Remote(host, changes) => restore_remote(&host, &changes),
                    }
                })
                .await;
            announce(&left_changed, cx);
            Err(Failed { why, left_changed })
        }
    }
}

/// Parse and validate `TEMPEST_EDITOR_SHOW` (`<mode>[@<col>][+<secs>]`).
/// Rejects unknown modes or malformed column/delay suffixes so a typo never
/// moves the cursor or applies an unintended edit.
fn parse_editor_show(raw: &str) -> Option<(&'static str, Option<u32>, u64)> {
    let (rest, wait) = match raw.split_once('+') {
        Some((rest, wait)) => (rest, wait.parse::<u64>().ok()?),
        None => (raw, 0),
    };
    let (mode, column) = match rest.split_once('@') {
        Some((mode, col)) => (mode, Some(col.parse::<u32>().ok()?)),
        None => (rest, None),
    };
    let what = match mode {
        "references" => "references",
        "rename" => "rename",
        "symbols" => "symbols",
        "signature" => "signature",
        "code-actions" => "code-actions",
        "code-action-apply" => "code-action-apply",
        _ => return None,
    };
    Some((what, column, wait))
}

impl EditorView {
    /// Say something that is not a failure, under the text.
    fn say(&mut self, said: impl Into<String>, cx: &mut Context<Self>) {
        self.said = Some(said.into());
        self.notice = None;
        cx.notify();
    }

    /// The file's server's capabilities, if it has one that is ready and
    /// says it can do `capability`; otherwise the reason is said.
    fn server_that(&mut self, capability: &str, what: &str, cx: &mut Context<Self>) -> bool {
        let Some(sync) = &self.sync else {
            self.say("This file has no language server.", cx);
            return false;
        };
        match sync.capabilities() {
            None => self.say("The language server is not ready yet.", cx),
            Some(capabilities) if !features::advertises(&capabilities, capability) => {
                self.say(format!("The language server cannot {what}."), cx)
            }
            Some(_) => return true,
        }
        false
    }

    /// How the open editors stand now, for a change about to be asked of
    /// this one's server; `None` if it has none. To be noted once every
    /// server has been told of its editors' texts.
    fn asked_now(&self, cx: &Context<Self>) -> Option<Asked> {
        let sync = self.sync.as_ref()?;
        let server = sync.server_id();
        let own = cx.entity();
        let own_machine = self.store.remote_machine();
        let mut editors = Vec::new();
        for editor in open_editors(cx) {
            // This one is being changed, and cannot be read as the others are.
            let view = if editor == own { self } else { editor.read(cx) };
            if view.store.remote_machine() != own_machine {
                continue;
            }
            let (Content::Ready(state), Some(path)) = (&view.content, &view.canonical) else {
                continue;
            };
            let version = view
                .sync
                .as_ref()
                .filter(|sync| sync.server_id() == server)
                .and_then(|sync| sync.told_version());
            editors.push(AskedEditor {
                editor: editor.downgrade(),
                path: path.clone(),
                text: state.read(cx).value().to_string(),
                version,
            });
        }
        let remote = match &self.store {
            FileStore::Remote { host, .. } => {
                Some((host.clone(), sync.workspace_fs_path().to_owned()))
            }
            FileStore::Local(_) => None,
        };
        Some(Asked { workspace: PathBuf::from(sync.workspace_fs_path()), remote, editors })
    }

    /// The text and the cursor's byte in it.
    fn text_and_cursor(&self, cx: &App) -> Option<(String, usize)> {
        let Content::Ready(state) = &self.content else {
            return None;
        };
        let state = state.read(cx);
        Some((state.value().to_string(), state.cursor()))
    }

    /// A development aid, for smoke runs, which cannot press keys: with
    /// `TEMPEST_EDITOR_SHOW=references|rename|symbols|signature|code-actions|code-action-apply`,
    /// do that once the file's server is ready. `@7` after the word puts the
    /// cursor at that column of its line first; `+5` waits that many
    /// seconds more, for a server that is slow to read its project.
    pub(super) fn show_for_smoke_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(wanted) = std::env::var("TEMPEST_EDITOR_SHOW") else {
            return;
        };
        let Some((what, column, wait)) = parse_editor_show(&wanted) else {
            return;
        };
        if what == "code-action-apply" {
            static APPLIED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if APPLIED.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return;
            }
        }
        cx.spawn_in(window, async move |this, cx| {
            for _ in 0..240 {
                let ready = this
                    .read_with(cx, |this, _| {
                        this.sync.as_ref().is_some_and(|sync| sync.capabilities().is_some())
                    })
                    .unwrap_or(false);
                if ready {
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
            }
            cx.background_executor().timer(std::time::Duration::from_secs(wait)).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let (Content::Ready(state), Some(column)) = (&this.content, column) {
                    state.update(cx, |state, cx| {
                        let line = state.cursor_position().line;
                        let position = gpui_kit::component::input::Position::new(line, column);
                        state.set_cursor_position(position, window, cx);
                    });
                }
                match what {
                    "references" => this.find_references(window, cx),
                    "rename" => this.start_rename(window, cx),
                    "symbols" => this.show_symbols(window, cx),
                    "signature" => this.ask_signature(None, true, cx),
                    "code-actions" => {
                        if let Content::Ready(state) = &this.content {
                            state.update(cx, |state, cx| state.focus(window, cx));
                            window.dispatch_action(
                                Box::new(gpui_kit::component::input::ToggleCodeActions),
                                cx,
                            );
                        }
                    }
                    "code-action-apply" => {
                        if let Content::Ready(state) = &this.content {
                            let state = state.clone();
                            let providers = state.read(cx).lsp().code_action_providers.clone();
                            let range = state.read(cx).selected_range();
                            if let Some(provider) = providers.into_iter().next() {
                                let ask = provider.code_actions(state.clone(), range, window, cx);
                                cx.spawn_in(window, async move |_, cx| {
                                    let Ok(actions) = ask.await else {
                                        return;
                                    };
                                    let Some(first) = actions.into_iter().next() else {
                                        return;
                                    };
                                    let run = cx.update(|window, cx| {
                                        provider.perform_code_action(
                                            state.clone(),
                                            first,
                                            true,
                                            window,
                                            cx,
                                        )
                                    });
                                    if let Ok(task) = run {
                                        let _ = task.await;
                                    }
                                })
                                .detach();
                            }
                        }
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    // --- Keys ---

    /// The keys of the lists and popups here.
    /// Returns whether the key was taken.
    pub(super) fn language_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = event.keystroke.key.as_str();
        if self.picker.is_some() {
            match key {
                "escape" => self.close_picker(window, cx),
                "down" => self.move_in_picker(1, cx),
                "up" => self.move_in_picker(-1, cx),
                "enter" => self.pick(window, cx),
                _ => return false,
            }
            return true;
        }
        if self.rename.is_some() {
            match key {
                "escape" => self.cancel_rename(window, cx),
                "enter" => self.confirm_rename(window, cx),
                _ => return false,
            }
            return true;
        }
        if self.signature.is_some() && key == "escape" {
            // Vim, if it is on, has its own use for the key too.
            self.hide_signature(cx);
        }
        false
    }

    // --- The list: references and symbols ---

    fn open_picker(
        &mut self,
        rows: Vec<Row>,
        ranked: bool,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let events =
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    if let Some(picker) = &mut this.picker {
                        picker.selected = 0;
                        picker.scroll.scroll_to_item(0);
                    }
                    cx.notify();
                }
                // The keyboard went elsewhere: the list goes with it.
                InputEvent::Blur => {
                    this.picker = None;
                    cx.notify();
                }
                _ => {}
            });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.hide_signature(cx);
        self.picker = Some(Picker {
            input,
            rows,
            ranked,
            selected: 0,
            scroll: ScrollHandle::new(),
            _events: events,
        });
        cx.notify();
    }

    /// The rows the list shows now, as places in all of its rows.
    fn picker_matches(&self, cx: &App) -> Vec<usize> {
        self.picker.as_ref().map_or_else(Vec::new, |picker| {
            let mut found = matching(&picker.rows, &picker.input.read(cx).value(), picker.ranked);
            found.truncate(MAX_ROWS);
            found
        })
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        self.focus(window, cx);
        cx.notify();
    }

    fn move_in_picker(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.picker_matches(cx).len();
        if let Some(picker) = self.picker.as_mut().filter(|_| count > 0) {
            picker.selected = (picker.selected as isize + step).rem_euclid(count as isize) as usize;
            picker.scroll.scroll_to_item(picker.selected);
            cx.notify();
        }
    }

    /// Go where the selected row leads.
    fn pick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let matches = self.picker_matches(cx);
        let Some(picker) = self.picker.take() else {
            return;
        };
        self.focus(window, cx);
        cx.notify();
        let Some(row) = matches.get(picker.selected).and_then(|index| picker.rows.get(*index))
        else {
            return;
        };
        match &row.target {
            Target::Here { line, character } => {
                if let Content::Ready(state) = &self.content {
                    state.update(cx, |state, cx| {
                        let at = position_offset(&state.value(), *line, *character);
                        let position = state.text().offset_to_position(at);
                        state.set_cursor_position(position, window, cx);
                    });
                }
            }
            Target::File { path, line } => {
                cx.emit(EditorViewEvent::OpenFile { path: path.clone(), line: Some(*line) })
            }
        }
    }

    /// List where the name at the cursor is used, to pick one and go there.
    pub fn find_references(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.server_that("referencesProvider", "find references", cx) {
            return;
        }
        let (Some(sync), Some((text, cursor))) = (self.sync.clone(), self.text_and_cursor(cx))
        else {
            return;
        };
        let extra = json!({ "context": { "includeDeclaration": true } });
        let answer = sync.ask_at("textDocument/references", &text, cursor, extra, cx);
        let (own, workspace) = (sync.uri.clone(), sync.workspace_fs_path().to_owned());
        let remote_machine = sync.remote_machine().map(str::to_owned);
        let store = self.store.clone();
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let rows = cx
                .background_executor()
                .spawn(async move {
                    let places = features::places(&answer?);
                    // This file's lines are as they are here; another's, as on disk (or host).
                    let mut text_of = |uri: &str| {
                        if uri == own {
                            return Some(text.clone());
                        }
                        let file_path = uri_path(uri)?;
                        match &store {
                            FileStore::Local(_) => read(&PathBuf::from(file_path)).ok(),
                            FileStore::Remote { host, .. } => {
                                host.read_file(&file_path).ok().map(|(body, _)| body)
                            }
                        }
                    };
                    anyhow::Ok(reference_rows_for(
                        &places,
                        &own,
                        &workspace,
                        remote_machine.as_deref(),
                        &mut text_of,
                    ))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match rows {
                Err(error) => {
                    this.notice = Some(format!("References could not be found: {error}"));
                    cx.notify();
                }
                Ok(rows) if rows.is_empty() => this.say("No references found.", cx),
                Ok(rows) => {
                    this.open_picker(rows, false, "References: type to narrow…", window, cx)
                }
            });
        })
        .detach();
    }

    /// List the file's symbols, to pick one and go to it.
    pub fn show_symbols(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.server_that("documentSymbolProvider", "list this file's symbols", cx) {
            return;
        }
        let (Some(sync), Some((text, _))) = (self.sync.clone(), self.text_and_cursor(cx)) else {
            return;
        };
        let answer = sync.ask_document("textDocument/documentSymbol", &text, cx);
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Typed in since: the places would be of another text.
                if this.text_and_cursor(cx).is_none_or(|(now, _)| now != text) {
                    return;
                }
                match answer.map(|answer| symbol_rows(&features::symbols(&answer))) {
                    Err(error) => {
                        this.notice = Some(format!("Symbols could not be listed: {error}"));
                        cx.notify();
                    }
                    Ok(rows) if rows.is_empty() => this.say("No symbols found in this file.", cx),
                    Ok(rows) => this.open_picker(rows, true, "Go to symbol…", window, cx),
                }
            });
        })
        .detach();
    }

    // --- Rename ---

    /// Ask for a new name for what is at the cursor.
    pub fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.server_that("renameProvider", "rename", cx) {
            return;
        }
        let (Some(sync), Some((text, cursor))) = (self.sync.clone(), self.text_and_cursor(cx))
        else {
            return;
        };
        // A server that can say what may be renamed is asked first.
        let prepares = sync
            .capabilities()
            .is_some_and(|capabilities| capabilities["renameProvider"]["prepareProvider"] == true);
        let asked = prepares
            .then(|| sync.ask_at("textDocument/prepareRename", &text, cursor, Value::Null, cx));
        cx.spawn_in(window, async move |this, cx| {
            let answer = match asked {
                Some(asked) => asked.await,
                None => Ok(Value::Null),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.ask_new_name(answer, text, cursor, window, cx)
            });
        })
        .detach();
    }

    fn ask_new_name(
        &mut self,
        prepared: anyhow::Result<Value>,
        text: String,
        cursor: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.text_and_cursor(cx).is_none_or(|(now, _)| now != text) {
            return;
        }
        let target = match prepared {
            Err(_) => return self.say("This cannot be renamed.", cx),
            Ok(answer) => features::rename_target(&answer),
        };
        // The server's word on what the name is; else the word at the cursor.
        let (range, placeholder) = match target {
            Some(((start, end), placeholder)) => {
                let start = position_offset(&text, start.line, start.character);
                let end = position_offset(&text, end.line, end.character);
                (start.min(end)..start.max(end), placeholder)
            }
            None => match word_at(&text, cursor) {
                Some(range) => (range, None),
                None => return self.say("There is nothing to rename here.", cx),
            },
        };
        let old = text[range.clone()].to_owned();
        let offered = placeholder.unwrap_or_else(|| old.clone());
        let input = cx.new(|cx| InputState::new(window, cx).default_value(offered));
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            // The keyboard went elsewhere: nothing is renamed.
            if matches!(event, InputEvent::Blur) {
                this.rename = None;
                cx.notify();
            }
        });
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        self.hide_signature(cx);
        // Inside the name, wherever the cursor has got to.
        let offset = if range.contains(&cursor) { cursor } else { range.start };
        self.rename = Some(RenameAsk { input, old, offset, text, _events: events });
        cx.notify();
    }

    fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rename = None;
        self.focus(window, cx);
        cx.notify();
    }

    /// Rename to what was typed, everywhere the server says the name is.
    fn confirm_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(asked) = self.rename.take() else {
            return;
        };
        self.focus(window, cx);
        cx.notify();
        let new = asked.input.read(cx).value().trim().to_owned();
        if new.is_empty() || new == asked.old {
            return;
        }
        let Some(sync) = self.sync.clone() else {
            return;
        };
        if self.text_and_cursor(cx).is_none_or(|(now, _)| now != asked.text) {
            self.notice = Some("Not renamed: the text was changed meanwhile.".to_owned());
            return;
        }
        // The server answers for every file as it last heard of it: tell
        // it now of what has been typed in the others.
        for editor in open_editors(cx).into_iter().filter(|editor| *editor != cx.entity()) {
            let editor = editor.read(cx);
            if let (Some(sync), Content::Ready(state)) = (&editor.sync, &editor.content) {
                sync.flush(&state.read(cx).value());
            }
        }
        let extra = json!({ "newName": new });
        let answer = sync.ask_at("textDocument/rename", &asked.text, asked.offset, extra, cx);
        // Now that every server has been told: how the editors stand,
        // which is what the answer will be about.
        let Some(stand) = self.asked_now(cx) else {
            return;
        };
        let (old, workspace) = (asked.old, sync.workspace_fs_path().to_owned());
        cx.spawn_in(window, async move |this, cx| {
            let outcome = match answer.await {
                Err(error) => Err(Failed::from(error.to_string())),
                Ok(edit) => make_workspace_edit(this.clone(), edit, stand, cx).await,
            };
            let _ = this.update(cx, |this, cx| match outcome {
                Ok((0, ..)) => this.say("The language server found nothing to rename.", cx),
                Ok((places, files, written)) => {
                    let mut said = format!(
                        "Renamed {old} to {new}: {} in {}",
                        plural(places, "place", "places"),
                        plural(files, "file", "files")
                    );
                    if written > 0 {
                        said += &format!(", {written} of them changed on disk");
                    }
                    this.say(said + ".", cx)
                }
                Err(failed) => {
                    this.said = None;
                    this.notice = Some(not_renamed(&failed, &workspace));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // --- Signature help ---

    pub(super) fn hide_signature(&mut self, cx: &mut Context<Self>) {
        self.signature_asked += 1;
        if self.signature.take().is_some() {
            cx.notify();
        }
    }

    /// The characters after which the server is asked for a signature.
    fn triggers(&mut self) -> &[char] {
        if self.signature_triggers.is_none() {
            let capabilities = self.sync.as_ref().and_then(|sync| sync.capabilities());
            self.signature_triggers = capabilities.map(|capabilities| {
                if !features::advertises(&capabilities, "signatureHelpProvider") {
                    return Vec::new();
                }
                let mut triggers = features::signature_triggers(&capabilities);
                // What Tempest 2 asked after, whatever the server lists.
                for usual in ['(', ','] {
                    if !triggers.contains(&usual) {
                        triggers.push(usual);
                    }
                }
                triggers
            });
        }
        self.signature_triggers.as_deref().unwrap_or_default()
    }

    /// The characters after which the server formats as the user types.
    pub(super) fn on_type_triggers(&mut self) -> &[char] {
        if self.on_type_triggers.is_none() {
            let capabilities = self.sync.as_ref().and_then(|sync| sync.capabilities());
            self.on_type_triggers = capabilities
                .map(|capabilities| features::on_type_formatting_triggers(&capabilities));
        }
        self.on_type_triggers.as_deref().unwrap_or_default()
    }

    /// Show signature help at the cursor on explicit user request.
    pub fn trigger_signature_help(&mut self, cx: &mut Context<Self>) {
        self.ask_signature(None, true, cx);
    }

    /// The text changed: ask for the signature if what was typed opens a
    /// call or moves to its next argument, or if one is being shown.
    pub(super) fn signature_after_change(&mut self, cx: &mut Context<Self>) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        if self.sync.is_none() {
            return;
        }
        let typed = {
            let state = state.read(cx);
            let cursor = state.cursor();
            state.text().chars_at(cursor).reversed().next()
        };
        let trigger = typed.filter(|typed| self.triggers().contains(typed));
        if trigger.is_some() || self.signature.is_some() {
            self.ask_signature(trigger, false, cx);
        }
    }

    /// The editor was redrawn: if the cursor has moved under a signature
    /// being shown, ask whether it is still in the call, and where.
    pub(super) fn signature_after_move(&mut self, cx: &mut Context<Self>) {
        let (Some(_), Content::Ready(state)) = (&self.signature, &self.content) else {
            return;
        };
        let now = {
            let state = state.read(cx);
            (state.cursor(), state.text().len())
        };
        // A change of the text is asked about where the change is heard of.
        if now.0 != self.signature_at.0 && now.1 == self.signature_at.1 {
            self.ask_signature(None, false, cx);
        }
    }

    /// Ask the server for the signature of the call the cursor is in.
    fn ask_signature(&mut self, trigger: Option<char>, by_hand: bool, cx: &mut Context<Self>) {
        let (Some(sync), Some((text, cursor))) = (self.sync.clone(), self.text_and_cursor(cx))
        else {
            return;
        };
        if self.triggers().is_empty() {
            return;
        }
        self.signature_asked += 1;
        let asked = self.signature_asked;
        self.signature_at = (cursor, text.len());
        // Why it is asked: by hand, after a character, or as the text moves on.
        let mut context = json!({
            "triggerKind": if by_hand { 1 } else if trigger.is_some() { 2 } else { 3 },
            "isRetrigger": self.signature.is_some(),
        });
        if let Some(trigger) = trigger {
            context["triggerCharacter"] = json!(trigger.to_string());
        }
        let extra = json!({ "context": context });
        let answer = sync.ask_at("textDocument/signatureHelp", &text, cursor, extra, cx);
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                // Asked again, or put away, since.
                if this.signature_asked != asked {
                    return;
                }
                this.signature = answer.ok().and_then(|answer| features::signature(&answer));
                cx.notify();
            });
        })
        .detach();
    }

    // --- Drawing ---

    /// Where the cursor was last drawn, in the window.
    fn cursor_bounds(&self, cx: &App) -> Option<Bounds<Pixels>> {
        let Content::Ready(state) = &self.content else {
            return None;
        };
        let state = state.read(cx);
        let cursor = state.cursor();
        state.range_to_bounds(&(cursor..cursor))
    }

    fn popup() -> gpui_kit::Div {
        div()
            .rounded_md()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_lg()
            .occlude()
    }

    pub(super) fn render_signature(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let signature = self.signature.as_ref()?;
        let at = self.cursor_bounds(cx)?;
        let style = gpui_kit::HighlightStyle {
            color: Some(theme::blue()),
            font_weight: Some(gpui_kit::FontWeight::BOLD),
            ..Default::default()
        };
        let label = gpui_kit::StyledText::new(signature.label.clone())
            .with_highlights(signature.parameter.clone().map(|range| (range, style)));
        let popup = Self::popup()
            .px_2()
            .py_1()
            .max_w(px(560.))
            .flex()
            .flex_col()
            .gap_1()
            .text_size(px(12.))
            .child(div().flex().gap_2().child(div().font_family("Menlo").child(label)).children(
                (signature.count > 1).then(|| {
                    div().flex_none().text_color(theme::overlay()).child(format!(
                        "{}/{}",
                        signature.index + 1,
                        signature.count
                    ))
                }),
            ))
            .children(signature.documentation.as_ref().map(|said| {
                // The first paragraph says what it is; the rest is on hover.
                let first = said.split("\n\n").next().unwrap_or_default();
                let first: String = first.chars().take(320).collect();
                div().text_color(theme::subtext()).child(first)
            }));
        Some(
            deferred(
                anchored()
                    .position(at.origin)
                    .anchor(Anchor::BottomLeft)
                    .snap_to_window()
                    // A gap between it and the line, inside what is measured.
                    .child(div().pb_1().child(popup)),
            )
            .into_any_element(),
        )
    }

    pub(super) fn render_rename(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rename = self.rename.as_ref()?;
        let popup = Self::popup()
            .w(px(280.))
            .flex()
            .flex_col()
            .text_size(px(12.))
            .child(div().px_1().child(Input::new(&rename.input).appearance(false)))
            .child(
                div()
                    .px_2()
                    .pb_1()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(format!("Rename {}: Enter to rename, Escape to cancel", rename.old)),
            );
        // Under the name, where it can be seen; else at the top.
        Some(match self.cursor_bounds(cx) {
            Some(at) => deferred(
                anchored()
                    .position(at.bottom_left())
                    .anchor(Anchor::TopLeft)
                    .snap_to_window()
                    .child(div().pt_1().child(popup)),
            )
            .into_any_element(),
            None => div()
                .absolute()
                .top_2()
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(popup)
                .into_any_element(),
        })
    }

    pub(super) fn render_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.picker.as_ref()?;
        let matches = self.picker_matches(cx);
        let mut list = div()
            .id("editor-picker-list")
            .max_h(px(320.))
            .overflow_y_scroll()
            .track_scroll(&picker.scroll)
            .py_1();
        if matches.is_empty() {
            list = list.child(div().px_3().py_2().text_color(theme::overlay()).child("No matches"));
        }
        for (shown, index) in matches.iter().enumerate() {
            let row = &picker.rows[*index];
            list = list.child(
                div()
                    .id(SharedString::from(format!("editor-picker-{shown}")))
                    .mx_1()
                    .px_2()
                    .py_1()
                    .pl(px(8. + 14. * row.depth as f32))
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded_md()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .when(shown == picker.selected, |row| row.bg(theme::surface1()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(picker) = &mut this.picker {
                            picker.selected = shown;
                        }
                        this.pick(window, cx);
                    }))
                    .child(div().flex_none().child(row.label.clone()))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(theme::overlay())
                            .child(row.detail.clone()),
                    ),
            );
        }
        let frame = Self::popup()
            .w(px(620.))
            .max_w_full()
            .flex()
            .flex_col()
            .child(div().p_1().child(Input::new(&picker.input).appearance(false)))
            .child(div().h(px(1.)).bg(theme::surface1()))
            .child(list);
        Some(
            div()
                .absolute()
                .top_2()
                .left_0()
                .right_0()
                .px_2()
                .flex()
                .justify_center()
                .child(frame)
                .into_any_element(),
        )
    }
}

#[cfg(any(test, feature = "test-support"))]
impl EditorView {
    /// Whether the file's language server has come up.
    pub fn server_ready(&self) -> bool {
        self.sync.as_ref().is_some_and(|sync| sync.capabilities().is_some())
    }

    pub fn text(&self, cx: &App) -> String {
        self.text_and_cursor(cx).map(|(text, _)| text).unwrap_or_default()
    }

    /// Put the cursor at a byte of the text.
    pub fn set_cursor(&self, at: usize, cx: &mut App) {
        if let Content::Ready(state) = &self.content {
            state.update(cx, |state, cx| state.set_selected_range(at..at, cx));
        }
    }

    /// Select a byte range of the text.
    pub fn set_selected_range_for_test(&self, range: std::ops::Range<usize>, cx: &mut App) {
        if let Content::Ready(state) = &self.content {
            state.update(cx, |state, cx| state.set_selected_range(range, cx));
        }
    }

    /// The line the cursor is on, from 0.
    pub fn cursor_line(&self, cx: &App) -> Option<u32> {
        match &self.content {
            Content::Ready(state) => Some(state.read(cx).cursor_position().line),
            _ => None,
        }
    }

    pub fn asking_new_name(&self) -> bool {
        self.rename.is_some()
    }

    /// What was last said under the text, and the last failure.
    pub fn messages(&self) -> (Option<String>, Option<String>) {
        (self.said.clone(), self.notice.clone())
    }

    /// The labels the list shows now.
    pub fn picker_labels(&self, cx: &App) -> Vec<String> {
        let Some(picker) = &self.picker else {
            return Vec::new();
        };
        self.picker_matches(cx).iter().map(|index| picker.rows[*index].label.clone()).collect()
    }

    pub fn shown_signature(&self) -> Option<(String, Option<String>)> {
        self.signature.as_ref().map(|signature| {
            let parameter =
                signature.parameter.clone().map(|range| signature.label[range].to_owned());
            (signature.label.clone(), parameter)
        })
    }
}

#[cfg(test)]
#[path = "language_served_tests.rs"]
mod served;

#[cfg(test)]
mod tests {
    use super::*;

    fn place(uri: &str, line: u64, character: u64) -> Place {
        let at = features::Position { line, character };
        Place { uri: uri.to_owned(), start: at, end: at }
    }

    #[test]
    fn references_are_listed_with_their_lines() {
        let places = [
            place("file:///ws/app/src/a.rs", 1, 4),
            place("file:///ws/app/src/b.rs", 0, 2),
            place("file:///elsewhere/c.rs", 9, 0),
            place("untitled:nothing", 0, 0),
        ];
        let mut asked = Vec::new();
        let mut text_of = |uri: &str| {
            asked.push(uri.to_owned());
            match uri {
                "file:///ws/app/src/a.rs" => Some("first\n    let name = 1;\r\n".to_owned()),
                "file:///ws/app/src/b.rs" => Some("  name()\n".to_owned()),
                _ => None,
            }
        };
        let rows = reference_rows(&places, "file:///ws/app/src/a.rs", "/ws/app", &mut text_of);
        let shown: Vec<(&str, &str)> =
            rows.iter().map(|row| (row.label.as_str(), row.detail.as_str())).collect();
        assert_eq!(
            shown,
            [("src/a.rs:2", "let name = 1;"), ("src/b.rs:1", "name()"), ("/elsewhere/c.rs:10", "")]
        );
        // One in this file is a place in it; one in another, a line of that file.
        assert_eq!(rows[0].target, Target::Here { line: 1, character: 4 });
        assert_eq!(rows[1].target, Target::File { path: "/ws/app/src/b.rs".into(), line: 1 });
        assert_eq!(asked.len(), 3, "each file is read once");
    }

    #[test]
    fn a_rename_that_left_files_changed_says_which() {
        let whole = Failed::from("b.txt was changed on disk meanwhile".to_owned());
        assert_eq!(
            not_renamed(&whole, "/ws/app"),
            "Not renamed: b.txt was changed on disk meanwhile."
        );
        let part = Failed {
            why: "c.txt could not be written: the disk is full".to_owned(),
            left_changed: vec!["/ws/app/src/a.txt".into(), "/ws/app/b.txt".into()],
        };
        assert_eq!(
            not_renamed(&part, "/ws/app"),
            "Renamed only in part: c.txt could not be written: the disk is full. \
             Already changed on disk, and not put back: src/a.txt, b.txt."
        );
    }

    #[test]
    fn a_list_is_narrowed_by_what_is_typed() {
        let row = |label: &str, detail: &str| Row {
            label: label.to_owned(),
            detail: detail.to_owned(),
            depth: 0,
            target: Target::Here { line: 0, character: 0 },
        };
        let rows = [row("render_status", "function"), row("Status", "class"), row("run", "method")];
        assert_eq!(matching(&rows, "  ", true), [0, 1, 2]);
        // Ranked: the better match first. Unranked: the order they are in.
        assert_eq!(matching(&rows, "status", true), [1, 0]);
        assert_eq!(matching(&rows, "status", false), [0, 1]);
        // What is beside the name is matched too.
        assert_eq!(matching(&rows, "method", true), [2]);
        assert!(matching(&rows, "zzz", true).is_empty());
    }

    #[test]
    fn symbols_are_rows_set_in_by_their_depth() {
        let at = features::Position { line: 3, character: 7 };
        let symbols = [
            Symbol { name: "Shape".into(), detail: None, kind: 5, depth: 0, at },
            Symbol {
                name: "area".into(),
                detail: Some("(): number".into()),
                kind: 6,
                depth: 1,
                at,
            },
        ];
        let rows = symbol_rows(&symbols);
        assert_eq!(
            (rows[0].label.as_str(), rows[0].detail.as_str(), rows[0].depth),
            ("Shape", "class", 0)
        );
        assert_eq!(rows[1].detail, "method  (): number");
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].target, Target::Here { line: 3, character: 7 });
    }

    #[test]
    fn parse_editor_show_rejects_malformed_or_unknown_values() {
        assert_eq!(parse_editor_show("code-actions@8+6"), Some(("code-actions", Some(8), 6)));
        assert_eq!(parse_editor_show("symbols"), Some(("symbols", None, 0)));
        assert_eq!(
            parse_editor_show("code-action-apply@2+2"),
            Some(("code-action-apply", Some(2), 2))
        );
        assert_eq!(parse_editor_show("code-action-apply@oops+2"), None);
        assert_eq!(parse_editor_show("code-action-apply@2+bad"), None);
        assert_eq!(parse_editor_show("unknown@5"), None);
        assert_eq!(parse_editor_show(""), None);
    }
}
