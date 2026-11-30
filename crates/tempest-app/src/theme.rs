//! Colours. These are tempest2's dark theme; the light theme is not ported yet.

use gpui_kit::{Hsla, rgb};

fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

macro_rules! colors {
    ($($name:ident = $hex:literal;)*) => {
        $(pub fn $name() -> Hsla { color($hex) })*
    };
}

colors! {
    text = 0xe5e5e5;
    subtext = 0xaaaaaa;
    overlay = 0x6e6e6e;
    surface1 = 0x484848;
    surface0 = 0x3a3a3a;
    base = 0x2e2e2e;
    crust = 0x2a2a2a;
    blue = 0x4a9eff;
    green = 0x5ec85e;
    red = 0xeb6f92;
    terminal_background = 0x242424;
}
