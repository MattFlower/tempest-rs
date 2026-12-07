//! Colours: tempest2's dark and light themes. The terminal is dark in
//! both, as it is in tempest2.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::{Hsla, SharedString, rgb};

/// Whether the light theme is the one in use.
static LIGHT: AtomicBool = AtomicBool::new(false);

pub fn is_light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

/// Take up the dark or the light theme: the app's own colours, and the
/// component library's to match. Windows are drawn again.
pub fn set_light(light: bool, cx: &mut gpui_kit::App) {
    use gpui_kit::component::{Theme, ThemeMode};
    LIGHT.store(light, Ordering::Relaxed);
    Theme::change(if light { ThemeMode::Light } else { ThemeMode::Dark }, None, cx);
    MONO.get_or_init(|| Theme::global(cx).mono_font_family.clone());
    apply_to_components(cx);
    cx.refresh_windows();
}

static MONO: OnceLock<SharedString> = OnceLock::new();

/// The monospace family for code, paths and figures: Menlo on macOS;
/// elsewhere one that is installed, as the component library chose it
/// when the theme was first set (DejaVu Sans Mono, Noto Sans Mono and the
/// like). A family that is not installed would be drawn proportional.
pub fn mono_font() -> SharedString {
    MONO.get().cloned().unwrap_or_else(|| {
        SharedString::new_static(if cfg!(target_os = "macos") {
            "Menlo"
        } else {
            "DejaVu Sans Mono"
        })
    })
}

fn color(dark: u32, light: u32) -> Hsla {
    rgb(if is_light() { light } else { dark }).into()
}

macro_rules! colors {
    ($($name:ident = $dark:literal, $light:literal;)*) => {
        $(pub fn $name() -> Hsla { color($dark, $light) })*
    };
}

// Each in the dark theme, then in the light.
colors! {
    text = 0xe5e5e5, 0x1a1a1a;
    subtext = 0xaaaaaa, 0x555555;
    overlay = 0x6e6e6e, 0x8c8c8c;
    surface1 = 0x484848, 0xcccccc;
    surface0 = 0x3a3a3a, 0xdfdfdf;
    base = 0x2e2e2e, 0xf0f0f0;
    crust = 0x2a2a2a, 0xdcdcdc;
    blue = 0x4a9eff, 0x1a6fdb;
    // Higher-contrast link foreground (>= 5.4:1 against surface0 in both themes).
    link = 0x70b8ff, 0x0b53b5;
    green = 0x5ec85e, 0x2c9e2c;
    red = 0xeb6f92, 0xd20f39;
    terminal_background = 0x242424, 0x242424;
    mantle = 0x303030, 0xe5e5e5;
    yellow = 0xf0d399, 0xd4970b;
    teal = 0x6ec2b8, 0x179299;
    subtext1 = 0xc8c8c8, 0x333333;
    surface2 = 0x555555, 0xb8b8b8;
    mauve = 0xc4a7e7, 0x8839ef;
}

/// What lies behind a pane's contents. A terminal is dark in both
/// themes; anything else is as light as the rest in the light one.
pub fn pane_background(terminal: bool) -> Hsla {
    if terminal || !is_light() { terminal_background() } else { base() }
}

/// Text written on a terminal's background: light, whichever theme.
pub fn on_terminal(dimmed: bool) -> Hsla {
    rgb(if dimmed { 0xaaaaaa } else { 0xe5e5e5 }).into()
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
        // What is written on the accent colour: dark on it in the dark
        // theme, white on it in the light.
        colors.primary_foreground = if is_light() { rgb(0xffffff).into() } else { crust() };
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
        colors.sidebar_primary_foreground = if is_light() { rgb(0xffffff).into() } else { crust() };
        colors.group_box = base();
        colors.group_box_foreground = text();
        colors.switch = surface1();
        colors.switch_thumb = if is_light() { rgb(0xffffff).into() } else { text() };
        colors.list = base();
        // The built-in editor sits on the pane's own background, gutter
        // and all, with the line the cursor is on a shade apart.
        let editor = std::sync::Arc::make_mut(&mut theme.highlight_theme);
        editor.style.editor_background = Some(pane_background(false));
        editor.style.editor_gutter_background = Some(pane_background(false));
        editor.style.editor_active_line = Some(if is_light() { mantle() } else { base() });
    });
}
