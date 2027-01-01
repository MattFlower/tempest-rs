//! What a phone may name when it starts work (docs/companion-api.md, "What
//! a phone cannot say"). These come before git, `jj` or an agent sees any of
//! it, and allow what is known to be plain rather than refuse what is known
//! to be bad.

use axum::http::StatusCode;

use crate::agents::failure;
use crate::server::Failure;

const MAX_NAME: usize = 100;
const MAX_BRANCH: usize = 200;
const MAX_MODEL: usize = 100;

fn bad(message: &str) -> Failure {
    failure(StatusCode::BAD_REQUEST, "bad_request", message)
}

/// A new worktree's name: one plain folder name, which may also become its
/// branch's.
pub fn worktree_name(name: &str) -> Result<(), Failure> {
    let plain = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    if name.is_empty()
        || name.chars().count() > MAX_NAME
        || name.starts_with('-')
        || !name.chars().all(plain)
    {
        return Err(bad(
            "A worktree's name is letters, digits, - and _, at most 100, and does not \
             start with -",
        ));
    }
    Ok(())
}

/// A branch's or bookmark's name, by git's rules and some of our own: nothing
/// that git or `jj` could take for an option, a path, another ref or an
/// expression.
pub fn branch(name: &str) -> Result<(), Failure> {
    let plain = |c: char| c.is_alphanumeric() || "-_./+@#=,%".contains(c);
    let part = |part: &str| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock");
    if name.chars().count() > MAX_BRANCH
        || name.starts_with('-')
        || name.starts_with("refs/")
        || name.ends_with('.')
        || matches!(name, "HEAD" | "@")
        || name.contains("..")
        || !name.chars().all(plain)
        || !name.split('/').all(part)
    {
        return Err(bad("That is not a branch's name"));
    }
    Ok(())
}

/// A title is only ever shown, and is refused only if it could not be.
pub fn title(title: &str) -> Result<(), Failure> {
    let most = tempest_core::worktree_titles::MAX_TITLE_CHARS;
    // Control characters, and the ones that turn text around.
    let unseen = |c: char| {
        c.is_control()
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if title.trim().is_empty()
        || title.chars().count() > most
        || title.trim_start().starts_with('-')
        || title.chars().any(unseen)
    {
        return Err(bad("A title is one line of at most 80 characters, and does not start with -"));
    }
    Ok(())
}

/// A model's name, for the command line of an agent.
pub fn model(model: &str) -> Result<(), Failure> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._:/@+-[]".contains(c);
    if model.len() > MAX_MODEL
        || !model.starts_with(|c: char| c.is_ascii_alphanumeric())
        || model.contains("..")
        || !model.chars().all(plain)
    {
        return Err(bad("That is not a model's name"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What none of them may be.
    const NEVER: &[&str] = &[
        "",
        "-x",
        "--upload-pack=touch /tmp/x",
        "/etc/passwd",
        "../up",
        "a/../b",
        "..",
        "a\nb",
        "a\0b",
        "a\u{1b}[31m",
        "a b",
        "$(id)",
        "`id`",
        "a;id",
        "a|id",
        "a'b",
        "a\"b",
        "~/x",
    ];

    #[test]
    fn names_are_plain() {
        for name in NEVER.iter().chain(&["a/b", ".hidden", "a.b", "a:b", &"x".repeat(101)]) {
            assert!(worktree_name(name).is_err(), "{name:?}");
        }
        for name in ["fix-login", "TEM_42", "größe", "7"] {
            assert_eq!(worktree_name(name), Ok(()), "{name}");
        }
    }

    #[test]
    fn branches_are_git_names_and_nothing_cleverer() {
        for name in NEVER.iter().chain(&[
            "a/",
            "/a",
            "a//b",
            ".a",
            "a/.b",
            "a.",
            "a.lock",
            "a.lock/b",
            "HEAD",
            "@",
            "a@{1}",
            "HEAD~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[b",
            "a\\b",
            "refs/heads/main",
            "all()",
            "x&y",
            &"x".repeat(201),
        ]) {
            assert!(branch(name).is_err(), "{name:?}");
        }
        for name in ["main", "feature/login-2", "user@host/fix_#12", "v1.2", "upstream/main"] {
            assert_eq!(branch(name), Ok(()), "{name}");
        }
    }

    #[test]
    fn titles_are_a_line_of_text() {
        for bad in ["", "  ", "-x", " --x", "a\nb", "a\u{1b}[31m", "a\u{202e}b", &"x".repeat(81)] {
            assert!(title(bad).is_err(), "{bad:?}");
        }
        for fine in ["Fix /login… again", "Wait... what?", "$(id) is text"] {
            assert_eq!(title(fine), Ok(()), "{fine}");
        }
    }

    #[test]
    fn models_are_names() {
        for name in NEVER.iter().chain(&["größe", "a,b", "a=b", &"x".repeat(101)]) {
            assert!(model(name).is_err(), "{name:?}");
        }
        for name in ["opus", "claude-opus-5-5[1m]", "gpt-6.2-astra", "openai/gpt-4o", "qwen3:8b"] {
            assert_eq!(model(name), Ok(()), "{name}");
        }
    }
}
