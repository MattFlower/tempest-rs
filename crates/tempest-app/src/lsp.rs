//! Language servers in the editor: keeping a server told about a file as
//! it is edited, and asking it for hovers, definitions and completions.
//!
//! `tempest-lsp` does the talking; this adapts it to the editor
//! component's provider traits. Requests block, so each runs on the
//! background executor.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gpui_kit::component::input::{
    CompletionProvider, DefinitionProvider, HoverProvider, Rope, RopeExt,
};
use gpui_kit::{App, Task, Window};
use lsp_types::{CompletionContext, CompletionResponse, Hover, Location, LocationLink};
use serde_json::{Value, json};
use tempest_lsp::registry::{Registry, RegistryEvents, ServerState};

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
    Diagnostics { uri: String, diagnostics: Value },
}

/// Passes the registry's reports, which arrive on its threads, into a
/// channel the main view reads.
pub struct Notices(pub futures::channel::mpsc::UnboundedSender<LspNotice>);

impl RegistryEvents for Notices {
    fn state(&self, state: ServerState) {
        let _ = self.0.unbounded_send(LspNotice::State(state));
    }

    fn diagnostics(&self, uri: String, diagnostics: Value) {
        let _ = self.0.unbounded_send(LspNotice::Diagnostics { uri, diagnostics });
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

/// One open file's link to its language server.
pub struct DocumentSync {
    registry: Registry,
    workspace_path: String,
    pub uri: String,
    language_id: String,
    version: Cell<i64>,
    /// The editor's text has changed since the server was last told.
    stale: Cell<bool>,
}

/// The `file://` URI of a path, as language servers name documents.
pub fn file_uri(path: &str) -> String {
    tempest_lsp::file_uri(path)
}

/// The path a `file://` URI names, if it is one.
pub fn uri_path(uri: &str) -> Option<String> {
    let encoded = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut rest = encoded.as_bytes();
    while let [first, tail @ ..] = rest {
        if *first == b'%'
            && let Some(hex) = tail.get(..2).and_then(|hex| std::str::from_utf8(hex).ok())
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            bytes.push(byte);
            rest = &tail[2..];
        } else {
            bytes.push(*first);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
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
        let uri = file_uri(path);
        if !registry.did_open(workspace_path, &uri, language_id, 1, text) {
            return None;
        }
        Some(Rc::new(DocumentSync {
            registry,
            workspace_path: workspace_path.to_owned(),
            uri,
            language_id: language_id.to_owned(),
            version: Cell::new(1),
            stale: Cell::new(false),
        }))
    }

    /// The text changed; the server is told at the next [`Self::flush`].
    pub fn mark_changed(&self) {
        self.stale.set(true);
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
    /// document. The server is first sent the exact text to format, so the
    /// version is reserved here, and the editor's own text is sent again
    /// at the next flush.
    pub fn format_handle(&self) -> LspFormat {
        let version = self.version.get() + 1;
        self.version.set(version);
        self.stale.set(true);
        LspFormat {
            registry: self.registry.clone(),
            workspace_path: self.workspace_path.clone(),
            uri: self.uri.clone(),
            language_id: self.language_id.clone(),
            version,
        }
    }

    /// The text was replaced wholesale (reloaded from disk).
    pub fn replaced(&self, text: &str) {
        self.stale.set(true);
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
    version: i64,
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

    /// Have the server format `text`. `Ok(None)` when it has nothing to change.
    pub fn format(
        &self,
        text: &str,
        tab_size: u32,
        insert_spaces: bool,
        timeout: Duration,
    ) -> Result<Option<String>, String> {
        // The server formats the text it has; make that this text.
        self.registry.did_change(
            &self.workspace_path,
            &self.uri,
            &self.language_id,
            self.version,
            text,
        );
        let params = json!({
            "textDocument": { "uri": self.uri },
            "options": { "tabSize": tab_size, "insertSpaces": insert_spaces },
        });
        let answer = self
            .registry
            .request(
                &self.workspace_path,
                &self.language_id,
                "textDocument/formatting",
                params,
                timeout,
            )
            .ok_or("LSP formatting is not available")?
            .map_err(|error| format!("LSP formatting failed: {error}"))?;
        if answer.is_null() || answer.as_array().is_some_and(Vec::is_empty) {
            return Ok(None);
        }
        let formatted = tempest_lsp::edits::apply_text_edits(text, &answer)
            .ok_or("LSP formatting failed: the server's edits could not be applied")?;
        Ok((formatted != text).then_some(formatted))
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
