//! A bounded buffer of a terminal's most recent raw output.

use std::collections::VecDeque;

pub const MAX_RING_BUFFER_BYTES: usize = 1024 * 1024;

pub struct OutputRing {
    chunks: VecDeque<Vec<u8>>,
    total_bytes: usize,
    max_bytes: usize,
    /// Sequence number of the newest chunk appended (0 when empty).
    pub seq: u32,
    /// Older output has been dropped, so a snapshot starts mid-stream.
    pub truncated: bool,
}

impl Default for OutputRing {
    fn default() -> Self {
        Self::with_capacity(MAX_RING_BUFFER_BYTES)
    }
}

impl OutputRing {
    pub fn with_capacity(max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            total_bytes: 0,
            max_bytes,
            seq: 0,
            truncated: false,
        }
    }

    pub fn append(&mut self, data: Vec<u8>, seq: u32) {
        self.total_bytes += data.len();
        self.chunks.push_back(data);
        self.seq = seq;

        while self.total_bytes > self.max_bytes && self.chunks.len() > 1 {
            let removed = self.chunks.pop_front().expect("more than one chunk");
            self.total_bytes -= removed.len();
            self.truncated = true;
        }
        if self.total_bytes > self.max_bytes
            && let Some(only) = self.chunks.front_mut()
        {
            only.drain(..only.len() - self.max_bytes);
            self.total_bytes = only.len();
            self.truncated = true;
        }
    }

    /// Replace the contents with a snapshot that covers output up to `seq`.
    pub fn reset(&mut self, data: Vec<u8>, seq: u32, truncated: bool) {
        self.chunks.clear();
        self.total_bytes = 0;
        if !data.is_empty() {
            self.append(data, seq);
        }
        self.seq = seq;
        self.truncated = truncated;
    }

    pub fn snapshot(&self) -> Vec<u8> {
        let mut merged = Vec::with_capacity(self.total_bytes);
        for chunk in &self.chunks {
            merged.extend_from_slice(chunk);
        }
        merged
    }

    pub fn len(&self) -> usize {
        self.total_bytes
    }

    pub fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_everything_until_full_then_drops_the_oldest() {
        let mut ring = OutputRing::with_capacity(10);
        ring.append(b"abcd".to_vec(), 1);
        ring.append(b"efgh".to_vec(), 2);
        assert_eq!(
            (ring.snapshot(), ring.seq, ring.truncated),
            (b"abcdefgh".to_vec(), 2, false)
        );

        ring.append(b"ijkl".to_vec(), 3);
        assert_eq!(ring.snapshot(), b"efghijkl");
        assert!(ring.truncated);
        assert_eq!((ring.seq, ring.len()), (3, 8));
    }

    #[test]
    fn a_single_oversized_chunk_keeps_its_tail() {
        let mut ring = OutputRing::with_capacity(4);
        ring.append(b"0123456789".to_vec(), 1);
        assert_eq!(ring.snapshot(), b"6789");
        assert!(ring.truncated);
        ring.append(b"ab".to_vec(), 2);
        assert_eq!(ring.snapshot(), b"ab", "the older chunk went whole");
    }

    #[test]
    fn reset_replaces_the_contents() {
        let mut ring = OutputRing::with_capacity(100);
        ring.append(b"old".to_vec(), 5);
        ring.reset(b"snapshot".to_vec(), 9, true);
        assert_eq!(
            (ring.snapshot(), ring.seq, ring.truncated),
            (b"snapshot".to_vec(), 9, true)
        );
        ring.reset(Vec::new(), 12, false);
        assert!(ring.is_empty());
        assert_eq!((ring.seq, ring.truncated), (12, false));
    }
}
