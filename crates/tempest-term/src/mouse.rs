//! Mouse reports for programs that track the mouse (vim, htop, the agents'
//! full-screen UIs). SGR encoding when the program asked for it, otherwise
//! the legacy X10 bytes.

use alacritty_terminal::term::TermMode;

use crate::keys::Mods;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Press(Button),
    Release(Button),
    /// Movement, with the button held if any.
    Move(Option<Button>),
    Wheel {
        up: bool,
    },
}

/// A mouse event at a cell of the visible screen (zero-based).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub row: u16,
    pub col: u16,
    pub mods: Mods,
}

fn button_code(button: Button) -> u8 {
    match button {
        Button::Left => 0,
        Button::Middle => 1,
        Button::Right => 2,
    }
}

/// The bytes to send for an event, or `None` if the program did not ask for
/// this kind of event (or shift is held, which keeps the mouse for the user).
pub fn encode(event: MouseEvent, mode: TermMode) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) || event.mods.shift {
        return None;
    }
    let (mut code, release) = match event.kind {
        MouseKind::Press(button) => (button_code(button), false),
        MouseKind::Release(button) => (button_code(button), true),
        MouseKind::Move(Some(button)) => {
            if !mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
                return None;
            }
            (button_code(button) + 32, false)
        }
        MouseKind::Move(None) => {
            if !mode.contains(TermMode::MOUSE_MOTION) {
                return None;
            }
            (3 + 32, false)
        }
        MouseKind::Wheel { up } => (if up { 64 } else { 65 }, false),
    };
    if event.mods.alt {
        code += 8;
    }
    if event.mods.control {
        code += 16;
    }
    let (col, row) = (event.col as u32 + 1, event.row as u32 + 1);

    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{col};{row}{end}").into_bytes());
    }
    // Legacy: a release does not say which button, and coordinates past 223
    // cannot be expressed.
    if release {
        code = (code & !3) | 3;
    }
    if col > 223 || row > 223 {
        return None;
    }
    Some(vec![
        0x1b,
        b'[',
        b'M',
        32 + code,
        32 + col as u8,
        32 + row as u8,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: MouseKind) -> MouseEvent {
        MouseEvent {
            kind,
            row: 4,
            col: 9,
            mods: Mods::default(),
        }
    }

    #[test]
    fn nothing_is_sent_unless_asked_for() {
        assert_eq!(
            encode(event(MouseKind::Press(Button::Left)), TermMode::empty()),
            None
        );
        let click_only = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            encode(event(MouseKind::Move(Some(Button::Left))), click_only),
            None
        );
        assert_eq!(
            encode(
                event(MouseKind::Move(None)),
                click_only | TermMode::MOUSE_DRAG
            ),
            None
        );
        let shifted = MouseEvent {
            mods: Mods {
                shift: true,
                ..Default::default()
            },
            ..event(MouseKind::Press(Button::Left))
        };
        assert_eq!(encode(shifted, click_only), None);
    }

    #[test]
    fn sgr_reports() {
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        let text = |kind| String::from_utf8(encode(event(kind), mode).unwrap()).unwrap();
        assert_eq!(text(MouseKind::Press(Button::Left)), "\x1b[<0;10;5M");
        assert_eq!(text(MouseKind::Release(Button::Right)), "\x1b[<2;10;5m");
        assert_eq!(text(MouseKind::Move(Some(Button::Left))), "\x1b[<32;10;5M");
        assert_eq!(text(MouseKind::Wheel { up: true }), "\x1b[<64;10;5M");
        assert_eq!(text(MouseKind::Wheel { up: false }), "\x1b[<65;10;5M");
        let ctrl = MouseEvent {
            mods: Mods {
                control: true,
                ..Default::default()
            },
            ..event(MouseKind::Press(Button::Middle))
        };
        assert_eq!(encode(ctrl, mode).unwrap(), b"\x1b[<17;10;5M");
    }

    #[test]
    fn legacy_reports() {
        let mode = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            encode(event(MouseKind::Press(Button::Left)), mode).unwrap(),
            [0x1b, b'[', b'M', 32, 42, 37]
        );
        assert_eq!(
            encode(event(MouseKind::Release(Button::Left)), mode).unwrap(),
            [0x1b, b'[', b'M', 35, 42, 37]
        );
        let far = MouseEvent {
            col: 300,
            ..event(MouseKind::Press(Button::Left))
        };
        assert_eq!(encode(far, mode), None);
    }
}
