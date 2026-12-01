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
    mantle = 0x303030;
    yellow = 0xf0d399;
    teal = 0x6ec2b8;
    subtext1 = 0xc8c8c8;
    surface2 = 0x555555;
}

/// Give the component library's buttons, menus and tooltips these colours,
/// so that what it draws sits with what the app draws itself.
pub fn apply_to_components(cx: &mut gpui_kit::App) {
    gpui_kit::component::Theme::update(cx, |theme| {
        let colors = &mut theme.colors;
        colors.background = base();
        colors.foreground = text();
        colors.border = surface0();
        colors.muted = surface0();
        colors.muted_foreground = subtext();
        colors.accent = surface1();
        colors.accent_foreground = text();
        colors.popover = surface0();
        colors.popover_foreground = text();
        colors.secondary = surface0();
        colors.secondary_hover = surface1();
        colors.secondary_active = surface1();
        colors.secondary_foreground = text();
        colors.primary = blue();
        colors.primary_hover = blue().opacity(0.9);
        colors.primary_active = blue().opacity(0.8);
        colors.primary_foreground = crust();
        colors.list_hover = surface1();
        colors.list_active = surface1();
        colors.title_bar = crust();
        colors.title_bar_border = surface0();
        colors.ring = blue();
        colors.input = surface1();
        colors.sidebar = crust();
        colors.sidebar_foreground = text();
        colors.sidebar_border = surface0();
        colors.sidebar_accent = surface0();
        colors.sidebar_accent_foreground = text();
        colors.sidebar_primary = blue();
        colors.sidebar_primary_foreground = crust();
        colors.group_box = base();
        colors.group_box_foreground = text();
        colors.switch = surface1();
        colors.switch_thumb = text();
        colors.list = base();
    });
}
