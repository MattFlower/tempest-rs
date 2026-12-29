//! The command registry: every command's id, label, category and default
//! keybinding, plus the lookup from keystrokes to commands with the user's
//! overrides applied. Running a command is the application's job.
//!
//! Ids match tempest2, because they are the keys of `keybindings` in
//! `config.json`.

use std::collections::{BTreeMap, HashMap};

use crate::keystroke::parse_keystroke;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandCategory {
    Palette,
    Tabs,
    Panes,
    Editor,
    View,
    Worktree,
    Repo,
    Claude,
    Github,
    App,
    Help,
}

impl CommandCategory {
    /// Every category, in the order the keymap reference lists them.
    pub const ALL: [CommandCategory; 11] = [
        CommandCategory::Palette,
        CommandCategory::Tabs,
        CommandCategory::Panes,
        CommandCategory::Editor,
        CommandCategory::View,
        CommandCategory::Worktree,
        CommandCategory::Repo,
        CommandCategory::Claude,
        CommandCategory::Github,
        CommandCategory::App,
        CommandCategory::Help,
    ];

    /// The heading a category is listed under.
    pub fn title(self) -> &'static str {
        match self {
            CommandCategory::Palette => "Palette",
            CommandCategory::Tabs => "Tabs",
            CommandCategory::Panes => "Panes",
            CommandCategory::Editor => "Editor",
            CommandCategory::View => "View",
            CommandCategory::Worktree => "Worktree",
            CommandCategory::Repo => "Repository",
            CommandCategory::Claude => "Claude",
            CommandCategory::Github => "GitHub",
            CommandCategory::App => "App",
            CommandCategory::Help => "Help",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub id: &'static str,
    pub label: &'static str,
    pub category: CommandCategory,
    pub default_keybinding: Option<&'static str>,
    /// The palette can open this in a new pane to the left or right.
    pub can_open_as_pane: bool,
}

const fn command(
    id: &'static str,
    label: &'static str,
    category: CommandCategory,
    default_keybinding: Option<&'static str>,
    can_open_as_pane: bool,
) -> Command {
    Command { id, label, category, default_keybinding, can_open_as_pane }
}

use CommandCategory::*;

/// Every command, in palette order. tempest2's "Toggle Progress View" and
/// "Toggle Developer Tools" are absent: the first feature is dropped and the
/// second has nothing to inspect.
pub const COMMANDS: &[Command] = &[
    command("palette.toggle", "Show Command Palette", Palette, Some("cmd+shift+p"), false),
    command("palette.files", "Go to File", Palette, Some("cmd+p"), false),
    command("palette.worktrees", "Search Worktrees", Palette, None, false),
    command("find-in-files", "Find in Files", Palette, Some("cmd+shift+f"), false),
    command("replace-in-files", "Replace in Files", Palette, Some("cmd+alt+f"), false),
    command("palette.recent-files", "Open Recent File", Palette, Some("cmd+e"), false),
    // Palette-only in tempest2; listed here so they can be found and bound.
    command("open-with-neovim", "Open with Neovim", Palette, None, false),
    // The id keeps tempest2's name for the built-in editor.
    command("open-with-monaco", "Open with Built-in Editor", Palette, None, false),
    command("new-claude", "Claude", Tabs, Some("cmd+t"), true),
    command("new-claude-omlx", "Claude (oMLX)", Tabs, None, true),
    command("new-pi", "Pi", Tabs, None, true),
    command("new-pi-omlx", "Pi (oMLX)", Tabs, None, true),
    command("new-codex", "Codex", Tabs, None, true),
    command("new-codex-omlx", "Codex (oMLX)", Tabs, None, true),
    command("new-antigravity", "Antigravity", Tabs, None, true),
    command("new-vibe", "Mistral Vibe", Tabs, None, true),
    command("new-vibe-omlx", "Mistral Vibe (oMLX)", Tabs, None, true),
    command("new-shell", "New Shell Tab", Tabs, Some("cmd+enter"), true),
    command("new-browser", "Browser", Tabs, Some("cmd+shift+b"), true),
    command("history", "Chat History", Tabs, Some("cmd+shift+h"), true),
    // tempest2's Code Review tab. PR Review is not a tab here: the app
    // takes this id to show the view, and leaves it out of the palette.
    command("pr-dashboard", "Show PR Review", View, None, false),
    command("close-tab", "Close Tab", Tabs, Some("cmd+w"), false),
    command("tab.move-to-new-window", "Move Tab to New Window", Tabs, None, false),
    command("window.new", "New Window", App, Some("cmd+shift+n"), false),
    command("window.close", "Close Window", App, Some("cmd+shift+w"), false),
    command("split-pane", "Split Pane", Panes, Some("cmd+d"), false),
    command("focus-next", "Focus Next Pane", Panes, Some("cmd+]"), false),
    command("focus-prev", "Focus Previous Pane", Panes, Some("cmd+["), false),
    command("focus-left", "Focus Pane Left", Panes, Some("cmd+alt+left"), false),
    command("focus-right", "Focus Pane Right", Panes, Some("cmd+alt+right"), false),
    command("toggle-maximize", "Toggle Maximize Pane", Panes, Some("cmd+shift+enter"), false),
    command("reset-ratios", "Reset Pane Sizes", Panes, Some("cmd+shift+="), false),
    // Editor language and formatting commands; active only when a built-in
    // editor has the keyboard. tempest2 left these to Monaco.
    command("editor.find-references", "Find References", Editor, Some("shift+f12"), false),
    command("editor.rename", "Rename Symbol", Editor, Some("f2"), false),
    command("editor.go-to-symbol", "Go to Symbol", Editor, Some("cmd+shift+o"), false),
    command("editor.signature-help", "Signature Help", Editor, Some("ctrl+shift+space"), false),
    command("editor.format-document", "Format Document", Editor, Some("alt+shift+f"), false),
    command("editor.format-selection", "Format Selection", Editor, Some("cmd+alt+shift+f"), false),
    command("editor.git-annotate", "Toggle Git Annotate", Editor, Some("cmd+alt+g"), false),
    // This id and open-workspace-claude-settings predate the rename from
    // "Workspace" to "Worktree"; kept so custom keybindings survive.
    command("sidebar.workspaces", "Show Worktrees", View, Some("cmd+1"), false),
    command("sidebar.files", "Show Files", View, Some("cmd+2"), false),
    command("session-panel.toggle", "Toggle Session Panel", View, Some("cmd+alt+b"), false),
    command("sidebar.attention", "Show Attention List", View, None, false),
    command(
        "attention.next",
        "Go to Next Agent Needing Attention",
        View,
        Some("cmd+shift+a"),
        false,
    ),
    command("notifications.toggle-silence", "Toggle Silence All Notifications", App, None, false),
    command("pr-auto-review.toggle", "Toggle PR Auto-Review Globally", App, None, false),
    command("ticket-pickup.toggle", "Toggle Automatic Ticket Pickup Globally", App, None, false),
    // The id predates the rename from "Dashboard"; kept so custom keybindings survive.
    command("dashboard-view", "Toggle PR Review View", View, Some("cmd+4"), false),
    // Not in tempest2: triage incoming PRs into straightforward vs needs human review.
    command("pr-triage", "PR Triage", View, None, false),
    command("vcs-view", "Toggle VCS View", View, Some("cmd+5"), false),
    command("vcs.refresh", "Refresh VCS View", View, Some("cmd+r"), false),
    command("vcs.add-comment", "Add Diff Comment", View, Some("cmd+alt+c"), false),
    command("vcs.comments-tray", "Toggle Diff Comments Tray", View, Some("cmd+alt+l"), false),
    command("vcs.send-comments", "Send Diff Comments to Agent", View, Some("cmd+alt+enter"), false),
    command("vcs.stage-hunk", "Stage Hunk", View, Some("cmd+alt+s"), false),
    command("vcs.unstage-hunk", "Unstage Hunk", View, Some("cmd+alt+u"), false),
    command("vcs.discard-hunk", "Discard Hunk", View, Some("cmd+alt+backspace"), false),
    command("vcs.restore-discarded", "Restore Discarded Changes…", View, None, false),
    command("vcs.stage-lines", "Stage Selected Lines", View, Some("cmd+alt+shift+s"), false),
    command("vcs.unstage-lines", "Unstage Selected Lines", View, Some("cmd+alt+shift+u"), false),
    command(
        "vcs.discard-lines",
        "Discard Selected Lines",
        View,
        Some("cmd+alt+shift+backspace"),
        false,
    ),
    command("vcs.next-hunk", "Next Hunk", View, Some("cmd+alt+down"), false),
    command("vcs.prev-hunk", "Previous Hunk", View, Some("cmd+alt+up"), false),
    command("terminal-view", "Terminal View", View, None, false),
    // Not in tempest2: every worktree of a repository, its size and pull request.
    command("worktree-manager", "Worktree Manager", View, None, false),
    // Not in tempest2: run one prompt across several agents side by side.
    command("fan-out.start", "Run with Several Agents…", Worktree, None, false),
    command("fan-out.compare", "Compare Agent Runs", View, None, false),
    // Not in tempest2: two reviewers check the worktree's change before a
    // pull request, and only what needs doing is reported.
    command("change-review.open", "Change Reviews", View, None, false),
    command("change-review.run", "Review Changes", Worktree, None, false),
    command("change-review.show-last", "Show Last Change Review", Worktree, None, false),
    // Not in tempest2: the repository's module policy, its ratchet, the
    // Gardener's candidate queue and the review of its surviving worktrees.
    command("architecture.open", "Architecture", View, None, false),
    command("review-stats.export", "Export Review Statistics", App, None, false),
    // Not in tempest2: every terminal herdr-core keeps, and where each shows.
    command("session-manager", "Session Manager", View, None, false),
    // Rebuilt over macOS launchd so schedules run with Tempest closed.
    command("scheduled-work", "Scheduled Work", View, None, false),
    // tempest2 runs scripts from its workspace toolbar and shows the Run
    // pane from its activity bar; here both are commands.
    command("run-script", "Run Script…", View, None, false),
    command("run-pane.toggle", "Toggle Run Pane", View, None, false),
    // Not in tempest2: pop-out window showing captured process console output.
    command("console-log", "Console Log", View, None, false),
    // The three under "Add repository" at the foot of the sidebar.
    command("add-repo", "Add Repository: Existing Folder…", Repo, None, false),
    command("clone-repo", "Add Repository: Clone from GitHub or URL…", Repo, None, false),
    // Not in tempest2.
    command("create-repo", "Add Repository: Create on GitHub…", Repo, None, false),
    // Not in tempest2: another machine to run terminals and agents on.
    command("add-host", "Add SSH Host…", Repo, None, false),
    command("host.forward-port", "Forward Port from Host…", Worktree, None, false),
    command("worktree.move-to-host", "Move Worktree to Host…", Worktree, None, false),
    command("install-herdr-core", "Install herdr-core…", App, None, false),
    // Not in tempest2, which had no updater.
    command("check-for-updates", "Check for Updates…", App, None, false),
    // Not in tempest2.
    command("about", "About Tempest", App, None, false),
    command("open-plan", "Open Current Plan", Claude, None, true),
    command("claude-cloud", "Claude Cloud Sessions", Claude, None, false),
    command("open-user-claude-settings", "Open User Claude Settings", Claude, None, true),
    command("open-workspace-claude-settings", "Open Worktree Claude Settings", Claude, None, true),
    command("open-repo-in-browser", "Open Repo in Browser", Github, None, true),
    command("view-pr-in-browser", "View PR in Browser", Github, None, true),
    // Not in tempest2, where these were buttons in the Session panel.
    command("pr.create", "Create Pull Request…", Github, None, true),
    command("pr.link", "Link Existing Pull Request…", Github, None, true),
    command("pr.review", "Check Out Pull Request for Review…", Github, None, true),
    command("toggle-sidebar", "Toggle Sidebar", App, None, false),
    // tempest2 opens its Settings from the app menu alone.
    command("open-settings", "Settings…", App, Some("cmd+,"), false),
    command("help.keymap", "Keyboard Shortcuts", Help, None, true),
];

pub fn get_command(id: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.id == id)
}

/// Whether a command acts on the built-in editor and should only take its
/// keybinding while an editor has focus.
pub fn is_editor_command(id: &str) -> bool {
    get_command(id).is_some_and(|command| command.category == CommandCategory::Editor)
}

/// User overrides: command id → keystroke, or `None` to unbind the default.
pub type KeybindingOverrides = BTreeMap<String, Option<String>>;

/// The keystroke a command answers to once overrides are applied.
pub fn effective_keystroke_for<'a>(
    command_id: &str,
    overrides: Option<&'a KeybindingOverrides>,
) -> Option<&'a str> {
    let command = get_command(command_id)?;
    match overrides.and_then(|overrides| overrides.get(command_id)) {
        Some(overridden) => overridden.as_deref(),
        None => command.default_keybinding,
    }
}

/// What a key press means given the bindings and any pending chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    /// Not a binding; let the key through.
    Unbound,
    /// The first chord of a sequence; wait for the second.
    Pending,
    /// Run this command.
    Run(&'static str),
    /// The second chord matched nothing. The key is swallowed all the same.
    Aborted,
}

/// One resolved entry in a [`Keymap`], remembering whether it came from an
/// explicit user override so explicit overrides always beat defaults across
/// global and editor scopes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    id: &'static str,
    overridden: bool,
}

/// Keystroke lookup tables. When a chord is both a binding of its own and
/// the start of a sequence, the sequence wins. Editor commands are kept apart
/// so their keys pass through untouched to terminals and other panes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keymap {
    exact: HashMap<String, Binding>,
    prefix: HashMap<String, HashMap<String, Binding>>,
    editor_exact: HashMap<String, Binding>,
    editor_prefix: HashMap<String, HashMap<String, Binding>>,
    pending: Option<String>,
}

impl Keymap {
    pub fn new(overrides: Option<&KeybindingOverrides>) -> Self {
        Self::new_available(overrides, |_| true)
    }

    /// Build a keymap containing only commands for which `available` returns
    /// `true`, so platform-unavailable commands do not claim or dispatch keys.
    pub fn new_available(
        overrides: Option<&KeybindingOverrides>,
        available: impl Fn(&str) -> bool,
    ) -> Self {
        let mut keymap = Keymap::default();
        for command in COMMANDS {
            if !available(command.id) {
                continue;
            }
            let overridden = overrides.is_some_and(|overrides| overrides.contains_key(command.id));
            let Some(stroke) = effective_keystroke_for(command.id, overrides) else {
                continue;
            };
            let binding = Binding { id: command.id, overridden };
            let (exact, prefix) = if command.category == CommandCategory::Editor {
                (&mut keymap.editor_exact, &mut keymap.editor_prefix)
            } else {
                (&mut keymap.exact, &mut keymap.prefix)
            };
            // Later commands win a shared keystroke. Sequences longer than
            // two chords are not supported.
            match parse_keystroke(stroke).as_slice() {
                [only] => {
                    exact.insert(only.clone(), binding);
                }
                [first, second] => {
                    prefix.entry(first.clone()).or_default().insert(second.clone(), binding);
                }
                _ => {}
            }
        }
        keymap
    }

    /// Pick between an editor binding and a global binding when inside an
    /// editor: an explicit user override always beats a default; on a tie,
    /// the editor binding wins.
    fn pick(editor: Option<Binding>, global: Option<Binding>) -> Option<&'static str> {
        match (editor, global) {
            (Some(ed), Some(gl)) => {
                if gl.overridden && !ed.overridden {
                    Some(gl.id)
                } else {
                    Some(ed.id)
                }
            }
            (Some(ed), None) => Some(ed.id),
            (None, Some(gl)) => Some(gl.id),
            (None, None) => None,
        }
    }

    /// The first chord waiting for its second, if any.
    pub fn pending(&self) -> Option<&str> {
        self.pending.as_deref()
    }

    /// Forget a pending chord, as when its timeout passes.
    pub fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// Feed one normalized chord with every command eligible (including
    /// editor commands).
    pub fn press(&mut self, chord: &str) -> KeyOutcome {
        self.press_in(chord, true)
    }

    /// Feed one normalized chord. Editor commands match only when `in_editor`
    /// is true; otherwise their keys (and prefixes) pass through unbound.
    pub fn press_in(&mut self, chord: &str, in_editor: bool) -> KeyOutcome {
        if let Some(first) = self.pending.take() {
            let global_seconds = self.prefix.get(&first);
            let editor_seconds = in_editor.then(|| self.editor_prefix.get(&first)).flatten();
            if global_seconds.is_none() && editor_seconds.is_none() {
                // Focus left the editor while an editor-only prefix was
                // pending; drop it and handle this chord normally.
            } else {
                let chosen = Self::pick(
                    editor_seconds.and_then(|s| s.get(chord)).copied(),
                    global_seconds.and_then(|s| s.get(chord)).copied(),
                );
                return match chosen {
                    Some(id) => KeyOutcome::Run(id),
                    None => KeyOutcome::Aborted,
                };
            }
        }
        // An explicit global override on a single chord takes precedence over
        // an editor-only default prefix on that same chord.
        let global_prefix = self.prefix.contains_key(chord);
        let editor_prefix = in_editor
            && self.editor_prefix.get(chord).is_some_and(|seconds| {
                let any_overridden = seconds.values().any(|b| b.overridden);
                let blocked_by_global_override =
                    self.exact.get(chord).is_some_and(|b| b.overridden && !any_overridden);
                !blocked_by_global_override
            });
        if global_prefix || editor_prefix {
            self.pending = Some(chord.to_owned());
            return KeyOutcome::Pending;
        }
        let chosen = if in_editor {
            Self::pick(self.editor_exact.get(chord).copied(), self.exact.get(chord).copied())
        } else {
            self.exact.get(chord).map(|b| b.id)
        };
        match chosen {
            Some(id) => KeyOutcome::Run(id),
            None => KeyOutcome::Unbound,
        }
    }
}

/// How long a first chord waits for its second.
pub const CHORD_TIMEOUT_MS: u64 = 1200;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keystroke::is_valid_keystroke;

    fn overrides(entries: &[(&str, Option<&str>)]) -> KeybindingOverrides {
        entries.iter().map(|(id, stroke)| (id.to_string(), stroke.map(str::to_owned))).collect()
    }

    #[test]
    fn the_registry_is_well_formed() {
        let mut ids = std::collections::HashSet::new();
        let mut strokes = std::collections::HashMap::new();
        for command in COMMANDS {
            assert!(ids.insert(command.id), "duplicate id {}", command.id);
            if let Some(stroke) = command.default_keybinding {
                assert!(is_valid_keystroke(stroke), "{} has an invalid default", command.id);
                assert_eq!(strokes.insert(stroke, command.id), None, "{stroke} is bound twice");
            }
        }
        assert_eq!(get_command("split-pane").unwrap().label, "Split Pane");
        assert!(get_command("toggle-progress-view").is_none());
    }

    #[test]
    fn defaults_dispatch() {
        let mut keymap = Keymap::new(None);
        assert_eq!(keymap.press("cmd+d"), KeyOutcome::Run("split-pane"));
        assert_eq!(keymap.press("cmd+shift+="), KeyOutcome::Run("reset-ratios"));
        assert_eq!(keymap.press("cmd+z"), KeyOutcome::Unbound);
        assert_eq!(keymap.press("a"), KeyOutcome::Unbound);
    }

    #[test]
    fn overrides_rebind_and_unbind() {
        let overrides = overrides(&[
            ("split-pane", Some("Cmd+Shift+D")),
            ("close-tab", None),
            ("new-pi", Some("cmd+alt+p")),
            ("not-a-command", Some("cmd+9")),
            ("history", Some("not a keystroke")),
        ]);
        let mut keymap = Keymap::new(Some(&overrides));
        assert_eq!(keymap.press("cmd+d"), KeyOutcome::Unbound);
        assert_eq!(keymap.press("cmd+shift+d"), KeyOutcome::Run("split-pane"));
        assert_eq!(keymap.press("cmd+w"), KeyOutcome::Unbound);
        assert_eq!(keymap.press("cmd+alt+p"), KeyOutcome::Run("new-pi"));
        assert_eq!(keymap.press("cmd+9"), KeyOutcome::Unbound);
        assert_eq!(keymap.press("cmd+shift+h"), KeyOutcome::Unbound, "an invalid override unbinds");

        assert_eq!(effective_keystroke_for("split-pane", Some(&overrides)), Some("Cmd+Shift+D"));
        assert_eq!(effective_keystroke_for("close-tab", Some(&overrides)), None);
        assert_eq!(effective_keystroke_for("close-tab", None), Some("cmd+w"));
        assert_eq!(effective_keystroke_for("nope", None), None);
    }

    #[test]
    fn chord_sequences() {
        let overrides = overrides(&[
            ("toggle-sidebar", Some("cmd+k cmd+s")),
            ("help.keymap", Some("cmd+k cmd+h")),
            // cmd+k alone is shadowed by the sequences that start with it.
            ("new-codex", Some("cmd+k")),
            ("new-pi", Some("cmd+k cmd+s cmd+x")),
        ]);
        let mut keymap = Keymap::new(Some(&overrides));

        assert_eq!(keymap.press("cmd+k"), KeyOutcome::Pending);
        assert_eq!(keymap.pending(), Some("cmd+k"));
        assert_eq!(keymap.press("cmd+s"), KeyOutcome::Run("toggle-sidebar"));
        assert_eq!(keymap.pending(), None);

        assert_eq!(keymap.press("cmd+k"), KeyOutcome::Pending);
        assert_eq!(keymap.press("cmd+h"), KeyOutcome::Run("help.keymap"));

        // A second chord that matches nothing is swallowed, even if it is
        // bound on its own.
        assert_eq!(keymap.press("cmd+k"), KeyOutcome::Pending);
        assert_eq!(keymap.press("cmd+d"), KeyOutcome::Aborted);
        assert_eq!(keymap.press("cmd+d"), KeyOutcome::Run("split-pane"));

        // After the timeout the first chord is forgotten.
        assert_eq!(keymap.press("cmd+k"), KeyOutcome::Pending);
        keymap.clear_pending();
        assert_eq!(keymap.press("cmd+s"), KeyOutcome::Unbound);
    }

    #[test]
    fn editor_commands_only_match_in_the_editor_and_can_be_rebound() {
        let mut keymap = Keymap::new(None);
        for (stroke, id) in [
            ("shift+f12", "editor.find-references"),
            ("f2", "editor.rename"),
            ("cmd+shift+o", "editor.go-to-symbol"),
            ("ctrl+shift+space", "editor.signature-help"),
            ("alt+shift+f", "editor.format-document"),
            ("cmd+alt+shift+f", "editor.format-selection"),
            ("cmd+alt+g", "editor.git-annotate"),
        ] {
            assert!(is_editor_command(id));
            assert_eq!(keymap.press_in(stroke, false), KeyOutcome::Unbound, "{stroke} outside");
            assert_eq!(keymap.press_in(stroke, true), KeyOutcome::Run(id), "{stroke} inside");
        }
        assert!(!is_editor_command("split-pane"));

        // An editor-scoped two-chord override must not swallow its prefix outside an editor.
        let chorded = overrides(&[("editor.format-selection", Some("cmd+k cmd+l"))]);
        let mut chord_map = Keymap::new(Some(&chorded));
        assert_eq!(chord_map.press_in("cmd+k", false), KeyOutcome::Unbound);
        assert_eq!(chord_map.press_in("cmd+k", true), KeyOutcome::Pending);
        assert_eq!(chord_map.press_in("cmd+l", true), KeyOutcome::Run("editor.format-selection"));
        // Leaving the editor drops an editor-only pending prefix so global keys still work.
        assert_eq!(chord_map.press_in("cmd+k", true), KeyOutcome::Pending);
        assert_eq!(chord_map.press_in("cmd+d", false), KeyOutcome::Run("split-pane"));

        // Rebinding and unbinding work through the same overrides table.
        let custom =
            overrides(&[("editor.rename", Some("cmd+alt+r")), ("editor.find-references", None)]);
        let mut keymap = Keymap::new(Some(&custom));
        assert_eq!(keymap.press_in("f2", true), KeyOutcome::Unbound);
        assert_eq!(keymap.press_in("cmd+alt+r", false), KeyOutcome::Unbound);
        assert_eq!(keymap.press_in("cmd+alt+r", true), KeyOutcome::Run("editor.rename"));
        assert_eq!(keymap.press_in("shift+f12", true), KeyOutcome::Unbound);

        // An explicit global override on a key that an editor command claims
        // by default wins even while focused inside an editor.
        let global_on_f2 = overrides(&[("split-pane", Some("f2"))]);
        let mut keymap = Keymap::new(Some(&global_on_f2));
        assert_eq!(keymap.press_in("f2", false), KeyOutcome::Run("split-pane"));
        assert_eq!(keymap.press_in("f2", true), KeyOutcome::Run("split-pane"));
    }

    #[test]
    fn new_available_skips_unavailable_commands() {
        let mut keymap = Keymap::new_available(None, |id| id != "new-browser");
        assert_eq!(keymap.press("cmd+shift+b"), KeyOutcome::Unbound);
        assert_eq!(keymap.press("cmd+d"), KeyOutcome::Run("split-pane"));
    }
}
