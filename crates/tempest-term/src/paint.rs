//! herdr-core's paint of a terminal, read for how its text looks.
//!
//! herdr-core reads a terminal out as plain text (`terminal.read`), and has
//! its colours only in what it paints for a viewer: each row's text with its
//! styles, then the cursor put in its place. [`Paint`] takes that in, and
//! [`Paint::looks_of`] finds in it the text that was read. The two are asked
//! for one after the other, so the terminal may have changed in between, and
//! nothing is said of a text that is not the one painted.
//!
//! The paint is not played into an emulator. That counts columns its own
//! way, so a row it takes for wider than herdr-core does (some emoji) would
//! break in two, and it needs a grid of cells for what is only text.

use std::ops::Range;

use alacritty_terminal::vte::ansi::{
    Attr, ClearMode, Color as AnsiColor, Handler, NamedColor, NamedPrivateMode, PrivateMode,
    Processor, Timeout,
};

/// A colour as the program chose it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Color {
    /// One of the terminal's 256; the first sixteen are the theme's.
    Palette(u8),
    Rgb(u8, u8, u8),
}

/// How text is drawn. No colour is the terminal's own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Look {
    pub foreground: Option<Color>,
    pub background: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub inverse: bool,
}

/// The bytes of a line that are drawn one way, other than plainly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub bytes: Range<usize>,
    pub look: Look,
}

/// How the lines of a text look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Looks {
    /// For each line of the text, its spans from left to right.
    pub lines: Vec<Vec<Span>>,
    /// The first line whose look is known: the paint may begin below the
    /// top of the text. The lines above it have no spans.
    pub known_from: usize,
}

#[derive(Debug, Default)]
struct Row {
    text: String,
    spans: Vec<Span>,
}

impl Row {
    fn is_blank(&self) -> bool {
        self.text.trim_end().is_empty()
    }
}

/// Updates a program marks as belonging together are not waited for: what
/// is painted is what is there.
#[derive(Default)]
struct Unsynced;

impl Timeout for Unsynced {
    fn set_timeout(&mut self, _: std::time::Duration) {}
    fn clear_timeout(&mut self) {}
    fn pending_timeout(&self) -> bool {
        false
    }
}

/// What herdr-core has painted of a terminal so far.
pub struct Paint {
    processor: Processor<Unsynced>,
    painted: Painted,
}

#[derive(Default)]
struct Painted {
    columns: usize,
    /// History, which is painted first and scrolled away. The blank rows at
    /// its end are not all there.
    above: Vec<Row>,
    rows: Vec<Row>,
    look: Look,
    /// Something has been painted on this screen.
    begun: bool,
    /// The cursor has been put in its place after that: the screen is whole.
    whole: bool,
    /// Something was printed after that, by the program itself.
    over: bool,
}

impl Paint {
    /// Of a terminal `columns` wide.
    pub fn new(columns: u16) -> Self {
        Paint {
            processor: Processor::new(),
            painted: Painted { columns: columns.into(), ..Painted::default() },
        }
    }

    /// The next bytes of the terminal's stream, which may end anywhere.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.painted, bytes);
    }

    /// Whether a screen has been painted to its end. Another may follow
    /// that covers it (a full-screen program's).
    pub fn is_whole(&self) -> bool {
        self.painted.whole
    }

    /// Whether the program's own output has come after the paint: nothing
    /// more will be painted.
    pub fn is_over(&self) -> bool {
        self.painted.over
    }

    /// How `text` looks, as `terminal.read` gave it, if that is what was
    /// painted. Looked for from the bottom up, since either may reach
    /// further up than the other.
    pub fn looks_of(&self, text: &str) -> Option<Looks> {
        let lines: Vec<&str> = text.split('\n').map(str::trim_end).collect();
        let mut looks = vec![Vec::new(); lines.len()];
        // How many lines are still to be found, from the top.
        let mut left = without_blank_end(&lines, |line| line.is_empty());
        let wanted = left;
        // What is still to be found of the last of them, once its end has
        // been: `terminal.read` joins the rows of a line that wrapped, and
        // the paint does not.
        let mut rest: Option<&str> = None;

        let Painted { columns, above, rows, .. } = &self.painted;
        let rows = &rows[..without_blank_end(rows, Row::is_blank)];
        for row in rows.iter().rev() {
            if left == 0 {
                // More on the screen than was read.
                if row.is_blank() {
                    continue;
                }
                return None;
            }
            rest = find(row, lines[left - 1], rest, *columns, &mut looks[left - 1])?;
            left -= usize::from(rest.is_none());
        }
        if rest.is_none() {
            // How many blank lines come between history and the screen, the
            // paint does not say.
            left = without_blank_end(&lines[..left], |line| line.is_empty());
        }
        for row in above.iter().rev() {
            if left == 0 {
                break;
            }
            rest = find(row, lines[left - 1], rest, *columns, &mut looks[left - 1])?;
            left -= usize::from(rest.is_none());
        }
        if rest.is_some() {
            // The paint begins part-way through this line.
            looks[left - 1].clear();
        }
        left = without_blank_end(&lines[..left], |line| line.is_empty());
        (wanted == 0 || left < wanted).then_some(Looks { lines: looks, known_from: left })
    }
}

/// How many of `items` there are up to the last that is not blank.
fn without_blank_end<T>(items: &[T], is_blank: impl Fn(&T) -> bool) -> usize {
    items.iter().rposition(|item| !is_blank(item)).map_or(0, |last| last + 1)
}

/// Find `row` at the end of `line`, or of the `rest` of it when what is
/// below was found in other rows, and put its spans before those in `spans`.
/// Gives what of the line is then still to be found, if anything; or nothing
/// at all if the row is not there.
fn find<'a>(
    row: &Row,
    line: &'a str,
    rest: Option<&'a str>,
    columns: usize,
    spans: &mut Vec<Span>,
) -> Option<Option<&'a str>> {
    let ahead = rest.unwrap_or(line);
    let visible = ahead.trim_end();
    let shown = row.text.trim_end();
    let from = if visible == shown {
        0
    } else if !shown.is_empty() {
        visible.strip_suffix(shown)?.len()
    } else if rest.is_some() && ahead.ends_with(' ') {
        // A row of nothing but the spaces in the middle of a line.
        ahead.len()
    } else {
        return None;
    };
    // A row only goes on in the next if it is full. No character is wider
    // than two cells, and one that is may leave a cell free at the end.
    if rest.is_some() && !shown.is_empty() && ahead[from..].chars().count() * 2 + 1 < columns {
        return None;
    }
    // The spaces a row ends in are not always painted.
    let painted = if ahead[from..].starts_with(&row.text) { row.text.len() } else { shown.len() };
    let mut found: Vec<Span> = row
        .spans
        .iter()
        .filter(|span| span.bytes.start < painted)
        .map(|span| Span {
            bytes: from + span.bytes.start..from + span.bytes.end.min(painted),
            look: span.look,
        })
        .collect();
    if let (Some(last), Some(next)) = (found.last_mut(), spans.first())
        && last.look == next.look
        && last.bytes.end == next.bytes.start
    {
        last.bytes.end = next.bytes.end;
        spans.remove(0);
    }
    found.append(spans);
    *spans = found;
    Some((from > 0).then(|| &ahead[..from]))
}

impl Painted {
    fn row(&mut self) -> &mut Row {
        if self.rows.is_empty() {
            self.rows.push(Row::default());
        }
        self.rows.last_mut().expect("a row was just ensured")
    }

    /// Whether what comes now is painted, and not the program's own.
    fn paints(&mut self) -> bool {
        self.over |= self.whole;
        self.begun = true;
        !self.whole
    }

    fn start_screen(&mut self) {
        self.rows.clear();
        (self.begun, self.whole, self.over) = (false, false, false);
    }
}

fn color(color: AnsiColor) -> Option<Color> {
    match color {
        AnsiColor::Named(NamedColor::Foreground | NamedColor::Background) => None,
        AnsiColor::Named(name) => u8::try_from(name as usize).ok().map(Color::Palette),
        AnsiColor::Indexed(index) => Some(Color::Palette(index)),
        AnsiColor::Spec(rgb) => Some(Color::Rgb(rgb.r, rgb.g, rgb.b)),
    }
}

impl Handler for Painted {
    fn input(&mut self, c: char) {
        if !self.paints() {
            return;
        }
        let look = self.look;
        let Row { text, spans } = self.row();
        let start = text.len();
        text.push(c);
        if look == Look::default() {
            return;
        }
        match spans.last_mut() {
            Some(last) if last.look == look && last.bytes.end == start => {
                last.bytes.end = text.len();
            }
            _ => spans.push(Span { bytes: start..text.len(), look }),
        }
    }

    fn linefeed(&mut self) {
        if self.paints() {
            self.row();
            self.rows.push(Row::default());
        }
    }

    fn goto(&mut self, _line: i32, _column: usize) {
        self.whole |= self.begun;
    }

    fn clear_screen(&mut self, mode: ClearMode) {
        if !matches!(mode, ClearMode::All) {
            return;
        }
        // What was painted before has been scrolled away.
        self.rows.truncate(without_blank_end(&self.rows, Row::is_blank));
        self.above.append(&mut self.rows);
        self.start_screen();
    }

    fn set_private_mode(&mut self, mode: PrivateMode) {
        // The screen of a full-screen program, which has no history.
        if matches!(mode, PrivateMode::Named(NamedPrivateMode::SwapScreenAndSetRestoreCursor)) {
            self.above.clear();
            self.start_screen();
        }
    }

    fn terminal_attribute(&mut self, attribute: Attr) {
        let look = &mut self.look;
        match attribute {
            Attr::Reset => *look = Look::default(),
            Attr::Bold => look.bold = true,
            Attr::Dim => look.dim = true,
            Attr::Italic => look.italic = true,
            Attr::Underline
            | Attr::DoubleUnderline
            | Attr::Undercurl
            | Attr::DottedUnderline
            | Attr::DashedUnderline => look.underline = true,
            Attr::Reverse => look.inverse = true,
            Attr::Strike => look.strikethrough = true,
            Attr::CancelBold => look.bold = false,
            Attr::CancelBoldDim => (look.bold, look.dim) = (false, false),
            Attr::CancelItalic => look.italic = false,
            Attr::CancelUnderline => look.underline = false,
            Attr::CancelReverse => look.inverse = false,
            Attr::CancelStrike => look.strikethrough = false,
            Attr::Foreground(to) => look.foreground = color(to),
            Attr::Background(to) => look.background = color(to),
            // Not told: text that blinks or is hidden, and what colour a line
            // under it has.
            Attr::BlinkSlow
            | Attr::BlinkFast
            | Attr::CancelBlink
            | Attr::Hidden
            | Attr::CancelHidden
            | Attr::UnderlineColor(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How herdr-core 0.1.22 begins a paint, the tab stops aside.
    const START: &str = "\x18\x1b[!p\x1b[?2026l\x1b[?2004l\x1b[=0;1u\x1b[?1049l\x1b[H\x1b[2J";
    const TABS: &str = "\x1b[3g\x1b[9G\x1bH\x1b[17G\x1bH\x1b[H";
    const END: &str = "\x1b[3;1H\x1b[0m\x1b[?9001l";

    fn painted(columns: u16, bytes: &str) -> Paint {
        let mut paint = Paint::new(columns);
        paint.feed(bytes.as_bytes());
        paint
    }

    fn fg(color: u8) -> Look {
        Look { foreground: Some(Color::Palette(color)), ..Look::default() }
    }

    /// The looks as `text` cut into its spans: `[(line, spanned text, look)]`.
    fn spans<'a>(looks: &Looks, text: &'a str) -> Vec<(usize, &'a str, Look)> {
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(looks.lines.len(), lines.len());
        looks
            .lines
            .iter()
            .enumerate()
            .flat_map(|(at, spans)| {
                let line = lines[at];
                spans.iter().map(move |span| (at, &line[span.bytes.clone()], span.look))
            })
            .collect()
    }

    #[test]
    fn a_screen_is_read_with_all_its_styles() {
        let paint = painted(
            80,
            &format!(
                "{START}{TABS}plain \x1b[0m\x1b[38;5;1mred\x1b[0m \x1b[0m\x1b[1m\x1b[38;5;2mbold\x1b[0m \
                 \x1b[0m\x1b[38;2;215;119;87mtrue\x1b[0m \x1b[7minv\x1b[0m \x1b[2mdim\x1b[0m \x1b[3mit\x1b[0m \
                 \x1b[4mun\x1b[0m \x1b[9mst\x1b[0m\r\n\r\n\x1b[0m\x1b[48;5;4mbar to the edge{}\x1b[0m\r\nend{END}",
                " ".repeat(65)
            ),
        );
        assert!(paint.is_whole() && !paint.is_over());
        let text = "plain red bold true inv dim it un st\n\nbar to the edge\nend";
        let looks = paint.looks_of(text).unwrap();
        assert_eq!(looks.known_from, 0);
        let plain = Look::default();
        assert_eq!(
            spans(&looks, text),
            [
                (0, "red", fg(1)),
                (0, "bold", Look { bold: true, ..fg(2) }),
                (0, "true", Look { foreground: Some(Color::Rgb(215, 119, 87)), ..plain }),
                (0, "inv", Look { inverse: true, ..plain }),
                (0, "dim", Look { dim: true, ..plain }),
                (0, "it", Look { italic: true, ..plain }),
                (0, "un", Look { underline: true, ..plain }),
                (0, "st", Look { strikethrough: true, ..plain }),
                // Without the spaces that the text does not have either.
                (2, "bar to the edge", Look { background: Some(Color::Palette(4)), ..plain }),
            ]
        );
    }

    #[test]
    fn another_text_has_no_looks() {
        let paint = painted(80, &format!("{START}{TABS}\x1b[31mone\x1b[0m\r\ntwo\r\n\r\nend{END}"));
        assert!(paint.looks_of("one\ntwo\n\nend").is_some());
        for other in [
            "",
            "one",
            "one\ntwo\n\nend.",
            "one\ntwo\nend",
            "one\n\ntwo\n\nend",
            "ones\ntwo\n\nend",
            "one two\n\nend",
            "onetwo\n\nend",
            "two\n\nend",
            "one\ntwo\n\nend\nmore",
        ] {
            assert_eq!(paint.looks_of(other), None, "{other:?}");
        }
        // Nothing there, and nothing read.
        let blank = painted(80, &format!("{START}{TABS}{END}"));
        assert_eq!(blank.looks_of(""), Some(Looks { lines: vec![vec![]], known_from: 0 }));
        assert_eq!(blank.looks_of("one"), None);
    }

    #[test]
    fn rows_of_a_line_that_wrapped_are_joined() {
        let text = format!("a{}b{}c\nend", "0".repeat(9), " ".repeat(29));
        let paint = painted(
            10,
            &format!(
                "{START}{TABS}a\x1b[34m{}\x1b[0m\r\n\x1b[31mb\x1b[0m\r\n\r\n\r\n\x1b[31mc\x1b[0m\r\nend{END}",
                "0".repeat(9)
            ),
        );
        let looks = paint.looks_of(&text).unwrap();
        assert_eq!(
            spans(&looks, &text),
            [(0, "000000000", fg(4)), (0, "b", fg(1)), (0, "c", fg(1))]
        );
        assert_eq!(looks.lines[0][2].bytes, 40..41);
        // One look across the break is one span.
        let paint = painted(
            4,
            &format!("{START}{TABS}\x1b[31mabcd\x1b[0m\r\n\x1b[31mef\x1b[0m\r\nghi\r\njk{END}"),
        );
        let looks = paint.looks_of("abcdef\nghi\njk").unwrap();
        assert_eq!(spans(&looks, "abcdef\nghi\njk"), [(0, "abcdef", fg(1))]);
        // A wide character that had no room leaves a cell free.
        let paint = painted(5, &format!("{START}{TABS}日本\r\n\x1b[31m語\x1b[0m\r\nend{END}"));
        assert_eq!(
            spans(&paint.looks_of("日本語\nend").unwrap(), "日本語\nend"),
            [(0, "語", fg(1))]
        );
    }

    #[test]
    fn history_is_above_whatever_blank_lines_come_between() {
        let scrolled = "\x1b[0m\r\n\n\n\n\x1b[H\x1b[2J";
        let paint = painted(
            80,
            &format!(
                "{START}\x1b[31mone\x1b[0m\r\n\x1b[32mtwo\x1b[0m{scrolled}{TABS}\r\n\x1b[33mthree\x1b[0m{END}"
            ),
        );
        for text in ["one\ntwo\n\n\n\nthree", "one\ntwo\n\nthree"] {
            let looks = paint.looks_of(text).unwrap();
            let last = text.split('\n').count() - 1;
            assert_eq!(
                spans(&looks, text),
                [(0, "one", fg(1)), (1, "two", fg(2)), (last, "three", fg(3))]
            );
            assert_eq!(looks.known_from, 0);
        }
        // The text of the screen alone, or with some of it.
        assert_eq!(paint.looks_of("\nthree").unwrap().known_from, 0);
        assert_eq!(spans(&paint.looks_of("two\n\nthree").unwrap(), "two\n\nthree").len(), 2);
        assert_eq!(paint.looks_of("one\n2\n\nthree"), None);
        // A text that reaches further up than the paint.
        let text = "zero\none\ntwo\n\nthree";
        let looks = paint.looks_of(text).unwrap();
        assert_eq!((looks.known_from, spans(&looks, text).len()), (1, 3));
        // A line that is partly on the screen, and one the paint has only
        // the end of.
        let paint = painted(
            4,
            &format!(
                "{START}\x1b[31mcdef\x1b[0m\r\n\x1b[32mabcd\x1b[0m{scrolled}{TABS}ef\r\ng{END}"
            ),
        );
        let text = "abcdcdef\nabcdef\ng";
        let looks = paint.looks_of(text).unwrap();
        assert_eq!((looks.known_from, spans(&looks, text)), (1, vec![(1, "abcd", fg(2))]));
    }

    #[test]
    fn a_full_screen_program_covers_the_rest() {
        let paint = painted(
            80,
            &format!(
                "{START}{TABS}\x1b[31mbefore\x1b[0m\x1b[2;1H\x1b[0m\x1b[?1049h\x1b[!p\x1b[?25l{TABS}\
                 \x1b[35mfull\x1b[0m\r\n\r\n   \x1b[1mmiddle\x1b[0m{END}"
            ),
        );
        let text = "full\n\n   middle";
        assert_eq!(
            spans(&paint.looks_of(text).unwrap(), text),
            [(0, "full", fg(5)), (2, "middle", Look { bold: true, ..Look::default() })]
        );
        assert_eq!(paint.looks_of("before"), None);
    }

    #[test]
    fn characters_of_any_width_keep_their_looks() {
        // Joined emoji, a flag, a variation selector and a combining accent,
        // in a row that an emulator counting them otherwise would break.
        let row = "日本語 📁👩\u{200d}👩\u{200d}👧 🇩🇪 ❤\u{fe0f} e\u{301}";
        let paint = painted(
            21,
            &format!(
                "{START}{TABS}\x1b[33m日本語\x1b[0m \x1b[31m📁👩\u{200d}👩\u{200d}👧\x1b[0m 🇩🇪 \
                 \x1b[32m❤\u{fe0f}\x1b[0m \x1b[34me\u{301}\x1b[0m\r\nend{END}"
            ),
        );
        let text = format!("{row}\nend");
        assert_eq!(
            spans(&paint.looks_of(&text).unwrap(), &text),
            [
                (0, "日本語", fg(3)),
                (0, "📁👩\u{200d}👩\u{200d}👧", fg(1)),
                (0, "❤\u{fe0f}", fg(2)),
                (0, "e\u{301}", fg(4)),
            ]
        );
    }

    #[test]
    fn it_may_come_in_any_pieces_and_what_follows_it_is_not_taken_for_it() {
        let bytes =
            format!("{START}{TABS}\x1b[38;2;1;2;3m日本\x1b[0m x\r\n\x1b[31mend\x1b[0m{END}");
        let text = "日本 x\nend";
        let whole = painted(80, &bytes).looks_of(text);
        assert_eq!(whole.as_ref().map(|looks| spans(looks, text).len()), Some(2));
        for cut in 0..bytes.len() {
            let mut paint = Paint::new(80);
            paint.feed(&bytes.as_bytes()[..cut]);
            paint.feed(&bytes.as_bytes()[cut..]);
            assert_eq!(paint.looks_of(text), whole, "cut at {cut}");
        }
        // The program goes on at once, in the same piece.
        for live in ["\r\x1b[2Kmore", "\x1b[1;1H\x1b[32mother", "\r\nmore\r\n"] {
            let paint = painted(80, &format!("{bytes}{live}"));
            assert!(paint.is_over(), "{live:?}");
            assert_eq!(paint.looks_of(text), whole, "{live:?}");
        }
        // Part-way through an update that belongs together.
        let paint = painted(80, &bytes.replace("日", "\x1b[?2026h日"));
        assert_eq!(paint.looks_of(text), whole);
    }
}
