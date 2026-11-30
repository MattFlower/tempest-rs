//! Framing on the daemon's Unix socket. Every frame is
//!
//! ```text
//! u32 BE length | u8 type | payload          (length counts type + payload)
//! ```
//!
//! Control traffic is JSON. Terminal bytes travel in binary frames, so the
//! hot path never pays for base64 or JSON escaping.
//!
//! FROZEN: this layout and [`FRAME_JSON`] must never change, because any
//! future Tempest has to be able to list and stop any past daemon.

use serde_json::Value;

pub const FRAME_JSON: u8 = 1;
/// daemon → app: `u16 idLen | id | u32 seq | bytes`
pub const FRAME_OUTPUT: u8 = 2;
/// app → daemon: `u16 idLen | id | bytes`
pub const FRAME_INPUT: u8 = 3;
/// daemon → app, sent just before the `attach` response: `u32 rid | u32 seq | bytes`
pub const FRAME_REPLAY: u8 = 4;

pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Json(Value),
    Output { id: String, seq: u32, data: Vec<u8> },
    Input { id: String, data: Vec<u8> },
    Replay { rid: u32, seq: u32, data: Vec<u8> },
}

fn frame(kind: u8, payload_len: usize) -> Vec<u8> {
    let mut buffer = Vec::with_capacity(5 + payload_len);
    buffer.extend_from_slice(&(1 + payload_len as u32).to_be_bytes());
    buffer.push(kind);
    buffer
}

pub fn encode_json(message: &impl serde::Serialize) -> Vec<u8> {
    let body = serde_json::to_vec(message).expect("protocol messages serialize");
    let mut buffer = frame(FRAME_JSON, body.len());
    buffer.extend_from_slice(&body);
    buffer
}

pub fn encode_output(id: &str, seq: u32, data: &[u8]) -> Vec<u8> {
    let mut buffer = frame(FRAME_OUTPUT, 2 + id.len() + 4 + data.len());
    buffer.extend_from_slice(&(id.len() as u16).to_be_bytes());
    buffer.extend_from_slice(id.as_bytes());
    buffer.extend_from_slice(&seq.to_be_bytes());
    buffer.extend_from_slice(data);
    buffer
}

pub fn encode_input(id: &str, data: &[u8]) -> Vec<u8> {
    let mut buffer = frame(FRAME_INPUT, 2 + id.len() + data.len());
    buffer.extend_from_slice(&(id.len() as u16).to_be_bytes());
    buffer.extend_from_slice(id.as_bytes());
    buffer.extend_from_slice(data);
    buffer
}

pub fn encode_replay(rid: u32, seq: u32, data: &[u8]) -> Vec<u8> {
    let mut buffer = frame(FRAME_REPLAY, 8 + data.len());
    buffer.extend_from_slice(&rid.to_be_bytes());
    buffer.extend_from_slice(&seq.to_be_bytes());
    buffer.extend_from_slice(data);
    buffer
}

/// The stream cannot be parsed any further.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MalformedStream(pub String);

impl std::fmt::Display for MalformedStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MalformedStream {}

fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// Decode one frame body (type byte and payload). `Ok(None)` is a frame of
/// a type this version does not know, which is skipped so newer peers can
/// add types.
fn decode_body(body: &[u8]) -> Result<Option<Frame>, MalformedStream> {
    let short = || MalformedStream("Frame is shorter than its header".into());
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    match body[0] {
        FRAME_JSON => serde_json::from_slice(&body[1..])
            .map(|message| Some(Frame::Json(message)))
            .map_err(|error| MalformedStream(format!("Invalid JSON frame: {error}"))),
        FRAME_OUTPUT => {
            let id_len = u16_at(body, 1).ok_or_else(short)?;
            let id = body.get(3..3 + id_len).ok_or_else(short)?;
            let seq = u32_at(body, 3 + id_len).ok_or_else(short)?;
            Ok(Some(Frame::Output {
                id: text(id),
                seq,
                data: body[7 + id_len..].to_vec(),
            }))
        }
        FRAME_INPUT => {
            let id_len = u16_at(body, 1).ok_or_else(short)?;
            let id = body.get(3..3 + id_len).ok_or_else(short)?;
            Ok(Some(Frame::Input {
                id: text(id),
                data: body[3 + id_len..].to_vec(),
            }))
        }
        FRAME_REPLAY => {
            let rid = u32_at(body, 1).ok_or_else(short)?;
            let seq = u32_at(body, 5).ok_or_else(short)?;
            Ok(Some(Frame::Replay {
                rid,
                seq,
                data: body[9..].to_vec(),
            }))
        }
        _ => Ok(None),
    }
}

/// Incremental frame parser.
#[derive(Default)]
pub struct FrameDecoder {
    pending: Vec<u8>,
}

impl FrameDecoder {
    /// Feed received bytes; returns every frame they complete.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Frame>, MalformedStream> {
        self.pending.extend_from_slice(chunk);
        let mut frames = Vec::new();
        let mut offset = 0;
        while self.pending.len() - offset >= 4 {
            let length = u32_at(&self.pending, offset).expect("four bytes are present") as usize;
            if !(1..=MAX_FRAME_BYTES).contains(&length) {
                return Err(MalformedStream(format!("Invalid frame length {length}")));
            }
            if self.pending.len() - offset - 4 < length {
                break;
            }
            let body = &self.pending[offset + 4..offset + 4 + length];
            frames.extend(decode_body(body)?);
            offset += 4 + length;
        }
        self.pending.drain(..offset);
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_every_frame_type() {
        let bytes = [0u8, 1, 2, 255, 27, 91];
        let mut stream = encode_json(&json!({ "t": "req", "rid": 7, "op": "list" }));
        stream.extend(encode_output("term-é", 42, &bytes));
        stream.extend(encode_input("term-1", &bytes));
        stream.extend(encode_replay(9, 41, &bytes));

        let frames = FrameDecoder::default().push(&stream).unwrap();
        assert_eq!(
            frames,
            [
                Frame::Json(json!({ "t": "req", "rid": 7, "op": "list" })),
                Frame::Output {
                    id: "term-é".into(),
                    seq: 42,
                    data: bytes.to_vec()
                },
                Frame::Input {
                    id: "term-1".into(),
                    data: bytes.to_vec()
                },
                Frame::Replay {
                    rid: 9,
                    seq: 41,
                    data: bytes.to_vec()
                },
            ]
        );
    }

    #[test]
    fn the_layout_is_the_frozen_one() {
        // u32 BE length (type + payload), then the type byte, then the payload.
        assert_eq!(
            encode_json(&json!({})),
            [0, 0, 0, 3, FRAME_JSON, b'{', b'}']
        );
        assert_eq!(
            encode_output("ab", 0x0102_0304, b"xy"),
            [
                0,
                0,
                0,
                11,
                FRAME_OUTPUT,
                0,
                2,
                b'a',
                b'b',
                1,
                2,
                3,
                4,
                b'x',
                b'y'
            ]
        );
        assert_eq!(
            encode_input("ab", b"z"),
            [0, 0, 0, 6, FRAME_INPUT, 0, 2, b'a', b'b', b'z']
        );
        assert_eq!(
            encode_replay(1, 2, b"q"),
            [0, 0, 0, 10, FRAME_REPLAY, 0, 0, 0, 1, 0, 0, 0, 2, b'q']
        );
        assert_eq!(FRAME_JSON, 1);
    }

    #[test]
    fn reassembles_frames_split_at_arbitrary_boundaries() {
        let mut stream = encode_output("a", 1, b"hello");
        stream.extend(encode_json(
            &json!({ "t": "ev", "ev": "exit", "id": "a", "code": 3 }),
        ));
        stream.extend(encode_output("b", 2, b""));
        for step in 1..=7 {
            let mut decoder = FrameDecoder::default();
            let mut frames = Vec::new();
            for chunk in stream.chunks(step) {
                frames.extend(decoder.push(chunk).unwrap());
            }
            assert_eq!(frames.len(), 3, "step {step}");
            assert!(
                matches!(&frames[0], Frame::Output { id, seq: 1, data } if id == "a" && data == b"hello")
            );
            assert!(matches!(&frames[1], Frame::Json(message) if message["code"] == 3));
            assert!(
                matches!(&frames[2], Frame::Output { id, seq: 2, data } if id == "b" && data.is_empty())
            );
        }
    }

    #[test]
    fn skips_unknown_frame_types_and_rejects_impossible_lengths() {
        let mut stream = vec![0, 0, 0, 2, 200, 1];
        stream.extend(encode_json(&json!({ "t": "req", "op": "list" })));
        assert_eq!(FrameDecoder::default().push(&stream).unwrap().len(), 1);

        assert!(
            FrameDecoder::default()
                .push(&[0xff, 0xff, 0xff, 0xff, 1])
                .is_err()
        );
        assert!(FrameDecoder::default().push(&[0, 0, 0, 0]).is_err());
        // A frame that claims an id longer than itself is malformed, not a panic.
        assert!(
            FrameDecoder::default()
                .push(&[0, 0, 0, 4, FRAME_OUTPUT, 0, 9, b'a'])
                .is_err()
        );
        assert!(
            FrameDecoder::default()
                .push(&[0, 0, 0, 3, FRAME_JSON, b'{', b'x'])
                .is_err()
        );
    }
}
