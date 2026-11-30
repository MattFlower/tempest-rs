//! herdr-core's framed mode. Every frame is
//!
//! ```text
//! channel u32 LE | kind u8 | length u32 LE | payload
//! ```
//!
//! Channel 0 carries JSON-RPC messages; every other channel is a stream.

use std::io::Read;

pub const DATA: u8 = 0;
/// u32 LE: bytes the receiver has consumed.
pub const CREDIT: u8 = 1;
pub const CLOSE: u8 = 2;
/// u16 LE cols, u16 LE rows.
pub const RESIZE: u8 = 3;
/// 1 gained focus, 0 lost it.
pub const FOCUS: u8 = 4;

/// The core's limit on one payload.
const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

pub struct Frame {
    pub channel: u32,
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(9 + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Read one frame. `None` when the stream ends or is malformed.
pub fn read_frame(reader: &mut impl Read) -> Option<Frame> {
    let mut header = [0u8; 9];
    reader.read_exact(&mut header).ok()?;
    let channel = u32::from_le_bytes(header[..4].try_into().ok()?);
    let length = u32::from_le_bytes(header[5..9].try_into().ok()?) as usize;
    if length > MAX_PAYLOAD {
        return None;
    }
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload).ok()?;
    Some(Frame { channel, kind: header[4], payload })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut stream = frame(0, DATA, b"{}");
        stream.extend(frame(7, RESIZE, &[120, 0, 40, 0]));
        stream.extend(frame(7, CLOSE, &[]));
        assert_eq!(&stream[..11], [0, 0, 0, 0, DATA, 2, 0, 0, 0, b'{', b'}']);

        let mut reader = &stream[..];
        let first = read_frame(&mut reader).unwrap();
        assert_eq!((first.channel, first.kind, first.payload.as_slice()), (0, DATA, &b"{}"[..]));
        let second = read_frame(&mut reader).unwrap();
        assert_eq!(
            (second.channel, second.kind, second.payload.as_slice()),
            (7, RESIZE, &[120, 0, 40, 0][..])
        );
        let third = read_frame(&mut reader).unwrap();
        assert_eq!((third.channel, third.kind, third.payload.len()), (7, CLOSE, 0));
        assert!(read_frame(&mut reader).is_none());
    }

    #[test]
    fn truncated_and_oversized_frames_end_the_stream() {
        let whole = frame(1, DATA, b"hello");
        assert!(read_frame(&mut &whole[..whole.len() - 1]).is_none());
        let mut oversized = 1u32.to_le_bytes().to_vec();
        oversized.push(DATA);
        oversized.extend_from_slice(&(MAX_PAYLOAD as u32 + 1).to_le_bytes());
        assert!(read_frame(&mut &oversized[..]).is_none());
    }
}
