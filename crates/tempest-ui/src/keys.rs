//! The command key. On macOS it is ⌘. On Linux it is Ctrl, as Linux
//! programs have it, or Super where the window manager lets that key
//! through; shortcuts are still written `cmd+…` in the settings, so one
//! keymap serves both.
//!
//! Ctrl is also how a terminal program, or Vim in the editor, is given a
//! control character (Ctrl+C, Ctrl+R, Ctrl+W). Where one of those has the
//! keyboard, Ctrl with a letter stays theirs ([`is_control_character`]),
//! and the terminal's own Copy, Paste and Find are Ctrl+Shift+C, V and F.

use gpui_kit::{Keystroke, Modifiers};

/// Whether the command key is held: ⌘ on macOS; Ctrl or Super elsewhere.
pub fn command_held(modifiers: &Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.platform
    } else {
        modifiers.platform || modifiers.control
    }
}

/// Whether this is Ctrl with a letter (or `[`, `\`, `]`, `/`, Space) and
/// nothing else held: a control character for a terminal program or Vim.
pub fn is_control_character(keystroke: &Keystroke) -> bool {
    let modifiers = keystroke.modifiers;
    if !modifiers.control || modifiers.alt || modifiers.shift || modifiers.platform {
        return false;
    }
    let key = keystroke.key.as_str();
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => c.is_ascii_alphabetic() || matches!(c, '[' | '\\' | ']' | '/'),
        _ => key == "space",
    }
}

/// Whether this is one of the terminal's own Copy, Paste and Find keys:
/// ⌘C, ⌘V and ⌘F on macOS; Ctrl+Shift+C, V and F elsewhere, as in Linux
/// terminals, since Ctrl with a letter is the program's.
pub fn terminal_command(keystroke: &Keystroke) -> Option<TerminalCommand> {
    let modifiers = keystroke.modifiers;
    let held = if cfg!(target_os = "macos") {
        modifiers.platform && !modifiers.control
    } else {
        modifiers.platform || (modifiers.control && modifiers.shift)
    };
    if !held || modifiers.alt {
        return None;
    }
    match keystroke.key.to_ascii_lowercase().as_str() {
        "c" => Some(TerminalCommand::Copy),
        "v" => Some(TerminalCommand::Paste),
        "f" => Some(TerminalCommand::Find),
        _ => None,
    }
}

/// The terminal's own keys ([`terminal_command`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalCommand {
    Copy,
    Paste,
    Find,
}

/// How the terminal's Copy, Paste and Find keys are shown in its menu.
pub fn terminal_command_label(command: TerminalCommand) -> &'static str {
    match (cfg!(target_os = "macos"), command) {
        (true, TerminalCommand::Copy) => "⌘C",
        (true, TerminalCommand::Paste) => "⌘V",
        (true, TerminalCommand::Find) => "⌘F",
        (false, TerminalCommand::Copy) => "Ctrl+Shift+C",
        (false, TerminalCommand::Paste) => "Ctrl+Shift+V",
        (false, TerminalCommand::Find) => "Ctrl+Shift+F",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(text: &'static str) -> Keystroke {
        Keystroke::parse(text).unwrap()
    }

    #[test]
    fn control_characters_are_ctrl_with_a_letter_alone() {
        for text in ["ctrl-c", "ctrl-r", "ctrl-w", "ctrl-[", "ctrl-space"] {
            assert!(is_control_character(&press(text)), "{text}");
        }
        for text in ["ctrl-shift-c", "ctrl-alt-c", "ctrl-1", "ctrl-enter", "c", "cmd-c"] {
            assert!(!is_control_character(&press(text)), "{text}");
        }
    }

    #[test]
    fn the_command_key_is_ctrl_off_macos() {
        let ctrl = press("ctrl-t").modifiers;
        let cmd = press("cmd-t").modifiers;
        assert!(command_held(&cmd));
        assert_eq!(command_held(&ctrl), !cfg!(target_os = "macos"));
    }

    #[test]
    fn the_terminals_copy_paste_and_find() {
        if cfg!(target_os = "macos") {
            assert_eq!(terminal_command(&press("cmd-c")), Some(TerminalCommand::Copy));
            assert_eq!(terminal_command(&press("ctrl-c")), None);
        } else {
            assert_eq!(terminal_command(&press("ctrl-shift-c")), Some(TerminalCommand::Copy));
            assert_eq!(terminal_command(&press("ctrl-shift-v")), Some(TerminalCommand::Paste));
            assert_eq!(terminal_command(&press("ctrl-shift-f")), Some(TerminalCommand::Find));
            assert_eq!(terminal_command(&press("ctrl-c")), None);
        }
        assert_eq!(terminal_command(&press("cmd-alt-c")), None);
    }
}
