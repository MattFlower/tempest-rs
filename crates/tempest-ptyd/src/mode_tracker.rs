//! Tracks the few terminal modes a program may have set earlier than the
//! oldest byte still in a terminal's ring buffer. When a client replays a
//! truncated ring into a fresh emulator, [`ModeTracker::preamble`] restores
//! those modes first, so paste bracketing, mouse reporting, key encoding
//! and the active screen match what the program believes.
//!
//! This is a scanner, not an emulator: it recognises `CSI ? Pm h|l` (DEC
//! private modes) and the kitty keyboard `CSI > Pn u` / `CSI < Pn u`
//! push and pop, and ignores everything else.

const TRACKED_MODES: [u32; 14] = [
    1,  // application cursor keys
    25, // cursor visible
    47, 1047, 1049, // alternate screen
    1000, 1002, 1003, // mouse tracking
    1004, // focus events
    1005, 1006, 1015, 1016, // mouse encodings
    2004, // bracketed paste
];

/// Modes that are set at power-on; every other tracked mode starts reset.
const DEFAULT_SET: [u32; 1] = [25];

const ALT_SCREEN_MODES: [u32; 3] = [47, 1047, 1049];

const ESC: u8 = 0x1b;
/// Longest sequence worth carrying across a chunk boundary.
const MAX_PENDING: usize = 64;

fn is_final(byte: u8) -> bool {
    (0x40..=0x7e).contains(&byte)
}

#[derive(Default)]
pub struct ModeTracker {
    /// Explicit state for modes that have been touched, in first-touch order.
    modes: Vec<(u32, bool)>,
    kitty_stack: Vec<u32>,
    /// The tail of the previous chunk, if it may be the start of a sequence.
    pending: Vec<u8>,
}

/// Parse `1;2;3`. Anything else (sub-parameters, intermediates) is not a
/// sequence we track, and yields nothing.
fn parse_params(bytes: &[u8]) -> Vec<u32> {
    let mut params = Vec::new();
    let mut current: Option<u32> = None;
    for &byte in bytes {
        match byte {
            b'0'..=b'9' => {
                current = Some(
                    current
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add((byte - b'0') as u32),
                );
            }
            b';' => params.push(current.take().unwrap_or(0)),
            _ => return Vec::new(),
        }
    }
    params.extend(current);
    params
}

impl ModeTracker {
    fn set_mode(&mut self, mode: u32, set: bool) {
        match self
            .modes
            .iter_mut()
            .find(|(existing, _)| *existing == mode)
        {
            Some(entry) => entry.1 = set,
            None => self.modes.push((mode, set)),
        }
    }

    /// `sequence` is a CSI's parameters followed by its final byte.
    fn apply_csi(&mut self, sequence: &[u8]) {
        let Some((&last, params)) = sequence.split_last() else {
            return;
        };
        match (params.first(), last) {
            (Some(b'?'), b'h' | b'l') => {
                for mode in parse_params(&params[1..]) {
                    if TRACKED_MODES.contains(&mode) {
                        self.set_mode(mode, last == b'h');
                    }
                }
            }
            (Some(b'>'), b'u') => {
                // Push kitty keyboard flags.
                self.kitty_stack
                    .push(parse_params(&params[1..]).first().copied().unwrap_or(0));
                if self.kitty_stack.len() > 16 {
                    self.kitty_stack.remove(0);
                }
            }
            (Some(b'<'), b'u') => {
                // Pop n entries (default 1).
                let count = parse_params(&params[1..])
                    .first()
                    .copied()
                    .filter(|n| *n > 0)
                    .unwrap_or(1);
                let keep = self.kitty_stack.len().saturating_sub(count as usize);
                self.kitty_stack.truncate(keep);
            }
            _ => {}
        }
    }

    pub fn feed(&mut self, data: &[u8]) {
        let mut i = 0;
        if !self.pending.is_empty() {
            // Finish a sequence that started in an earlier chunk.
            while i < data.len() {
                let byte = data[i];
                i += 1;
                self.pending.push(byte);
                if self.pending.len() == 2 && byte != b'[' {
                    self.pending.clear();
                    // Not a CSI; rescan this byte in case it starts a new sequence.
                    i -= 1;
                    break;
                }
                if self.pending.len() > 2 && is_final(byte) {
                    let sequence = std::mem::take(&mut self.pending);
                    self.apply_csi(&sequence[2..]);
                    break;
                }
                if self.pending.len() > MAX_PENDING {
                    self.pending.clear();
                    break;
                }
            }
        }

        while i < data.len() {
            let Some(found) = data[i..].iter().position(|&byte| byte == ESC) else {
                return;
            };
            let start = i + found;
            if start + 1 >= data.len() {
                self.pending = vec![ESC];
                return;
            }
            if data[start + 1] != b'[' {
                i = start + 1;
                continue;
            }
            // Parameter and intermediate bytes, then a final byte.
            let mut end = start + 2;
            while end < data.len() && !is_final(data[end]) && end - start <= MAX_PENDING {
                end += 1;
            }
            if end >= data.len() {
                self.pending = data[start..].to_vec();
                return;
            }
            if end - start <= MAX_PENDING {
                self.apply_csi(&data[start + 2..=end]);
            }
            i = end + 1;
        }
    }

    pub fn alt_screen(&self) -> bool {
        self.modes
            .iter()
            .any(|(mode, set)| *set && ALT_SCREEN_MODES.contains(mode))
    }

    /// Escape sequences that bring a freshly reset emulator to the tracked state.
    pub fn preamble(&self) -> Vec<u8> {
        let mut out = String::new();
        // Enter the alternate screen first, so later output lands on it.
        for mode in ALT_SCREEN_MODES {
            if self.modes.contains(&(mode, true)) {
                out.push_str(&format!("\x1b[?{mode}h"));
            }
        }
        for &(mode, set) in &self.modes {
            if ALT_SCREEN_MODES.contains(&mode) {
                continue;
            }
            if set != DEFAULT_SET.contains(&mode) {
                out.push_str(&format!("\x1b[?{mode}{}", if set { 'h' } else { 'l' }));
            }
        }
        for flags in &self.kitty_stack {
            out.push_str(&format!("\x1b[>{flags}u"));
        }
        out.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preamble_after(chunks: &[&[u8]]) -> String {
        let mut tracker = ModeTracker::default();
        for chunk in chunks {
            tracker.feed(chunk);
        }
        String::from_utf8(tracker.preamble()).unwrap()
    }

    #[test]
    fn starts_with_an_empty_preamble() {
        let tracker = ModeTracker::default();
        assert!(tracker.preamble().is_empty());
        assert!(!tracker.alt_screen());
    }

    #[test]
    fn records_set_modes_and_forgets_ones_that_were_reset_again() {
        assert_eq!(
            preamble_after(&[b"\x1b[?2004h\x1b[?1000;1006h plain \x1b[?1000l"]),
            "\x1b[?2004h\x1b[?1006h"
        );
        // The cursor is visible by default, so only hiding it needs restoring.
        assert_eq!(preamble_after(&[b"\x1b[?25l"]), "\x1b[?25l");
        assert_eq!(preamble_after(&[b"\x1b[?25l\x1b[?25h"]), "");
    }

    #[test]
    fn tracks_the_alternate_screen_and_emits_it_first() {
        let mut tracker = ModeTracker::default();
        tracker.feed(b"\x1b[?2004h\x1b[?1049h");
        assert!(tracker.alt_screen());
        assert_eq!(
            String::from_utf8(tracker.preamble()).unwrap(),
            "\x1b[?1049h\x1b[?2004h"
        );
        tracker.feed(b"\x1b[?1049l");
        assert!(!tracker.alt_screen());
        assert_eq!(
            String::from_utf8(tracker.preamble()).unwrap(),
            "\x1b[?2004h"
        );
    }

    #[test]
    fn handles_sequences_split_across_chunks_at_every_position() {
        let stream = b"text\x1b[?1049h more \x1b[?2004h\x1b[>1u tail";
        for split in 0..=stream.len() {
            let (first, second) = stream.split_at(split);
            assert_eq!(
                preamble_after(&[first, second]),
                "\x1b[?1049h\x1b[?2004h\x1b[>1u",
                "split at {split}"
            );
        }
        // One byte at a time.
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(preamble_after(&bytes), "\x1b[?1049h\x1b[?2004h\x1b[>1u");
    }

    #[test]
    fn tracks_kitty_keyboard_push_and_pop() {
        assert_eq!(preamble_after(&[b"\x1b[>1u\x1b[>3u"]), "\x1b[>1u\x1b[>3u");
        assert_eq!(preamble_after(&[b"\x1b[>1u\x1b[>3u\x1b[<u"]), "\x1b[>1u");
        assert_eq!(preamble_after(&[b"\x1b[>1u\x1b[>3u\x1b[<2u"]), "");
        assert_eq!(
            preamble_after(&[b"\x1b[<5u"]),
            "",
            "popping an empty stack is harmless"
        );
    }

    #[test]
    fn ignores_untracked_modes_other_csi_and_a_bare_escape() {
        assert_eq!(
            preamble_after(&[b"\x1b[?12h\x1b[31m\x1b[2004h\x1bM\x1b]0;title\x07\x1b[?2004:1h"]),
            ""
        );
        // An escape that starts no CSI does not swallow the one after it.
        assert_eq!(preamble_after(&[b"\x1b", b"\x1b[?2004h"]), "\x1b[?2004h");
        // An absurdly long sequence is dropped rather than buffered.
        let mut long = b"\x1b[?".to_vec();
        long.extend(std::iter::repeat_n(b'1', 200));
        long.extend_from_slice(b"h\x1b[?2004h");
        assert_eq!(preamble_after(&[&long]), "\x1b[?2004h");
    }
}
