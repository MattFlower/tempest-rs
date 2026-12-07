//! Reading `.editorconfig` files: the settings that apply to one file,
//! from every `.editorconfig` between it and the worktree root.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndentStyle {
    Space,
    Tab,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndOfLine {
    Lf,
    Crlf,
    Cr,
}

/// What `.editorconfig` says about a file. `None` means it says nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub indent_style: Option<IndentStyle>,
    pub indent_size: Option<u32>,
    pub tab_width: Option<u32>,
    pub end_of_line: Option<EndOfLine>,
    pub trim_trailing_whitespace: Option<bool>,
    pub insert_final_newline: Option<bool>,
}

/// One `[pattern]` section and its properties, in file order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub pattern: String,
    pub props: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// `root = true`: no `.editorconfig` above this one applies.
    pub root: bool,
    pub sections: Vec<Section>,
}

pub fn parse(raw: &str) -> Parsed {
    let mut parsed = Parsed::default();
    for line in raw.lines().map(str::trim) {
        if line.is_empty() || line.starts_with([';', '#']) {
            continue;
        }
        if let Some(pattern) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            parsed.sections.push(Section { pattern: pattern.to_owned(), props: Vec::new() });
            continue;
        }
        // `key = value` or `key: value`, whichever separator comes first.
        let Some(at) = line.find(['=', ':']) else {
            continue;
        };
        let (key, value) = (line[..at].trim().to_lowercase(), line[at + 1..].trim());
        if key.is_empty() {
            continue;
        }
        match parsed.sections.last_mut() {
            Some(section) => {
                // A key given twice keeps its last value.
                section.props.retain(|(existing, _)| *existing != key);
                section.props.push((key, value.to_owned()));
            }
            None => parsed.root |= key == "root" && value.eq_ignore_ascii_case("true"),
        }
    }
    parsed
}

/// Match `text` against a glob: `*` (not across `/`), `**`, `?`, `[abc]`,
/// `[!abc]` and `{a,b}`.
fn glob(pattern: &[char], text: &[char]) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return text.is_empty();
    };
    match first {
        '*' if rest.first() == Some(&'*') => {
            // `**` matches anything, slashes included; a slash after it is
            // part of it, so `**/x` also matches `x`.
            let rest = &rest[1..];
            let rest = rest.strip_prefix(&['/']).unwrap_or(rest);
            (0..=text.len()).any(|skip| glob(rest, &text[skip..]))
        }
        '*' => (0..=text.len())
            .take_while(|&skip| skip == 0 || text[skip - 1] != '/')
            .any(|skip| glob(rest, &text[skip..])),
        '?' => text.first().is_some_and(|c| *c != '/') && glob(rest, &text[1..]),
        '[' => {
            let Some(close) = rest.iter().position(|c| *c == ']') else {
                return text.first() == Some(&'[') && glob(rest, &text[1..]);
            };
            let (negate, set) = match rest[..close].split_first() {
                Some((&'!', set)) => (true, set),
                _ => (false, &rest[..close]),
            };
            let Some(c) = text.first() else {
                return false;
            };
            let mut inside = false;
            let mut index = 0;
            while index < set.len() {
                if index + 2 < set.len() && set[index + 1] == '-' {
                    inside |= (set[index]..=set[index + 2]).contains(c);
                    index += 3;
                } else {
                    inside |= set[index] == *c;
                    index += 1;
                }
            }
            inside != negate && glob(&rest[close + 1..], &text[1..])
        }
        '{' => {
            // Find the matching brace and try each alternative.
            let mut depth = 0;
            let mut close = None;
            for (index, c) in rest.iter().enumerate() {
                match c {
                    '{' => depth += 1,
                    '}' if depth == 0 => {
                        close = Some(index);
                        break;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            let Some(close) = close else {
                return text.first() == Some(&'{') && glob(rest, &text[1..]);
            };
            let (body, after) = (&rest[..close], &rest[close + 1..]);
            let mut alternatives = Vec::new();
            let (mut depth, mut start) = (0, 0);
            for (index, c) in body.iter().enumerate() {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    ',' if depth == 0 => {
                        alternatives.push(&body[start..index]);
                        start = index + 1;
                    }
                    _ => {}
                }
            }
            alternatives.push(&body[start..]);
            alternatives.into_iter().any(|alternative| {
                let joined: Vec<char> = alternative.iter().chain(after).copied().collect();
                glob(&joined, text)
            })
        }
        literal => text.first() == Some(&literal) && glob(rest, &text[1..]),
    }
}

/// Whether a section's pattern applies to a file, given the file's path
/// relative to the `.editorconfig`. A pattern without a `/` is matched
/// against the file's name alone, at any depth.
pub fn matches_glob(pattern: &str, relative_path: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let subject = if pattern.contains('/') {
        relative_path
    } else {
        relative_path.rsplit('/').next().unwrap_or(relative_path)
    };
    let (pattern, subject): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), subject.chars().collect());
    glob(&pattern, &subject)
}

fn number(value: &str) -> Option<u32> {
    value.parse::<u32>().ok().filter(|n| (1..=32).contains(n))
}

fn boolean(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn apply(settings: &mut Settings, props: &[(String, String)]) {
    let value = |key: &str| {
        props.iter().find(|(name, _)| name == key).map(|(_, value)| value.to_lowercase())
    };
    // `tab_width` first: `indent_size = tab` in the same section refers to it.
    if let Some(width) = value("tab_width") {
        if width == "unset" {
            settings.tab_width = None;
        } else if let Some(width) = number(&width) {
            settings.tab_width = Some(width);
        }
    }
    for (key, raw) in props {
        let value = raw.to_lowercase();
        let unset = value == "unset";
        match key.as_str() {
            "indent_style" => match value.as_str() {
                "space" => settings.indent_style = Some(IndentStyle::Space),
                "tab" => settings.indent_style = Some(IndentStyle::Tab),
                _ if unset => settings.indent_style = None,
                _ => {}
            },
            "indent_size" => {
                if unset {
                    settings.indent_size = None;
                } else if value == "tab" {
                    if settings.tab_width.is_some() {
                        settings.indent_size = settings.tab_width;
                    }
                } else if let Some(size) = number(&value) {
                    settings.indent_size = Some(size);
                }
            }
            "end_of_line" => match value.as_str() {
                "lf" => settings.end_of_line = Some(EndOfLine::Lf),
                "crlf" => settings.end_of_line = Some(EndOfLine::Crlf),
                "cr" => settings.end_of_line = Some(EndOfLine::Cr),
                _ if unset => settings.end_of_line = None,
                _ => {}
            },
            "trim_trailing_whitespace" => {
                if unset {
                    settings.trim_trailing_whitespace = None;
                } else if let Some(flag) = boolean(&value) {
                    settings.trim_trailing_whitespace = Some(flag);
                }
            }
            "insert_final_newline" => {
                if unset {
                    settings.insert_final_newline = None;
                } else if let Some(flag) = boolean(&value) {
                    settings.insert_final_newline = Some(flag);
                }
            }
            _ => {}
        }
    }
}

/// The settings for `file`, reading candidate `.editorconfig` files via
/// `read_file` instead of touching the local filesystem (used for SSH hosts).
pub fn resolve_with(
    file: &Path,
    worktree: Option<&Path>,
    mut read_file: impl FnMut(&Path) -> Option<String>,
) -> Settings {
    let mut found: Vec<(PathBuf, Parsed)> = Vec::new();
    let mut dir = file.parent();
    while let Some(current) = dir {
        let candidate = current.join(".editorconfig");
        if let Some(raw) = read_file(&candidate) {
            let parsed = parse(&raw);
            let root = parsed.root;
            found.push((candidate, parsed));
            if root {
                break;
            }
        }
        if worktree == Some(current) {
            break;
        }
        dir = current.parent();
    }
    let mut settings = Settings::default();
    for (path, parsed) in found.into_iter().rev() {
        let Some(relative) = path.parent().and_then(|dir| file.strip_prefix(dir).ok()) else {
            continue;
        };
        let relative = relative.to_string_lossy();
        for section in &parsed.sections {
            if matches_glob(&section.pattern, &relative) {
                apply(&mut settings, &section.props);
            }
        }
    }
    settings
}

/// The settings for `file`. Files nearer to it win over those further up,
/// and later sections of one file over earlier ones.
pub fn resolve(file: &Path, worktree: Option<&Path>) -> Settings {
    resolve_with(file, worktree, |candidate| {
        candidate.is_file().then(|| std::fs::read_to_string(candidate).unwrap_or_default())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(matches_glob("*.js", "foo.js"));
        assert!(!matches_glob("*.js", "foo.go"));
        assert!(matches_glob("*.{js,ts}", "a.js"));
        assert!(matches_glob("*.{js,ts}", "a.ts"));
        assert!(!matches_glob("*.{js,ts}", "a.go"));
        assert!(matches_glob("**.go", "file.go"));
        assert!(matches_glob("?.js", "a.js"));
        assert!(!matches_glob("?.js", "ab.js"));
        assert!(matches_glob("foo.[ch]", "foo.c"));
        assert!(matches_glob("foo.[ch]", "foo.h"));
        assert!(!matches_glob("foo.[ch]", "foo.s"));
        assert!(matches_glob("foo.[!ch]", "foo.s"));
        assert!(matches_glob("v[0-9].txt", "v7.txt"));
        assert!(matches_glob("{Makefile,*.mk}", "rules.mk"));
        assert!(matches_glob("{Makefile,*.mk}", "Makefile"));
    }

    #[test]
    fn a_pattern_without_a_slash_matches_the_name_at_any_depth() {
        assert!(matches_glob("*.py", "foo.py"));
        assert!(matches_glob("*.py", "deep/nested/foo.py"));
        assert!(!matches_glob("*.py", "foo.go"));
        assert!(matches_glob("src/**/*.go", "src/cmd/main.go"));
        assert!(matches_glob("src/**/*.go", "src/main.go"));
        assert!(!matches_glob("src/**/*.go", "lib/main.go"));
        assert!(!matches_glob("src/*.go", "src/cmd/main.go"), "* does not cross a slash");
        assert!(matches_glob("*", "any/path/to/anything"));
    }

    #[test]
    fn parsing() {
        let parsed = parse(
            "# top\nroot = true\n\n[*]\nindent_style = space\n; note\nIndent_Size: 2\n\n[*.py]\nindent_size = 4\nindent_size = 4\nnonsense\n",
        );
        assert!(parsed.root);
        assert_eq!(parsed.sections.len(), 2);
        assert_eq!(parsed.sections[0].pattern, "*");
        assert_eq!(
            parsed.sections[0].props,
            [
                ("indent_style".to_owned(), "space".to_owned()),
                ("indent_size".to_owned(), "2".to_owned())
            ]
        );
        assert_eq!(parsed.sections[1].props, [("indent_size".to_owned(), "4".to_owned())]);
        // `root` only counts before the first section.
        assert!(!parse("[*]\nroot = true\n").root);
    }

    fn worktree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, contents) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        dir
    }

    #[test]
    fn no_editorconfig_means_no_settings() {
        let ws = worktree(&[("src/foo.ts", "")]);
        assert_eq!(resolve(&ws.path().join("src/foo.ts"), Some(ws.path())), Settings::default());
    }

    #[test]
    fn sections_apply_by_pattern_and_later_ones_win() {
        let ws = worktree(&[(
            ".editorconfig",
            "root = true\n[*]\nindent_style = space\nindent_size = 2\ntrim_trailing_whitespace = true\ninsert_final_newline = true\n[*.py]\nindent_size = 4\n",
        )]);
        let ts = resolve(&ws.path().join("src/foo.ts"), Some(ws.path()));
        assert_eq!(ts.indent_style, Some(IndentStyle::Space));
        assert_eq!(ts.indent_size, Some(2));
        assert_eq!(ts.trim_trailing_whitespace, Some(true));
        assert_eq!(ts.insert_final_newline, Some(true));
        assert_eq!(resolve(&ws.path().join("src/foo.py"), Some(ws.path())).indent_size, Some(4));
    }

    #[test]
    fn a_nearer_file_overrides_one_further_up() {
        let ws = worktree(&[
            (
                ".editorconfig",
                "[*]\nindent_style = space\nindent_size = 2\ntrim_trailing_whitespace = true\n",
            ),
            ("sub/.editorconfig", "[*]\nindent_size = 4\ntrim_trailing_whitespace = unset\n"),
        ]);
        let settings = resolve(&ws.path().join("sub/x.ts"), Some(ws.path()));
        assert_eq!(settings.indent_style, Some(IndentStyle::Space), "from the outer file");
        assert_eq!(settings.indent_size, Some(4), "overridden by the inner");
        assert_eq!(settings.trim_trailing_whitespace, None, "unset removes it");
    }

    #[test]
    fn root_stops_the_search_and_the_worktree_bounds_it() {
        let ws = worktree(&[
            (".editorconfig", "[*]\nend_of_line = crlf\nindent_style = space\n"),
            ("ws/.editorconfig", "[*]\nend_of_line = lf\n"),
            ("ws/inner/.editorconfig", "root = true\n[*]\nindent_style = tab\n"),
        ]);
        let inner = resolve(&ws.path().join("ws/inner/a.c"), Some(&ws.path().join("ws")));
        assert_eq!(inner.end_of_line, None, "nothing above a root file applies");
        assert_eq!(inner.indent_style, Some(IndentStyle::Tab));
        // Above the worktree is not looked at.
        let outer = resolve(&ws.path().join("ws/b.c"), Some(&ws.path().join("ws")));
        assert_eq!(outer.end_of_line, Some(EndOfLine::Lf));
        assert_eq!(outer.indent_style, None);
    }

    #[test]
    fn indent_size_tab_takes_the_tab_width() {
        let ws = worktree(&[(
            ".editorconfig",
            "[*]\nindent_style = tab\nindent_size = tab\ntab_width = 8\n",
        )]);
        let settings = resolve(&ws.path().join("a.go"), Some(ws.path()));
        assert_eq!(
            (settings.indent_style, settings.tab_width, settings.indent_size),
            (Some(IndentStyle::Tab), Some(8), Some(8))
        );
        // Out-of-range and nonsense values are ignored.
        let ws = worktree(&[(
            ".editorconfig",
            "[*]\ntab_width = 4\nindent_size = tab\n[*.x]\nindent_size = 99\ntab_width = many\n",
        )]);
        let settings = resolve(&ws.path().join("a.x"), Some(ws.path()));
        assert_eq!((settings.tab_width, settings.indent_size), (Some(4), Some(4)));
    }
}
