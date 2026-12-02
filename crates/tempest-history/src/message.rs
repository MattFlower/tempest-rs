//! What every transcript parser produces, whichever agent wrote the file.

use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    User,
    Assistant,
    System,
}

impl MessageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MessageKind::User => "user",
            MessageKind::Assistant => "assistant",
            MessageKind::System => "system",
        }
    }
}

/// One use of a tool by the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub name: String,
    /// The one thing worth showing about the call: the command, the file.
    pub input_summary: String,
    /// The whole input, as indented JSON with its keys in order.
    pub full_input: Option<String>,
    pub input_param_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedMessage {
    pub kind: MessageKind,
    pub uuid: Option<String>,
    pub timestamp: Option<String>,
    pub session_id: Option<String>,
    pub git_branch: Option<String>,
    /// The folder the agent was working in when it wrote this, when the
    /// record or the turn it is in says.
    pub cwd: Option<String>,
    pub text_content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// The text and the tool calls together, for searching.
    pub searchable_text: Option<String>,
}

/// A string field of an object, if it is there and is a string.
pub(crate) fn string_field(object: &Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// The value with every object's keys in alphabetical order, all the way down.
pub(crate) fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|key| (key.clone(), sorted(&object[key]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// A tool's input as indented JSON with sorted keys.
pub(crate) fn pretty_input(input: &Map<String, Value>) -> Option<String> {
    serde_json::to_string_pretty(&sorted(&Value::Object(input.clone()))).ok()
}

/// The text and the tool calls joined for searching.
pub(crate) fn searchable_text(text: Option<&str>, tool_calls: &[ToolCall]) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(text) = text.filter(|text| !text.is_empty()) {
        parts.push(text);
    }
    for call in tool_calls {
        parts.push(&call.name);
        if !call.input_summary.is_empty() {
            parts.push(&call.input_summary);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}
