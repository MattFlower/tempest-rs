//! Linear issue references: `TEM-9` or the address of its page
//! (`https://linear.app/acme/issue/TEM-9/…`). Talking to Linear is the
//! `tempest-linear` crate's.

use super::{IssueRef, IssueSource};

/// Parse a Linear issue identifier (`TEM-9`, any case) or the address of its
/// page (`https://linear.app/acme/issue/TEM-9/some-title`).
pub fn parse_linear_target(text: &str) -> Option<IssueRef> {
    let text = text.trim();
    let address = linear_url_parts(text);
    let (identifier, number) =
        parse_identifier(address.map_or(text, |(_, identifier)| identifier))?;
    Some(IssueRef {
        source: IssueSource::Linear,
        repo_slug: None,
        number,
        identifier: Some(identifier),
        workspace: address.map(|(workspace, _)| workspace.to_ascii_lowercase()),
    })
}

/// An identifier (`TEM-9`, any case) in uppercase, and its number. ptrack's
/// have the same form, and an imported issue the same identifier.
pub fn parse_identifier(text: &str) -> Option<(String, u64)> {
    let identifier = text.trim().to_ascii_uppercase();
    let (team, number) = identifier.split_once('-')?;
    let mut team_chars = team.chars();
    if !team_chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        || !team_chars.all(|c| c.is_ascii_alphanumeric())
        || team.len() > 10
        || number.is_empty()
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let number = number.parse::<u64>().ok().filter(|n| *n > 0)?;
    Some((identifier, number))
}

/// The workspace part of a Linear issue address (`acme` in
/// `https://linear.app/acme/issue/TEM-9/…`), lowercase.
pub fn linear_url_workspace(url: &str) -> Option<String> {
    linear_url_parts(url.trim())
        .map(|(workspace, _)| workspace.to_ascii_lowercase().replace("[redacted]", "[REDACTED]"))
}

/// The workspace and identifier in a Linear issue address, unchecked.
fn linear_url_parts(text: &str) -> Option<(&str, &str)> {
    let rest =
        text.strip_prefix("https://").or_else(|| text.strip_prefix("http://")).unwrap_or(text);
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    if !rest.get(..10)?.eq_ignore_ascii_case("linear.app") {
        return None;
    }
    let mut parts = rest[10..].split(['?', '#']).next()?.split('/');
    // `linear.app/<workspace>/issue/<identifier>[/<title slug>]`
    let (empty, workspace, kind, identifier) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (empty.is_empty() && !workspace.is_empty() && kind == "issue")
        .then_some((workspace, identifier))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::IssueDetail;

    #[test]
    fn parses_linear_identifiers_and_addresses() {
        let tem9 = Some(IssueRef {
            source: IssueSource::Linear,
            repo_slug: None,
            number: 9,
            identifier: Some("TEM-9".into()),
            workspace: None,
        });
        for good in [
            "TEM-9",
            " tem-9 ",
            "https://linear.app/tempest-rs/issue/TEM-9/new-session-from-linear-ticket",
            "https://linear.app/tempest-rs/issue/TEM-9",
            "linear.app/tempest-rs/issue/tem-9/x?foo=1",
            "https://linear.app/tempest-rs/issue/TEM-9#comment-1",
        ] {
            let parsed = parse_linear_target(good).unwrap();
            let expected_workspace = good.contains("linear.app").then(|| "tempest-rs".to_owned());
            assert_eq!(parsed.workspace, expected_workspace, "{good:?}");
            assert_eq!(Some(IssueRef { workspace: None, ..parsed }), tem9, "{good:?}");
        }
        assert_eq!(
            linear_url_workspace("https://linear.app/Acme/issue/TEM-9/x").as_deref(),
            Some("acme")
        );
        for bad in [
            "",
            "42",
            "#42",
            "owner/repo#42",
            "TEM-0",
            "TEM-",
            "-9",
            "9-9",
            "TE M-9",
            "TEM-9a",
            "https://github.com/o/r/issues/9",
            "https://linear.app/tempest-rs/project/TEM-9",
            "https://example.com/tempest-rs/issue/TEM-9",
        ] {
            assert_eq!(parse_linear_target(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn unsafe_linear_branch_names_fall_back_to_the_worktree_name() {
        let detail = |branch: &str| IssueDetail {
            source: IssueSource::Linear,
            repo_slug: String::new(),
            number: 9,
            title: "Fix it".into(),
            body: String::new(),
            url: String::new(),
            state: String::new(),
            author: String::new(),
            labels: Vec::new(),
            identifier: Some("TEM-9".into()),
            branch_name: Some(branch.into()),
            comments: Vec::new(),
            comments_truncated: false,
        };
        assert_eq!(detail("me/tem-9-fix-it").branch_name(), "me/tem-9-fix-it");
        assert_eq!(detail("me/a.locked/head").branch_name(), "me/a.locked/head");
        for bad in [
            "",
            "-x",
            "a/../b",
            "a//b",
            "a/.b",
            "a b",
            "a.lock",
            "topic.lock/fix",
            "a/b.lock/c",
            "a.LOCK",
            "topic.Lock/fix",
            "a/",
            "x;rm",
            "HEAD",
            "head",
        ] {
            assert_eq!(detail(bad).branch_name(), "tem-9-fix-it", "{bad:?}");
        }
    }
}
