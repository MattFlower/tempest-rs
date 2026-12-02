//! Language servers: starting them, speaking their protocol, and keeping
//! them told about the files open in the editor. No UI dependency.
//!
//! Ported from Tempest 2's `src/bun/lsp/`.

pub mod documents;
pub mod edits;
pub mod features;
pub mod install;
pub mod jsonrpc;
pub mod memory;
pub mod recipes;
pub mod registry;
pub mod server;
pub mod watched;

/// A path as a `file://` URI, with whatever a URI cannot hold as it is
/// (a space, `#`, `%`, anything not ASCII) percent-encoded.
pub fn file_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                uri.push(byte as char)
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri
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
