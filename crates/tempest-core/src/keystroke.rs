//! Keystroke strings: parsing, normalizing and display.
//!
//! Normalized form:
//! - one chord: `cmd+shift+p`, `cmd+]`, `cmd+shift+enter`
//! - a sequence: `cmd+k cmd+s` (chords separated by spaces)
//! - modifiers in the order cmd, ctrl, alt, shift
//! - keys are lowercase letters, digits, or names such as `enter` and `left`

const MODIFIERS: [&str; 4] = ["cmd", "ctrl", "alt", "shift"];

const NAMED_KEYS: [&str; 25] = [
    "enter",
    "escape",
    "tab",
    "space",
    "backspace",
    "delete",
    "left",
    "right",
    "up",
    "down",
    "home",
    "end",
    "pageup",
    "pagedown",
    "-",
    "=",
    "[",
    "]",
    "\\",
    ";",
    "'",
    ",",
    ".",
    "/",
    "`",
];

/// Whether `key` can end a chord.
pub fn is_valid_key(key: &str) -> bool {
    if NAMED_KEYS.contains(&key) {
        return true;
    }
    let mut chars = key.chars();
    match (chars.next(), chars.as_str()) {
        (Some(c), "") => c.is_ascii_lowercase() || c.is_ascii_digit(),
        (Some('f'), number) => {
            number.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)) && !number.starts_with('0')
        }
        _ => false,
    }
}

/// Build a normalized chord from a key and the modifiers held.
pub fn chord(key: &str, cmd: bool, ctrl: bool, alt: bool, shift: bool) -> Option<String> {
    if !is_valid_key(key) {
        return None;
    }
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    for (held, name) in [cmd, ctrl, alt, shift].into_iter().zip(MODIFIERS) {
        if held {
            parts.push(name);
        }
    }
    parts.push(key);
    Some(parts.join("+"))
}

fn normalize_chord(text: &str) -> Option<String> {
    let lowered = text.trim().to_lowercase();
    // A chord may end in "+" only if the key itself were "+", which is not a key.
    let mut parts: Vec<&str> = lowered
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let key = parts.pop()?;
    if parts.iter().any(|modifier| !MODIFIERS.contains(modifier)) {
        return None;
    }
    let held = |name: &str| parts.contains(&name);
    chord(key, held("cmd"), held("ctrl"), held("alt"), held("shift"))
}

/// Parse a keystroke into its normalized chords. Empty if any chord is invalid.
pub fn parse_keystroke(input: &str) -> Vec<String> {
    input
        .split_whitespace()
        .map(normalize_chord)
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

pub fn is_valid_keystroke(input: &str) -> bool {
    !parse_keystroke(input).is_empty()
}

fn format_chord(chord: &str) -> String {
    let mut parts: Vec<&str> = chord.split('+').collect();
    // "cmd+=" splits cleanly; a trailing empty part cannot occur in normalized chords.
    let key = parts.pop().unwrap_or_default();
    let mut out = String::new();
    for modifier in parts {
        out.push_str(match modifier {
            "cmd" => "⌘",
            "ctrl" => "⌃",
            "alt" => "⌥",
            "shift" => "⇧",
            _ => "",
        });
    }
    match key {
        "enter" => out.push('⏎'),
        "escape" => out.push_str("esc"),
        "space" => out.push('␣'),
        "tab" => out.push('⇥'),
        "backspace" => out.push('⌫'),
        "delete" => out.push_str("del"),
        "left" => out.push('←'),
        "right" => out.push('→'),
        "up" => out.push('↑'),
        "down" => out.push('↓'),
        "pageup" => out.push_str("pgup"),
        "pagedown" => out.push_str("pgdn"),
        "home" | "end" => out.push_str(key),
        other => out.push_str(&other.to_uppercase()),
    }
    out
}

/// A display form with ⌘⇧⌥⌃ glyphs, chords separated by a space.
pub fn format_keystroke(keystroke: &str) -> String {
    parse_keystroke(keystroke)
        .iter()
        .map(|chord| format_chord(chord))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_modifier_order_case_and_duplicates() {
        assert_eq!(parse_keystroke("Shift+CMD+P"), ["cmd+shift+p"]);
        assert_eq!(
            parse_keystroke("alt+ctrl+cmd+shift+f12"),
            ["cmd+ctrl+alt+shift+f12"]
        );
        assert_eq!(parse_keystroke("cmd+cmd+k"), ["cmd+k"]);
        assert_eq!(parse_keystroke("  cmd+k   cmd+s "), ["cmd+k", "cmd+s"]);
        assert_eq!(parse_keystroke("cmd+]"), ["cmd+]"]);
        assert_eq!(parse_keystroke("cmd+shift+="), ["cmd+shift+="]);
        assert_eq!(parse_keystroke("escape"), ["escape"]);
    }

    #[test]
    fn rejects_unknown_keys_and_modifiers() {
        for bad in [
            "",
            "   ",
            "cmd+",
            "cmd",
            "hyper+p",
            "cmd+f25",
            "cmd+f0",
            "cmd+f01",
            "cmd+pp",
            "cmd+k cmd+nope",
        ] {
            assert!(!is_valid_keystroke(bad), "{bad:?}");
        }
        assert!(is_valid_keystroke("cmd+f24"));
    }

    #[test]
    fn builds_chords_from_held_modifiers() {
        assert_eq!(
            chord("p", true, false, false, true).as_deref(),
            Some("cmd+shift+p")
        );
        assert_eq!(
            chord("left", true, false, true, false).as_deref(),
            Some("cmd+alt+left")
        );
        assert_eq!(chord("a", false, false, false, false).as_deref(), Some("a"));
        assert_eq!(chord("shift", true, false, false, false), None);
    }

    #[test]
    fn formats_with_glyphs() {
        assert_eq!(format_keystroke("cmd+shift+p"), "⌘⇧P");
        assert_eq!(format_keystroke("cmd+k cmd+s"), "⌘K ⌘S");
        assert_eq!(format_keystroke("cmd+alt+left"), "⌘⌥←");
        assert_eq!(format_keystroke("cmd+shift+enter"), "⌘⇧⏎");
        assert_eq!(format_keystroke("ctrl+f5"), "⌃F5");
        assert_eq!(format_keystroke("cmd+]"), "⌘]");
        assert_eq!(format_keystroke("nonsense+q"), "");
    }
}
