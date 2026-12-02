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
