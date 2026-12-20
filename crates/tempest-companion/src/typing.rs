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

use axum::http::StatusCode;
use tempest_control::types::AgentKind;
use tempest_hc::HcTerminal;

use crate::agents::{
    Agents, Streamed, changed, core_failure, failure, may_type, not_in_shell_mode, not_running,
    session_over, shell_input_off,
};
use crate::server::Failure;

/// How long an agent is given to draw what was typed before a held piece
/// is typed after it. The same wait as after a key (`agents::REDRAW`).
const DRAWS_WITHIN: Duration = Duration::from_millis(300);

/// Where typed bytes go: the stream's own way into the terminal.
pub trait Keyboard {
    /// Type `bytes` into exactly this `terminal`, or into nothing.
    /// Make ready to type into `terminal`, which may take a while (an
    /// attach on an SSH host). Whether anything had to be done: what was
    /// checked before it is then stale.
    fn ready(&mut self, _terminal: &HcTerminal) -> Result<bool, Failure> {
        Ok(false)
    }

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
    // Esc, Backspace and Ctrl-C, named by that number and no other: a
    // second name could be read as another key.
    match (codes, modifiers) {
        ([27 | 127], 0 | 1) => Class::Leaves,
        ([99], 5) => Class::Leaves,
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
        // The mouse wheel. A click may press what is on screen: held.
        b'M' if parameters.first() == Some(&b'<')
            && numbers(&parameters[1..]).0.first().is_some_and(|button| button & 64 != 0) =>
        {
            Class::Free
        }
        b'~' if plain => match firsts.as_slice() {
            // Home, Insert, Delete, End, Page Up, Page Down.
            [1..=8] | [1..=8, _] => Class::Free,
            [27, modifiers, code] => named(&[*code], *modifiers),
            _ => Class::Held,
        },
        // With text of its own (a third field), it is whatever that says.
        b'u' if firsts.len() > 2 => match named(&alternates, firsts[1]) {
            Class::Refused => Class::Refused,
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

/// A draft heavier than this may not all be on screen, so that the screen
/// cannot show that it does not start with `!`.
const LONG_DRAFT: usize = 256;
const KEY_WEIGHT: usize = 40;

/// Whether `typed` holds a `!`, a `！` or a byte-order mark (which Pi trims
/// off before a `!`), or stops where one of the last two could have begun.
fn could_hold_a_bang(typed: &[u8]) -> bool {
    typed.contains(&b'!')
        || typed.windows(3).any(|three| matches!(three, [0xef, 0xbc, 0x81] | [0xef, 0xbb, 0xbf]))
        || matches!(typed, [.., 0xef] | [.., 0xef, 0xbc | 0xbb])
}

/// Keys in one frame that each wait for the screen. More than this is a
/// message, and `send` types those.
const MAX_HELD: usize = 16;

impl Agents {
    fn streamed(&self, id: &str) -> Option<(Instant, bool)> {
        self.streamed.lock().get(id).map(|typed| (typed.at, typed.unfinished))
    }

    /// Whether what a stream typed since the last line was submitted
    /// could hold a `!` that is no longer on screen.
    fn draft_could_hide_a_command(&self, id: &str) -> bool {
        self.streamed.lock().get(id).is_some_and(|typed| typed.bang && typed.weight > LONG_DRAFT)
    }

    /// Wait until an agent has had time to draw what a stream last typed.
    pub(crate) fn wait_for_what_was_streamed(&self, id: &str) {
        if let Some((at, _)) = self.streamed(id)
            && let Some(wait) = DRAWS_WITHIN.checked_sub(at.elapsed())
        {
            std::thread::sleep(wait);
        }
    }

    fn note_streamed(&self, id: &str, terminal: &HcTerminal, typed: &[u8], unfinished: bool) {
        let mut streamed = self.streamed.lock();
        if streamed.len() > 256 {
            streamed.retain(|_, typed| typed.at.elapsed() < Duration::from_secs(60));
        }
        let created_ms = terminal.created_ms;
        // What was typed into the terminal that was there before is gone
        // with it.
        let before = streamed.get(id).copied().filter(|before| before.created_ms == created_ms);
        let (mut weight, mut bang, backslash) = before
            .map_or((0, false, false), |before| (before.weight, before.bang, before.backslash));
        let enter = matches!(typed, [b'\r']) && !backslash;
        if enter || typed.contains(&0x03) || typed == b"\x1b[99;5u" {
            // Enter submits the line, and Ctrl-C clears it.
            (weight, bang) = (0, false);
        } else {
            // Backspace only takes away.
            let keys = typed
                .iter()
                .filter(|byte| byte.is_ascii_control() && !matches!(byte, 0x7f | 0x08))
                .count();
            weight = weight.saturating_add(typed.len() + keys * KEY_WEIGHT);
            bang |= could_hold_a_bang(typed);
        }
        let backslash = typed.last() == Some(&b'\\');
        let at = Instant::now();
        let typed = Streamed { at, created_ms, unfinished, weight, bang, backslash };
        streamed.insert(id.to_owned(), typed);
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
        shown: u64,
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
        // The terminal the phone was shown, or none: `shown` is when
        // that one was made.
        let find = || {
            let (terminal, kind) = self.find_any(&client, id)?;
            if !terminal.is_live() {
                return Err(not_running());
            }
            if terminal.created_ms != shown {
                return Err(changed());
            }
            Ok((terminal, kind))
        };
        let (mut terminal, mut kind) = find()?;
        // What is refused anyway is refused before anything is attached.
        let refuse_shells = |kind: Option<AgentKind>, terminal: &HcTerminal| match kind {
            _ if self.shell_input() => Ok(()),
            None => Err(shell_input_off(
                "Typing into shells is turned off: Settings → Phone on the Mac allows it",
            )),
            Some(kind) => may_type(terminal, kind, false),
        };
        refuse_shells(kind, &terminal)?;
        // Then the slow part, so that nothing is checked before it and
        // typed after it: everything is looked at again from here.
        if keyboard.ready(&terminal)? {
            (terminal, kind) = find()?;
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
                self.note_streamed(id, &terminal, bytes, true);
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
        if runs.iter().filter(|run| run.held).count() > MAX_HELD {
            return Err(failure(
                StatusCode::CONFLICT,
                "multiline_unsafe",
                "Too many lines or keys at once to check each on screen: send it as a message",
            ));
        }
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
                    let (terminal, now) = find()?;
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
            if run.held && self.draft_could_hide_a_command(id) {
                return Err(shell_input_off(
                    "Too much was typed with a ! in it to see on screen that it is not a shell command: clear it with Ctrl-C, or send it as a message",
                ));
            }
            if !live() {
                return Err(session_over());
            }
            self.note_typing(id);
            let typed = &bytes[run.bytes];
            keyboard.write(&terminal, typed)?;
            self.note_streamed(id, &terminal, typed, index == last && unfinished);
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
    fn a_bang_is_known_from_wide_letters() {
        assert!(could_hold_a_bang(b"well done!"));
        assert!(could_hold_a_bang("！ls".as_bytes()));
        assert!(could_hold_a_bang("\u{feff}".as_bytes()));
        // Cut where one could have begun.
        assert!(could_hold_a_bang(b"abc\xef"));
        assert!(could_hold_a_bang(b"abc\xef\xbc"));
        assert!(!could_hold_a_bang("ＡＢＣ fullwidth".as_bytes()));
        assert!(!could_hold_a_bang("héllo 🎉".as_bytes()));
    }

    #[test]
    fn only_the_plain_names_of_the_keys_that_leave_are_let_through_unseen() {
        for leaves in [&b"\x1b[27u"[..], b"\x1b[127u", b"\x1b[27;1u", b"\x1b[99;5u"] {
            assert_eq!(classes(leaves), [Class::Leaves], "{leaves:?}");
        }
        // A second name, or text of its own, could be read as another key.
        for held in [
            &b"\x1b[27::13u"[..],
            b"\x1b[27:13u",
            b"\x1b[27;1;13u",
            b"\x1b[127::13u",
            b"\x1b[99:13;5u",
            // A click may press what is on screen.
            b"\x1b[<0;10;10M",
            b"\x1b[<2;10;10M",
            b"\x1b[<0;10;10m",
        ] {
            assert_eq!(classes(held), [Class::Held], "{held:?}");
        }
        assert_eq!(classes(b"\x1b[97;5;7u"), [Class::Held]);
        assert_eq!(classes(b"\x1b[103;5;7u"), [Class::Refused]);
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
            b"\x1b[<64;1;1M\x1b[<65;1;1M\x1b[<68;1;1M",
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
