//! Default terminal colours and resolution of cell colours to RGB.

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

pub const DEFAULT_FG: u32 = 0xd4d4d4;
pub const DEFAULT_BG: u32 = 0x1e1e1e;
pub const DEFAULT_CURSOR: u32 = 0xd4d4d4;

const ANSI: [u32; 16] = [
    0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, 0x666666,
    0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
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
