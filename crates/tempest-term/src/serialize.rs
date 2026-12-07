//! Turning a terminal's contents back into text with escape sequences, so
//! it can be saved and replayed into a new terminal later.

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{Color, NamedColor};

/// The SGR parameters that select a colour, for foreground or background.
/// `low_indexed_as_named` writes the first sixteen indexed colours as the
/// named ones they show as.
fn color_params(color: Color, foreground: bool, low_indexed_as_named: bool) -> Option<String> {
    let (base, bright_base, extended) = if foreground { (30, 90, 38) } else { (40, 100, 48) };
    match color {
        Color::Indexed(index @ 0..=7) if low_indexed_as_named => {
            Some((base + usize::from(index)).to_string())
        }
        Color::Indexed(index @ 8..=15) if low_indexed_as_named => {
            Some((bright_base + usize::from(index) - 8).to_string())
        }
        Color::Named(NamedColor::Foreground | NamedColor::Background) => None,
        Color::Named(name) => {
            let index = name as usize;
            match index {
                0..=7 => Some((base + index).to_string()),
                8..=15 => Some((bright_base + index - 8).to_string()),
                // Dim and other derived names are carried by the cell's flags.
                _ => None,
            }
        }
        Color::Indexed(index) => Some(format!("{extended};5;{index}")),
        Color::Spec(rgb) => Some(format!("{extended};2;{};{};{}", rgb.r, rgb.g, rgb.b)),
    }
}

/// The escape sequence that sets a cell's whole style from a clean slate.
fn style_sequence(cell: &Cell, low_indexed_as_named: bool) -> String {
    let mut params: Vec<String> = vec!["0".into()];
    let flags = [
        (Flags::BOLD, "1"),
        (Flags::DIM, "2"),
        (Flags::ITALIC, "3"),
        (Flags::ALL_UNDERLINES, "4"),
        (Flags::INVERSE, "7"),
        (Flags::HIDDEN, "8"),
        (Flags::STRIKEOUT, "9"),
    ];
    for (flag, param) in flags {
        if cell.flags.intersects(flag) {
            params.push(param.into());
        }
    }
    params.extend(color_params(cell.fg, true, low_indexed_as_named));
    params.extend(color_params(cell.bg, false, low_indexed_as_named));
    format!("\x1b[{}m", params.join(";"))
}

fn is_blank(cell: &Cell) -> bool {
    (cell.c == ' ' || cell.c == '\0')
        && matches!(cell.bg, Color::Named(NamedColor::Background))
        && !cell.flags.intersects(Flags::INVERSE | Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
}

/// The last `max_lines` lines of history and screen as replayable text.
/// Trailing blank lines are left out.
pub fn serialize<T: EventListener>(term: &Term<T>, max_lines: usize) -> String {
    serialize_lines(term, max_lines, false)
}

/// As [`serialize`], for a terminal that has had herdr-core's paint of
/// another played into it when `from_paint`. The paint writes every colour
/// of the sixteen as indexed (`38;5;2` for `32`), so those are written back
/// as the named ones programs mostly use; and blank rows at the top of the
/// history are left out, as a fresh terminal told to clear its screen
/// pushes one there.
pub fn serialize_lines<T: EventListener>(
    term: &Term<T>,
    max_lines: usize,
    from_paint: bool,
) -> String {
    let grid = term.grid();
    let columns = term.columns();
    let mut top = -(term.history_size() as i32);
    while from_paint
        && top < 0
        && (0..columns).all(|column| is_blank(&grid[Line(top)][Column(column)]))
    {
        top += 1;
    }
    let mut bottom = term.screen_lines() as i32 - 1;
    while bottom >= top && (0..columns).all(|column| is_blank(&grid[Line(bottom)][Column(column)]))
    {
        bottom -= 1;
    }
    if bottom < top {
        return String::new();
    }
    let first = top.max(bottom - max_lines.saturating_sub(1) as i32);

    let mut out = String::new();
    let mut current_style = String::from("\x1b[0m");
    for line in first..=bottom {
        let row = &grid[Line(line)];
        let wrapped = row[Column(columns - 1)].flags.contains(Flags::WRAPLINE);
        let used = if wrapped {
            columns
        } else {
            (0..columns)
                .rev()
                .find(|&column| !is_blank(&row[Column(column)]))
                .map_or(0, |last| last + 1)
        };
        for column in 0..used {
            let cell = &row[Column(column)];
            if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let style = style_sequence(cell, from_paint);
            if style != current_style {
                out.push_str(&style);
                current_style = style;
            }
            out.push(if cell.c == '\0' { ' ' } else { cell.c });
            if let Some(extra) = cell.zerowidth() {
                out.extend(extra);
            }
        }
        // A line that wrapped continues on the next row without a break.
        if line != bottom && !wrapped {
            // Reset first, so a background colour cannot spill into the new line.
            if current_style != "\x1b[0m" {
                out.push_str("\x1b[0m");
                current_style = String::from("\x1b[0m");
            }
            out.push_str("\r\n");
        }
    }
    if current_style != "\x1b[0m" {
        out.push_str("\x1b[0m");
    }
    out
}
