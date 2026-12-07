//! Language servers in the editor: keeping a server told about a file as
//! it is edited, and asking it for hovers, definitions and completions.
//!
//! `tempest-lsp` does the talking; this adapts it to the editor
//! component's provider traits. Requests block, so each runs on the
//! background executor.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use gpui_kit::component::input::{
    CodeActionProvider, CompletionProvider, DefinitionProvider, EditorState, HoverProvider, Rope,
    RopeExt,
};
use gpui_kit::{App, Task, Window};
use lsp_types::{CompletionContext, CompletionResponse, Hover, Location, LocationLink};
use serde_json::{Value, json};
use tempest_lsp::edits::EditHunk;
use tempest_lsp::registry::{DocumentSnapshot, Registry, RegistryEvents, ServerState};

/// Whether any character of the text takes two UTF-16 units: only then do
/// a server's columns and the editor's differ.
pub fn has_wide_characters(text: &str) -> bool {
    text.chars().any(|c| c.len_utf16() > 1)
}

/// A range as a server gave it, columns in UTF-16 units, with its columns
/// counted in characters as the editor counts them.
pub fn range_in_characters(text: &str, range: lsp_types::Range) -> lsp_types::Range {
    let convert = |position: lsp_types::Position| {
        let line = text.split('\n').nth(position.line as usize).unwrap_or_default();
        let (mut units, mut characters) = (0, 0);
        for c in line.chars() {
            if units >= position.character {
                break;
            }
            units += c.len_utf16() as u32;
            characters += 1;
        }
        lsp_types::Position::new(position.line, characters)
    };
    lsp_types::Range::new(convert(range.start), convert(range.end))
}

/// What the language servers report, on its way to the main thread.
pub enum LspNotice {
    State(ServerState),
    Diagnostics { server_id: String, uri: String, version: Option<i64>, diagnostics: Value },
}

/// Passes the registry's reports, which arrive on its threads, into a
/// channel the main view reads.
pub struct Notices(pub futures::channel::mpsc::UnboundedSender<LspNotice>);

impl RegistryEvents for Notices {
    fn state(&self, state: ServerState) {
        let _ = self.0.unbounded_send(LspNotice::State(state));
    }

    fn diagnostics(
        &self,
        server_id: String,
        uri: String,
        version: Option<i64>,
        diagnostics: Value,
    ) {
        let _ =
            self.0.unbounded_send(LspNotice::Diagnostics { server_id, uri, version, diagnostics });
    }
}

/// What an editor needs to reach its file's language server.
#[derive(Clone)]
pub struct LspContext {
    pub registry: Registry,
    pub workspace_path: String,
}

/// How long a hover or definition may take before it is given up on.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Says why something asked of the server was not done.
pub type Refused = Box<dyn Fn(String, &mut App)>;

/// Snapshot captured when `textDocument/codeAction` was requested, so a chosen
/// action only applies to the same document text, version, and server.
#[derive(Clone, Default)]
struct ActionSnapshot {
    text: String,
    version: i64,
    server_id: Option<String>,
    generation: Option<u64>,
    can_resolve: bool,
}

/// One open file's link to its language server.
pub struct DocumentSync {
    registry: Registry,
    workspace_path: String,
    /// SSH host machine name when `workspace_path` is `ssh://<machine>/…`.
    remote_machine: Option<String>,
    pub uri: String,
    language_id: String,
    /// Stable server id for routing diagnostics (even while stopping).
    stable_server_id: Option<String>,
    version: Cell<i64>,
    /// The snapshot the code actions last offered were about.
    last_actions: std::cell::RefCell<ActionSnapshot>,
    /// The latest raw diagnostics published for this document, forwarded to
    /// `textDocument/codeAction` so diagnostic quick fixes are offered.
    diagnostics: std::cell::RefCell<Vec<Value>>,
    /// Set once LSP is detached for this editor; blocks any further provider
    /// requests or in-flight code-action applications.
    detached: Rc<Cell<bool>>,
    /// Told why a code action chosen was not made.
    refused: Rc<std::cell::RefCell<Option<Refused>>>,
    /// The editor's text has changed since the server was last told.
    stale: Cell<bool>,
}

/// The `file://` URI of a path, as language servers name documents.
pub fn file_uri(path: &str) -> String {
    tempest_lsp::file_uri(path)
}

/// The path a `file://` URI names, if it is one.
pub fn uri_path(uri: &str) -> Option<String> {
    tempest_lsp::uri_path(uri)
}

impl DocumentSync {
    /// Tell the language's server the file is open, starting the server
    /// if need be. `None` when no server is known for the language.
    pub fn open(
        registry: Registry,
        workspace_path: &str,
        path: &str,
        language_id: &str,
        text: &str,
    ) -> Option<Rc<DocumentSync>> {
        let uri = tempest_lsp::document_uri(path);
        if !registry.did_open(workspace_path, &uri, language_id, 1, text) {
            return None;
        }
        let stable_server_id = registry.server_id(workspace_path, language_id);
        let remote_machine =
            tempest_lsp::parse_host_path(workspace_path).map(|(machine, _)| machine.to_owned());
        Some(Rc::new(DocumentSync {
            registry,
            workspace_path: workspace_path.to_owned(),
            remote_machine,
            uri,
            language_id: language_id.to_owned(),
            stable_server_id,
            version: Cell::new(1),
            stale: Cell::new(false),
            last_actions: Default::default(),
            diagnostics: Default::default(),
            detached: Rc::new(Cell::new(false)),
            refused: Default::default(),
        }))
    }

    /// Detach this document from LSP: invalidate cached diagnostics and refuse
    /// any pending or subsequent provider requests.
    pub fn detach(&self) {
        self.detached.set(true);
        self.diagnostics.borrow_mut().clear();
        *self.refused.borrow_mut() = None;
    }

    /// Whether LSP has been detached for this editor.
    pub fn is_detached(&self) -> bool {
        self.detached.get()
    }

    /// Remember the latest diagnostics the server published for this document.
    /// Returns `false` if this document was detached or if a versioned
    /// publication is for an older document version.
    pub fn set_diagnostics(&self, version: Option<i64>, diagnostics: &Value) -> bool {
        if self.is_detached() {
            return false;
        }
        if version.is_some_and(|v| v != self.version.get()) {
            return false;
        }
        let list = diagnostics.as_array().cloned().unwrap_or_default();
        *self.diagnostics.borrow_mut() = list;
        true
    }

    /// Who is told why a code action chosen was not made.
    pub fn on_refused(&self, refused: Refused) {
        *self.refused.borrow_mut() = Some(refused);
    }

    /// The text changed; the server is told at the next [`Self::flush`].
    /// Clears cached diagnostics so a code action requested before the next
    /// publication does not forward obsolete ranges.
    pub fn mark_changed(&self) {
        self.stale.set(true);
        self.diagnostics.borrow_mut().clear();
    }

    /// Send the text to the server if it has changed since the last time.
    /// The whole text goes each time, as in Tempest 2.
    pub fn flush(&self, text: &str) {
        if !self.stale.replace(false) {
            return;
        }
        let version = self.version.get() + 1;
        self.version.set(version);
        self.registry.did_change(&self.workspace_path, &self.uri, &self.language_id, version, text);
    }

    /// What a background thread needs to ask the server to format this
    /// document. The snapshot and formatting request are enqueued atomically
    /// on the background thread (no UI-thread serialization); when `revision`
    /// is given, a stale worker skips sending `didChange` if the editor has
    /// already moved on.
    pub fn format_handle(&self, revision: Option<(Arc<AtomicU64>, u64)>) -> LspFormat {
        LspFormat {
            registry: self.registry.clone(),
            workspace_path: self.workspace_path.clone(),
            uri: self.uri.clone(),
            language_id: self.language_id.clone(),
            revision,
        }
    }

    /// The text was replaced wholesale (reloaded from disk).
    pub fn replaced(&self, text: &str) {
        self.mark_changed();
        self.flush(text);
    }

    /// Ask the server about a position, on a background thread.
    fn request(
        &self,
        method: &'static str,
        text: &Rope,
        offset: usize,
        extra: Value,
        cx: &mut App,
    ) -> Task<Result<Value>> {
        // The answer must be about the text as it is now.
        if self.stale.get() {
            self.flush(&text.to_string());
        }
        // The editor counts a column in characters; servers count it in
        // UTF-16 units, which differ after an emoji and the like.
        let position = text.offset_to_position(offset);
        let line_start = text.position_to_offset(&lsp_types::Position::new(position.line, 0));
        let whole = text.to_string();
        let column = whole
            .get(line_start..offset)
            .map_or(position.character, |before| before.encode_utf16().count() as u32);
        let mut params = json!({
            "textDocument": { "uri": self.uri },
            "position": { "line": position.line, "character": column },
        });
        if let (Some(params), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
            params.extend(extra.clone());
        }
        let (registry, workspace, language) =
            (self.registry.clone(), self.workspace_path.clone(), self.language_id.clone());
        cx.background_executor().spawn(async move {
            match registry.request(&workspace, &language, method, params, REQUEST_TIMEOUT) {
                // No server, or not ready yet: nothing to show.
                None => Ok(Value::Null),
                Some(answer) => answer.map_err(|error| anyhow!("{method}: {error}")),
            }
        })
    }
}

impl DocumentSync {
    /// What the file's server said it can do; `None` until it is ready.
    pub fn capabilities(&self) -> Option<Value> {
        self.registry.ready_process(&self.workspace_path, &self.language_id)?.capabilities()
    }

    /// The stable server id for this document, even if the server just stopped.
    pub fn stable_server_id(&self) -> Option<&str> {
        self.stable_server_id.as_deref()
    }

    /// The current process generation of this document's server.
    pub fn server_generation(&self) -> Option<u64> {
        self.registry.generation(&self.workspace_path, &self.language_id)
    }

    /// Which server the file is told to: two files with the same one are
    /// both known to it as they are in their editors.
    pub fn server_id(&self) -> Option<String> {
        self.registry.state(&self.workspace_path, &self.language_id).map(|state| state.id)
    }

    /// The version of the file the server was last told: what an answer
    /// of its is about, if nothing has been told it since.
    pub fn told_version(&self) -> Option<i64> {
        self.registry.document_version(&self.workspace_path, &self.language_id, &self.uri)
    }

    /// The workspace the file's server works in.
    pub fn workspace_path(&self) -> &str {
        &self.workspace_path
    }

    /// The SSH host machine name when this document lives on a remote host.
    pub fn remote_machine(&self) -> Option<&str> {
        self.remote_machine.as_deref()
    }

    /// The filesystem path of the workspace as the language server sees it
    /// (strips `ssh://<machine>` for host worktrees).
    pub fn workspace_fs_path(&self) -> &str {
        tempest_lsp::parse_host_path(&self.workspace_path)
            .map_or(self.workspace_path.as_str(), |(_, remote)| remote)
    }

    /// Convert a `file://` URI returned by the server into the path Tempest
    /// uses to open tabs (`ssh://<machine><path>` for host documents, or plain
    /// `<path>` for local documents).
    pub fn to_app_path(&self, uri: &str) -> Option<String> {
        let path = uri_path(uri)?;
        match &self.remote_machine {
            Some(machine) => tempest_core::hosts::host_path(machine, &path),
            None => Some(path),
        }
    }

    /// Files Tempest changed on disk for this document's server (those a
    /// rename reached that no editor had open): servers are told, since
    /// they may not be watching for themselves.
    /// Paths are absolute, as the server named them. Matched against its
    /// watchers and sent on a background thread: a rename can reach many.
    pub fn files_changed(&self, paths: Vec<String>, cx: &App) {
        if paths.is_empty() {
            return;
        }
        let changes: Vec<_> = paths
            .into_iter()
            .map(|path| (path, tempest_lsp::watched::FileChange::Changed))
            .collect();
        let (registry, workspace, language) =
            (self.registry.clone(), self.workspace_path.clone(), self.language_id.clone());
        cx.background_executor()
            .spawn(async move { registry.files_changed(&workspace, &language, &changes) })
            .detach();
    }

    /// Ask the server about a place in the text (a byte of it), on a
    /// background thread. `extra` is added to the request's parameters.
    pub fn ask_at(
        &self,
        method: &'static str,
        text: &str,
        offset: usize,
        extra: Value,
        cx: &mut App,
    ) -> Task<Result<Value>> {
        // The answer must be about the text as it is now.
        self.flush(text);
        let mut params = json!({
            "textDocument": { "uri": self.uri },
            "position": position_at(text, offset),
        });
        if let (Some(params), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
            params.extend(extra.clone());
        }
        self.ask(method, params, cx)
    }

    /// Ask the server about the document as a whole.
    pub fn ask_document(
        &self,
        method: &'static str,
        text: &str,
        cx: &mut App,
    ) -> Task<Result<Value>> {
        self.flush(text);
        self.ask(method, json!({ "textDocument": { "uri": self.uri } }), cx)
    }

    /// Ask the server something that is not about one position, on a
    /// background thread. Nothing comes back where there is no server.
    fn ask(&self, method: &'static str, params: Value, cx: &mut App) -> Task<Result<Value>> {
        let (registry, workspace, language) =
            (self.registry.clone(), self.workspace_path.clone(), self.language_id.clone());
        cx.background_executor().spawn(async move {
            match registry.request(&workspace, &language, method, params, REQUEST_TIMEOUT) {
                None => Ok(Value::Null),
                Some(answer) => answer.map_err(|error| anyhow!("{method}: {error}")),
            }
        })
    }
}

/// Where a byte of the text is, as a server counts: lines from 0, and
/// columns in UTF-16 units.
pub fn position_at(text: &str, offset: usize) -> lsp_types::Position {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    lsp_types::Position::new(
        before.matches('\n').count() as u32,
        before[line_start..].encode_utf16().count() as u32,
    )
}

/// The text with a code action's edits made to it, or why they cannot be.
/// As for a rename, edits that overlap, or that start or end inside a
/// character, are refused whole: made in part, or moved to the next
/// character, they would change the text in a way the server did not mean.
pub fn with_edits(text: &str, edits: &[lsp_types::TextEdit]) -> Result<String, String> {
    let edits = serde_json::to_value(edits).unwrap_or(Value::Null);
    tempest_lsp::edits::apply_text_edits(text, &edits)
        .ok_or_else(|| "Not changed: the language server's edits could not be applied.".to_owned())
}

/// The edits a workspace edit makes to one document.
fn edits_for(edit: &lsp_types::WorkspaceEdit, uri: &str) -> Vec<lsp_types::TextEdit> {
    let mut found = Vec::new();
    for (target, edits) in edit.changes.iter().flatten() {
        if target.as_str() == uri {
            found.extend(edits.iter().cloned());
        }
    }
    let documents = match &edit.document_changes {
        Some(lsp_types::DocumentChanges::Edits(edits)) => edits.iter().collect(),
        Some(lsp_types::DocumentChanges::Operations(operations)) => operations
            .iter()
            .filter_map(|operation| match operation {
                lsp_types::DocumentChangeOperation::Edit(edit) => Some(edit),
                lsp_types::DocumentChangeOperation::Op(_) => None,
            })
            .collect::<Vec<_>>(),
        None => Vec::new(),
    };
    for document in documents.into_iter().filter(|d| d.text_document.uri.as_str() == uri) {
        found.extend(document.edits.iter().map(|edit| match edit {
            lsp_types::OneOf::Left(edit) => edit.clone(),
            lsp_types::OneOf::Right(annotated) => annotated.text_edit.clone(),
        }));
    }
    found
}

/// Whether a workspace edit changes this one document and nothing else:
/// no other file, and no file made, renamed or deleted.
fn only_this_document(edit: &lsp_types::WorkspaceEdit, uri: &str) -> bool {
    let changes = edit.changes.iter().flatten().all(|(target, _)| target.as_str() == uri);
    let documents = match &edit.document_changes {
        None => true,
        Some(lsp_types::DocumentChanges::Edits(edits)) => {
            edits.iter().all(|edit| edit.text_document.uri.as_str() == uri)
        }
        Some(lsp_types::DocumentChanges::Operations(operations)) => {
            operations.iter().all(|operation| match operation {
                lsp_types::DocumentChangeOperation::Edit(edit) => {
                    edit.text_document.uri.as_str() == uri
                }
                lsp_types::DocumentChangeOperation::Op(_) => false,
            })
        }
    };
    changes && documents
}

/// Whether a server's `codeActionProvider` advertises `resolveProvider: true`.
pub fn can_resolve_code_actions(capabilities: Option<&Value>) -> bool {
    capabilities
        .and_then(|caps| caps.get("codeActionProvider"))
        .and_then(|provider| provider.get("resolveProvider"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Whether any versioned `TextDocumentEdit` for `uri` targets a document
/// version different from `expected`.
fn document_version_matches(edit: &lsp_types::WorkspaceEdit, uri: &str, expected: i64) -> bool {
    let documents: Vec<&lsp_types::TextDocumentEdit> = match &edit.document_changes {
        Some(lsp_types::DocumentChanges::Edits(edits)) => edits.iter().collect(),
        Some(lsp_types::DocumentChanges::Operations(operations)) => operations
            .iter()
            .filter_map(|operation| match operation {
                lsp_types::DocumentChangeOperation::Edit(edit) => Some(edit),
                lsp_types::DocumentChangeOperation::Op(_) => None,
            })
            .collect(),
        None => Vec::new(),
    };
    documents
        .into_iter()
        .filter(|d| d.text_document.uri.as_str() == uri)
        .all(|d| d.text_document.version.is_none_or(|version| i64::from(version) == expected))
}

/// The published diagnostics whose half-open LSP range overlaps `[start, end)`,
/// with explicit point semantics for collapsed cursors and zero-width
/// diagnostics, for `textDocument/codeAction`'s `context.diagnostics`.
pub fn diagnostics_in_range(
    diagnostics: &[Value],
    start: lsp_types::Position,
    end: lsp_types::Position,
) -> Vec<Value> {
    let pos = |value: &Value| -> Option<(u64, u64)> {
        Some((value.get("line")?.as_u64()?, value.get("character")?.as_u64()?))
    };
    let req_start = (u64::from(start.line), u64::from(start.character));
    let req_end = (u64::from(end.line), u64::from(end.character));
    diagnostics
        .iter()
        .filter(|diag| {
            let Some(range) = diag.get("range") else {
                return false;
            };
            let (Some(d_start), Some(d_end)) = (pos(&range["start"]), pos(&range["end"])) else {
                return false;
            };
            if req_start == req_end {
                if d_start == d_end {
                    d_start == req_start
                } else {
                    d_start <= req_start && req_start < d_end
                }
            } else if d_start == d_end {
                req_start <= d_start && d_start < req_end
            } else {
                d_start < req_end && req_start < d_end
            }
        })
        .cloned()
        .collect()
}

/// The code actions among a server's answer. Bare commands and command-bearing
/// actions are left out (Tempest applies local document edits only); lazy
/// actions without an edit are offered only when `can_resolve` is true.
pub fn code_actions_in(answer: Value, can_resolve: bool) -> Vec<lsp_types::CodeAction> {
    let Value::Array(items) = answer else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter(|item| !item["command"].is_string())
        .filter_map(|item| serde_json::from_value::<lsp_types::CodeAction>(item).ok())
        .filter(|action| action.disabled.is_none() && action.command.is_none())
        .filter(|action| action.edit.is_some() || can_resolve)
        .collect()
}

impl CodeActionProvider for Provider {
    fn id(&self) -> gpui_kit::SharedString {
        "tempest-lsp".into()
    }

    fn code_actions(
        &self,
        state: gpui_kit::Entity<EditorState>,
        range: std::ops::Range<usize>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<lsp_types::CodeAction>>> {
        if self.0.is_detached() {
            return Task::ready(Ok(Vec::new()));
        }
        let text = state.read(cx).text().to_string();
        // The answer must be about the text as it is now.
        if self.0.stale.get() {
            self.0.flush(&text);
        }
        let version = self.0.version.get();
        let server_id = self.0.server_id();
        let generation = self.0.server_generation();
        let can_resolve = can_resolve_code_actions(self.0.capabilities().as_ref());
        let start = position_at(&text, range.start);
        let end = position_at(&text, range.end);
        let diagnostics = diagnostics_in_range(&self.0.diagnostics.borrow(), start, end);
        let params = json!({
            "textDocument": { "uri": self.0.uri },
            "range": {
                "start": start,
                "end": end,
            },
            "context": { "diagnostics": diagnostics, "triggerKind": 1 },
        });
        let answer = self.0.ask("textDocument/codeAction", params, cx);
        // Remembered: the actions are about this text, version, and server.
        *self.0.last_actions.borrow_mut() =
            ActionSnapshot { text, version, server_id, generation, can_resolve };
        let own = self.0.uri.clone();
        cx.background_executor().spawn(async move {
            // One that would change another file as well is not offered:
            // half of a change is worse than none.
            let mut actions = code_actions_in(answer.await?, can_resolve);
            actions.retain(|action| {
                action.edit.as_ref().is_none_or(|edit| {
                    only_this_document(edit, &own) && document_version_matches(edit, &own, version)
                })
            });
            Ok(actions)
        })
    }

    fn perform_code_action(
        &self,
        state: gpui_kit::Entity<EditorState>,
        action: lsp_types::CodeAction,
        _push_to_history: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let detached = self.0.detached.clone();
        let snapshot = self.0.last_actions.borrow().clone();
        let current_server = self.0.server_id();
        let current_generation = self.0.server_generation();
        let own = self.0.uri.clone();
        let refused_to = self.0.refused.clone();
        let needs_resolve = action.edit.is_none();
        let same_server =
            current_server == snapshot.server_id && current_generation == snapshot.generation;
        let resolved = (!detached.get() && same_server && needs_resolve && snapshot.can_resolve)
            .then(|| {
                let whole = serde_json::to_value(&action).unwrap_or(Value::Null);
                self.0.ask("codeAction/resolve", whole, cx)
            });
        window.spawn(cx, async move |cx| {
            let report = |why: String, cx: &mut gpui_kit::AsyncWindowContext| -> Result<()> {
                if let Some(refused) = refused_to.borrow().as_ref() {
                    let _ = cx.update(|_, cx| refused(why.clone(), cx));
                }
                Err(anyhow!(why))
            };
            if detached.get() {
                return report("Not changed: language servers were turned off.".to_owned(), cx);
            }
            if !same_server {
                return report("Not changed: the language server restarted.".to_owned(), cx);
            }
            let action = if needs_resolve {
                let Some(answer) = resolved else {
                    return report(
                        "Not changed: the language server cannot resolve this code action."
                            .to_owned(),
                        cx,
                    );
                };
                match answer.await {
                    Ok(value) => match serde_json::from_value::<lsp_types::CodeAction>(value) {
                        Ok(resolved) => resolved,
                        Err(_) => {
                            return report(
                                "Not changed: the language server returned an invalid code action."
                                    .to_owned(),
                                cx,
                            );
                        }
                    },
                    Err(error) => {
                        return report(
                            format!("Not changed: could not resolve code action ({error})."),
                            cx,
                        );
                    }
                }
            } else {
                action
            };
            if let Some(disabled) = action.disabled {
                return report(format!("Not changed: {}", disabled.reason), cx);
            }
            if action.command.is_some() {
                return report(
                    "Not changed: this code action requires running a server command.".to_owned(),
                    cx,
                );
            }
            let Some(edit) = action.edit else {
                return report("Not changed: the code action returned no edits.".to_owned(), cx);
            };
            if !document_version_matches(&edit, &own, snapshot.version) {
                return report(
                    "Not changed: the edit was for another version of this file.".to_owned(),
                    cx,
                );
            }
            let made = make_action_edit(edit, &own, snapshot.text, &detached, &state, cx).await;
            if let Err(why) = made {
                return report(why, cx);
            }
            Ok(())
        })
    }
}

/// Make a code action's edit to the document, or say why it was not made.
/// The new text is worked out off the main thread, from the text the
/// actions were asked about; it replaces the editor's only if that is
/// still the text there and LSP is still attached.
async fn make_action_edit(
    edit: lsp_types::WorkspaceEdit,
    own: &str,
    asked_about: String,
    detached: &Rc<Cell<bool>>,
    state: &gpui_kit::Entity<EditorState>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<(), String> {
    // All of it is in this document, or none of it is done: half of a
    // change is worse than none.
    if !only_this_document(&edit, own) {
        return Err("Not changed: the action would also change other files.".to_owned());
    }
    let edits = edits_for(&edit, own);
    let changed = cx
        .background_executor()
        .spawn(
            async move { with_edits(&asked_about, &edits).map(|changed| (asked_about, changed)) },
        )
        .await;
    let (before, changed) = changed?;
    if detached.get() {
        return Err("Not changed: language servers were turned off.".to_owned());
    }
    let updated = state.update_in(cx, |state, window, cx| {
        // The places it names are in the text it was asked about: typed in
        // since, the text is another, and is left alone.
        if *state.text() != before {
            return Err("Not changed: the text was changed meanwhile.".to_owned());
        }
        if changed != before {
            let cursor = state.cursor_position();
            state.set_value(changed, window, cx);
            state.set_cursor_position(cursor, window, cx);
            // Setting the text says nothing of it; say it, so that the
            // file is marked unsaved and the server is told.
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        }
        Ok(())
    });
    updated.map_err(|_| "Not changed: the editor was closed.".to_owned())?
}

impl Drop for DocumentSync {
    fn drop(&mut self) {
        self.registry.did_close(&self.workspace_path, &self.uri, &self.language_id);
    }
}

/// Formatting by the document's language server, usable off the main thread.
pub struct LspFormat {
    registry: Registry,
    workspace_path: String,
    uri: String,
    language_id: String,
    /// When set, checked under the registry lock before publishing `didChange`
    /// so a delayed worker cannot overwrite a newer editor snapshot on the server.
    revision: Option<(Arc<AtomicU64>, u64)>,
}

impl LspFormat {
    /// Whether a server is running for the document and says it formats.
    pub fn available(&self) -> bool {
        self.registry
            .ready_process(&self.workspace_path, &self.language_id)
            .and_then(|process| process.capabilities())
            .is_some_and(|capabilities| {
                tempest_lsp::edits::advertises_formatting(&capabilities, false)
            })
    }

    /// Whether a server is running for the document and says it formats ranges.
    pub fn available_range(&self) -> bool {
        self.registry
            .ready_process(&self.workspace_path, &self.language_id)
            .and_then(|process| process.capabilities())
            .is_some_and(|capabilities| {
                tempest_lsp::edits::advertises_formatting(&capabilities, true)
            })
    }

    /// Whether the document revision this handle was created for is still
    /// current in the editor.
    pub fn is_current(&self) -> bool {
        self.revision
            .as_ref()
            .is_none_or(|(latest, expected)| latest.load(Ordering::Acquire) == *expected)
    }

    /// Atomically publish `text` and send a formatting request under one
    /// registry lock. Returns `Ok(None)` if the revision is already stale or
    /// the server returned no edits.
    fn request_edits(
        &self,
        text: &str,
        method: &str,
        params: Value,
        timeout: Duration,
        label: &str,
    ) -> Result<Option<(String, Vec<EditHunk>)>, String> {
        let snapshot = DocumentSnapshot {
            workspace_path: &self.workspace_path,
            uri: &self.uri,
            language_id: &self.language_id,
            text,
        };
        let answer =
            match self
                .registry
                .request_with_text(snapshot, method, params, timeout, || self.is_current())
            {
                None if !self.is_current() => return Ok(None),
                None => return Err(format!("{label} is not available")),
                Some(answer) => answer.map_err(|error| format!("{label} failed: {error}"))?,
            };
        if answer.is_null() || answer.as_array().is_some_and(Vec::is_empty) {
            return Ok(None);
        }
        let (formatted, hunks) = tempest_lsp::edits::apply_text_edits_with_hunks(text, &answer)
            .ok_or_else(|| format!("{label} failed: the server's edits could not be applied"))?;
        Ok((formatted != text).then_some((formatted, hunks)))
    }

    /// Have the server format `text`. `Ok(None)` when it has nothing to change.
    pub fn format(
        &self,
        text: &str,
        tab_size: u32,
        insert_spaces: bool,
        timeout: Duration,
    ) -> Result<Option<(String, Vec<EditHunk>)>, String> {
        let params = json!({
            "textDocument": { "uri": self.uri },
            "options": { "tabSize": tab_size, "insertSpaces": insert_spaces },
        });
        self.request_edits(text, "textDocument/formatting", params, timeout, "LSP formatting")
    }

    /// Have the server format the byte `range` of `text`, returning the new
    /// text and minimal edit hunks. `Ok(None)` when nothing changes.
    pub fn format_range(
        &self,
        text: &str,
        range: std::ops::Range<usize>,
        tab_size: u32,
        insert_spaces: bool,
        timeout: Duration,
    ) -> Result<Option<(String, Vec<EditHunk>)>, String> {
        let params = json!({
            "textDocument": { "uri": self.uri },
            "range": {
                "start": position_at(text, range.start),
                "end": position_at(text, range.end),
            },
            "options": { "tabSize": tab_size, "insertSpaces": insert_spaces },
        });
        self.request_edits(
            text,
            "textDocument/rangeFormatting",
            params,
            timeout,
            "LSP range formatting",
        )
    }

    /// Have the server format after typing `ch` at byte `offset`, returning
    /// the new text and minimal edit hunks.
    pub fn format_on_type(
        &self,
        text: &str,
        offset: usize,
        ch: char,
        tab_size: u32,
        insert_spaces: bool,
        timeout: Duration,
    ) -> Result<Option<(String, Vec<EditHunk>)>, String> {
        let params = json!({
            "textDocument": { "uri": self.uri },
            "position": position_at(text, offset),
            "ch": ch.to_string(),
            "options": { "tabSize": tab_size, "insertSpaces": insert_spaces },
        });
        self.request_edits(
            text,
            "textDocument/onTypeFormatting",
            params,
            timeout,
            "LSP on-type formatting",
        )
    }
}

/// `textDocument/definition` answers with one location, several, or links.
/// The editor wants links.
pub fn definition_links(answer: Value) -> Vec<LocationLink> {
    let items = match answer {
        Value::Null => return Vec::new(),
        Value::Array(items) => items,
        single => vec![single],
    };
    items
        .into_iter()
        .filter_map(|item| {
            if item.get("targetUri").is_some() {
                return serde_json::from_value::<LocationLink>(item).ok();
            }
            let location = serde_json::from_value::<Location>(item).ok()?;
            Some(LocationLink {
                origin_selection_range: None,
                target_uri: location.uri,
                target_range: location.range,
                target_selection_range: location.range,
            })
        })
        .collect()
}

/// The editor's providers, backed by a document's language server.
pub struct Provider(pub Rc<DocumentSync>);

impl HoverProvider for Provider {
    fn hover(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Option<Hover>>> {
        let answer = self.0.request("textDocument/hover", text, offset, Value::Null, cx);
        cx.background_executor().spawn(async move {
            // A hover the editor cannot read is no hover, not an error.
            Ok(serde_json::from_value::<Option<Hover>>(answer.await?).unwrap_or(None))
        })
    }
}

impl DefinitionProvider for Provider {
    fn definitions(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<LocationLink>>> {
        let answer = self.0.request("textDocument/definition", text, offset, Value::Null, cx);
        // A place in this same document is in the server's columns, which
        // the editor would take for its own.
        let wide = text.to_string();
        let wide = has_wide_characters(&wide).then_some(wide);
        let own = self.0.uri.clone();
        cx.background_executor().spawn(async move {
            let mut links = definition_links(answer.await?);
            if let Some(text) = &wide {
                for link in links.iter_mut().filter(|link| link.target_uri.as_str() == own) {
                    link.target_range = range_in_characters(text, link.target_range);
                    link.target_selection_range =
                        range_in_characters(text, link.target_selection_range);
                }
            }
            Ok(links)
        })
    }
}

impl CompletionProvider for Provider {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let context = serde_json::to_value(&trigger).unwrap_or(Value::Null);
        let answer = self.0.request(
            "textDocument/completion",
            text,
            offset,
            json!({ "context": context }),
            cx,
        );
        // Only a text with such characters in it needs its columns counted again.
        let wide = text.to_string();
        let wide = has_wide_characters(&wide).then_some(wide);
        cx.background_executor().spawn(async move {
            let answer = answer.await?;
            let mut response = serde_json::from_value::<Option<CompletionResponse>>(answer)
                .ok()
                .flatten()
                .unwrap_or(CompletionResponse::Array(Vec::new()));
            if let Some(text) = &wide {
                let items = match &mut response {
                    CompletionResponse::Array(items) => items,
                    CompletionResponse::List(list) => &mut list.items,
                };
                for item in items {
                    match &mut item.text_edit {
                        Some(lsp_types::CompletionTextEdit::Edit(edit)) => {
                            edit.range = range_in_characters(text, edit.range);
                        }
                        Some(lsp_types::CompletionTextEdit::InsertAndReplace(edit)) => {
                            edit.insert = range_in_characters(text, edit.insert);
                            edit.replace = range_in_characters(text, edit.replace);
                        }
                        None => {}
                    }
                    for edit in item.additional_text_edits.iter_mut().flatten() {
                        edit.range = range_in_characters(text, edit.range);
                    }
                }
            }
            Ok(response)
        })
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        // After a word character, or one of the usual member separators.
        new_text.chars().last().is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ':'))
    }
}

/// A registry whose only server is the stand-in of `tempest-lsp`'s tests,
/// serving plain text, so that a `.txt` file has a language server.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use serde_json::Value;
    use tempest_lsp::install::Installer;
    use tempest_lsp::recipes::{Installer as Spec, Recipe};
    use tempest_lsp::registry::{Registry, RegistryEvents, ServerState};

    static RECIPES: [Recipe; 1] = [Recipe {
        name: "fake-ls",
        language_ids: &["plaintext"],
        installer: Spec::System { binary: "fake-ls" },
        args: &[],
    }];

    struct Unheard;

    impl RegistryEvents for Unheard {
        fn state(&self, _: ServerState) {}
        fn diagnostics(&self, _: String, _: String, _: Option<i64>, _: Value) {}
    }

    /// Create the stand-in `fake-ls` launcher script inside `scratch/fake-ls-bin`
    /// and return that directory, or `None` when `python3` is not installed.
    pub fn fake_bin_dir(scratch: &Path) -> Option<std::path::PathBuf> {
        let python = std::process::Command::new("python3").arg("--version").output().ok()?;
        if !python.status.success() {
            return None;
        }
        let bin = scratch.join("fake-ls-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../tempest-lsp/tests/fake_server.py");
        let launcher = bin.join("fake-ls");
        std::fs::write(&launcher, format!("#!/bin/sh\nexec python3 '{script}' \"$@\"\n")).unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        Some(bin)
    }

    /// `None` when `python3`, which the stand-in is written in, is not
    /// installed. `scratch` is a folder to keep its launcher in. Stop its
    /// servers when done: `Registry::stop_all_and_wait`.
    pub fn fake_registry(scratch: &Path) -> Option<Registry> {
        let bin = fake_bin_dir(scratch)?;
        let search_path =
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let installer = Installer::new(scratch.join("fake-ls-install"), search_path.clone());
        Some(Registry::new(&RECIPES, installer, search_path, Box::new(Unheard)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_uris_convert_both_ways() {
        assert_eq!(file_uri("/ws/app/src/main.rs"), "file:///ws/app/src/main.rs");
        assert_eq!(file_uri("/My Code/a+b/é.rs"), "file:///My%20Code/a%2Bb/%C3%A9.rs");
        for path in ["/ws/app/src/main.rs", "/My Code/a+b/é.rs", "/100%/x"] {
            assert_eq!(uri_path(&file_uri(path)).as_deref(), Some(path));
        }
        assert_eq!(uri_path("https://example.com/x"), None);
        assert_eq!(
            uri_path("file:///plain/%zz").as_deref(),
            Some("/plain/%zz"),
            "a stray % is kept"
        );
    }

    #[test]
    fn a_servers_edits_are_made_to_the_text() {
        let text = "let 😀 = 1;\nsecond line\n";
        let at = |line, character| lsp_types::Position::new(line, character);
        // Bytes to positions, across a character of two units.
        let one = text.find('1').unwrap();
        assert_eq!(position_at(text, one), at(0, 9));
        let edit = |from, to, new: &str| lsp_types::TextEdit {
            range: lsp_types::Range::new(from, to),
            new_text: new.to_owned(),
        };
        // Given in any order, made from the end, each where it was meant.
        // Two put in at one place come out in the order given.
        let together = [edit(at(1, 0), at(1, 0), "a"), edit(at(1, 0), at(1, 0), "b")];
        assert_eq!(with_edits(text, &together).unwrap(), "let 😀 = 1;\nabsecond line\n");
        let edits = [edit(at(0, 9), at(0, 10), "2"), edit(at(1, 0), at(1, 6), "third")];
        assert_eq!(with_edits(text, &edits).unwrap(), "let 😀 = 2;\nthird line\n");
        // One that overlaps another refuses the whole action, as a rename
        // does: nothing is made on top of anything, nor left out.
        let clash = [edit(at(1, 0), at(1, 6), "A"), edit(at(1, 3), at(1, 8), "B")];
        assert!(with_edits(text, &clash).is_err());
        // So does one that starts inside the emoji (between its two units),
        // where before it was moved forward to the character's end.
        let inside = [edit(at(0, 5), at(0, 6), "x")];
        assert!(with_edits(text, &inside).is_err());
        let after = [edit(at(0, 6), at(0, 6), "x")];
        assert_eq!(with_edits(text, &after).unwrap(), "let 😀x = 1;\nsecond line\n");
    }

    #[test]
    fn only_actions_that_say_what_to_change_are_offered() {
        let raw = json!([
            { "title": "Run the thing", "command": "thing.run", "arguments": [] },
            { "title": "Import it", "kind": "quickfix", "edit": { "changes": {} } },
            { "title": "Edit and run", "edit": { "changes": {} }, "command": { "title": "c", "command": "x" } },
            { "title": "Later", "data": { "id": 1 } },
            { "title": "Cannot", "edit": { "changes": {} }, "disabled": { "reason": "no" } },
            { "title": "Lazy without data" },
        ]);
        // Without resolveProvider, only eager edit-only actions are offered.
        let eager: Vec<String> =
            code_actions_in(raw.clone(), false).into_iter().map(|a| a.title).collect();
        assert_eq!(eager, ["Import it"]);
        // With resolveProvider, lazy actions (with or without `data`) are offered too.
        let lazy: Vec<String> = code_actions_in(raw, true).into_iter().map(|a| a.title).collect();
        assert_eq!(lazy, ["Import it", "Later", "Lazy without data"]);
        assert!(code_actions_in(Value::Null, true).is_empty());
        assert!(can_resolve_code_actions(Some(
            &json!({ "codeActionProvider": { "resolveProvider": true } })
        )));
        assert!(!can_resolve_code_actions(Some(&json!({ "codeActionProvider": true }))));
    }

    #[test]
    fn code_action_context_uses_half_open_lsp_range_overlap() {
        let diag = |line: u64, start: u64, end: u64, msg: &str| {
            json!({
                "range": {
                    "start": { "line": line, "character": start },
                    "end": { "line": line, "character": end },
                },
                "message": msg,
            })
        };
        let all = vec![
            diag(1, 4, 10, "before"),
            diag(2, 4, 16, "on cursor"),
            diag(2, 16, 16, "zero-width at 16"),
            diag(3, 0, 5, "after"),
        ];
        let at = lsp_types::Position::new;
        // Collapsed cursor strictly inside [4, 16).
        let inside = diagnostics_in_range(&all, at(2, 8), at(2, 8));
        assert_eq!(inside.len(), 1);
        assert_eq!(inside[0]["message"], "on cursor");
        // Collapsed cursor at exclusive end 16 does NOT match [4, 16), matches zero-width [16, 16).
        let at_end = diagnostics_in_range(&all, at(2, 16), at(2, 16));
        assert_eq!(at_end.len(), 1);
        assert_eq!(at_end[0]["message"], "zero-width at 16");
        // Non-empty selection ending at diagnostic start 4 does NOT overlap [4, 16).
        assert!(diagnostics_in_range(&all, at(2, 0), at(2, 4)).is_empty());
        // Non-empty selection [0, 5) overlaps [4, 16).
        let sel = diagnostics_in_range(&all, at(2, 0), at(2, 5));
        assert_eq!(sel.len(), 1);
        assert_eq!(sel[0]["message"], "on cursor");
    }

    #[test]
    fn a_servers_columns_become_the_editors() {
        let text = "let a = 1;\nlet s = \"😀😀\"; x\n";
        assert!(has_wide_characters(text) && !has_wide_characters("plain é"));
        let at = |line, from, to| {
            lsp_types::Range::new(
                lsp_types::Position::new(line, from),
                lsp_types::Position::new(line, to),
            )
        };
        // `x` is at UTF-16 column 16, and is the 15th character.
        assert_eq!(range_in_characters(text, at(1, 16, 17)), at(1, 14, 15));
        // A plain line is as it was; a line that is not there is its start.
        assert_eq!(range_in_characters(text, at(0, 4, 5)), at(0, 4, 5));
        assert_eq!(range_in_characters(text, at(9, 3, 4)), at(9, 0, 0));
    }

    #[test]
    fn definitions_come_as_one_location_several_or_links() {
        let range =
            json!({ "start": { "line": 1, "character": 2 }, "end": { "line": 1, "character": 5 } });
        let location = json!({ "uri": "file:///a.rs", "range": range });
        assert!(definition_links(Value::Null).is_empty());
        let one = definition_links(location.clone());
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].target_uri.as_str(), "file:///a.rs");
        assert_eq!(one[0].target_selection_range.start.character, 2);
        assert_eq!(definition_links(json!([location, location])).len(), 2);
        let link = json!({ "targetUri": "file:///b.rs", "targetRange": range, "targetSelectionRange": range });
        assert_eq!(definition_links(json!([link]))[0].target_uri.as_str(), "file:///b.rs");
        assert!(definition_links(json!([{ "nonsense": true }])).is_empty());
    }
}
