//! Which apps agents may drive, and what the driver is told of it.

/// The driver's tools Tempest itself calls; it refuses all others.
const DRIVER_TOOLS: &str =
    "list_windows, get_window_state, click, type_text, press_key, scroll, check_permissions";

/// Apps that are never driven, approved or not: with one of these an agent
/// would be out of its sandbox, or could approve things for itself. One
/// ending in a dot stands for all that begin so.
const NEVER: &[&str] = &[
    // Tempest and its terminals.
    "com.tempest.app",
    "com.tempest.app.",
    "dev.herdr.",
    // Terminals, and editors with one inside.
    "com.apple.terminal",
    "com.googlecode.iterm2",
    "com.mitchellh.ghostty",
    "net.kovidgoyal.kitty",
    "org.alacritty",
    "com.github.wez.wezterm",
    "co.zeit.hyper",
    "dev.warp.",
    "dev.zed.",
    "com.microsoft.vscode",
    "com.microsoft.vscodeinsiders",
    "com.todesktop.230313mzl4w4u92",
    "com.apple.dt.xcode",
    "com.jetbrains.",
    // What runs scripts or opens anything.
    "com.apple.finder",
    "com.apple.scripteditor2",
    "com.apple.automator",
    "com.apple.shortcuts",
    // Settings and secrets.
    "com.apple.systempreferences",
    "com.apple.keychainaccess",
    "com.apple.passwords",
    "com.1password.",
    "com.agilebits.",
    "com.bitwarden.",
];

/// Whether the user can approve this app at all, and why not.
pub fn approvable(app: &str) -> Result<(), String> {
    // Also what keeps the manifest from being written by the list.
    if !app.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        || !app.contains('.')
    {
        return Err(format!("'{app}' is not a bundle identifier"));
    }
    if never(app) {
        return Err(format!("{app} can never be driven by agents"));
    }
    Ok(())
}

/// The apps the user approved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Approved(Vec<String>);

impl Approved {
    /// Those of `apps` that can be approved. The settings file may name
    /// others, from an older Tempest or by hand.
    pub fn of<T: AsRef<str>>(apps: &[T]) -> Approved {
        let mut approved = Approved::default();
        for app in apps.iter().map(AsRef::as_ref) {
            if approvable(app).is_ok() && approved.find(app).is_none() {
                approved.0.push(app.to_owned());
            }
        }
        approved
    }

    pub fn apps(&self) -> &[String] {
        &self.0
    }

    /// The approved app of this name, as it was approved.
    pub fn find(&self, app: &str) -> Option<&str> {
        self.0.iter().find(|known| known.eq_ignore_ascii_case(app)).map(String::as_str)
    }

    /// The driver's own ceiling: only these tools, on only these apps. It
    /// holds even if something is wrong on Tempest's side.
    pub fn manifest(&self) -> String {
        let mut text =
            format!("version: 3\nallow:\n  tools: [{DRIVER_TOOLS}]\nresources:\n  apps:\n");
        for app in &self.0 {
            text.push_str(&format!("    - bundle_id: \"{app}\"\n      launch: false\n"));
        }
        text
    }
}

fn never(app: &str) -> bool {
    let app = app.to_ascii_lowercase();
    NEVER.iter().any(|no| if no.ends_with('.') { app.starts_with(no) } else { app == *no })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approves_what_is_named_and_nothing_else() {
        let approved =
            Approved::of(&["com.apple.TextEdit", "org.example.App", "com.apple.textedit"]);
        assert_eq!(approved.apps(), ["com.apple.TextEdit", "org.example.App"]);
        assert_eq!(approved.find("COM.apple.textedit"), Some("com.apple.TextEdit"));
        assert_eq!(approved.find("com.apple.Text"), None);
    }

    #[test]
    fn some_apps_can_never_be_approved() {
        for app in [
            "com.tempest.app",
            "com.tempest.app.dev",
            "com.apple.Terminal",
            "dev.warp.Warp-Stable",
            "com.apple.systempreferences",
            "com.apple.finder",
        ] {
            assert!(approvable(app).is_err(), "{app}");
            assert_eq!(Approved::of(&["com.apple.TextEdit", app]).apps(), ["com.apple.TextEdit"]);
        }
        // Only what the list means: this one is another app.
        assert!(approvable("com.tempest.application").is_ok());
    }

    #[test]
    fn a_list_cannot_write_the_manifest() {
        for app in ["", " ", "TextEdit", "a.b\"\n  tools: [kill_app]", "a.b: x", "*.*"] {
            assert!(approvable(app).is_err(), "{app:?}");
            assert!(Approved::of(&[app]).apps().is_empty(), "{app:?}");
        }
        let manifest = Approved::of(&["a.b"]).manifest();
        assert!(manifest.contains("- bundle_id: \"a.b\"\n      launch: false\n"));
        for tool in ["launch_app", "kill_app", "run_script", "clipboard_read", "browser_cdp"] {
            assert!(!manifest.contains(tool), "{tool}");
        }
    }
}
