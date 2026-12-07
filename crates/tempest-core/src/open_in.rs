//! "Open In": the editors, terminals and file managers a worktree can be
//! opened in, which of them are installed, and how to launch each.

use std::path::Path;

use crate::config::PathResolver;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Editor,
    Terminal,
    FileManager,
}

/// An application a directory can be opened in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct App {
    pub id: &'static str,
    pub name: &'static str,
    pub category: Category,
    /// Where its bundle may be installed.
    app_paths: &'static [&'static str],
    /// Command-line programs that show it is installed.
    binaries: &'static [&'static str],
}

const fn app(
    id: &'static str,
    name: &'static str,
    category: Category,
    app_paths: &'static [&'static str],
    binaries: &'static [&'static str],
) -> App {
    App { id, name, category, app_paths, binaries }
}

use Category::{Editor, FileManager, Terminal};

pub const APPS: &[App] = &[
    app("cursor", "Cursor", Editor, &["/Applications/Cursor.app"], &["cursor"]),
    app(
        "intellij",
        "IntelliJ IDEA",
        Editor,
        &[
            "/Applications/IntelliJ IDEA.app",
            "/Applications/IntelliJ IDEA CE.app",
            "/Applications/IntelliJ IDEA Ultimate.app",
        ],
        &["idea"],
    ),
    app("neovim", "Neovim", Editor, &[], &["nvim"]),
    app("vscode", "VS Code", Editor, &["/Applications/Visual Studio Code.app"], &["code"]),
    app("xcode", "Xcode", Editor, &["/Applications/Xcode.app"], &[]),
    // Linux packages name it `zeditor`.
    app("zed", "Zed", Editor, &["/Applications/Zed.app"], &["zed", "zeditor"]),
    app("alacritty", "Alacritty", Terminal, &["/Applications/Alacritty.app"], &["alacritty"]),
    app(
        "apple-terminal",
        "Apple Terminal",
        Terminal,
        &["/System/Applications/Utilities/Terminal.app"],
        &[],
    ),
    app("ghostty", "Ghostty", Terminal, &["/Applications/Ghostty.app"], &["ghostty"]),
    app("gnome-terminal", "GNOME Terminal", Terminal, &[], &["gnome-terminal"]),
    app("iterm2", "iTerm2", Terminal, &["/Applications/iTerm.app"], &[]),
    app("kitty", "Kitty", Terminal, &["/Applications/kitty.app"], &["kitty"]),
    app("wezterm", "WezTerm", Terminal, &["/Applications/WezTerm.app"], &["wezterm"]),
    app("dolphin", "Dolphin", FileManager, &[], &["dolphin"]),
    app("explorer", "Explorer", FileManager, &[], &["explorer.exe"]),
    // The desktop's own file manager, whichever it is, on Linux.
    app("file-manager", "File Manager", FileManager, &[], &["xdg-open"]),
    app("finder", "Finder", FileManager, &["/System/Library/CoreServices/Finder.app"], &[]),
    app("nautilus", "Files (Nautilus)", FileManager, &[], &["nautilus"]),
];

/// The apps that are installed, by name. Looks at the disk and the
/// search path, so call it off the main thread.
pub fn installed(resolver: &PathResolver) -> Vec<&'static App> {
    let mut found: Vec<&'static App> = APPS
        .iter()
        .filter(|app| {
            app.app_paths.iter().any(|path| Path::new(path).exists())
                || app.binaries.iter().any(|binary| resolver.resolve(binary, None).is_ok())
        })
        .collect();
    found.sort_by_key(|app| app.name.to_lowercase());
    found
}

/// How to open a directory in an app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Open {
    /// Run this program; it shows its own window.
    Spawn(Vec<String>),
    /// Run this in a terminal tab: the app is a terminal program.
    InTerminal(Vec<String>),
}

/// The command that opens `dir` in the app with this id. The directory is
/// always an argument of its own, never part of a script.
pub fn open_command(id: &str, dir: &str) -> Option<Open> {
    if cfg!(target_os = "macos") {
        open_command_macos(id, dir)
    } else {
        open_command_linux(id, dir)
    }
}

/// The program to run for a [`Open::Spawn`] command: `program` as found on
/// the search path, or else another of the names its app goes by (Zed is
/// `zeditor` in Linux packages). Looks at the disk, so off the main thread.
pub fn spawn_program(program: &str, resolver: &PathResolver) -> std::path::PathBuf {
    if program.starts_with('/') {
        return program.into();
    }
    let names = APPS
        .iter()
        .find(|app| app.binaries.first() == Some(&program))
        .map_or(&[][..], |app| app.binaries);
    std::iter::once(program)
        .chain(names.iter().copied())
        .find_map(|name| resolver.resolve(name, None).ok())
        .unwrap_or_else(|| program.into())
}

fn open_command_linux(id: &str, dir: &str) -> Option<Open> {
    let spawn =
        |parts: &[&str]| Some(Open::Spawn(parts.iter().map(|part| part.to_string()).collect()));
    match id {
        "cursor" => spawn(&["cursor", dir]),
        "intellij" => spawn(&["idea", dir]),
        "neovim" => open_command_macos(id, dir),
        "vscode" => spawn(&["code", dir]),
        "zed" => spawn(&["zed", dir]),
        "alacritty" => spawn(&["alacritty", "--working-directory", dir]),
        "ghostty" => spawn(&["ghostty", &format!("--working-directory={dir}")]),
        "gnome-terminal" => spawn(&["gnome-terminal", &format!("--working-directory={dir}")]),
        "kitty" => spawn(&["kitty", "-d", dir]),
        "wezterm" => spawn(&["wezterm", "start", "--cwd", dir]),
        "dolphin" => spawn(&["dolphin", dir]),
        "explorer" => spawn(&["explorer.exe", dir]),
        "file-manager" => spawn(&["xdg-open", dir]),
        "nautilus" => spawn(&["nautilus", dir]),
        // Mac applications.
        _ => None,
    }
}

fn open_command_macos(id: &str, dir: &str) -> Option<Open> {
    let spawn =
        |parts: &[&str]| Some(Open::Spawn(parts.iter().map(|part| part.to_string()).collect()));
    match id {
        "cursor" => spawn(&["open", "-a", "Cursor", dir]),
        "intellij" => spawn(&["open", "-a", "IntelliJ IDEA", dir]),
        "neovim" => Some(Open::InTerminal(
            [
                crate::shell::login_shell(),
                "-lic",
                r#"target_dir="$1"; cd "$target_dir" && exec nvim ."#,
                "_",
                dir,
            ]
            .iter()
            .map(|part| part.to_string())
            .collect(),
        )),
        "vscode" => spawn(&["open", "-a", "Visual Studio Code", dir]),
        "xcode" => spawn(&["open", "-a", "Xcode", dir]),
        "zed" => spawn(&["open", "-a", "Zed", dir]),
        "alacritty" => spawn(&[
            "/Applications/Alacritty.app/Contents/MacOS/alacritty",
            "--working-directory",
            dir,
        ]),
        "apple-terminal" => spawn(&["open", "-a", "Terminal", dir]),
        "ghostty" => {
            spawn(&["open", "-na", "Ghostty.app", "--args", &format!("--working-directory={dir}")])
        }
        "gnome-terminal" => spawn(&["gnome-terminal", &format!("--working-directory={dir}")]),
        "iterm2" => spawn(&["open", "-a", "iTerm", dir]),
        "kitty" => spawn(&["/Applications/kitty.app/Contents/MacOS/kitty", "-d", dir]),
        "wezterm" => {
            spawn(&["/Applications/WezTerm.app/Contents/MacOS/wezterm", "start", "--cwd", dir])
        }
        "dolphin" => spawn(&["dolphin", dir]),
        "explorer" => spawn(&["explorer.exe", dir]),
        "file-manager" => spawn(&["xdg-open", dir]),
        "finder" => spawn(&["open", dir]),
        "nautilus" => spawn(&["nautilus", dir]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neovim_opens_in_a_terminal_without_the_directory_in_the_script() {
        let dir = "/tmp/it's a \"dir\"; rm -rf ~";
        let Some(Open::InTerminal(command)) = open_command("neovim", dir) else {
            panic!("neovim runs in a terminal");
        };
        assert_eq!(command[..2], [crate::shell::login_shell(), "-lic"]);
        assert!(!command[2].contains("rm -rf"), "the directory is not part of the script");
        assert_eq!(command.last().map(String::as_str), Some(dir));
    }

    #[test]
    fn every_app_has_a_command_and_unknown_ids_have_none() {
        for app in APPS {
            // A Mac application, found by its bundle only, has none elsewhere.
            if !cfg!(target_os = "macos") && app.binaries.is_empty() {
                assert_eq!(open_command(app.id, "/ws/app"), None, "{}", app.id);
                continue;
            }
            let command = open_command(app.id, "/ws/app")
                .unwrap_or_else(|| panic!("{} has no command", app.id));
            let parts = match command {
                Open::Spawn(parts) | Open::InTerminal(parts) => parts,
            };
            assert!(
                parts.iter().any(|part| part.contains("/ws/app")),
                "{} is not given the directory",
                app.id
            );
        }
        assert_eq!(open_command("emacs-deluxe", "/ws"), None);
        if cfg!(target_os = "macos") {
            assert_eq!(
                open_command("finder", "/ws/app"),
                Some(Open::Spawn(vec!["open".into(), "/ws/app".into()]))
            );
        } else {
            assert_eq!(
                open_command("zed", "/ws/app"),
                Some(Open::Spawn(vec!["zed".into(), "/ws/app".into()]))
            );
        }
        let ids: std::collections::HashSet<&str> = APPS.iter().map(|app| app.id).collect();
        assert_eq!(ids.len(), APPS.len(), "ids are unique");
    }

    #[test]
    fn installed_apps_are_found_by_bundle_or_binary_and_sorted_by_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for binary in ["zed", "nvim"] {
            let path = dir.path().join(binary);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let resolver = PathResolver::with_search_path(dir.path().to_string_lossy());
        let found = installed(&resolver);
        let names: Vec<&str> = found.iter().map(|app| app.name).collect();
        assert!(names.contains(&"Zed") && names.contains(&"Neovim"), "{names:?}");
        let mut sorted = names.clone();
        sorted.sort_by_key(|name| name.to_lowercase());
        assert_eq!(names, sorted);
        // On a Mac, Finder is always there.
        if cfg!(target_os = "macos") {
            assert!(names.contains(&"Finder"));
        }
        assert!(!names.contains(&"GNOME Terminal") || cfg!(not(target_os = "macos")));
    }

    #[test]
    fn a_program_is_found_by_any_of_its_names() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let zeditor = dir.path().join("zeditor");
        std::fs::write(&zeditor, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&zeditor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let resolver = PathResolver::with_search_path(dir.path().to_string_lossy());
        assert_eq!(spawn_program("zed", &resolver), zeditor);
        assert_eq!(spawn_program("code", &resolver), std::path::PathBuf::from("code"));
        assert_eq!(
            spawn_program("/usr/bin/open", &resolver),
            std::path::PathBuf::from("/usr/bin/open")
        );
    }
}
