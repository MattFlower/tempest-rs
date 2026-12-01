//! The wire format language servers speak: JSON-RPC 2.0 messages, each
//! behind a `Content-Length` header. This module only frames and
//! classifies them; matching answers to requests is the server process's job.

use serde_json::Value;

/// What kind of message a decoded value is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Has an id and a method: the server asks something of us.
    Request,
    /// Has a method and no id: the server tells us something.
    Notification,
    /// Has an id and no method: the answer to a request of ours.
    Response,
    /// None of these; not a JSON-RPC message.
    Other,
}

pub fn kind(message: &Value) -> Kind {
    let has_id = message.get("id").is_some_and(|id| !id.is_null());
    match (has_id, message.get("method").is_some()) {
        (true, true) => Kind::Request,
        (false, true) => Kind::Notification,
        (true, false) => Kind::Response,
        (false, false) => Kind::Other,
    }
}

/// Frame one message for the wire. The length counts bytes, not characters.
pub fn encode(message: &Value) -> Vec<u8> {
    let body = message.to_string();
    let mut framed = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    framed.extend_from_slice(body.as_bytes());
    framed
}

/// Turns a byte stream back into messages. A server may split one message
/// over several writes or put several in one, so bytes are buffered until
/// a whole message is there.
#[derive(Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

/// More than any header runs to.
const MAX_HEADER: usize = 16 * 1024;
/// More than any message runs to; a server claiming more is broken.
const MAX_BODY: usize = 256 * 1024 * 1024;

/// The value of the `Content-Length` header among `header`'s lines.
fn content_length(header: &str) -> Option<usize> {
    header.split("\r\n").find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok())?
    })
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder::default()
    }

    /// Take in more bytes and return the messages they complete.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Value> {
        self.buffer.extend_from_slice(chunk);
        let mut messages = Vec::new();
        let mut start = 0;
        loop {
            let rest = &self.buffer[start..];
            let Some(header_end) = rest.windows(4).position(|window| window == b"\r\n\r\n") else {
                // Whatever this is, it is not a header: let it go rather
                // than keep all a broken server writes.
                if rest.len() > MAX_HEADER {
                    start = self.buffer.len();
                }
                break;
            };
            let body_start = header_end + 4;
            // A length no message has is as unreadable as none at all.
            let length = content_length(&String::from_utf8_lossy(&rest[..header_end]))
                .filter(|length| *length <= MAX_BODY);
            let Some(length) = length else {
                // A header we cannot read, as a crashing server might leave:
                // step past it rather than stall on it for ever.
                start += body_start;
                continue;
            };
            if rest.len() < body_start + length {
                break;
            }
            // A body that is not JSON is dropped, for the same reason.
            if let Ok(message) = serde_json::from_slice(&rest[body_start..body_start + length]) {
                messages.push(message);
            }
            start += body_start + length;
        }
        self.buffer.drain(..start);
        messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_broken_server_cannot_fill_memory_or_overflow() {
        let mut decoder = Decoder::new();
        // A length beyond counting, then a good message.
        let huge = format!("Content-Length: {}\r\n\r\n", usize::MAX);
        assert!(decoder.push(huge.as_bytes()).is_empty());
        let good = b"Content-Length: 2\r\n\r\n{}";
        assert_eq!(decoder.push(good), [json!({})]);
        // Endless output with no header in it is not kept.
        for _ in 0..40 {
            decoder.push(&[b'x'; 1024]);
        }
        assert!(decoder.buffer.len() <= MAX_HEADER + 1024);
    }

    #[test]
    fn messages_are_told_apart() {
        assert_eq!(
            kind(&json!({ "jsonrpc": "2.0", "id": 1, "method": "workspace/configuration" })),
            Kind::Request
        );
        assert_eq!(
            kind(&json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics" })),
            Kind::Notification
        );
        assert_eq!(kind(&json!({ "jsonrpc": "2.0", "id": "a", "result": null })), Kind::Response);
        assert_eq!(
            kind(&json!({ "jsonrpc": "2.0", "id": 2, "error": { "code": -1, "message": "x" } })),
            Kind::Response
        );
        assert_eq!(
            kind(&json!({ "jsonrpc": "2.0", "id": null, "method": "m" })),
            Kind::Notification
        );
        assert_eq!(kind(&json!({})), Kind::Other);
    }

    #[test]
    fn the_length_counts_bytes() {
        let framed = encode(&json!({ "text": "日本" }));
        let text = String::from_utf8(framed).unwrap();
        assert_eq!(text, "Content-Length: 17\r\n\r\n{\"text\":\"日本\"}");
    }

    #[test]
    fn messages_survive_any_splitting_of_the_stream() {
        let first = json!({ "jsonrpc": "2.0", "id": 1, "result": { "text": "héllo" } });
        let second = json!({ "jsonrpc": "2.0", "method": "window/logMessage", "params": { "message": "hi" } });
        let stream = [encode(&first), encode(&second)].concat();

        // All at once.
        assert_eq!(Decoder::new().push(&stream), [first.clone(), second.clone()]);
        // One byte at a time, cutting headers, bodies and characters.
        let mut decoder = Decoder::new();
        let decoded: Vec<Value> = stream.iter().flat_map(|byte| decoder.push(&[*byte])).collect();
        assert_eq!(decoded, [first.clone(), second.clone()]);
        // Cut in the middle of the second message.
        let mut decoder = Decoder::new();
        let cut = encode(&first).len() + 10;
        assert_eq!(decoder.push(&stream[..cut]), [first]);
        assert_eq!(decoder.push(&stream[cut..]), [second]);
    }

    #[test]
    fn other_headers_are_allowed_and_names_are_case_insensitive() {
        let body = r#"{"id":1,"result":true}"#;
        let framed = format!(
            "content-length: {}\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{body}",
            body.len()
        );
        assert_eq!(Decoder::new().push(framed.as_bytes()), [json!({ "id": 1, "result": true })]);
    }

    #[test]
    fn garbage_is_skipped_without_wedging_the_stream() {
        let good = json!({ "id": 7, "result": 1 });
        let mut stream = b"Content-Length: oops\r\n\r\n".to_vec();
        stream.extend(b"Content-Length: 8\r\n\r\nnot json");
        stream.extend(encode(&good));
        assert_eq!(Decoder::new().push(&stream), [good]);
    }
}
