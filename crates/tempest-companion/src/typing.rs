//! Typing a phone's raw bytes into a terminal (docs/companion-api.md,
//! "Live terminals", "Typing").
//!
//! A shell takes them only while the Mac's user allows typing into shells.
//! An agent takes them under the rules of "Never a shell", made for bytes:
//! everything is looked at afresh for each frame, and whatever could
//! submit a line waits until the screen has shown what came before it.
//! Nothing typed is ever logged, nor put into an error's message.

use std::ops::Range;
use std::time::{Duration, Instant};

use tempest_hc::HcTerminal;

use crate::agents::{
    Agents, changed, core_failure, may_type, not_in_shell_mode, not_running, session_over,
    shell_input_off,
};
use crate::server::Failure;

/// How long an agent is given to draw what was typed before a held piece
/// is typed after it. The same wait as after a key (`agents::REDRAW`).
const DRAWS_WITHIN: Duration = Duration::from_millis(300);

/// Where typed bytes go: the stream's own way into the terminal.
pub trait Keyboard {
    /// Type `bytes` into exactly this `terminal`, or into nothing.
    fn write(&mut self, terminal: &HcTerminal, bytes: &[u8]) -> Result<(), Failure>;
}

/// What a piece of typed bytes may do to an agent that could be taking a
/// shell command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    /// Text and plain movement: it can neither submit a line nor spell
    /// one out unseen.
    Free,
    /// Free, and it can only leave `!` mode: Esc, Ctrl-C, Backspace.
    Leaves,
    /// It may submit what is typed, or name a key that does, or one that
    /// is text: typed only once the screen shows what came before.
    Held,
    /// Opens an editor over the agent (Ctrl-G, Ctrl-X).
    Refused,
}

/// A key named by number, as in `CSI code ; modifiers u`.
fn named(codes: &[u32], modifiers: u32) -> Class {
    let ctrl = modifiers.saturating_sub(1) & 4 != 0;
    // g, G, x, X: under any of the names a keyboard layout gives the key.
    if ctrl && codes.iter().any(|code| matches!(code, 103 | 71 | 120 | 88)) {
        return Class::Refused;
    }
    match (codes.first(), modifiers) {
        (Some(27 | 127), 0 | 1) => Class::Leaves,
        (Some(99), 5) => Class::Leaves,
        _ => Class::Held,
    }
}

/// The number each `;`-separated parameter starts with, and for the first
/// one every `:`-separated number in it.
fn numbers(parameters: &[u8]) -> (Vec<u32>, Vec<u32>) {
    let number = |digits: &[u8]| {
        std::str::from_utf8(digits).ok().and_then(|digits| digits.parse().ok()).unwrap_or(0)
    };
    let fields: Vec<&[u8]> = parameters.split(|byte| *byte == b';').collect();
    let firsts =
        fields.iter().map(|field| number(field.split(|b| *b == b':').next().unwrap_or(&[])));
    let alternates = fields.first().map(|field| field.split(|b| *b == b':').map(number).collect());
    (firsts.collect(), alternates.unwrap_or_default())
}

/// A whole control sequence: `ESC [ parameters final`.
fn control_sequence(parameters: &[u8], last: u8) -> Class {
    let plain = parameters.iter().all(|byte| byte.is_ascii_digit() || *byte == b';');
    let (firsts, alternates) = numbers(parameters);
    match last {
        // Arrows, Home, End, Shift-Tab, with or without modifiers.
        b'A' | b'B' | b'C' | b'D' | b'H' | b'F' | b'Z' if plain => Class::Free,
        // The terminal gained or lost focus.
        b'I' | b'O' if parameters.is_empty() => Class::Free,
        // The mouse.
        b'M' | b'm' if parameters.first() == Some(&b'<') => Class::Free,
        b'~' if plain => match firsts.as_slice() {
            // Home, Insert, Delete, End, Page Up, Page Down.
            [1..=8] | [1..=8, _] => Class::Free,
            [27, modifiers, code] => named(&[*code], *modifiers),
            _ => Class::Held,
        },
        b'u' => named(&alternates, firsts.get(1).copied().unwrap_or(1)),
        _ => Class::Held,
    }
}

/// The first piece of `bytes` (which is not empty): its length, what it
/// is, and whether it stops part-way through an escape sequence.
fn piece(bytes: &[u8]) -> (usize, Class, bool) {
    let printable = |byte: &u8| (0x20..0x7f).contains(byte);
    match bytes[0] {
        0x1b => match bytes.get(1) {
            // Esc by itself, as far as can be seen.
            None => (1, Class::Leaves, true),
            Some(b'[') => {
                let parameters =
                    bytes[2..].iter().take_while(|byte| (0x30..=0x3f).contains(*byte)).count();
                let between = bytes[2 + parameters..]
                    .iter()
                    .take_while(|byte| (0x20..=0x2f).contains(*byte))
                    .count();
                let end = 2 + parameters + between;
                match bytes.get(end) {
                    None => (end, Class::Held, true),
                    Some(last @ 0x40..=0x7e) if between == 0 => {
                        (end + 1, control_sequence(&bytes[2..2 + parameters], *last), false)
                    }
                    Some(0x40..=0x7e) => (end + 1, Class::Held, false),
                    // Not a sequence after all; what cut it short is
                    // judged by itself.
                    Some(_) => (end, Class::Held, false),
                }
            }
            Some(b'O') => match bytes.get(2) {
                None => (2, Class::Held, true),
                // Arrows, Home, End, F1 to F4.
                Some(key) if b"ABCDHFPQRS".contains(key) => (3, Class::Free, false),
                Some(key) if printable(key) => (3, Class::Held, false),
                Some(_) => (2, Class::Held, false),
            },
            // Alt with a key.
            Some(key) if printable(key) => (2, Class::Held, false),
            Some(_) => (1, Class::Held, false),
        },
        0x03 | 0x08 | 0x7f => (1, Class::Leaves, false),
        b'\t' => (1, Class::Free, false),
        0x07 | 0x18 => (1, Class::Refused, false),
        0x00..=0x1f => (1, Class::Held, false),
        // A control character of the second set, as UTF-8.
        0xc2 if matches!(bytes.get(1), Some(0x80..=0x9f)) => (2, Class::Held, false),
        _ => (1, Class::Free, false),
    }
}

/// Bytes typed in one go, after one look at the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Run {
    bytes: Range<usize>,
    /// Typed only once the screen shows what came before.
    held: bool,
    /// Nothing in it but what leaves `!` mode.
    leaves: bool,
}

/// `bytes` as runs to type one after another, or `None` if any of it is
/// refused; and whether it stops part-way through an escape sequence.
/// Every held piece is a run by itself: several of them could spell a
/// command and its Enter.
fn runs(bytes: &[u8], hold_first: bool) -> (Option<Vec<Run>>, bool) {
    let mut found: Vec<Run> = Vec::new();
    let (mut at, mut unfinished) = (0, false);
    while at < bytes.len() {
        let (length, class, cut) = piece(&bytes[at..]);
        unfinished = cut;
        let here = at..at + length;
        at += length;
        let leaves = class == Class::Leaves;
        match class {
            Class::Refused => return (None, unfinished),
            Class::Held => found.push(Run { bytes: here, held: true, leaves }),
            Class::Free | Class::Leaves => match found.last_mut() {
                Some(run) if !run.held => {
                    run.bytes.end = here.end;
                    run.leaves &= leaves;
                }
                _ => found.push(Run { bytes: here, held: false, leaves }),
            },
        }
    }
    if hold_first && let Some(first) = found.first_mut() {
        first.held = true;
        first.leaves = false;
    }
    (Some(found), unfinished)
}

impl Agents {
    fn streamed(&self, id: &str) -> Option<(Instant, bool)> {
        self.streamed.lock().get(id).copied()
    }

    fn note_streamed(&self, id: &str, unfinished: bool) {
        let mut streamed = self.streamed.lock();
        if streamed.len() > 256 {
            streamed.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
        }
        streamed.insert(id.to_owned(), (Instant::now(), unfinished));
    }

    /// Whether typing into terminal `id` would be refused now, and with
    /// which error kind. A hint for a phone; nothing is decided by it.
    pub fn would_refuse(&self, id: &str) -> Option<&'static str> {
        let refused = (|| {
            let client = self.client()?;
            let (terminal, kind) = self.find_any(&client, id)?;
            if !terminal.is_live() {
                return Err(not_running());
            }
            if self.shell_input() {
                return Ok(());
            }
            let Some(kind) = kind else {
                return Err(shell_input_off("Typing into shells is not allowed"));
            };
            may_type(&terminal, kind, false)?;
            let address = &terminal.address;
            let screen = client.read(address, 0).map_err(|error| core_failure(error, address))?;
            not_in_shell_mode(&screen)
        })();
        refused.err().map(|Failure(_, kind, _)| kind)
    }

    /// Type `bytes`, as a phone sent them on a stream, into terminal `id`
    /// through `keyboard`. `live` says whether the phone's session still
    /// is. On a refusal, what was left of `bytes` was not typed.
    pub fn type_bytes(
        &self,
        id: &str,
        bytes: &[u8],
        keyboard: &mut dyn Keyboard,
        live: &dyn Fn() -> bool,
    ) -> Result<(), Failure> {
        if bytes.is_empty() {
            return Ok(());
        }
        let client = self.client()?;
        // One frame at a time for each terminal, in turn with `keys`.
        let lock = self.pressing_lock(id);
        let _typing = lock.lock();
        let (terminal, kind) = self.find_any(&client, id)?;
        if !terminal.is_live() {
            return Err(not_running());
        }
        let shells = self.shell_input();
        let kind = match kind {
            // Into anything, since the Mac's user says so.
            _ if shells => {
                if !live() {
                    return Err(session_over());
                }
                self.note_typing(id);
                // Where it stopped is not looked at here; should the
                // switch go off, the next frame is held to be safe.
                self.note_streamed(id, true);
                return keyboard.write(&terminal, bytes);
            }
            None => {
                return Err(shell_input_off(
                    "Typing into shells is turned off: Settings → Phone on the Mac allows it",
                ));
            }
            Some(kind) => kind,
        };
        let before = self.streamed(id);
        let (runs, unfinished) = runs(bytes, before.is_some_and(|(_, unfinished)| unfinished));
        let Some(runs) = runs else {
            return Err(shell_input_off(
                "Ctrl-G and Ctrl-X open an editor over the agent, so a phone cannot press them",
            ));
        };
        // What was found above serves the first run, if nothing is waited
        // for; after that, everything is looked at again.
        let mut found = Some(terminal);
        let last = runs.len().saturating_sub(1);
        for (index, run) in runs.into_iter().enumerate() {
            if run.held
                && let Some((at, _)) = self.streamed(id)
                && let Some(wait) = DRAWS_WITHIN.checked_sub(at.elapsed())
            {
                std::thread::sleep(wait);
                found = None;
            }
            let terminal = match found.take() {
                Some(terminal) => terminal,
                None => {
                    let (terminal, now) = self.find_any(&client, id)?;
                    if now != Some(kind) {
                        return Err(changed());
                    }
                    terminal
                }
            };
            may_type(&terminal, kind, false)?;
            let address = &terminal.address;
            let screen = client.read(address, 0).map_err(|error| core_failure(error, address))?;
            if !run.leaves {
                not_in_shell_mode(&screen)?;
            }
            if !live() {
                return Err(session_over());
            }
            self.note_typing(id);
            keyboard.write(&terminal, &bytes[run.bytes])?;
            self.note_streamed(id, index == last && unfinished);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classes(bytes: &[u8]) -> Vec<Class> {
        let mut found = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let (length, class, _) = piece(&bytes[at..]);
            found.push(class);
            at += length;
        }
        found
    }

    fn shape(bytes: &[u8], hold_first: bool) -> Option<Vec<(String, bool, bool)>> {
        runs(bytes, hold_first).0.map(|runs| {
            runs.into_iter()
                .map(|run| {
                    let text = String::from_utf8_lossy(&bytes[run.bytes]).into_owned();
                    (text, run.held, run.leaves)
                })
                .collect()
        })
    }

    #[test]
    fn text_and_movement_are_free() {
        for free in [
            &b"hello, world! \xc3\xa9\xf0\x9f\x98\x80"[..],
            b"\t",
            b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F\x1b[Z",
            b"\x1b[1;5C\x1b[1;2A",
            b"\x1bOA\x1bOD\x1bOP",
            b"\x1b[3~\x1b[5~\x1b[6~\x1b[2~\x1b[5;2~",
            b"\x1b[<0;10;5M\x1b[<0;10;5m\x1b[<64;1;1M",
            b"\x1b[I\x1b[O",
        ] {
            let found = classes(free);
            assert!(found.iter().all(|class| *class == Class::Free), "{free:?}: {found:?}");
        }
        for leaves in
            [&b"\x1b"[..], b"\x03", b"\x7f", b"\x08", b"\x1b[27u", b"\x1b[127u", b"\x1b[99;5u"]
        {
            assert_eq!(classes(leaves), [Class::Leaves], "{leaves:?}");
        }
    }

    #[test]
    fn what_could_submit_or_spell_a_key_is_held() {
        for held in [
            &b"\r"[..],
            b"\n",
            b"\x04",
            b"\x1a",
            b"\x00",
            b"\x1b[13u",
            b"\x1b[13;2u",
            b"\x1b[33u",
            b"\x1b[49;2u",
            b"\x1b[57414u",
            b"\x1b[27;2;13~",
            b"\x1b[27;1;33~",
            b"\x1bOM",
            b"\x1b[200~",
            b"\x1b[201~",
            b"\x1bb",
            b"\x1b[M",
            b"\x1b[?1;2c",
            b"\x1b[1$u",
            b"\x1b[5:1A",
            b"\xc2\x9b",
            b"\x1b[",
            b"\x1b[13",
            b"\x1bO",
        ] {
            assert_eq!(classes(held), [Class::Held], "{held:?}");
        }
        // Each control character is judged by itself, wherever it hides.
        assert_eq!(classes(b"\x1b\r"), [Class::Held, Class::Held]);
        assert_eq!(classes(b"\x1b[1\r"), [Class::Held, Class::Held]);
        assert_eq!(classes(b"\x1bO\r"), [Class::Held, Class::Held]);
        assert_eq!(classes(b"\x1b\x1b"), [Class::Held, Class::Leaves]);
    }

    #[test]
    fn the_keys_that_open_an_editor_are_refused_however_spelled() {
        for refused in [
            &b"\x07"[..],
            b"\x18",
            b"\x1b[103;5u",
            b"\x1b[120;5u",
            b"\x1b[71;6u",
            b"\x1b[103;13u",
            b"\x1b[103;5:1u",
            b"\x1b[1087::103;5u",
            b"\x1b[27;5;103~",
            b"\x1b[27;5;120~",
            b"\x1b\x07",
            b"\x1b[1\x07",
            b"\x1bO\x18",
            b"hello\x07",
            b"\x1b[A\x18",
        ] {
            assert!(classes(refused).contains(&Class::Refused), "{refused:?}");
            assert_eq!(runs(refused, false).0, None, "{refused:?}");
        }
        // The letters themselves are text.
        assert_eq!(classes(b"gxGX"), [Class::Free; 4]);
        assert_eq!(classes(b"\x1b[103u"), [Class::Held]);
    }

    #[test]
    fn a_frame_is_typed_in_runs_and_every_held_piece_alone() {
        let free = |text: &str| (text.to_owned(), false, false);
        let held = |text: &str| (text.to_owned(), true, false);
        assert_eq!(shape(b"hello", false), Some(vec![free("hello")]));
        assert_eq!(shape(b"!ls\r", false), Some(vec![free("!ls"), held("\r")]));
        assert_eq!(
            shape(b"a\r\nb\x1b[A\r", false),
            Some(vec![free("a"), held("\r"), held("\n"), free("b\x1b[A"), held("\r")])
        );
        // Keys spelled out, which could be a command and its Enter.
        assert_eq!(
            shape(b"\x1b[33u\x1b[108u\x1b[13u", false),
            Some(vec![held("\x1b[33u"), held("\x1b[108u"), held("\x1b[13u")])
        );
        assert_eq!(
            shape(b"\x7f\x03\x1b", false),
            Some(vec![("\x7f\x03\x1b".to_owned(), false, true)])
        );
        // Alt-Backspace is not Esc and Backspace.
        assert_eq!(
            shape(b"\x1b\x7f", false),
            Some(vec![held("\x1b"), ("\x7f".to_owned(), false, true)])
        );
        assert_eq!(shape(b"\x7fa", false), Some(vec![free("\x7fa")]));
        assert_eq!(shape(b"", false), Some(vec![]));
    }

    #[test]
    fn what_follows_an_unfinished_sequence_is_held() {
        // Esc, then what would make it an Enter: the Esc is typed, and
        // says that more may belong to it.
        assert_eq!(
            runs(b"\x1b", false),
            (Some(vec![Run { bytes: 0..1, held: false, leaves: true }]), true)
        );
        assert!(runs(b"ls\x1b[13", false).1);
        assert!(!runs(b"ls\x1b[13u", false).1);
        assert!(!runs(b"\x1b[13ux", false).1);
        assert_eq!(shape(b"[13u", true), Some(vec![("[13u".to_owned(), true, false)]));
        assert_eq!(
            shape(b"\x7f\x7fab\rc", true),
            Some(vec![
                ("\x7f\x7fab".to_owned(), true, false),
                ("\r".to_owned(), true, false),
                ("c".to_owned(), false, false)
            ])
        );
    }
}
