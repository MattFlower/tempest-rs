//! A small Vim: the keys for moving about a file, selecting, and making
//! simple changes, for the built-in editor.
//!
//! It is deliberately modest. The built-in editor is for reading code and
//! touching it up; real editing happens in Neovim. So: motions, counts,
//! visual and visual-line selection, the `d` `c` `y` `>` `<` operators
//! with motions and the common text objects, and the everyday one-key
//! commands. No ex commands, macros, marks, named registers or `.` repeat.
//!
//! This module knows nothing of the editor. It is given the text and the
//! cursor with each key and answers with what to do; all offsets are byte
//! offsets on character boundaries.

use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    /// Characterwise selection (`v`).
    Visual,
    /// Linewise selection (`V`).
    VisualLine,
}

/// A key press. `key` is the key's name as the UI reports it ("a",
/// "escape", "enter"); `text` is the character it types, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key<'a> {
    pub key: &'a str,
    pub text: Option<char>,
    pub ctrl: bool,
}

impl<'a> Key<'a> {
    /// A key that types a character.
    pub fn char(c: char) -> Key<'static> {
        Key { key: "", text: Some(c), ctrl: false }
    }

    pub fn named(key: &'a str) -> Key<'a> {
        Key { key, text: None, ctrl: false }
    }

    pub fn ctrl(c: char) -> Key<'static> {
        Key { key: "", text: Some(c), ctrl: true }
    }
}

/// Something for the editor to do, in order. An edit's range refers to the
/// text as it is once the effects before it have been applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Replace `range` with `text`.
    Edit {
        range: Range<usize>,
        text: String,
    },
    /// Put the cursor here, with nothing selected.
    Cursor(usize),
    /// Select from `anchor` to `head`; the cursor is at `head`.
    Select {
        anchor: usize,
        head: usize,
    },
    Undo,
    Redo,
    /// Open the editor's search.
    Search,
    GoToDefinition,
    /// Scroll by this many lines (negative is up); the cursor moves with it.
    Scroll(isize),
}

/// What a key did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// False when the key is not Vim's: the editor should handle it itself
    /// (every typed character in insert mode, for one).
    pub handled: bool,
    pub effects: Vec<Effect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operator {
    Delete,
    Change,
    Yank,
    Indent,
    Outdent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Find {
    /// `f`: onto the character, forward.
    To,
    /// `t`: just before it.
    Till,
    /// `F`: onto it, backward.
    BackTo,
    /// `T`: just after it, backward.
    BackTill,
}

/// What Vim is waiting for after a key that needs another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    None,
    /// `g`: the second key of `gg`, `gd`.
    G,
    /// `f` `t` `F` `T`: the character to find.
    Find(Find),
    /// `r`: the replacement character.
    Replace,
    /// `i` or `a` after an operator or in visual mode: which text object.
    Object {
        around: bool,
    },
}

#[derive(Clone, Debug)]
pub struct Vim {
    mode: Mode,
    count: Option<usize>,
    operator: Option<(Operator, usize)>,
    pending: Pending,
    /// What `y`, `d` and `c` last took, and whether it was whole lines.
    register: (String, bool),
    last_find: Option<(Find, char)>,
    /// Where a visual selection started, and where its cursor is.
    anchor: usize,
    head: usize,
    /// The column `j` and `k` try to keep, in characters.
    column: Option<usize>,
    /// Spaces per indent level, for `>` and `<`.
    pub indent: String,
}

impl Default for Vim {
    fn default() -> Self {
        Self::new()
    }
}

// --- Text helpers. All offsets are bytes on character boundaries. ---

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

/// The offset of the line's newline, or the end of the text.
fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |newline| at + newline)
}

fn next_char(text: &str, at: usize) -> usize {
    text[at..].chars().next().map_or(at, |c| at + c.len_utf8())
}

fn prev_char(text: &str, at: usize) -> usize {
    text[..at].chars().next_back().map_or(at, |c| at - c.len_utf8())
}

fn char_at(text: &str, at: usize) -> Option<char> {
    text[at..].chars().next()
}

/// The last character's offset on the line, or its start if it is empty:
/// as far right as the cursor goes in normal mode.
fn last_char(text: &str, at: usize) -> usize {
    let (start, end) = (line_start(text, at), line_end(text, at));
    if end > start { prev_char(text, end) } else { start }
}

fn first_non_blank(text: &str, at: usize) -> usize {
    let (start, end) = (line_start(text, at), line_end(text, at));
    text[start..end].find(|c: char| !c.is_whitespace()).map_or(end, |offset| start + offset)
}

/// The start of the last line. A file that ends in a newline has no
/// line after it, though the editor will put its cursor there.
fn last_line(text: &str) -> usize {
    match text.strip_suffix('\n') {
        Some(body) if !body.is_empty() => line_start(text, body.len()),
        _ => line_start(text, text.len()),
    }
}

/// The start of the line `lines` below (or above) the one holding `at`,
/// stopping at the first or last line.
fn line_offset(text: &str, at: usize, lines: isize) -> usize {
    let mut start = line_start(text, at);
    for _ in 0..lines.unsigned_abs() {
        if lines > 0 {
            let end = line_end(text, start);
            // The newline that ends the file does not begin another line.
            if end == text.len() || end + 1 == text.len() {
                break;
            }
            start = end + 1;
        } else {
            if start == 0 {
                break;
            }
            start = line_start(text, start - 1);
        }
    }
    start
}

/// The offset `column` characters into the line, or its last character.
fn at_column(text: &str, line: usize, column: usize) -> usize {
    let end = line_end(text, line);
    let offset =
        text[line..end].char_indices().nth(column).map_or(end, |(offset, _)| line + offset);
    offset.min(last_char(text, line))
}

fn column_of(text: &str, at: usize) -> usize {
    text[line_start(text, at)..at].chars().count()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Space,
    Word,
    Punctuation,
}

fn class(c: char, big: bool) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if big || c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punctuation
    }
}

/// `w`: the start of the next word.
fn word_forward(text: &str, at: usize, big: bool) -> usize {
    let mut chars = text[at..].char_indices().peekable();
    let Some(&(_, first)) = chars.peek() else {
        return at;
    };
    let start_class = class(first, big);
    let mut left_start = start_class == Class::Space;
    for (offset, c) in chars {
        let this = class(c, big);
        if !left_start && this != start_class {
            left_start = true;
        }
        if left_start && this != Class::Space {
            return at + offset;
        }
        // An empty line is a word of its own.
        if c == '\n' && offset > 0 && text[at + offset + 1..].starts_with('\n') {
            return at + offset + 1;
        }
    }
    text.len()
}

/// `b`: the start of this word, or of the one before.
fn word_backward(text: &str, at: usize, big: bool) -> usize {
    let mut position = at;
    // Skip the blanks before the cursor, then the word they follow.
    while position > 0 {
        let previous = prev_char(text, position);
        if char_at(text, previous).is_some_and(|c| class(c, big) != Class::Space) {
            break;
        }
        position = previous;
    }
    if position == 0 {
        return 0;
    }
    let word = class(char_at(text, prev_char(text, position)).unwrap_or(' '), big);
    while position > 0 {
        let previous = prev_char(text, position);
        if char_at(text, previous).is_none_or(|c| class(c, big) != word) {
            break;
        }
        position = previous;
    }
    position
}

/// `e`: the end of this word, or of the next.
fn word_end(text: &str, at: usize, big: bool) -> usize {
    let mut position = next_char(text, at);
    while char_at(text, position).is_some_and(|c| class(c, big) == Class::Space) {
        position = next_char(text, position);
    }
    let Some(first) = char_at(text, position) else {
        // Nothing ahead: stay put.
        return at;
    };
    let word = class(first, big);
    loop {
        let next = next_char(text, position);
        if char_at(text, next).is_none_or(|c| class(c, big) != word) {
            return position;
        }
        position = next;
    }
}

/// `%`: the bracket matching the one at, or after, the cursor on its line.
fn matching_bracket(text: &str, at: usize) -> Option<usize> {
    const PAIRS: [(char, char); 3] = [('(', ')'), ('[', ']'), ('{', '}')];
    let end = line_end(text, at);
    let (from, bracket) = text[at..end]
        .char_indices()
        .find(|(_, c)| "()[]{}".contains(*c))
        .map(|(o, c)| (at + o, c))?;
    let (open, close, forward) = PAIRS.iter().find_map(|&(open, close)| {
        (bracket == open)
            .then_some((open, close, true))
            .or((bracket == close).then_some((open, close, false)))
    })?;
    let mut depth = 0usize;
    if forward {
        for (offset, c) in text[from..].char_indices() {
            if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    return Some(from + offset);
                }
            }
        }
    } else {
        for (offset, c) in text[..next_char(text, from)].char_indices().rev() {
            if c == close {
                depth += 1;
            } else if c == open {
                depth -= 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
        }
    }
    None
}

/// `}` and `{`: the next or previous blank line.
fn paragraph(text: &str, at: usize, forward: bool) -> usize {
    let blank = |line: usize| line_end(text, line) == line;
    let mut line = line_start(text, at);
    // Leave any blank lines the cursor is already among.
    loop {
        let next = line_offset(text, line, if forward { 1 } else { -1 });
        if next == line {
            return if forward { last_char(text, last_line(text)) } else { 0 };
        }
        let was_blank = blank(line);
        line = next;
        if blank(line) && !was_blank {
            return line;
        }
    }
}

/// A motion's result: where it lands, and how an operator should take it.
struct Motion {
    to: usize,
    /// The operator takes whole lines.
    linewise: bool,
    /// The operator takes the character landed on as well.
    inclusive: bool,
}

impl Motion {
    fn exclusive(to: usize) -> Motion {
        Motion { to, linewise: false, inclusive: false }
    }

    fn inclusive(to: usize) -> Motion {
        Motion { to, linewise: false, inclusive: true }
    }

    fn lines(to: usize) -> Motion {
        Motion { to, linewise: true, inclusive: false }
    }
}

/// A text object's range (`iw`, `a"`, `i(`...), around the cursor.
fn text_object(text: &str, at: usize, object: char, around: bool) -> Option<Range<usize>> {
    match object {
        'w' | 'W' => {
            let big = object == 'W';
            let here = class(char_at(text, at)?, big);
            let (mut start, mut end) = (at, next_char(text, at));
            while start > line_start(text, at)
                && char_at(text, prev_char(text, start)).is_some_and(|c| class(c, big) == here)
            {
                start = prev_char(text, start);
            }
            let line_stop = line_end(text, at);
            while end < line_stop && char_at(text, end).is_some_and(|c| class(c, big) == here) {
                end = next_char(text, end);
            }
            if around {
                // The blanks after the word; failing that, those before it.
                let after = end;
                while end < line_stop && char_at(text, end).is_some_and(|c| c == ' ' || c == '\t') {
                    end = next_char(text, end);
                }
                if end == after {
                    while start > line_start(text, at)
                        && char_at(text, prev_char(text, start))
                            .is_some_and(|c| c == ' ' || c == '\t')
                    {
                        start = prev_char(text, start);
                    }
                }
            }
            Some(start..end)
        }
        '"' | '\'' | '`' => {
            // The quotes on this line: the pair around the cursor, or the next.
            let (start, end) = (line_start(text, at), line_end(text, at));
            let quotes: Vec<usize> = text[start..end]
                .char_indices()
                .filter(|(_, c)| *c == object)
                .map(|(o, _)| start + o)
                .collect();
            let pair = quotes.as_chunks::<2>().0.iter().find(|pair| at <= pair[1])?;
            Some(if around { pair[0]..pair[1] + 1 } else { pair[0] + 1..pair[1] })
        }
        '(' | ')' | 'b' | '[' | ']' | '{' | '}' | 'B' | '<' | '>' => {
            let (open, close) = match object {
                '(' | ')' | 'b' => ('(', ')'),
                '[' | ']' => ('[', ']'),
                '{' | '}' | 'B' => ('{', '}'),
                _ => ('<', '>'),
            };
            // Outward from the cursor to the opening bracket that encloses it.
            let mut depth = 0usize;
            let mut start = None;
            for (offset, c) in text[..next_char(text, at)].char_indices().rev() {
                if c == close && offset != at {
                    depth += 1;
                } else if c == open {
                    if depth == 0 {
                        start = Some(offset);
                        break;
                    }
                    depth -= 1;
                }
            }
            let start = start?;
            let mut depth = 0usize;
            let end = text[start..].char_indices().find_map(|(offset, c)| {
                if c == open {
                    depth += 1;
                } else if c == close {
                    depth -= 1;
                    if depth == 0 {
                        return Some(start + offset);
                    }
                }
                None
            })?;
            Some(if around { start..end + 1 } else { start + 1..end })
        }
        _ => None,
    }
}

impl Vim {
    pub fn new() -> Vim {
        Vim {
            mode: Mode::Normal,
            count: None,
            operator: None,
            pending: Pending::None,
            register: (String::new(), false),
            last_find: None,
            anchor: 0,
            head: 0,
            column: None,
            indent: "    ".to_owned(),
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The keys typed so far of a command that is not finished, for the
    /// status line: `2d`, `g`, `ci`.
    pub fn pending_keys(&self) -> String {
        let mut keys = String::new();
        if let Some((operator, count)) = self.operator {
            if count > 1 {
                keys.push_str(&count.to_string());
            }
            keys.push(match operator {
                Operator::Delete => 'd',
                Operator::Change => 'c',
                Operator::Yank => 'y',
                Operator::Indent => '>',
                Operator::Outdent => '<',
            });
        }
        if let Some(count) = self.count {
            keys.push_str(&count.to_string());
        }
        match self.pending {
            Pending::None => {}
            Pending::G => keys.push('g'),
            Pending::Find(Find::To) => keys.push('f'),
            Pending::Find(Find::Till) => keys.push('t'),
            Pending::Find(Find::BackTo) => keys.push('F'),
            Pending::Find(Find::BackTill) => keys.push('T'),
            Pending::Replace => keys.push('r'),
            Pending::Object { around } => keys.push(if around { 'a' } else { 'i' }),
        }
        keys
    }

    fn reset(&mut self) {
        self.count = None;
        self.operator = None;
        self.pending = Pending::None;
    }

    /// Forget any half-typed command, and leave visual or insert mode:
    /// what happens when the editor loses focus or the text is replaced.
    pub fn interrupt(&mut self) {
        self.reset();
        self.mode = Mode::Normal;
    }

    fn find(&self, text: &str, at: usize, find: Find, target: char, count: usize) -> Option<usize> {
        let (start, end) = (line_start(text, at), line_end(text, at));
        match find {
            Find::To | Find::Till => {
                let from = next_char(text, at);
                // `t` already sitting before a match looks for the next one.
                let from = if find == Find::Till && char_at(text, from) == Some(target) {
                    next_char(text, from)
                } else {
                    from
                };
                let hit = text[from.min(end)..end]
                    .char_indices()
                    .filter(|(_, c)| *c == target)
                    .nth(count - 1)
                    .map(|(offset, _)| from + offset)?;
                Some(if find == Find::Till { prev_char(text, hit) } else { hit })
            }
            Find::BackTo | Find::BackTill => {
                let until = if find == Find::BackTill
                    && at > start
                    && char_at(text, prev_char(text, at)) == Some(target)
                {
                    prev_char(text, at)
                } else {
                    at
                };
                let hit = text[start..until]
                    .char_indices()
                    .rev()
                    .filter(|(_, c)| *c == target)
                    .nth(count - 1)
                    .map(|(offset, _)| start + offset)?;
                Some(if find == Find::BackTill { next_char(text, hit) } else { hit })
            }
        }
    }

    /// The motion a key names, if it names one.
    fn motion(&mut self, key: char, text: &str, at: usize, count: Option<usize>) -> Option<Motion> {
        let times = count.unwrap_or(1);
        let vertical = matches!(key, 'j' | 'k');
        if !vertical {
            self.column = None;
        }
        Some(match key {
            'h' => {
                let start = line_start(text, at);
                let mut to = at;
                for _ in 0..times {
                    if to > start {
                        to = prev_char(text, to);
                    }
                }
                Motion::exclusive(to)
            }
            'l' | ' ' => {
                let end = line_end(text, at);
                let mut to = at;
                for _ in 0..times {
                    if to < end {
                        to = next_char(text, to);
                    }
                }
                Motion::exclusive(to)
            }
            'j' | 'k' => {
                let column = *self.column.get_or_insert_with(|| column_of(text, at));
                let lines = if key == 'j' { times as isize } else { -(times as isize) };
                let line = line_offset(text, at, lines);
                Motion::lines(at_column(text, line, column))
            }
            '0' => Motion::exclusive(line_start(text, at)),
            '^' | '_' => Motion::exclusive(first_non_blank(text, at)),
            '$' => {
                let line = line_offset(text, at, times as isize - 1);
                Motion::inclusive(last_char(text, line))
            }
            'w' | 'W' => {
                let to = (0..times).fold(at, |at, _| word_forward(text, at, key == 'W'));
                Motion::exclusive(to)
            }
            'b' | 'B' => {
                let to = (0..times).fold(at, |at, _| word_backward(text, at, key == 'B'));
                Motion::exclusive(to)
            }
            'e' | 'E' => {
                let to = (0..times).fold(at, |at, _| word_end(text, at, key == 'E'));
                Motion::inclusive(to)
            }
            'G' => {
                let line = match count {
                    Some(line) => line_offset(text, 0, line as isize - 1),
                    None => last_line(text),
                };
                Motion::lines(first_non_blank(text, line))
            }
            '%' => Motion::inclusive(matching_bracket(text, at)?),
            '}' => Motion::exclusive((0..times).fold(at, |at, _| paragraph(text, at, true))),
            '{' => Motion::exclusive((0..times).fold(at, |at, _| paragraph(text, at, false))),
            ';' | ',' => {
                let (find, target) = self.last_find?;
                let find = if key == ';' {
                    find
                } else {
                    match find {
                        Find::To => Find::BackTo,
                        Find::Till => Find::BackTill,
                        Find::BackTo => Find::To,
                        Find::BackTill => Find::Till,
                    }
                };
                let to = self.find(text, at, find, target, times)?;
                if matches!(find, Find::To | Find::Till) {
                    Motion::inclusive(to)
                } else {
                    Motion::exclusive(to)
                }
            }
            _ => return None,
        })
    }

    /// The range an operator takes for a motion from `at`, and whether it
    /// is whole lines.
    fn operator_range(text: &str, at: usize, motion: &Motion) -> (Range<usize>, bool) {
        let (from, to) = (at.min(motion.to), at.max(motion.to));
        if motion.linewise {
            return (Self::whole_lines(text, from, to), true);
        }
        let to = if motion.inclusive { next_char(text, to) } else { to };
        (from..to, false)
    }

    /// The lines holding `from` to `to`, with the newline that ends them.
    fn whole_lines(text: &str, from: usize, to: usize) -> Range<usize> {
        let start = line_start(text, from);
        let end = line_end(text, to);
        start..(end + 1).min(text.len()).max(end)
    }

    /// Carry out an operator over a range, and say where that leaves the cursor.
    fn operate(
        &mut self,
        operator: Operator,
        text: &str,
        range: Range<usize>,
        linewise: bool,
        effects: &mut Vec<Effect>,
    ) {
        let taken = text[range.clone()].to_owned();
        match operator {
            Operator::Yank => {
                self.register = (taken, linewise);
                effects.push(Effect::Cursor(range.start));
            }
            Operator::Delete => {
                self.register = (taken, linewise);
                let mut range = range;
                // The last line has no newline after it: take the one before.
                if linewise
                    && range.end == text.len()
                    && !text[range.clone()].ends_with('\n')
                    && range.start > 0
                {
                    range.start -= 1;
                }
                let mut after = String::with_capacity(text.len());
                after.push_str(&text[..range.start]);
                after.push_str(&text[range.end..]);
                let at = range.start.min(after.len());
                let cursor = if linewise {
                    // Not onto the nothing after the file's final newline.
                    let line = line_start(&after, at).min(last_line(&after));
                    first_non_blank(&after, line)
                } else {
                    at.min(last_char(&after, at))
                };
                effects.push(Effect::Edit { range, text: String::new() });
                effects.push(Effect::Cursor(cursor));
            }
            Operator::Change => {
                self.register = (taken.clone(), linewise);
                // Changing lines keeps the line itself, and its indentation.
                let (range, replacement) = if linewise {
                    let body = range.start..(if taken.ends_with('\n') {
                        range.end - 1
                    } else {
                        range.end
                    });
                    let indent_end =
                        first_non_blank(text, range.start).min(line_end(text, range.start));
                    (body, text[range.start..indent_end].to_owned())
                } else {
                    (range, String::new())
                };
                let cursor = range.start + replacement.len();
                effects.push(Effect::Edit { range, text: replacement });
                effects.push(Effect::Cursor(cursor));
                self.mode = Mode::Insert;
            }
            Operator::Indent | Operator::Outdent => {
                let start = line_start(text, range.start);
                let block = &text[start..range.end];
                let shifted: String = block
                    .split_inclusive('\n')
                    .map(|line| {
                        if operator == Operator::Indent {
                            if line.trim().is_empty() {
                                line.to_owned()
                            } else {
                                format!("{}{line}", self.indent)
                            }
                        } else if let Some(rest) = line.strip_prefix(&self.indent) {
                            rest.to_owned()
                        } else if let Some(rest) = line.strip_prefix('\t') {
                            rest.to_owned()
                        } else {
                            line.trim_start_matches(' ').to_owned()
                        }
                    })
                    .collect();
                let mut after = String::with_capacity(text.len() + shifted.len());
                after.push_str(&text[..start]);
                after.push_str(&shifted);
                after.push_str(&text[range.end..]);
                effects.push(Effect::Edit { range: start..range.end, text: shifted });
                effects.push(Effect::Cursor(first_non_blank(&after, start)));
            }
        }
    }

    fn paste(&self, text: &str, at: usize, before: bool, count: usize, effects: &mut Vec<Effect>) {
        let (register, linewise) = &self.register;
        if register.is_empty() {
            return;
        }
        if *linewise {
            let mut lines = register.repeat(count);
            if !lines.ends_with('\n') {
                lines.push('\n');
            }
            let end = line_end(text, at);
            let (insert_at, pasted) = if before {
                (line_start(text, at), lines)
            } else if end == text.len() {
                // After the last line, which has no newline of its own.
                (end, format!("\n{}", lines.trim_end_matches('\n')))
            } else {
                (end + 1, lines)
            };
            let first_line = if pasted.starts_with('\n') { insert_at + 1 } else { insert_at };
            let mut after = text.to_owned();
            after.insert_str(insert_at, &pasted);
            effects.push(Effect::Edit { range: insert_at..insert_at, text: pasted });
            effects.push(Effect::Cursor(first_non_blank(&after, first_line)));
        } else {
            let pasted = register.repeat(count);
            let insert_at = if before || line_end(text, at) == line_start(text, at) {
                at
            } else {
                next_char(text, at)
            };
            let cursor =
                insert_at + pasted.len() - pasted.chars().next_back().map_or(0, char::len_utf8);
            effects.push(Effect::Edit { range: insert_at..insert_at, text: pasted });
            effects.push(Effect::Cursor(cursor));
        }
    }

    fn select(&mut self, text: &str, head: usize, effects: &mut Vec<Effect>) {
        self.head = head;
        let (from, to) = (self.anchor.min(head), self.anchor.max(head));
        let range = match self.mode {
            Mode::VisualLine => Self::whole_lines(text, from, to),
            // The character under the cursor is part of the selection.
            _ => from..next_char(text, to).min(text.len()),
        };
        // Keep the head at the end the cursor is on.
        let (anchor, head) =
            if head < self.anchor { (range.end, range.start) } else { (range.start, range.end) };
        effects.push(Effect::Select { anchor, head });
    }

    /// The range a visual selection covers, and whether it is whole lines.
    fn visual_range(&self, text: &str, head: usize) -> (Range<usize>, bool) {
        let (from, to) = (self.anchor.min(head), self.anchor.max(head));
        match self.mode {
            Mode::VisualLine => (Self::whole_lines(text, from, to), true),
            _ => (from..next_char(text, to).min(text.len()), false),
        }
    }

    /// Handle a key. `cursor` is where the editor's cursor is; in visual
    /// mode Vim keeps its own, and `cursor` is ignored.
    /// `page` is how many lines fit on screen, for `ctrl-d` and friends.
    pub fn key(&mut self, key: Key, text: &str, cursor: usize, page: usize) -> Outcome {
        let cursor = cursor.min(text.len());
        let mut effects = Vec::new();
        let handled = self.handle(key, text, cursor, page, &mut effects);
        Outcome { handled, effects }
    }

    fn handle(
        &mut self,
        key: Key,
        text: &str,
        at: usize,
        page: usize,
        effects: &mut Vec<Effect>,
    ) -> bool {
        // In visual mode the cursor is Vim's own: the editor only knows the
        // selection, which for whole lines has lost the column.
        let at = if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
            let mut head = self.head.min(text.len());
            while !text.is_char_boundary(head) {
                head -= 1;
            }
            head
        } else {
            at
        };
        if key.key == "escape" || (key.ctrl && key.text == Some('[')) {
            return match self.mode {
                Mode::Insert => {
                    self.mode = Mode::Normal;
                    // Leaving insert mode steps back onto the last character typed.
                    let to = if at > line_start(text, at) { prev_char(text, at) } else { at };
                    effects.push(Effect::Cursor(to));
                    true
                }
                Mode::Visual | Mode::VisualLine => {
                    self.mode = Mode::Normal;
                    self.reset();
                    effects.push(Effect::Cursor(at.min(last_char(text, at))));
                    true
                }
                Mode::Normal => {
                    // Only swallow the key if it cancelled something.
                    let pending = self.count.is_some()
                        || self.operator.is_some()
                        || self.pending != Pending::None;
                    self.reset();
                    pending
                }
            };
        }
        if self.mode == Mode::Insert {
            return false;
        }
        let page = page.max(2);
        if key.ctrl {
            let lines = match key.text {
                Some('d') => (page / 2) as isize,
                Some('u') => -((page / 2) as isize),
                Some('f') => page as isize,
                Some('b') => -(page as isize),
                Some('r') => {
                    self.reset();
                    effects.push(Effect::Redo);
                    return true;
                }
                // Other control keys are the application's.
                _ => return false,
            };
            self.reset();
            let column = *self.column.get_or_insert_with(|| column_of(text, at));
            let to = at_column(text, line_offset(text, at, lines), column);
            effects.push(Effect::Scroll(lines));
            if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
                self.select(text, to, effects);
            } else {
                effects.push(Effect::Cursor(to));
            }
            return true;
        }
        let Some(c) = key.text else {
            // Arrow keys and the like keep working as the editor has them,
            // but they end a half-typed command.
            self.reset();
            return false;
        };

        // A key that completes something begun by an earlier one.
        match std::mem::replace(&mut self.pending, Pending::None) {
            Pending::None => {}
            Pending::Replace => {
                self.reset();
                if at < line_end(text, at) && c != '\n' {
                    effects
                        .push(Effect::Edit { range: at..next_char(text, at), text: c.to_string() });
                    effects.push(Effect::Cursor(at));
                }
                return true;
            }
            Pending::Find(find) => {
                self.last_find = Some((find, c));
                let times = self.count.take().unwrap_or(1);
                match self.find(text, at, find, c, times) {
                    Some(to) => {
                        let forward = matches!(find, Find::To | Find::Till);
                        let motion =
                            if forward { Motion::inclusive(to) } else { Motion::exclusive(to) };
                        self.apply_motion(motion, text, at, effects);
                    }
                    None => self.reset(),
                }
                return true;
            }
            Pending::G => {
                match c {
                    'g' => {
                        let line =
                            line_offset(text, 0, self.count.take().unwrap_or(1) as isize - 1);
                        self.column = None;
                        self.apply_motion(
                            Motion::lines(first_non_blank(text, line)),
                            text,
                            at,
                            effects,
                        );
                    }
                    'd' if self.operator.is_none() => {
                        self.reset();
                        effects.push(Effect::GoToDefinition);
                    }
                    _ => self.reset(),
                }
                return true;
            }
            Pending::Object { around } => {
                match text_object(text, at, c, around) {
                    Some(range) if matches!(self.mode, Mode::Visual | Mode::VisualLine) => {
                        self.mode = Mode::Visual;
                        self.anchor = range.start;
                        let head = prev_char(text, range.end).max(range.start);
                        self.select(text, head, effects);
                    }
                    Some(range) => {
                        if let Some((operator, _)) = self.operator.take() {
                            self.operate(operator, text, range, false, effects);
                        }
                        self.reset();
                    }
                    None => self.reset(),
                }
                return true;
            }
        }

        // Counts. A leading 0 is the motion, not a digit.
        if let Some(digit) = c.to_digit(10)
            && (digit != 0 || self.count.is_some())
        {
            self.count = Some(
                self.count
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit as usize)
                    .min(99_999),
            );
            return true;
        }

        let visual = matches!(self.mode, Mode::Visual | Mode::VisualLine);

        // Keys that wait for another.
        match c {
            'g' => {
                self.pending = Pending::G;
                return true;
            }
            'f' | 't' | 'F' | 'T' => {
                self.pending = Pending::Find(match c {
                    'f' => Find::To,
                    't' => Find::Till,
                    'F' => Find::BackTo,
                    _ => Find::BackTill,
                });
                return true;
            }
            'i' | 'a' if self.operator.is_some() || visual => {
                self.pending = Pending::Object { around: c == 'a' };
                return true;
            }
            'r' if !visual && self.operator.is_none() => {
                self.pending = Pending::Replace;
                return true;
            }
            _ => {}
        }

        // Operators.
        let operator = match c {
            'd' => Some(Operator::Delete),
            'c' => Some(Operator::Change),
            'y' => Some(Operator::Yank),
            '>' => Some(Operator::Indent),
            '<' => Some(Operator::Outdent),
            _ => None,
        };
        if let Some(operator) = operator {
            if visual {
                let (range, linewise) = self.visual_range(text, at);
                self.mode = Mode::Normal;
                self.operate(operator, text, range, linewise, effects);
                self.reset();
                return true;
            }
            return match self.operator {
                // Doubled: this line, and `count - 1` below it.
                Some((pending, first)) if pending == operator => {
                    let lines = first * self.count.unwrap_or(1);
                    let last = line_offset(text, at, lines as isize - 1);
                    let range = Self::whole_lines(text, at, last);
                    self.reset();
                    self.operate(operator, text, range, true, effects);
                    true
                }
                Some(_) => {
                    self.reset();
                    true
                }
                None => {
                    self.operator = Some((operator, self.count.take().unwrap_or(1)));
                    true
                }
            };
        }

        // Motions.
        let count = match (self.operator, self.count.take()) {
            (Some((_, first)), second) if first > 1 || second.is_some() => {
                Some(first * second.unwrap_or(1))
            }
            (_, count) => count,
        };
        if let Some(motion) = self.motion(c, text, at, count) {
            // `cw` on a word changes to its end, not into the blanks after.
            let motion = match (self.operator, c) {
                (Some((Operator::Change, _)), 'w' | 'W')
                    if char_at(text, at).is_some_and(|here| !here.is_whitespace()) =>
                {
                    let big = c == 'W';
                    let here = char_at(text, at).map(|here| class(here, big));
                    let mut end = at;
                    while char_at(text, end).map(|next| class(next, big)) == here && here.is_some()
                    {
                        end = next_char(text, end);
                    }
                    match count.unwrap_or(1) {
                        0 | 1 => Motion::exclusive(end),
                        times => Motion::inclusive(
                            (1..times).fold(prev_char(text, end), |position, _| {
                                word_end(text, position, big)
                            }),
                        ),
                    }
                }
                _ => motion,
            };
            self.apply_motion(motion, text, at, effects);
            return true;
        }
        if matches!(
            c,
            'h' | 'l'
                | 'j'
                | 'k'
                | 'w'
                | 'b'
                | 'e'
                | 'W'
                | 'B'
                | 'E'
                | '$'
                | '0'
                | '^'
                | '_'
                | 'G'
                | '%'
                | '{'
                | '}'
                | ';'
                | ','
                | ' '
        ) {
            // A motion with nowhere to go.
            self.reset();
            return true;
        }

        let count = count.unwrap_or(1);
        if self.operator.is_some() {
            // Not a motion: the operator is abandoned.
            self.reset();
            return true;
        }

        if visual {
            match c {
                'v' | 'V' => {
                    let wanted = if c == 'v' { Mode::Visual } else { Mode::VisualLine };
                    if self.mode == wanted {
                        self.mode = Mode::Normal;
                        effects.push(Effect::Cursor(at));
                    } else {
                        self.mode = wanted;
                        self.select(text, at, effects);
                    }
                }
                'o' => {
                    let head = self.anchor;
                    self.anchor = at;
                    self.select(text, head, effects);
                }
                'x' => {
                    let (range, linewise) = self.visual_range(text, at);
                    self.mode = Mode::Normal;
                    self.operate(Operator::Delete, text, range, linewise, effects);
                }
                's' => {
                    let (range, linewise) = self.visual_range(text, at);
                    self.mode = Mode::Normal;
                    self.operate(Operator::Change, text, range, linewise, effects);
                }
                'p' | 'P' => {
                    let (range, _) = self.visual_range(text, at);
                    let pasted = self.register.0.clone();
                    self.mode = Mode::Normal;
                    let cursor = range.start + pasted.len().saturating_sub(1);
                    effects.push(Effect::Edit { range, text: pasted });
                    effects.push(Effect::Cursor(cursor));
                }
                _ => {}
            }
            self.reset();
            return true;
        }

        let (start, end) = (line_start(text, at), line_end(text, at));
        match c {
            'i' => self.insert_at(at, effects),
            'a' => self.insert_at(if end > start { next_char(text, at) } else { at }, effects),
            'I' => self.insert_at(first_non_blank(text, at), effects),
            'A' => self.insert_at(end, effects),
            'o' | 'O' => {
                let indent = text[start..first_non_blank(text, at).min(end)].to_owned();
                let (insert_at, inserted, cursor) = if c == 'o' {
                    (end, format!("\n{indent}"), end + 1 + indent.len())
                } else {
                    (start, format!("{indent}\n"), start + indent.len())
                };
                effects.push(Effect::Edit { range: insert_at..insert_at, text: inserted });
                effects.push(Effect::Cursor(cursor));
                self.mode = Mode::Insert;
            }
            'v' | 'V' => {
                self.mode = if c == 'v' { Mode::Visual } else { Mode::VisualLine };
                self.anchor = at;
                self.select(text, at, effects);
            }
            'x' => {
                let mut to = at;
                for _ in 0..count {
                    if to < end {
                        to = next_char(text, to);
                    }
                }
                if to > at {
                    self.operate(Operator::Delete, text, at..to, false, effects);
                }
            }
            'X' => {
                let mut from = at;
                for _ in 0..count {
                    if from > start {
                        from = prev_char(text, from);
                    }
                }
                if from < at {
                    self.operate(Operator::Delete, text, from..at, false, effects);
                }
            }
            'D' => {
                if end > at {
                    self.operate(Operator::Delete, text, at..end, false, effects);
                }
            }
            'C' => self.operate(Operator::Change, text, at..end, false, effects),
            's' => self.operate(
                Operator::Change,
                text,
                at..next_char(text, at).min(end).max(at),
                false,
                effects,
            ),
            'S' => {
                let range = Self::whole_lines(text, at, at);
                self.operate(Operator::Change, text, range, true, effects);
            }
            'Y' => {
                let last = line_offset(text, at, count as isize - 1);
                self.register = (text[Self::whole_lines(text, at, last)].to_owned(), true);
            }
            'p' | 'P' => self.paste(text, at, c == 'P', count, effects),
            'u' => effects.extend(std::iter::repeat_n(Effect::Undo, count)),
            'J' => {
                if end < text.len() {
                    // The newline and the next line's indentation become one space.
                    let next = first_non_blank(text, end + 1).min(line_end(text, end + 1));
                    let trimmed = text[start..end].trim_end().len() + start;
                    let joiner =
                        if next == line_end(text, end + 1) || trimmed == start { "" } else { " " };
                    effects.push(Effect::Edit { range: trimmed..next, text: joiner.to_owned() });
                    effects.push(Effect::Cursor(trimmed));
                }
            }
            '~' => {
                if at < end {
                    let here = char_at(text, at).unwrap_or(' ');
                    let flipped: String = if here.is_uppercase() {
                        here.to_lowercase().collect()
                    } else {
                        here.to_uppercase().collect()
                    };
                    let next = at + flipped.len();
                    effects.push(Effect::Edit { range: at..next_char(text, at), text: flipped });
                    effects.push(Effect::Cursor(next.min(end + next - next_char(text, at))));
                }
            }
            '/' | '?' => effects.push(Effect::Search),
            // Anything else is not a command; swallow it so it is not typed.
            _ => {}
        }
        self.reset();
        true
    }

    fn insert_at(&mut self, at: usize, effects: &mut Vec<Effect>) {
        self.mode = Mode::Insert;
        effects.push(Effect::Cursor(at));
    }

    /// Move, select or operate, whichever the mode and any pending operator call for.
    fn apply_motion(&mut self, motion: Motion, text: &str, at: usize, effects: &mut Vec<Effect>) {
        if let Some((operator, _)) = self.operator.take() {
            let (range, linewise) = Self::operator_range(text, at, &motion);
            self.reset();
            if !range.is_empty() || operator == Operator::Change {
                self.operate(operator, text, range, linewise, effects);
            }
            return;
        }
        self.count = None;
        match self.mode {
            Mode::Visual | Mode::VisualLine => self.select(text, motion.to, effects),
            // In normal mode the cursor rests on a character, not after the last.
            _ => effects.push(Effect::Cursor(motion.to.min(last_char(text, motion.to)))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer the effects are applied to, as the editor would.
    struct Buffer {
        vim: Vim,
        text: String,
        cursor: usize,
        selection: Option<(usize, usize)>,
        seen: Vec<Effect>,
    }

    impl Buffer {
        /// `|` marks the cursor.
        fn new(marked: &str) -> Buffer {
            let cursor = marked.find('|').expect("a | for the cursor");
            Buffer {
                vim: Vim::new(),
                text: marked.replacen('|', "", 1),
                cursor,
                selection: None,
                seen: Vec::new(),
            }
        }

        fn press(&mut self, key: Key) -> bool {
            let cursor = self.cursor;
            let outcome = self.vim.key(key, &self.text, cursor, 10);
            for effect in &outcome.effects {
                match effect {
                    Effect::Edit { range, text } => {
                        self.text.replace_range(range.clone(), text);
                        self.selection = None;
                    }
                    Effect::Cursor(at) => {
                        self.cursor = *at;
                        self.selection = None;
                    }
                    Effect::Select { anchor, head } => {
                        self.selection = Some((*anchor, *head));
                        self.cursor = *head;
                    }
                    other => self.seen.push(other.clone()),
                }
            }
            outcome.handled
        }

        /// Type keys: each character is a key; `<esc>` and `<c-x>` are named.
        fn keys(&mut self, keys: &str) -> &mut Self {
            let mut rest = keys;
            while !rest.is_empty() {
                if let Some(after) = rest.strip_prefix("<esc>") {
                    self.press(Key::named("escape"));
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("<c-") {
                    let c = after.chars().next().unwrap();
                    self.press(Key::ctrl(c));
                    rest = &after[c.len_utf8() + 1..];
                } else {
                    let c = rest.chars().next().unwrap();
                    // In insert mode, an unhandled key is typed by the editor.
                    if !self.press(Key::char(c)) {
                        self.text.insert(self.cursor, c);
                        self.cursor += c.len_utf8();
                    }
                    rest = &rest[c.len_utf8()..];
                }
            }
            self
        }

        /// The text with `|` at the cursor.
        fn shown(&self) -> String {
            let mut shown = self.text.clone();
            shown.insert(self.cursor.min(shown.len()), '|');
            shown
        }

        fn selected(&self) -> &str {
            let (anchor, head) = self.selection.expect("a selection");
            &self.text[anchor.min(head)..anchor.max(head)]
        }
    }

    fn after(start: &str, keys: &str) -> String {
        let mut buffer = Buffer::new(start);
        buffer.keys(keys);
        buffer.shown()
    }

    #[test]
    fn moving_by_character_and_line() {
        assert_eq!(after("ab|cd\nefgh", "h"), "a|bcd\nefgh");
        assert_eq!(after("ab|cd\nefgh", "l"), "abc|d\nefgh");
        assert_eq!(
            after("ab|cd\nefgh", "5l"),
            "abc|d\nefgh",
            "the cursor stops on the last character"
        );
        assert_eq!(after("|abcd", "h"), "|abcd");
        assert_eq!(after("ab|cd\nefgh", "j"), "abcd\nef|gh");
        assert_eq!(after("abcd\nef|gh", "k"), "ab|cd\nefgh");
        assert_eq!(after("ab|cd\nefgh", "9j"), "abcd\nef|gh", "no further than the last line");
        // The column is remembered across a short line.
        assert_eq!(after("abc|d\nx\nefgh", "jj"), "abcd\nx\nefg|h");
        assert_eq!(after("abc|d\n\nefgh", "j"), "abcd\n|\nefgh");
        assert_eq!(
            after("日本|語\nabcdef", "j"),
            "日本語\nab|cdef",
            "columns are characters, not bytes"
        );
    }

    #[test]
    fn line_ends_and_starts() {
        assert_eq!(after("  ab|cd", "0"), "|  abcd");
        assert_eq!(after("  ab|cd", "^"), "  |abcd");
        assert_eq!(after("  ab|cd", "$"), "  abc|d");
        assert_eq!(after("a|b\ncd\nef", "2$"), "ab\nc|d\nef");
        assert_eq!(after("|a\nb\n  c", "G"), "a\nb\n  |c");
        assert_eq!(after("a\nb\n  |c", "gg"), "|a\nb\n  c");
        assert_eq!(after("|a\nb\nc\nd", "3G"), "a\nb\n|c\nd");
        assert_eq!(after("a\nb\nc\n|d", "2gg"), "a\n|b\nc\nd");
        assert_eq!(after("|a\nb", "10"), "|a\nb", "a count is not a motion");
    }

    #[test]
    fn words() {
        assert_eq!(after("|foo bar.baz", "w"), "foo |bar.baz");
        assert_eq!(after("foo |bar.baz", "w"), "foo bar|.baz");
        assert_eq!(after("foo |bar.baz qux", "W"), "foo bar.baz |qux");
        assert_eq!(after("|foo bar baz", "2w"), "foo bar |baz");
        assert_eq!(after("foo\n  |bar", "b"), "|foo\n  bar");
        assert_eq!(after("foo bar.b|az", "b"), "foo bar.|baz");
        assert_eq!(after("foo bar.b|az", "B"), "foo |bar.baz");
        assert_eq!(after("|foo bar", "e"), "fo|o bar");
        assert_eq!(after("fo|o bar", "e"), "foo ba|r");
        assert_eq!(after("fo|o\nbar", "w"), "foo\n|bar");
        assert_eq!(after("foo ba|r", "w"), "foo ba|r", "nowhere to go at the end");
    }

    #[test]
    fn finding_characters() {
        assert_eq!(after("|a(b)c(d)", "f("), "a|(b)c(d)");
        assert_eq!(after("|a(b)c(d)", "2f("), "a(b)c|(d)");
        assert_eq!(after("|a(b)c(d)", "t)"), "a(|b)c(d)");
        assert_eq!(after("a(b)c(d|)", "F("), "a(b)c|(d)");
        assert_eq!(after("a(b)c(d|)", "Tb"), "a(b|)c(d)");
        assert_eq!(after("|a(b)c(d)", "f(;"), "a(b)c|(d)");
        assert_eq!(after("|a(b)c(d)", "f(;,"), "a|(b)c(d)");
        assert_eq!(after("|abc\nxyz", "fx"), "|abc\nxyz", "a find stays on its line");
        assert_eq!(
            after("|a,b,c", "t,;"),
            "a,|b,c",
            "repeating t moves past the match it sits before"
        );
    }

    #[test]
    fn brackets_and_paragraphs() {
        assert_eq!(after("|f(a[1], {b})", "%"), "f(a[1], {b}|)");
        assert_eq!(after("f(a[1], {b}|)", "%"), "f|(a[1], {b})");
        assert_eq!(after("f(a|[1])", "%"), "f(a[1|])");
        assert_eq!(after("|no brackets", "%"), "|no brackets");
        assert_eq!(after("|a\nb\n\nc\nd\n\ne", "}"), "a\nb\n|\nc\nd\n\ne");
        assert_eq!(after("a\nb\n|\nc\nd\n\ne", "}"), "a\nb\n\nc\nd\n|\ne");
        assert_eq!(after("a\nb\n\nc\n|d", "{"), "a\nb\n|\nc\nd");
    }

    #[test]
    fn deleting() {
        assert_eq!(after("a|bc", "x"), "a|c");
        assert_eq!(after("ab|c", "x"), "a|b", "the cursor steps back off the end");
        assert_eq!(after("a|bcd", "2x"), "a|d");
        assert_eq!(after("ab|c", "X"), "a|c");
        assert_eq!(after("foo |bar baz", "dw"), "foo |baz");
        assert_eq!(after("foo |bar baz qux", "2dw"), "foo |qux");
        assert_eq!(after("foo |bar baz qux", "d2w"), "foo |qux");
        assert_eq!(after("foo b|ar baz", "de"), "foo b| baz");
        assert_eq!(after("foo b|ar baz", "d$"), "foo |b");
        assert_eq!(after("foo b|ar baz", "D"), "foo |b");
        assert_eq!(after("foo b|ar baz", "d0"), "|ar baz");
        assert_eq!(after("a(b|, c)d", "dt)"), "a(b|)d");
        assert_eq!(after("a(b|, c)d", "df)"), "a(b|d");
        assert_eq!(after("a\n  b|c\nd", "dd"), "a\n|d");
        assert_eq!(after("a\nb|c\nd\ne", "2dd"), "a\n|e");
        assert_eq!(
            after("a\nb|c", "dd"),
            "|a",
            "deleting the last line takes the newline before it"
        );
        assert_eq!(after("a\nb|c\nd\ne", "dj"), "a\n|e");
        assert_eq!(after("a\nb\n|c", "dgg"), "|");
        assert_eq!(after("on|ly", "dd"), "|");
        // A file that ends in a newline has no line after it to land on.
        assert_eq!(after("a\nb|c\n", "dd"), "|a\n");
        assert_eq!(after("|a\nb\n", "jj"), "a\n|b\n");
        assert_eq!(after("|a\n  b\n", "G"), "a\n  |b\n");
        assert_eq!(after("|a\nb\n", "dG"), "|");
        assert_eq!(
            after("a\n|b\n", "ddp"),
            "a\n|b\n",
            "and a line pasted after the last stays a line"
        );
        assert_eq!(after("ab|c", "dfz"), "ab|c", "a find that fails deletes nothing");
    }

    #[test]
    fn changing_enters_insert_mode() {
        let mut buffer = Buffer::new("foo |bar baz");
        buffer.keys("cwqux<esc>");
        assert_eq!(buffer.shown(), "foo qu|x baz");
        assert_eq!(buffer.vim.mode(), Mode::Normal);
        assert_eq!(after("foo |bar baz", "C!"), "foo !|");
        assert_eq!(after("  fo|o\nbar", "ccx"), "  x|\nbar", "the line's indentation is kept");
        assert_eq!(after("fo|o", "sX"), "foX|");
        assert_eq!(after("f(a|, b)", "ci(x"), "f(x|)");
        assert_eq!(after("say \"h|i there\" now", "ci\"yo"), "say \"yo|\" now");
    }

    #[test]
    fn text_objects() {
        assert_eq!(after("foo b|ar baz", "diw"), "foo | baz");
        assert_eq!(after("foo b|ar baz", "daw"), "foo |baz");
        assert_eq!(after("foo ba|r", "daw"), "fo|o", "with no blanks after, those before go");
        assert_eq!(after("f(a, [b|], c)", "di["), "f(a, [|], c)");
        assert_eq!(after("f(a, [b|], c)", "da["), "f(a, |, c)");
        assert_eq!(after("f(a, [b|], c)", "dib"), "f(|)");
        assert_eq!(after("x = { a: {b|} }", "di{"), "x = { a: {|} }");
        assert_eq!(
            after("x = { a: {b|} }", "2di{"),
            "x = { a: {|} }",
            "counts on objects are not supported"
        );
        assert_eq!(after("a 'b|c' d", "da'"), "a | d");
        assert_eq!(after("|a 'bc' d", "di'"), "a '|' d", "the next quoted string on the line");
        assert_eq!(after("no |quotes", "di\""), "no |quotes");
    }

    #[test]
    fn yanking_and_pasting() {
        assert_eq!(after("|foo bar", "yiwwP"), "foo fo|obar");
        assert_eq!(after("|foo bar", "yiw$p"), "foo barfo|o");
        assert_eq!(after("|a\nb", "yyp"), "a\n|a\nb");
        assert_eq!(after("a\n|b", "yyP"), "a\n|b\nb");
        assert_eq!(after("a\n|b", "yyp"), "a\nb\n|b", "after the last line, which has no newline");
        assert_eq!(after("|a\nb", "yy2p"), "a\n|a\na\nb");
        assert_eq!(after("a|b\ncd", "ddp"), "cd\n|ab", "a deleted line can be put back elsewhere");
        assert_eq!(after("a|bc", "xp"), "ac|b", "x fills the register too");
        assert_eq!(after("|a\nb\nc", "2Yjp"), "a\nb\n|a\nb\nc");
        assert_eq!(after("|abc", "p"), "|abc", "nothing to paste");
        // Yanking leaves the cursor at the start of what was taken.
        assert_eq!(after("foo b|ar", "yiw"), "foo |bar");
    }

    #[test]
    fn opening_lines_and_inserting() {
        assert_eq!(after("  a|b\nc", "ox"), "  ab\n  x|\nc");
        assert_eq!(after("  a|b\nc", "Ox"), "  x|\n  ab\nc");
        assert_eq!(after("a|b", "ix<esc>"), "a|xb");
        assert_eq!(after("a|b", "ax<esc>"), "ab|x");
        assert_eq!(after("  a|b", "Ix<esc>"), "  |xab");
        assert_eq!(after("a|b", "Ax<esc>"), "ab|x");
        assert_eq!(after("|", "ax<esc>"), "|x");
        let mut buffer = Buffer::new("a|b");
        assert!(buffer.press(Key::char('i')));
        assert!(!buffer.press(Key::char('d')), "in insert mode a key is the editor's to type");
        assert!(!buffer.press(Key::named("left")));
        assert!(buffer.press(Key::named("escape")));
        assert!(
            !buffer.press(Key::named("escape")),
            "an escape with nothing to cancel passes through"
        );
    }

    #[test]
    fn small_edits() {
        assert_eq!(after("a|bc", "rX"), "a|Xc");
        assert_eq!(after("a|bc", "~"), "aB|c");
        assert_eq!(after("fo|o\n  bar", "J"), "foo| bar");
        assert_eq!(after("fo|o  \n\nbar", "J"), "foo|\nbar");
        assert_eq!(after("  a|b\ncd", ">>"), "      |ab\ncd");
        assert_eq!(after("      a|b\n  cd", "2<<"), "  |ab\ncd");
        assert_eq!(after("|a\n\nb", ">j"), "    |a\n\nb", "blank lines are not indented");
        let mut buffer = Buffer::new("|abc");
        buffer.keys("u2u<c-r>/");
        assert_eq!(
            buffer.seen,
            [Effect::Undo, Effect::Undo, Effect::Undo, Effect::Redo, Effect::Search]
        );
        buffer.seen.clear();
        buffer.keys("gd");
        assert_eq!(buffer.seen, [Effect::GoToDefinition]);
    }

    #[test]
    fn visual_mode() {
        let mut buffer = Buffer::new("foo |bar baz");
        buffer.keys("v");
        assert_eq!(buffer.vim.mode(), Mode::Visual);
        assert_eq!(buffer.selected(), "b", "the character under the cursor is selected");
        buffer.keys("e");
        assert_eq!(buffer.selected(), "bar");
        buffer.keys("w");
        assert_eq!(buffer.selected(), "bar b");
        buffer.keys("d");
        assert_eq!(buffer.shown(), "foo |az");
        assert_eq!(buffer.vim.mode(), Mode::Normal);

        // Backwards from the anchor.
        let mut buffer = Buffer::new("foo ba|r baz");
        buffer.keys("vb");
        assert_eq!(buffer.selected(), "bar");
        buffer.keys("b");
        assert_eq!(buffer.selected(), "foo bar");
        buffer.keys("o");
        assert_eq!(buffer.selected(), "foo bar");
        buffer.keys("l");
        assert_eq!(buffer.selected(), "foo bar ", "o moved the cursor to the other end");
        buffer.keys("<esc>");
        assert_eq!(buffer.vim.mode(), Mode::Normal);
        assert!(buffer.selection.is_none());

        assert_eq!(after("f(a|, b) c", "vi(d"), "f(|) c");
        assert_eq!(after("foo |bar baz", "viwy$p"), "foo bar bazba|r");
        assert_eq!(after("foo |bar baz", "vecX<esc>"), "foo |X baz");
        assert_eq!(after("|ab cd", "yiwwviwp"), "ab a|b");
    }

    #[test]
    fn visual_line_mode() {
        let mut buffer = Buffer::new("a\nb|c\nd\ne");
        buffer.keys("V");
        assert_eq!(buffer.selected(), "bc\n");
        buffer.keys("j");
        assert_eq!(buffer.selected(), "bc\nd\n");
        buffer.keys("d");
        assert_eq!(buffer.shown(), "a\n|e");

        assert_eq!(after("a\n|b\nc", "Vjy"), "a\n|b\nc");
        assert_eq!(after("a\n|b\nc", "VyP"), "a\n|b\nb\nc");
        assert_eq!(after("a\nb\n|c", "Vkd"), "|a");
        assert_eq!(after("|a\nb", "Vj>"), "    |a\n    b");
        // v from V, and back, switch the kind of selection.
        let mut buffer = Buffer::new("a|b\ncd");
        buffer.keys("Vv");
        assert_eq!((buffer.vim.mode(), buffer.selected()), (Mode::Visual, "b"));
        buffer.keys("v");
        assert_eq!(buffer.vim.mode(), Mode::Normal);
    }

    #[test]
    fn scrolling_moves_the_cursor_with_the_page() {
        let text: String = (0..30).map(|n| format!("line {n}\n")).collect();
        let mut buffer = Buffer::new(&format!("|{text}"));
        buffer.keys("<c-d>");
        assert_eq!(buffer.seen, [Effect::Scroll(5)]);
        assert!(buffer.shown().contains("|line 5"));
        buffer.keys("<c-f>");
        assert!(buffer.shown().contains("|line 15"));
        buffer.keys("<c-u><c-b>");
        assert!(buffer.shown().starts_with("|line 0"));
        // Other control keys belong to the application.
        assert!(!buffer.press(Key::ctrl('s')));
    }

    #[test]
    fn half_typed_commands_are_shown_and_can_be_cancelled() {
        let mut buffer = Buffer::new("|foo bar");
        buffer.keys("2d");
        assert_eq!(buffer.vim.pending_keys(), "2d");
        buffer.keys("3");
        assert_eq!(buffer.vim.pending_keys(), "2d3");
        buffer.keys("<esc>");
        assert_eq!(buffer.vim.pending_keys(), "");
        buffer.keys("ci");
        assert_eq!(buffer.vim.pending_keys(), "ci");
        buffer.keys("z");
        assert_eq!((buffer.vim.pending_keys().as_str(), buffer.vim.mode()), ("", Mode::Normal));
        buffer.keys("dy");
        assert_eq!(buffer.shown(), "|foo bar", "two different operators cancel");
        buffer.keys("dz");
        assert_eq!(buffer.shown(), "|foo bar", "a key that is no motion cancels the operator");
        // Keys that are not commands are swallowed, not typed.
        assert!(buffer.press(Key::char('Q')));
        assert_eq!(buffer.shown(), "|foo bar");
        buffer.keys("v");
        buffer.vim.interrupt();
        assert_eq!(buffer.vim.mode(), Mode::Normal);
    }

    #[test]
    fn nothing_panics_at_the_edges() {
        for text in ["|", "|\n", "\n|", "a|", "|日本", "日|本\n", "\n\n|\n"] {
            for keys in [
                "hjklwbe0^$",
                "ggG%{}",
                "xXDdd",
                "ddp",
                "yyP",
                "vd",
                "Vd",
                "viwd",
                "cw<esc>",
                "J~rx",
                "o<esc>O<esc>",
                ">><<",
                "dawdiw",
                "f日;,",
                "<c-d><c-u>",
                "A<esc>I<esc>",
            ] {
                let mut buffer = Buffer::new(text);
                buffer.keys(keys);
                assert!(buffer.cursor <= buffer.text.len(), "{text:?} {keys:?}");
                assert!(buffer.text.is_char_boundary(buffer.cursor), "{text:?} {keys:?}");
            }
        }
    }
}
