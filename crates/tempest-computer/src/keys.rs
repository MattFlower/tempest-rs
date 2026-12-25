//! Which keys an agent may press in an app.
//!
//! A key goes to the app alone, but every app passes some on: the Apple
//! menu's shortcuts lock the screen (⌃⌘Q) and log the user out (⇧⌘Q)
//! whichever app gets them. So what is not known to stay in the app is
//! refused.

const NAMED: &[&str] = &[
    "return", "tab", "escape", "space", "delete", "up", "down", "left", "right", "home", "end",
    "pageup", "pagedown",
];
const MODIFIERS: &[&str] = &["cmd", "shift", "option", "ctrl"];

pub fn allowed(key: &str, modifiers: &[String]) -> Result<(), String> {
    let one = {
        let mut letters = key.chars();
        letters.next().filter(|c| c.is_ascii_alphanumeric() && letters.next().is_none())
    };
    let function = key
        .strip_prefix('f')
        .is_some_and(|n| matches!(n.parse::<u8>(), Ok(1..=12)) && !n.starts_with(['0', '+']));
    if one.is_none() && !function && !NAMED.contains(&key) {
        return Err(format!("'{key}' is not a key that can be pressed"));
    }
    if let Some(other) = modifiers.iter().find(|name| !MODIFIERS.contains(&name.as_str())) {
        return Err(format!("'{other}' is not a modifier"));
    }
    let held = |name: &str| modifiers.iter().any(|held| held == name);
    let (cmd, shift, option, ctrl) = (held("cmd"), held("shift"), held("option"), held("ctrl"));
    let letter = one.is_some_and(|c| c.is_ascii_alphabetic());
    let digit = one.is_some_and(|c| c.is_ascii_digit());
    let is = |name: &str| key.eq_ignore_ascii_case(name);
    let the_macs = (ctrl && (cmd || option || !letter))
        || (function && !modifiers.is_empty())
        || (["tab", "escape", "space"].contains(&key) && (cmd || option))
        || (digit && cmd && shift)
        || (cmd && is("q") && (shift || option))
        || (cmd && option && is("d"));
    if the_macs {
        return Err("That shortcut is the Mac's, not the app's, and is not pressed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn may(chord: &str) -> bool {
        let mut parts: Vec<String> = chord.split('-').map(str::to_owned).collect();
        let key = parts.pop().unwrap();
        allowed(&key, &parts).is_ok()
    }

    #[test]
    fn keys_of_the_app_are_pressed() {
        for chord in [
            "a",
            "Z",
            "7",
            "return",
            "escape",
            "f5",
            "shift-tab",
            "cmd-c",
            "cmd-shift-z",
            "cmd-1",
            "cmd-left",
            "option-right",
            "cmd-option-f",
            "ctrl-a",
            "cmd-q",
            "cmd-w",
        ] {
            assert!(may(chord), "{chord}");
        }
    }

    #[test]
    fn keys_of_the_mac_are_not() {
        for chord in [
            // Lock, log out (with and without asking), force quit.
            "ctrl-cmd-q",
            "cmd-ctrl-Q",
            "cmd-shift-q",
            "cmd-option-shift-q",
            "cmd-option-escape",
            // Other apps, Spotlight, spaces, pictures of the screen, the menu bar.
            "cmd-tab",
            "cmd-shift-tab",
            "cmd-space",
            "option-space",
            "ctrl-space",
            "ctrl-left",
            "ctrl-up",
            "ctrl-1",
            "cmd-shift-3",
            "cmd-shift-5",
            "ctrl-f2",
            "cmd-f5",
            "cmd-option-d",
        ] {
            assert!(!may(chord), "{chord}");
        }
        // Nor by another name.
        for chord in ["command-ctrl-q", "control-cmd-q", "fn-a", "cmd+q", "power", "f13", "f+2", ""]
        {
            assert!(!may(chord), "{chord}");
        }
    }
}
