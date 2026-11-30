//! Translation of key presses into the bytes a terminal program expects.
//!
//! This is the legacy (xterm) encoding. The kitty keyboard protocol is not
//! implemented yet.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
}

/// A key press. `key` is the key's name ("a", "enter", "up", "f5") and `text`
/// is what the press would type, if anything.
#[derive(Clone, Copy, Debug)]
pub struct Key<'a> {
    pub key: &'a str,
    pub text: Option<&'a str>,
    pub mods: Mods,
}

/// The xterm modifier parameter: 1 + shift(1) + alt(2) + control(4).
fn modifier_param(mods: Mods) -> u8 {
    1 + mods.shift as u8 + 2 * mods.alt as u8 + 4 * mods.control as u8
}

fn csi_letter(letter: char, mods: Mods, app_cursor: bool) -> Vec<u8> {
    let param = modifier_param(mods);
    if param > 1 {
        format!("\x1b[1;{param}{letter}").into_bytes()
    } else if app_cursor {
        format!("\x1bO{letter}").into_bytes()
    } else {
        format!("\x1b[{letter}").into_bytes()
    }
}

fn csi_tilde(number: u8, mods: Mods) -> Vec<u8> {
    let param = modifier_param(mods);
    if param > 1 {
        format!("\x1b[{number};{param}~").into_bytes()
    } else {
        format!("\x1b[{number}~").into_bytes()
    }
}

/// Encode a key press, or `None` if the terminal should not consume it
/// (for example a Cmd shortcut).
pub fn encode(key: Key<'_>, app_cursor: bool) -> Option<Vec<u8>> {
    let Key {
        key: name,
        text,
        mods,
    } = key;
    if mods.platform {
        return None;
    }
    let with_alt = |mut bytes: Vec<u8>| {
        if mods.alt {
            bytes.insert(0, 0x1b);
        }
        bytes
    };
    let bytes = match name {
        "enter" => with_alt(vec![b'\r']),
        "tab" if mods.shift => b"\x1b[Z".to_vec(),
        "tab" => with_alt(vec![b'\t']),
        "backspace" if mods.control => with_alt(vec![0x08]),
        "backspace" => with_alt(vec![0x7f]),
        "escape" => with_alt(vec![0x1b]),
        "space" if mods.control => with_alt(vec![0x00]),
        "up" => csi_letter('A', mods, app_cursor),
        "down" => csi_letter('B', mods, app_cursor),
        "right" => csi_letter('C', mods, app_cursor),
        "left" => csi_letter('D', mods, app_cursor),
        "home" => csi_letter('H', mods, app_cursor),
        "end" => csi_letter('F', mods, app_cursor),
        "insert" => csi_tilde(2, mods),
        "delete" => csi_tilde(3, mods),
        "pageup" => csi_tilde(5, mods),
        "pagedown" => csi_tilde(6, mods),
        "f1" => csi_letter('P', mods, true),
        "f2" => csi_letter('Q', mods, true),
        "f3" => csi_letter('R', mods, true),
        "f4" => csi_letter('S', mods, true),
        "f5" => csi_tilde(15, mods),
        "f6" => csi_tilde(17, mods),
        "f7" => csi_tilde(18, mods),
        "f8" => csi_tilde(19, mods),
        "f9" => csi_tilde(20, mods),
        "f10" => csi_tilde(21, mods),
        "f11" => csi_tilde(23, mods),
        "f12" => csi_tilde(24, mods),
        _ => {
            let mut chars = name.chars();
            let single = match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            };
            if mods.control {
                let c = single?;
                let byte = match c.to_ascii_lowercase() {
                    c @ 'a'..='z' => c as u8 - b'a' + 1,
                    '@' | '2' => 0x00,
                    '[' | '3' => 0x1b,
                    '\\' | '4' => 0x1c,
                    ']' | '5' => 0x1d,
                    '^' | '6' => 0x1e,
                    '_' | '-' | '7' | '/' => 0x1f,
                    '8' | '?' => 0x7f,
                    _ => return None,
                };
                with_alt(vec![byte])
            } else if mods.alt {
                // Option acts as Meta: send ESC followed by the unmodified key.
                let c = single?;
                let c = if mods.shift {
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                let mut bytes = vec![0x1b];
                bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                bytes
            } else {
                text.filter(|t| !t.is_empty())?.as_bytes().to_vec()
            }
        }
    };
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(key: &str, text: Option<&str>, mods: Mods) -> Option<Vec<u8>> {
        encode(Key { key, text, mods }, false)
    }

    #[test]
    fn plain_text_uses_typed_text() {
        assert_eq!(press("a", Some("a"), Mods::default()), Some(b"a".to_vec()));
        let shift = Mods {
            shift: true,
            ..Default::default()
        };
        assert_eq!(press("a", Some("A"), shift), Some(b"A".to_vec()));
    }

    #[test]
    fn control_letters() {
        let ctrl = Mods {
            control: true,
            ..Default::default()
        };
        assert_eq!(press("c", None, ctrl), Some(vec![0x03]));
        assert_eq!(press("[", None, ctrl), Some(vec![0x1b]));
    }

    #[test]
    fn alt_prefixes_escape() {
        let alt = Mods {
            alt: true,
            ..Default::default()
        };
        assert_eq!(press("b", Some("∫"), alt), Some(b"\x1bb".to_vec()));
        assert_eq!(press("backspace", None, alt), Some(vec![0x1b, 0x7f]));
    }

    #[test]
    fn arrows_follow_cursor_mode_and_modifiers() {
        let none = Mods::default();
        assert_eq!(press("up", None, none), Some(b"\x1b[A".to_vec()));
        assert_eq!(
            encode(
                Key {
                    key: "up",
                    text: None,
                    mods: none
                },
                true
            ),
            Some(b"\x1bOA".to_vec())
        );
        let ctrl = Mods {
            control: true,
            ..Default::default()
        };
        assert_eq!(press("right", None, ctrl), Some(b"\x1b[1;5C".to_vec()));
    }

    #[test]
    fn platform_shortcuts_are_not_consumed() {
        let cmd = Mods {
            platform: true,
            ..Default::default()
        };
        assert_eq!(press("c", Some("c"), cmd), None);
    }
}
