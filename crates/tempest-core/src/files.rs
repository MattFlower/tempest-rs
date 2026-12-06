//! Finding and classifying a worktree's files, for "Go to File" and the
//! editor.

use std::path::Path;

/// Directories never worth listing: dependencies, build output, VCS data.
const IGNORED_DIRS: [&str; 14] = [
    "node_modules",
    ".git",
    ".jj",
    "dist",
    "build",
    ".next",
    ".cache",
    ".turbo",
    "coverage",
    "__pycache__",
    ".venv",
    "target",
    ".idea",
    ".vscode",
];

/// "Go to File" offers at most this many files.
pub const MAX_FILES: usize = 5000;

/// The files under `root`, as paths relative to it: each directory's own
/// files in name order, then its subdirectories. Ignored directories are skipped, symbolic links are
/// not followed, and the list stops at [`MAX_FILES`].
pub fn list_files(root: &Path) -> Vec<String> {
    list_files_with_limit(root, MAX_FILES)
}

fn list_files_with_limit(root: &Path, limit: usize) -> Vec<String> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        let mut subdirs = Vec::new();
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                let name = entry.file_name();
                if !IGNORED_DIRS.iter().any(|ignored| name == *ignored) {
                    subdirs.push(path);
                }
            } else if kind.is_file()
                && let Ok(relative) = path.strip_prefix(root)
            {
                files.push(relative.to_string_lossy().into_owned());
                if files.len() >= limit {
                    return files;
                }
            }
        }
        // Depth first, in name order.
        pending.extend(subdirs.into_iter().rev());
    }
    files
}

/// The extension of a path, lower case.
fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map(|(_, extension)| extension.to_lowercase()).unwrap_or_default()
}

/// Whether a file is shown rendered, in the markdown viewer.
pub fn is_markdown_file(path: &str) -> bool {
    matches!(extension(path).as_str(), "md" | "markdown")
}

/// Whether a file is shown in the image viewer.
pub fn is_image_file(path: &str) -> bool {
    matches!(
        extension(path).as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "tif"
            | "tiff"
            | "ico"
            | "heic"
            | "heif"
            | "avif"
    )
}

/// The language of a file, going by its name. The names are Tempest 2's
/// (Monaco's), which the LSP and formatter settings are keyed by.
pub fn infer_language(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    if name == "dockerfile" || name.starts_with("dockerfile.") {
        return "dockerfile";
    }
    if name == "makefile" || name == "gnumakefile" {
        return "makefile";
    }
    let Some((_, extension)) = name.rsplit_once('.') else {
        return "plaintext";
    };
    match extension {
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "json" | "jsonc" => "json",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "md" | "mdx" => "markdown",
        "py" => "python",
        "rs" => "rust",
        "go" => "go",
        "java" => "java",
        "kt" => "kotlin",
        "swift" => "swift",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        "cs" => "csharp",
        "rb" => "ruby",
        "php" => "php",
        "sh" | "bash" | "zsh" | "fish" => "shell",
        "yaml" | "yml" => "yaml",
        "toml" | "ini" => "ini",
        "xml" | "svg" => "xml",
        "sql" => "sql",
        "graphql" | "gql" => "graphql",
        "dockerfile" => "dockerfile",
        "lua" => "lua",
        "r" => "r",
        "dart" => "dart",
        "ex" | "exs" => "elixir",
        "clj" => "clojure",
        "scala" => "scala",
        "zig" => "zig",
        "jsonnet" | "libsonnet" => "jsonnet",
        _ => "plaintext",
    }
}

/// The command that opens a file in the user's editor (`nvim`, `hx`,
/// `code`...), at a line if one is given. Terminal editors run through a
/// login shell so the user's profile applies; the editor's name and the
/// path are passed as arguments, never pasted into the script.
pub fn editor_command(editor: &str, file_path: &str, line: Option<u32>) -> Vec<String> {
    let line = line.filter(|line| *line > 0);
    let plus_line = || match line {
        Some(line) => vec![format!("+{line}"), file_path.to_owned()],
        None => vec![file_path.to_owned()],
    };
    let colon_line = || match line {
        Some(line) => vec![format!("{file_path}:{line}")],
        None => vec![file_path.to_owned()],
    };
    // Whether it runs in the terminal, and how it takes a line number.
    let (in_terminal, args) = match editor {
        "hx" => (true, colon_line()),
        "zed" => (false, colon_line()),
        "code" => (
            false,
            match line {
                Some(line) => vec!["--goto".to_owned(), format!("{file_path}:{line}")],
                None => vec![file_path.to_owned()],
            },
        ),
        // nvim, vim, nano, micro, emacs, and anything unknown.
        _ => (true, plus_line()),
    };
    if !in_terminal {
        return std::iter::once(editor.to_owned()).chain(args).collect();
    }
    let script = r#"editor="$1"; shift; exec "$editor" "$@""#;
    ["/bin/zsh", "-lic", script, "_", editor].into_iter().map(str::to_owned).chain(args).collect()
}

/// Whether bytes look like text an editor can show: valid UTF-8 with no
/// NUL bytes.
pub fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewers_are_chosen_by_extension() {
        assert!(is_markdown_file("/a/README.md") && is_markdown_file("notes.MARKDOWN"));
        assert!(!is_markdown_file("/a/md") && !is_markdown_file("/a.md/file.txt"));
        assert!(is_image_file("/a/logo.PNG") && is_image_file("photo.heic"));
        assert!(!is_image_file("/a/logo.svgz") && !is_image_file("png"));
    }

    #[test]
    fn files_are_listed_relative_and_in_order_without_ignored_directories() {
        let dir = tempfile::tempdir().unwrap();
        for file in [
            "src/main.rs",
            "src/lib/mod.rs",
            "README.md",
            ".env",
            "node_modules/x/index.js",
            "target/debug/app",
            "docs/.git/config",
            "a/target.rs",
        ] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        std::os::unix::fs::symlink(dir.path().join("src"), dir.path().join("link")).unwrap();
        assert_eq!(
            list_files(dir.path()),
            [".env", "README.md", "a/target.rs", "src/main.rs", "src/lib/mod.rs"]
        );
        assert!(list_files(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn the_list_is_capped() {
        assert_eq!(MAX_FILES, 5000);
        let dir = tempfile::tempdir().unwrap();
        let cap = 50;
        for n in 0..cap + 20 {
            std::fs::write(dir.path().join(format!("f{n:05}")), "").unwrap();
        }
        assert_eq!(list_files_with_limit(dir.path(), cap).len(), cap);
    }

    #[test]
    fn languages_by_name() {
        assert_eq!(infer_language("/a/b/main.rs"), "rust");
        assert_eq!(infer_language("App.TSX"), "typescript");
        assert_eq!(infer_language("Cargo.toml"), "ini");
        assert_eq!(infer_language("/x/Dockerfile"), "dockerfile");
        assert_eq!(infer_language("Dockerfile.dev"), "dockerfile");
        assert_eq!(infer_language("GNUmakefile"), "makefile");
        assert_eq!(infer_language("run.zsh"), "shell");
        assert_eq!(infer_language("LICENSE"), "plaintext");
        assert_eq!(infer_language("archive.xyz"), "plaintext");
    }

    #[test]
    fn editor_commands() {
        let terminal = |editor: &str, args: &[&str]| -> Vec<String> {
            ["/bin/zsh", "-lic", r#"editor="$1"; shift; exec "$editor" "$@""#, "_", editor]
                .iter()
                .chain(args)
                .map(|part| part.to_string())
                .collect()
        };
        assert_eq!(
            editor_command("nvim", "/path/to/file.ts", None),
            terminal("nvim", &["/path/to/file.ts"])
        );
        assert_eq!(
            editor_command("nvim", "/path/to/file.ts", Some(42)),
            terminal("nvim", &["+42", "/path/to/file.ts"])
        );
        // A path is an argument, so quotes in it need no escaping.
        assert_eq!(
            editor_command("nvim", "/tmp/O'Brien.ts", None),
            terminal("nvim", &["/tmp/O'Brien.ts"])
        );
        assert_eq!(
            editor_command("vim", "/file.ts", Some(10)),
            terminal("vim", &["+10", "/file.ts"])
        );
        assert_eq!(editor_command("hx", "/file.ts", Some(10)), terminal("hx", &["/file.ts:10"]));
        assert_eq!(editor_command("hx", "/file.ts", None), terminal("hx", &["/file.ts"]));
        assert_eq!(
            editor_command("nano", "/file.ts", Some(5)),
            terminal("nano", &["+5", "/file.ts"])
        );
        assert_eq!(editor_command("code", "/file.ts", Some(10)), ["code", "--goto", "/file.ts:10"]);
        assert_eq!(editor_command("code", "/file.ts", None), ["code", "/file.ts"]);
        assert_eq!(editor_command("zed", "/file.ts", Some(10)), ["zed", "/file.ts:10"]);
        assert_eq!(
            editor_command("my-editor", "/file.ts", Some(10)),
            terminal("my-editor", &["+10", "/file.ts"])
        );
        assert_eq!(
            editor_command("my-editor", "/file.ts", None),
            terminal("my-editor", &["/file.ts"])
        );
    }

    #[test]
    fn text_is_told_from_binary() {
        assert!(is_text("héllo\n".as_bytes()));
        assert!(is_text(b""));
        assert!(!is_text(b"\x89PNG\r\n\x1a\n\0\0"));
        assert!(!is_text(&[0xff, 0xfe, 0x41]));
    }
}
