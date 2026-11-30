//! Default terminal colours and resolution of cell colours to RGB.

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

// tempest2's dark terminal theme. The light theme is not ported yet.
pub const DEFAULT_FG: u32 = 0xffffff;
pub const DEFAULT_BG: u32 = 0x242424;
pub const DEFAULT_CURSOR: u32 = 0xffffff;
pub const SELECTION_BG: u32 = 0xffffff;
pub const SELECTION_FG: u32 = 0x2e2e2e;

const ANSI: [u32; 16] = [
    0x1d1f21, 0xcc6666, 0xb5bd68, 0xf0c674, 0x81a2be, 0xb294bb, 0x8abeb7, 0xc5c8c6, 0x666666,
    0xd54e53, 0xb9ca4a, 0xe7c547, 0x7aa6da, 0xc397d8, 0x70c0b1, 0xeaeaea,
];

fn pack(rgb: Rgb) -> u32 {
    ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | rgb.b as u32
}

fn dim(rgb: u32) -> u32 {
    let f = |shift: u32| (((rgb >> shift) & 0xff) * 2 / 3) << shift;
    f(16) | f(8) | f(0)
}

/// The built-in colour for a palette index (0..=255) or a named slot above it.
pub fn default_indexed(index: usize) -> u32 {
    match index {
        0..=15 => ANSI[index],
        16..=231 => {
            let i = index - 16;
            let level = |v: usize| if v == 0 { 0 } else { 55 + 40 * v as u32 };
            (level(i / 36) << 16) | (level((i / 6) % 6) << 8) | level(i % 6)
        }
        232..=255 => {
            let v = 8 + 10 * (index as u32 - 232);
            (v << 16) | (v << 8) | v
        }
        _ => DEFAULT_FG,
    }
}

fn named(name: NamedColor) -> u32 {
    match name {
        NamedColor::Foreground | NamedColor::BrightForeground => DEFAULT_FG,
        NamedColor::Background => DEFAULT_BG,
        NamedColor::Cursor => DEFAULT_CURSOR,
        NamedColor::DimForeground => dim(DEFAULT_FG),
        NamedColor::DimBlack
        | NamedColor::DimRed
        | NamedColor::DimGreen
        | NamedColor::DimYellow
        | NamedColor::DimBlue
        | NamedColor::DimMagenta
        | NamedColor::DimCyan
        | NamedColor::DimWhite => dim(ANSI[name as usize - NamedColor::DimBlack as usize]),
        other => default_indexed(other as usize),
    }
}

/// Resolve a cell colour, honouring any colours the program has redefined.
pub fn resolve(color: Color, overrides: &Colors) -> u32 {
    match color {
        Color::Spec(rgb) => pack(rgb),
        Color::Named(name) => overrides[name].map(pack).unwrap_or_else(|| named(name)),
        Color::Indexed(index) => overrides[index as usize]
            .map(pack)
            .unwrap_or_else(|| default_indexed(index as usize)),
    }
}

pub fn dimmed(rgb: u32) -> u32 {
    dim(rgb)
}
