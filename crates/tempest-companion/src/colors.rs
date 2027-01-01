//! The colours of an agent's text (docs/companion-api.md, "Colours").
//!
//! herdr-core reads a terminal out without its colours, and has them only
//! in what it paints for a viewer. So each read is asked for together with
//! a paint for a watcher, who neither types nor sizes the terminal, and the
//! watching ends as soon as the paint is in. Colours are given only for a
//! text that is the one painted. Nothing here fails a read: without its
//! colours a text is what it always was.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_hc::{AttachSink, HcClient, HcError, HcTerminal};
use tempest_term::paint::{Color, Look, Looks, Paint};

use crate::api::{StyleRun, TextColor, TextColors, TextStyle};

/// How often a terminal is looked at for its colours before its text goes
/// without, when it changes between the read and the paint every time.
pub const TRIES: usize = 3;
/// The most that is taken in of a paint: more is not worth its colours.
const MAX_PAINT: usize = 4 * 1024 * 1024;
/// How long the paint may take to come once the text is there.
const PAINTED_WITHIN: Duration = Duration::from_millis(250);
/// How long after a screen that is not the one read another may still come,
/// before the terminal is taken to have changed.
const ANOTHER_WITHIN: Duration = Duration::from_millis(20);

/// Hands a paint over from herdr-core's reader thread, which must not wait.
struct Taken {
    to: Option<Sender<Vec<u8>>>,
    room: usize,
}

impl AttachSink for Taken {
    fn data(&mut self, bytes: &[u8]) {
        match self.room.checked_sub(bytes.len()) {
            Some(room) => self.room = room,
            None => self.to = None,
        }
        if let Some(to) = &self.to
            && to.send(bytes.to_vec()).is_err()
        {
            self.to = None;
        }
    }

    fn closed(&mut self, _reason: Value) {
        self.to = None;
    }
}

/// A terminal's text, and how it looks.
pub struct Read {
    /// What `terminal.read` answered.
    pub answer: Value,
    pub looks: Option<Looks>,
    /// It has no looks only because the terminal changed before it was
    /// painted: another try may do better.
    pub changed: bool,
}

impl Read {
    pub fn text(&self) -> &str {
        self.answer["text"].as_str().unwrap_or_default()
    }
}

/// Read `terminal` with `lines` of history, and its colours if they can be
/// told.
pub fn read(
    client: &HcClient,
    terminal: &HcTerminal,
    lines: usize,
    timeout: Duration,
) -> Result<Read, HcError> {
    let address = &terminal.address;
    if !terminal.is_live() {
        // Nobody can be painted a terminal that has ended.
        let asked = json!({ "terminal": address, "lines": lines });
        let answer = client.call_within("terminal.read", asked, timeout)?;
        return Ok(Read { answer, looks: None, changed: false });
    }
    let (to, pieces) = mpsc::channel();
    let sink = Taken { to: Some(to), room: MAX_PAINT };
    // Rows are painted and lines are read. Where lines wrap, those of a
    // screen alone may begin further up than it does.
    let painted = lines + usize::from(terminal.rows);
    let (answer, watching) =
        client.read_and_watch(address, lines, painted, Box::new(sink), timeout)?;
    let text = answer["text"].as_str().unwrap_or_default();
    // A full-screen program's history is read by scrolling it, and painted
    // never.
    let scrolled = answer["how"] == "stitched";
    let (looks, changed) = match &watching {
        Some(_) if !scrolled => looks_of(text, terminal.cols, &pieces),
        _ => (None, false),
    };
    drop(watching);
    Ok(Read { answer, looks, changed })
}

/// How `text` looks in the paint that `pieces` bring; and if it is not
/// there, whether the terminal has changed since it was read.
fn looks_of(text: &str, columns: u16, pieces: &Receiver<Vec<u8>>) -> (Option<Looks>, bool) {
    let until = Instant::now() + PAINTED_WITHIN;
    let mut paint = Paint::new(columns);
    let mut begun = false;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match pieces.recv_timeout(if begun { left.min(ANOTHER_WITHIN) } else { left }) {
            Ok(piece) => {
                begun = true;
                paint.feed(&piece);
                if paint.is_whole()
                    && let Some(looks) = paint.looks_of(text)
                {
                    return (Some(looks), false);
                }
                if paint.is_over() || left.is_zero() {
                    return (None, paint.is_over());
                }
            }
            Err(RecvTimeoutError::Disconnected) => return (None, false),
            Err(RecvTimeoutError::Timeout) => {
                // Nothing marks the end of a paint. If this is all of it, it
                // has the text.
                let looks = paint.looks_of(text);
                if looks.is_some() || paint.is_whole() || left <= ANOTHER_WITHIN {
                    let changed = looks.is_none() && paint.is_whole();
                    return (looks, changed);
                }
            }
        }
    }
}

/// `looks` for the phone: of the lines from `from` on, which are `text`, in
/// at most `most` bytes. What is over is left out from the top, whole lines
/// at a time, and the lines keep their places.
pub fn colors(looks: &Looks, from: usize, text: &str, most: usize) -> Option<TextColors> {
    let shown: Vec<&str> = text.split('\n').collect();
    // Of an empty text nothing is left but one empty line.
    let looks_of = |line: usize| looks.lines.get(from + line).map_or(&[][..], Vec::as_slice);
    let mut colors = TextColors {
        styles: Vec::new(),
        lines: vec![Vec::new(); shown.len()],
        truncated: looks.known_from > from,
    };
    let mut room = most.checked_sub(size_of(&colors))?;
    let mut places: HashMap<Look, u32> = HashMap::new();
    for (at, line) in shown.iter().enumerate().rev() {
        let mut runs = Vec::new();
        let mut styles = Vec::new();
        let mut size = 0;
        // Where the last run ended: in bytes, and as the phone counts.
        let (mut bytes, mut start) = (0, 0);
        for span in looks_of(at) {
            let units = |bytes: std::ops::Range<usize>| {
                line.get(bytes).map(|part| part.encode_utf16().count() as u32)
            };
            start += units(bytes..span.bytes.start)?;
            let length = units(span.bytes.clone())?;
            let next = places.len() as u32;
            let place = *places.entry(span.look).or_insert_with(|| {
                let style = style(span.look);
                size += size_of(&style) + 1;
                styles.push(style);
                next
            });
            let run = StyleRun(start, length, place);
            size += size_of(&run) + 1;
            runs.push(run);
            (bytes, start) = (span.bytes.end, start + length);
        }
        let Some(rest) = room.checked_sub(size) else {
            colors.truncated = true;
            break;
        };
        room = rest;
        colors.styles.append(&mut styles);
        colors.lines[at] = runs;
    }
    Some(colors)
}

/// How long something is as JSON.
fn size_of(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |json| json.len())
}

fn style(look: Look) -> TextStyle {
    let color = |color: Color| match color {
        Color::Palette(index) => TextColor::Palette(index),
        Color::Rgb(r, g, b) => TextColor::Rgb(format!("#{r:02x}{g:02x}{b:02x}")),
    };
    TextStyle {
        foreground: look.foreground.map(color),
        background: look.background.map(color),
        bold: look.bold,
        dim: look.dim,
        italic: look.italic,
        underline: look.underline,
        strikethrough: look.strikethrough,
        inverse: look.inverse,
    }
}

#[cfg(test)]
mod tests {
    use tempest_term::paint::Span;

    use super::*;

    fn red() -> Look {
        Look { foreground: Some(Color::Palette(1)), ..Look::default() }
    }

    fn looks(lines: &[&[(std::ops::Range<usize>, Look)]], known_from: usize) -> Looks {
        let span = |(bytes, look): &(std::ops::Range<usize>, Look)| Span {
            bytes: bytes.clone(),
            look: *look,
        };
        Looks {
            lines: lines.iter().map(|line| line.iter().map(span).collect()).collect(),
            known_from,
        }
    }

    #[test]
    fn runs_are_counted_in_utf_16_and_share_their_styles() {
        let bold =
            Look { bold: true, foreground: Some(Color::Rgb(1, 171, 255)), ..Look::default() };
        let text = "é📁 x 日本\n\nx";
        let looks =
            looks(&[&[(2..6, red()), (7..8, bold), (9..15, red())], &[], &[(0..1, bold)]], 0);
        let colors = colors(&looks, 0, text, 1000).unwrap();
        assert_eq!(
            serde_json::to_value(&colors).unwrap(),
            json!({
                "styles": [
                    { "foreground": { "rgb": "#01abff" }, "bold": true },
                    { "foreground": { "palette": 1 } },
                ],
                "lines": [[[1, 2, 1], [4, 1, 0], [6, 2, 1]], [], [[0, 1, 0]]],
                "truncated": false,
            })
        );
    }

    #[test]
    fn colors_keep_to_their_lines_when_either_is_cut() {
        let line: &[(std::ops::Range<usize>, Look)] = &[(0..3, red())];
        let all = looks(&[line, &[], line, line], 0);
        // The top two lines of the text are not sent.
        let cut = colors(&all, 2, "one\ntwo", 1000).unwrap();
        assert_eq!(cut.lines, [vec![StyleRun(0, 3, 0)], vec![StyleRun(0, 3, 0)]]);
        assert!(!cut.truncated);
        // No room for more than the last line's.
        let text = "one\n\ntwo\nend";
        let whole = colors(&all, 0, text, 1000).unwrap();
        let size = size_of(&whole);
        for most in 0..size {
            let Some(some) = colors(&all, 0, text, most) else {
                assert!(most < 60, "{most}");
                continue;
            };
            assert!(size_of(&some) <= most, "{most}: {some:?}");
            assert!(some.truncated && some.lines.len() == 4);
            let first = some.lines.iter().position(|runs| !runs.is_empty()).unwrap_or(4);
            assert_eq!(some.lines[first..], whole.lines[first..], "whole from the bottom");
        }
        // Where the paint did not reach to the top.
        let part = looks(&[&[], &[], line, line], 2);
        assert!(colors(&part, 0, text, 1000).unwrap().truncated);
        assert!(!colors(&part, 2, "two\nend", 1000).unwrap().truncated);
        // Nothing left of the text, and nothing in it.
        for (looks, from) in [(&all, 4), (&looks(&[&[]], 0), 0)] {
            let empty = colors(looks, from, "", 1000).unwrap();
            assert_eq!((empty.lines, empty.styles.len()), (vec![vec![]], 0));
        }
    }

    /// `text` as looked for in what comes in these pieces.
    fn found(text: &str, pieces: &[&str], over: bool) -> (Option<Looks>, bool) {
        let (to, from) = mpsc::channel();
        for piece in pieces {
            to.send(piece.as_bytes().to_vec()).unwrap();
        }
        let to = (!over).then_some(to);
        let found = looks_of(text, 80, &from);
        drop(to);
        found
    }

    #[test]
    fn a_paint_is_waited_for_and_one_of_another_text_is_not_taken() {
        let paint = "\x1b[H\x1b[2J\x1b[H\x1b[31mone\x1b[0m\r\ntwo\x1b[2;4H\x1b[0m";
        let (begin, end) = paint.split_at(20);
        assert!(found("one\ntwo", &[paint], false).0.is_some());
        assert!(found("one\ntwo", &[begin, end, "\r\nmore"], false).0.is_some());
        // Without a cursor put anywhere at its end.
        let bare = paint.strip_suffix("\x1b[2;4H\x1b[0m").unwrap();
        assert!(found("one\ntwo", &[bare], false).0.is_some());
        // A full-screen program's comes after the one it covers.
        let full = "\x1b[?1049h\x1b[H\x1b[32mfull\x1b[0m\x1b[1;1H";
        assert!(found("full", &[paint, full], false).0.is_some());
        // It has changed: worth another try.
        assert_eq!(found("one\n2", &[paint], false), (None, true));
        assert_eq!(found("one\n2", &[paint, "\r\nmore"], false), (None, true));
        // It never came, or not all of it: not worth one.
        assert_eq!(found("one\ntwo", &[], true), (None, false));
        assert_eq!(found("one\ntwo", &[], false), (None, false));
        assert_eq!(found("one\ntwo", &[begin], false), (None, false));
    }
}
