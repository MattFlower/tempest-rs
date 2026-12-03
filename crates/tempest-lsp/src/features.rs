//! Reading what a server answers to the requests behind Find References,
//! Rename, signature help, the symbol list and the call hierarchy.
//!
//! Servers answer the same question in several shapes; each is read here
//! into one. Columns stay as the server counts them, in UTF-16 units:
//! [`crate::edits::position_offset`] turns one into a place in a text.

use std::collections::BTreeMap;
use std::ops::Range;

use serde_json::Value;

/// Whether a server's capabilities say it does something: the capability
/// is `true` or an object of options.
pub fn advertises(capabilities: &Value, name: &str) -> bool {
    match &capabilities[name] {
        Value::Bool(flag) => *flag,
        Value::Object(_) => true,
        _ => false,
    }
}

/// The characters after which a server wants to be asked for signature
/// help, as its capabilities list them.
pub fn signature_triggers(capabilities: &Value) -> Vec<char> {
    let options = &capabilities["signatureHelpProvider"];
    ["triggerCharacters", "retriggerCharacters"]
        .iter()
        .flat_map(|name| options[name].as_array().into_iter().flatten())
        .filter_map(|item| item.as_str()?.chars().next())
        .collect()
}

/// The characters after which a server formats as the user types, from
/// `documentOnTypeFormattingProvider` in its capabilities.
pub fn on_type_formatting_triggers(capabilities: &Value) -> Vec<char> {
    let options = &capabilities["documentOnTypeFormattingProvider"];
    let mut triggers = Vec::new();
    if let Some(first) =
        options["firstTriggerCharacter"].as_str().and_then(|text| text.chars().next())
    {
        triggers.push(first);
    }
    for more in options["moreTriggerCharacter"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str()?.chars().next())
    {
        if !triggers.contains(&more) {
            triggers.push(more);
        }
    }
    triggers
}

/// A line and a column, as the protocol counts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub line: u64,
    pub character: u64,
}

fn position(value: &Value) -> Option<Position> {
    Some(Position { line: value["line"].as_u64()?, character: value["character"].as_u64()? })
}

fn range(value: &Value) -> Option<(Position, Position)> {
    Some((position(&value["start"])?, position(&value["end"])?))
}

/// Somewhere in a document.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub uri: String,
    pub start: Position,
    pub end: Position,
}

/// The places in an answer to `textDocument/references` (or any request
/// answered with locations): one location, several, or links. In the
/// order of their documents and then down each, none twice.
pub fn places(answer: &Value) -> Vec<Place> {
    let items = match answer {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![answer],
        _ => Vec::new(),
    };
    let mut found: Vec<Place> = items
        .into_iter()
        .filter_map(|item| {
            let (uri, range_value) = match item.get("targetUri") {
                Some(uri) => (uri, item.get("targetSelectionRange").or(item.get("targetRange"))?),
                None => (item.get("uri")?, item.get("range")?),
            };
            let (start, end) = range(range_value)?;
            Some(Place { uri: uri.as_str()?.to_owned(), start, end })
        })
        .collect();
    // Documents keep the order the server gave them in.
    let mut order: Vec<&str> = Vec::new();
    for place in &found {
        if !order.contains(&place.uri.as_str()) {
            order.push(&place.uri);
        }
    }
    let rank: BTreeMap<String, usize> =
        order.into_iter().enumerate().map(|(index, uri)| (uri.to_owned(), index)).collect();
    found.sort_by_key(|place| (rank[&place.uri], place.start, place.end));
    found.dedup();
    found
}

/// One of a document's symbols, in a list that reads from the top of the
/// file down.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub detail: Option<String>,
    /// The protocol's `SymbolKind` number.
    pub kind: u64,
    /// How many symbols it is inside of.
    pub depth: usize,
    /// Where its name is.
    pub at: Position,
}

/// The symbols in an answer to `textDocument/documentSymbol`: a tree of
/// them, laid out flat with each symbol's children after it, or the older
/// flat list, whose containers are named and not nested.
pub fn symbols(answer: &Value) -> Vec<Symbol> {
    fn walk(items: &[Value], depth: usize, found: &mut Vec<Symbol>) {
        let mut items: Vec<(&Value, Position)> = items
            .iter()
            .filter_map(|item| {
                // The tree's shape first, then the flat list's.
                let at = item
                    .get("selectionRange")
                    .or(item.get("range"))
                    .or(item.get("location").and_then(|location| location.get("range")))?;
                Some((item, position(&at["start"])?))
            })
            .collect();
        items.sort_by_key(|(_, at)| *at);
        for (item, at) in items {
            let Some(name) = item["name"].as_str() else {
                continue;
            };
            let detail = item["detail"]
                .as_str()
                .or(item["containerName"].as_str())
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            found.push(Symbol {
                name: name.to_owned(),
                detail,
                kind: item["kind"].as_u64().unwrap_or(0),
                depth,
                at,
            });
            if let Some(children) = item["children"].as_array() {
                walk(children, depth + 1, found);
            }
        }
    }
    let mut found = Vec::new();
    if let Some(items) = answer.as_array() {
        walk(items, 0, &mut found);
    }
    found
}

/// What a `SymbolKind` number is called.
pub fn symbol_kind_name(kind: u64) -> &'static str {
    const NAMES: [&str; 26] = [
        "file",
        "module",
        "namespace",
        "package",
        "class",
        "method",
        "property",
        "field",
        "constructor",
        "enum",
        "interface",
        "function",
        "variable",
        "constant",
        "string",
        "number",
        "boolean",
        "array",
        "object",
        "key",
        "null",
        "enum member",
        "struct",
        "event",
        "operator",
        "type parameter",
    ];
    kind.checked_sub(1).and_then(|index| NAMES.get(index as usize)).copied().unwrap_or("symbol")
}

/// The signature to show while a call's arguments are typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub label: String,
    /// The bytes of the label that are the argument being typed.
    pub parameter: Option<Range<usize>>,
    /// What the server says of that argument, or else of the function.
    pub documentation: Option<String>,
    /// Which of the overloads this is, from 0, and how many there are.
    pub index: usize,
    pub count: usize,
}

/// Documentation is plain text or `{ kind, value }`.
fn documentation(value: &Value) -> Option<String> {
    let text = value.as_str().or(value["value"].as_str())?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The byte range of a UTF-16 range of a text, if it is one.
fn utf16_range(text: &str, start: u64, end: u64) -> Option<Range<usize>> {
    let byte = |units: u64| {
        let mut seen = 0;
        for (at, c) in text.char_indices() {
            if seen >= units {
                return Some(at);
            }
            seen += c.len_utf16() as u64;
        }
        (seen >= units).then_some(text.len())
    };
    let (start, end) = (byte(start)?, byte(end)?);
    (start <= end).then_some(start..end)
}

/// The active signature in an answer to `textDocument/signatureHelp`, with
/// the argument the cursor is in picked out. `None` when there is nothing
/// to show.
pub fn signature(answer: &Value) -> Option<Signature> {
    let signatures = answer["signatures"].as_array().filter(|list| !list.is_empty())?;
    let index = answer["activeSignature"]
        .as_u64()
        .map_or(0, |index| index as usize)
        .min(signatures.len() - 1);
    let chosen = &signatures[index];
    let label = chosen["label"].as_str()?.to_owned();
    // The signature's own word on which argument goes over the answer's.
    let active = chosen["activeParameter"].as_u64().or(answer["activeParameter"].as_u64());
    let parameter = chosen["parameters"]
        .as_array()
        .and_then(|parameters| parameters.get(active.unwrap_or(0) as usize));
    let place = parameter.and_then(|parameter| match &parameter["label"] {
        // The argument's own text, to be found in the label: after the
        // name of the function, where there is a bracket to go by.
        Value::String(text) if !text.is_empty() => {
            let from = label.find('(').unwrap_or(0);
            let at = label[from..].find(text.as_str()).map(|at| at + from)?;
            Some(at..at + text.len())
        }
        Value::Array(ends) => utf16_range(&label, ends.first()?.as_u64()?, ends.get(1)?.as_u64()?),
        _ => None,
    });
    let said = parameter
        .and_then(|parameter| documentation(&parameter["documentation"]))
        .or_else(|| documentation(&chosen["documentation"]));
    Some(Signature { label, parameter: place, documentation: said, index, count: signatures.len() })
}

/// What an answer to `textDocument/prepareRename` says may be renamed: the
/// range of the name, and what to offer as the new one if the server
/// says. `None` when the server leaves it to the editor to pick the word
/// under the cursor.
pub fn rename_target(answer: &Value) -> Option<((Position, Position), Option<String>)> {
    if let Some(found) = range(answer) {
        return Some((found, None));
    }
    let found = range(&answer["range"])?;
    Some((found, answer["placeholder"].as_str().map(str::to_owned)))
}

/// Something a call hierarchy is about: a function, method or
/// constructor, as `textDocument/prepareCallHierarchy` names it.
#[derive(Clone, Debug, PartialEq)]
pub struct CallHierarchyItem {
    pub name: String,
    /// The protocol's `SymbolKind` number.
    pub kind: u64,
    pub detail: Option<String>,
    pub uri: String,
    /// Where its name is.
    pub selection_start: Position,
    pub selection_end: Position,
    /// The item as the server sent it, to be handed back whole in
    /// `callHierarchy/incomingCalls` and `callHierarchy/outgoingCalls`.
    pub raw: Value,
}

/// A call into an item: the function it is made from, and where in that
/// function's document the calls are.
#[derive(Clone, Debug, PartialEq)]
pub struct IncomingCall {
    pub from: CallHierarchyItem,
    pub from_ranges: Vec<(Position, Position)>,
}

/// A call an item makes: the function called, and where in the caller's
/// document the calls are.
#[derive(Clone, Debug, PartialEq)]
pub struct OutgoingCall {
    pub to: CallHierarchyItem,
    pub from_ranges: Vec<(Position, Position)>,
}

fn call_hierarchy_item(value: &Value) -> Option<CallHierarchyItem> {
    // The name's range is the one that matters; a server that leaves it
    // out still gives the whole range.
    let (selection_start, selection_end) =
        range(&value["selectionRange"]).or_else(|| range(&value["range"]))?;
    Some(CallHierarchyItem {
        name: value["name"].as_str()?.to_owned(),
        kind: value["kind"].as_u64().unwrap_or(0),
        detail: value["detail"].as_str().filter(|text| !text.is_empty()).map(str::to_owned),
        uri: value["uri"].as_str()?.to_owned(),
        selection_start,
        selection_end,
        raw: value.clone(),
    })
}

fn ranges(value: &Value) -> Vec<(Position, Position)> {
    value.as_array().into_iter().flatten().filter_map(range).collect()
}

/// The items in an answer to `textDocument/prepareCallHierarchy`: none
/// when the server finds nothing callable there (it answers null), and
/// any it sends malformed are left out.
pub fn call_hierarchy_items(answer: &Value) -> Vec<CallHierarchyItem> {
    answer.as_array().into_iter().flatten().filter_map(call_hierarchy_item).collect()
}

/// The calls in an answer to `callHierarchy/incomingCalls`.
pub fn incoming_calls(answer: &Value) -> Vec<IncomingCall> {
    answer
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|call| {
            Some(IncomingCall {
                from: call_hierarchy_item(&call["from"])?,
                from_ranges: ranges(&call["fromRanges"]),
            })
        })
        .collect()
}

/// The calls in an answer to `callHierarchy/outgoingCalls`.
pub fn outgoing_calls(answer: &Value) -> Vec<OutgoingCall> {
    answer
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|call| {
            Some(OutgoingCall {
                to: call_hierarchy_item(&call["to"])?,
                from_ranges: ranges(&call["fromRanges"]),
            })
        })
        .collect()
}

/// The edits a workspace edit makes to one document: a list of the
/// protocol's `TextEdit`, for [`crate::edits::apply_text_edits`].
#[derive(Clone, Debug, PartialEq)]
pub struct DocumentEdits {
    pub uri: String,
    pub edits: Value,
    /// The version of the document the edits were worked out from, where
    /// the server says: they mean nothing in any other.
    pub version: Option<i64>,
}

/// A workspace edit (the answer to `textDocument/rename`) as edits for
/// each document it changes, in the order it names them. Refused, with
/// the reason, when it would do more than change text: make, rename or
/// delete a file.
pub fn workspace_edit(edit: &Value) -> Result<Vec<DocumentEdits>, String> {
    let mut found: Vec<DocumentEdits> = Vec::new();
    let mut add = |uri: &str, version: Option<i64>, edits: &[Value]| {
        if edits.is_empty() {
            return Ok(());
        }
        let at = match found.iter().position(|document| document.uri == uri) {
            Some(at) => at,
            None => {
                found.push(DocumentEdits {
                    uri: uri.to_owned(),
                    edits: Value::Array(Vec::new()),
                    version,
                });
                found.len() - 1
            }
        };
        let document = &mut found[at];
        match (document.version, version) {
            (Some(known), Some(version)) if known != version => {
                return Err("it names two versions of one document");
            }
            (None, Some(_)) => document.version = version,
            _ => {}
        }
        if let Value::Array(list) = &mut document.edits {
            list.extend(edits.iter().cloned());
        }
        Ok(())
    };
    // Where both are given, `documentChanges` is the one to go by.
    if let Some(changes) = edit["documentChanges"].as_array() {
        for change in changes {
            if change.get("kind").is_some() {
                return Err("it would create, rename or delete files".to_owned());
            }
            let document = &change["textDocument"];
            let uri = document["uri"].as_str().ok_or("it names no document")?;
            // Null for a document the server does not have open.
            let version = document["version"].as_i64();
            add(uri, version, change["edits"].as_array().ok_or("it has no edits")?)?;
        }
    } else if let Some(changes) = edit["changes"].as_object() {
        for (uri, edits) in changes {
            add(uri, None, edits.as_array().ok_or("it has no edits")?)?;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn span(line: u64, from: u64, to: u64) -> Value {
        json!({
            "start": { "line": line, "character": from },
            "end": { "line": line, "character": to },
        })
    }

    #[test]
    fn capabilities_are_flags_or_options() {
        let capabilities = json!({
            "referencesProvider": true,
            "renameProvider": { "prepareProvider": true },
            "documentSymbolProvider": false,
            "signatureHelpProvider": { "triggerCharacters": ["(", ","], "retriggerCharacters": [")"] },
        });
        assert!(advertises(&capabilities, "referencesProvider"));
        assert!(advertises(&capabilities, "renameProvider"));
        assert!(!advertises(&capabilities, "documentSymbolProvider"));
        assert!(!advertises(&capabilities, "inlayHintProvider"));
        assert_eq!(signature_triggers(&capabilities), ['(', ',', ')']);
        assert!(signature_triggers(&json!({ "signatureHelpProvider": true })).is_empty());
        assert_eq!(
            on_type_formatting_triggers(&json!({
                "documentOnTypeFormattingProvider": {
                    "firstTriggerCharacter": ";",
                    "moreTriggerCharacter": ["\n", "}", ";"],
                }
            })),
            [';', '\n', '}']
        );
        assert!(on_type_formatting_triggers(&json!({})).is_empty());
    }

    #[test]
    fn references_come_as_locations_or_links_and_are_put_in_order() {
        assert!(places(&Value::Null).is_empty());
        let answer = json!([
            { "uri": "file:///b.rs", "range": span(4, 1, 3) },
            { "uri": "file:///a.rs", "range": span(9, 0, 2) },
            { "uri": "file:///b.rs", "range": span(1, 5, 7) },
            { "uri": "file:///a.rs", "range": span(9, 0, 2) },
            { "targetUri": "file:///c.rs", "targetRange": span(0, 0, 9), "targetSelectionRange": span(0, 3, 6) },
            { "nonsense": true },
        ]);
        let found: Vec<(String, u64, u64)> = places(&answer)
            .into_iter()
            .map(|place| (place.uri, place.start.line, place.start.character))
            .collect();
        let expected = [("file:///b.rs", 1, 5), ("file:///b.rs", 4, 1), ("file:///a.rs", 9, 0)];
        assert_eq!(found[..3], expected.map(|(uri, line, column)| (uri.to_owned(), line, column)));
        assert_eq!(found[3], ("file:///c.rs".to_owned(), 0, 3), "a link's name, not its whole");
        assert_eq!(found.len(), 4, "the one given twice is listed once");
        // One location alone.
        assert_eq!(places(&json!({ "uri": "file:///a.rs", "range": span(2, 0, 1) })).len(), 1);
    }

    #[test]
    fn a_tree_of_symbols_is_laid_out_flat() {
        let answer = json!([
            { "name": "later", "kind": 12, "range": span(20, 0, 9), "selectionRange": span(20, 3, 8) },
            { "name": "Shape", "kind": 5, "detail": "class", "range": span(1, 0, 9),
              "selectionRange": span(1, 6, 11), "children": [
                { "name": "area", "kind": 6, "range": span(3, 2, 9), "selectionRange": span(3, 4, 8) },
                { "name": "new", "kind": 9, "range": span(2, 2, 9), "selectionRange": span(2, 4, 7) },
            ]},
        ]);
        let found: Vec<(String, usize, u64)> = symbols(&answer)
            .into_iter()
            .map(|symbol| (symbol.name, symbol.depth, symbol.at.line))
            .collect();
        let expected = [("Shape", 0, 1), ("new", 1, 2), ("area", 1, 3), ("later", 0, 20)];
        assert_eq!(found, expected.map(|(name, depth, line)| (name.to_owned(), depth, line)));
        assert_eq!(symbols(&answer)[0].detail.as_deref(), Some("class"));
        // The older, flat shape: a place and the name of what it is in.
        let flat = json!([
            { "name": "run", "kind": 12, "containerName": "App",
              "location": { "uri": "file:///a.rs", "range": span(7, 3, 6) } },
        ]);
        let run = &symbols(&flat)[0];
        assert_eq!((run.at.line, run.at.character, run.detail.as_deref()), (7, 3, Some("App")));
        assert!(symbols(&Value::Null).is_empty());
        assert_eq!(symbol_kind_name(5), "class");
        assert_eq!(symbol_kind_name(26), "type parameter");
        assert_eq!(symbol_kind_name(0), "symbol");
        assert_eq!(symbol_kind_name(99), "symbol");
    }

    #[test]
    fn the_argument_being_typed_is_picked_out_of_the_signature() {
        assert_eq!(signature(&Value::Null), None);
        assert_eq!(signature(&json!({ "signatures": [] })), None);
        // Labels of arguments as text; the answer says which is active.
        let answer = json!({
            "signatures": [
                { "label": "other()" },
                { "label": "a(a: number, b: string): void", "documentation": "Does a.",
                  "parameters": [{ "label": "a: number" }, { "label": "b: string", "documentation": { "kind": "markdown", "value": "The **b**." } }] },
            ],
            "activeSignature": 1,
            "activeParameter": 0,
        });
        let first = signature(&answer).unwrap();
        // Not the `a` that is the function's name.
        assert_eq!(&first.label[first.parameter.clone().unwrap()], "a: number");
        assert_eq!(first.documentation.as_deref(), Some("Does a."));
        assert_eq!((first.index, first.count), (1, 2));
        let mut second = answer.clone();
        second["activeParameter"] = json!(1);
        let second = signature(&second).unwrap();
        assert_eq!(&second.label[second.parameter.clone().unwrap()], "b: string");
        assert_eq!(second.documentation.as_deref(), Some("The **b**."));
        // Labels as UTF-16 offsets; the signature's own active argument wins.
        let offsets = json!({
            "signatures": [{ "label": "f(😀: T, x: U)", "activeParameter": 1,
              "parameters": [{ "label": [2, 7] }, { "label": [9, 13] }] }],
            "activeParameter": 0,
        });
        let found = signature(&offsets).unwrap();
        assert_eq!(&found.label[found.parameter.unwrap()], "x: U");
        // Past the last argument, or offsets that make no sense: no mark.
        let past = json!({ "signatures": [{ "label": "f(a)", "parameters": [{ "label": "a" }] }], "activeParameter": 3 });
        assert_eq!(signature(&past).unwrap().parameter, None);
        let wrong =
            json!({ "signatures": [{ "label": "f(a)", "parameters": [{ "label": [3, 99] }] }] });
        assert_eq!(signature(&wrong).unwrap().parameter, None);
        // An active signature that is not there is the last one.
        let beyond = json!({ "signatures": [{ "label": "f()" }], "activeSignature": 4 });
        assert_eq!(signature(&beyond).unwrap().label, "f()");
    }

    #[test]
    fn what_may_be_renamed_is_a_range_with_or_without_a_name() {
        let at = |line, character| Position { line, character };
        assert_eq!(rename_target(&span(2, 4, 9)), Some(((at(2, 4), at(2, 9)), None)));
        assert_eq!(
            rename_target(&json!({ "range": span(2, 4, 9), "placeholder": "name" })),
            Some(((at(2, 4), at(2, 9)), Some("name".to_owned())))
        );
        assert_eq!(rename_target(&json!({ "defaultBehavior": true })), None);
        assert_eq!(rename_target(&Value::Null), None);
    }

    fn item(name: &str, uri: &str, line: u64) -> Value {
        json!({
            "name": name, "kind": 12, "uri": uri, "detail": "fn()",
            "range": span(line, 0, 30), "selectionRange": span(line, 3, 3 + name.len() as u64),
            "data": { "opaque": 7 },
        })
    }

    #[test]
    fn call_hierarchy_items_are_read_and_keep_what_the_server_sent() {
        let answer = json!([
            item("parse", "file:///a.rs", 4),
            // No selection range: the whole range stands in.
            { "name": "wide", "kind": 6, "uri": "file:///b.rs", "range": span(9, 1, 20), "detail": "" },
            { "name": "nowhere", "kind": 12, "uri": "file:///c.rs" },
            { "kind": 12, "uri": "file:///c.rs", "range": span(1, 0, 1) },
            "nonsense",
        ]);
        let found = call_hierarchy_items(&answer);
        assert_eq!(found.len(), 2, "items without a name or a place are left out");
        let parse = &found[0];
        assert_eq!(
            (parse.name.as_str(), parse.kind, parse.uri.as_str()),
            ("parse", 12, "file:///a.rs")
        );
        assert_eq!(parse.detail.as_deref(), Some("fn()"));
        assert_eq!(parse.selection_start, Position { line: 4, character: 3 });
        assert_eq!(parse.selection_end, Position { line: 4, character: 8 });
        assert_eq!(parse.raw["data"]["opaque"], 7, "the item goes back to the server whole");
        assert_eq!(found[1].selection_start, Position { line: 9, character: 1 });
        assert_eq!(found[1].detail, None);
        assert!(call_hierarchy_items(&Value::Null).is_empty());
        assert!(call_hierarchy_items(&json!([])).is_empty());
        assert!(call_hierarchy_items(&json!({ "name": "x" })).is_empty());
    }

    #[test]
    fn incoming_and_outgoing_calls_are_read_with_their_ranges() {
        let incoming = json!([
            { "from": item("caller", "file:///b.rs", 10), "fromRanges": [span(12, 4, 9), span(14, 4, 9), "bad"] },
            { "from": item("other", "file:///c.rs", 2) },
            { "from": { "name": "broken" }, "fromRanges": [] },
            { "fromRanges": [span(1, 0, 1)] },
        ]);
        let found = incoming_calls(&incoming);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].from.name, "caller");
        assert_eq!(
            found[0].from_ranges,
            [
                (Position { line: 12, character: 4 }, Position { line: 12, character: 9 }),
                (Position { line: 14, character: 4 }, Position { line: 14, character: 9 }),
            ]
        );
        assert!(found[1].from_ranges.is_empty(), "missing ranges are none, not a failure");
        assert!(incoming_calls(&Value::Null).is_empty());
        assert!(incoming_calls(&json!({ "from": item("x", "file:///x.rs", 0) })).is_empty());

        let outgoing = json!([
            { "to": item("callee", "file:///d.rs", 3), "fromRanges": [span(5, 8, 14)] },
            { "from": item("wrong-way", "file:///e.rs", 3) },
        ]);
        let found = outgoing_calls(&outgoing);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].to.name, "callee");
        assert_eq!(found[0].from_ranges.len(), 1);
        assert!(outgoing_calls(&Value::Null).is_empty());
        assert!(outgoing_calls(&json!("nonsense")).is_empty());
    }

    #[test]
    fn a_workspace_edit_is_read_document_by_document() {
        let edit = |line, text: &str| json!({ "range": span(line, 0, 1), "newText": text });
        let plain = json!({ "changes": {
            "file:///a.rs": [edit(1, "x"), edit(2, "y")],
            "file:///b.rs": [],
        }});
        let found = workspace_edit(&plain).unwrap();
        assert_eq!(found.len(), 1, "a document with nothing to change is left out");
        assert_eq!(found[0].uri, "file:///a.rs");
        assert_eq!(found[0].edits.as_array().unwrap().len(), 2);
        // `documentChanges` goes over `changes`; a document named twice is one.
        let versioned = json!({
            "changes": { "file:///ignored.rs": [edit(0, "z")] },
            "documentChanges": [
                { "textDocument": { "uri": "file:///a.rs", "version": 3 }, "edits": [edit(1, "x")] },
                { "textDocument": { "uri": "file:///b.rs", "version": null }, "edits": [edit(5, "y")] },
                { "textDocument": { "uri": "file:///a.rs", "version": 3 }, "edits": [edit(7, "w")] },
            ],
        });
        let found = workspace_edit(&versioned).unwrap();
        let uris: Vec<&str> = found.iter().map(|document| document.uri.as_str()).collect();
        assert_eq!(uris, ["file:///a.rs", "file:///b.rs"]);
        assert_eq!(found[0].edits.as_array().unwrap().len(), 2);
        // The version the edits are of is kept, where there is one.
        let versions: Vec<Option<i64>> = found.iter().map(|document| document.version).collect();
        assert_eq!(versions, [Some(3), None]);
        assert_eq!(workspace_edit(&plain).unwrap()[0].version, None);
        let two = json!({ "documentChanges": [
            { "textDocument": { "uri": "file:///a.rs", "version": 3 }, "edits": [edit(1, "x")] },
            { "textDocument": { "uri": "file:///a.rs", "version": 4 }, "edits": [edit(7, "w")] },
        ]});
        assert_eq!(workspace_edit(&two).unwrap_err(), "it names two versions of one document");
        // Anything done to a file as a whole is refused, edits and all.
        let renames = json!({ "documentChanges": [
            { "textDocument": { "uri": "file:///a.rs", "version": 1 }, "edits": [edit(1, "x")] },
            { "kind": "rename", "oldUri": "file:///a.rs", "newUri": "file:///b.rs" },
        ]});
        assert_eq!(
            workspace_edit(&renames).unwrap_err(),
            "it would create, rename or delete files"
        );
        assert!(workspace_edit(&json!({ "changes": { "file:///a.rs": 3 } })).is_err());
        assert!(workspace_edit(&Value::Null).unwrap().is_empty());
    }
}
