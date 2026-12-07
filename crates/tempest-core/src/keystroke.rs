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
    let mut parts: Vec<&str> =
        lowered.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
    let key = parts.pop()?;
    if parts.iter().any(|modifier| !MODIFIERS.contains(modifier)) {
        return None;
    }
    let held = |name: &str| parts.contains(&name);
    chord(key, held("cmd"), held("ctrl"), held("alt"), held("shift"))
}

/// Parse a keystroke into its normalized chords. Empty if any chord is invalid.
pub fn parse_keystroke(input: &str) -> Vec<String> {
    input.split_whitespace().map(normalize_chord).collect::<Option<Vec<_>>>().unwrap_or_default()
}

pub fn is_valid_keystroke(input: &str) -> bool {
    !parse_keystroke(input).is_empty()
}

/// How a chord is shown: with macOS's glyphs (`⌘⇧P`), or spelled out as
/// Linux shows shortcuts (`Ctrl+Shift+P`). There `cmd` is Ctrl: Tempest
/// reads Ctrl (or Super) as the command key.
fn format_chord(chord: &str, glyphs: bool) -> String {
    let mut parts: Vec<&str> = chord.split('+').collect();
    // "cmd+=" splits cleanly; a trailing empty part cannot occur in normalized chords.
    let key = parts.pop().unwrap_or_default();
    if !glyphs {
        let mut words: Vec<String> = Vec::with_capacity(parts.len() + 1);
        for modifier in parts {
            let word = match modifier {
                "cmd" | "ctrl" => "Ctrl",
                "alt" => "Alt",
                "shift" => "Shift",
                _ => continue,
            };
            if !words.iter().any(|held| held == word) {
                words.push(word.to_owned());
            }
        }
        words.push(spelled_key(key));
        return words.join("+");
    }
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

/// A key's name as Linux spells it in a shortcut: `Enter`, `Left`, `P`.
fn spelled_key(key: &str) -> String {
    match key {
        "escape" => "Esc".to_owned(),
        "pageup" => "PgUp".to_owned(),
        "pagedown" => "PgDn".to_owned(),
        other if other.chars().count() == 1 => other.to_uppercase(),
        other => {
            let mut chars = other.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    }
}

/// A display form: with ⌘⇧⌥⌃ glyphs on macOS, spelled out elsewhere
/// (`Ctrl+Shift+P`); chords separated by a space.
pub fn format_keystroke(keystroke: &str) -> String {
    format_keystroke_with(keystroke, cfg!(target_os = "macos"))
}

fn format_keystroke_with(keystroke: &str, glyphs: bool) -> String {
    parse_keystroke(keystroke)
        .iter()
        .map(|chord| format_chord(chord, glyphs))
        .collect::<Vec<_>>()
        .join(" ")
}

const GLYPH_MODIFIERS: [char; 4] = ['⌘', '⌃', '⌥', '⇧'];

/// Rewrite the macOS shortcuts written into a label (`Copy ⌘C`, `⌘⌥⇧U`,
/// `⌘⏎ to save`, `⌘-click to open`) as Linux spells them (`Ctrl+C`,
/// `Ctrl+Alt+Shift+U`, `Ctrl+Enter`, `Ctrl-click`). Everything else in
/// the text is left as it is.
pub fn spell_out_shortcuts(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if !GLYPH_MODIFIERS.contains(&c) {
            out.push(c);
            continue;
        }
        let mut words: Vec<&str> = Vec::new();
        let mut held = Some(c);
        while let Some(modifier) = held {
            let word = match modifier {
                '⌘' | '⌃' => "Ctrl",
                '⌥' => "Alt",
                _ => "Shift",
            };
            if !words.contains(&word) {
                words.push(word);
            }
            held = chars.next_if(|next| GLYPH_MODIFIERS.contains(next));
        }
        out.push_str(&words.join("+"));
        // "⌘-click" stays a word joined by its dash; "⌥Click" gains a plus.
        match chars.peek() {
            Some('-') | None => continue,
            Some(next) if next.is_whitespace() => continue,
            _ => {}
        }
        let key = chars.next().unwrap_or_default();
        out.push('+');
        match key {
            '⏎' => out.push_str("Enter"),
            '⌫' => out.push_str("Backspace"),
            '⇥' => out.push_str("Tab"),
            '␣' => out.push_str("Space"),
            '←' => out.push_str("Left"),
            '→' => out.push_str("Right"),
            '↑' => out.push_str("Up"),
            '↓' => out.push_str("Down"),
            other => out.extend(other.to_uppercase()),
        }
    }
    out
}

/// A label with shortcuts in it, for this system: as written on macOS,
/// spelled out ([`spell_out_shortcuts`]) elsewhere. Labels are few and
/// fixed, so each one spelled out is kept for the life of the process.
pub fn shortcut_label(text: &'static str) -> &'static str {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    if cfg!(target_os = "macos") || !text.contains(GLYPH_MODIFIERS) {
        return text;
    }
    static SPELLED: OnceLock<Mutex<HashMap<&'static str, &'static str>>> = OnceLock::new();
    let mut spelled =
        SPELLED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    spelled.entry(text).or_insert_with(|| Box::leak(spell_out_shortcuts(text).into_boxed_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_modifier_order_case_and_duplicates() {
        assert_eq!(parse_keystroke("Shift+CMD+P"), ["cmd+shift+p"]);
        assert_eq!(parse_keystroke("alt+ctrl+cmd+shift+f12"), ["cmd+ctrl+alt+shift+f12"]);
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
        assert_eq!(chord("p", true, false, false, true).as_deref(), Some("cmd+shift+p"));
        assert_eq!(chord("left", true, false, true, false).as_deref(), Some("cmd+alt+left"));
        assert_eq!(chord("a", false, false, false, false).as_deref(), Some("a"));
        assert_eq!(chord("shift", true, false, false, false), None);
    }

    #[test]
    fn formats_spelled_out_off_macos() {
        let spelled = |keys| format_keystroke_with(keys, false);
        assert_eq!(spelled("cmd+shift+p"), "Ctrl+Shift+P");
        assert_eq!(spelled("cmd+k cmd+s"), "Ctrl+K Ctrl+S");
        assert_eq!(spelled("cmd+alt+left"), "Ctrl+Alt+Left");
        assert_eq!(spelled("cmd+shift+enter"), "Ctrl+Shift+Enter");
        assert_eq!(spelled("ctrl+shift+space"), "Ctrl+Shift+Space");
        assert_eq!(spelled("cmd+ctrl+a"), "Ctrl+A");
        assert_eq!(spelled("shift+f12"), "Shift+F12");
        assert_eq!(spelled("cmd+,"), "Ctrl+,");
        assert_eq!(spelled("cmd+]"), "Ctrl+]");
    }

    #[test]
    fn shortcuts_in_labels_are_spelled_out() {
        assert_eq!(spell_out_shortcuts("⌘C"), "Ctrl+C");
        assert_eq!(spell_out_shortcuts("Worktrees  ⌘1"), "Worktrees  Ctrl+1");
        assert_eq!(spell_out_shortcuts("Settings  ⌘,"), "Settings  Ctrl+,");
        assert_eq!(
            spell_out_shortcuts("Unstage Selected Lines (⌘⌥⇧U)"),
            "Unstage Selected Lines (Ctrl+Alt+Shift+U)"
        );
        assert_eq!(spell_out_shortcuts("Discard Hunk (⌘⌥⌫)"), "Discard Hunk (Ctrl+Alt+Backspace)");
        assert_eq!(
            spell_out_shortcuts("⌘⏎ to save · Esc to cancel"),
            "Ctrl+Enter to save · Esc to cancel"
        );
        assert_eq!(
            spell_out_shortcuts("⌘-click to open in your browser"),
            "Ctrl-click to open in your browser"
        );
        assert_eq!(spell_out_shortcuts("⌘Click"), "Ctrl+Click");
        assert_eq!(spell_out_shortcuts("⌥Click"), "Alt+Click");
        assert_eq!(spell_out_shortcuts("Pick (⌘⇧E)"), "Pick (Ctrl+Shift+E)");
        assert_eq!(spell_out_shortcuts("no shortcut here"), "no shortcut here");
        if !cfg!(target_os = "macos") {
            assert_eq!(shortcut_label("Find (⌘F)"), "Find (Ctrl+F)");
            assert!(std::ptr::eq(shortcut_label("Find (⌘F)"), shortcut_label("Find (⌘F)")));
        }
        assert_eq!(shortcut_label("plain"), "plain");
    }

    #[test]
    fn formats_with_glyphs() {
        let format_keystroke = |keys| format_keystroke_with(keys, true);
        assert_eq!(format_keystroke("cmd+shift+p"), "⌘⇧P");
        assert_eq!(format_keystroke("cmd+k cmd+s"), "⌘K ⌘S");
        assert_eq!(format_keystroke("cmd+alt+left"), "⌘⌥←");
        assert_eq!(format_keystroke("cmd+shift+enter"), "⌘⇧⏎");
        assert_eq!(format_keystroke("ctrl+f5"), "⌃F5");
        assert_eq!(format_keystroke("cmd+]"), "⌘]");
        assert_eq!(format_keystroke("nonsense+q"), "");
    }
}
