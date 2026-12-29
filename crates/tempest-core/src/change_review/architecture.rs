//! Translate machine-checked violations into the same report the author already reads.
use super::*;
use crate::arch::check::Violation;
use crate::arch::config::{EdgeKind, verify_quote};

pub(super) fn finding(violation: Violation, id: String) -> Finding {
    let (file, line, target, rule, hint) = match violation {
        Violation::Edge { edge, line, module, remediation } => {
            let rule = match edge.kind {
                EdgeKind::Layer => format!("Module {module} does not allow this dependency"),
                EdgeKind::DeepImport => {
                    format!("Imports into {module} must use a declared entrypoint")
                }
            };
            (edge.from_file, line, edge.to_file, rule, remediation)
        }
        Violation::Cycle { component, via, remediation } => {
            let members = component.members.into_iter().collect::<Vec<_>>().join(", ");
            let rule = format!(
                "New or enlarged dependency cycle ({members}, {} internal edges)",
                component.max_edges
            );
            (via.from_file, via.line, via.to_file, rule, remediation)
        }
    };
    let detail = format!("{file}:{line} → {target}");
    let scenario = format!("{rule}. {detail}. {hint}");
    Finding {
        id,
        architecture: true,
        tier: Tier::Fix,
        severity: Severity::Major,
        title: format!("{rule}: {detail}"),
        file,
        line,
        failure_scenario: scenario,
        consequence: Consequence::RuleViolation,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: detail,
        rule: hint,
        security: false,
        focused: false,
        reviewers: vec!["tempest arch".into()],
        corroborated: false,
        grounded: true,
        why: "The dependency graph violates the architecture ratchet.".into(),
        withheld_as: None,
        check: None,
        carried: None,
    }
}

pub(super) fn verified(root: &Path, source: &str, quote: &str, request: Option<&str>) -> bool {
    if source.trim().eq_ignore_ascii_case("request") {
        let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let q = norm(quote);
        return !q.is_empty()
            && request.is_some_and(|text| {
                let request = norm(text);
                request == q
                    || (q.chars().count() >= super::decide::MIN_QUOTE_CHARS && request.contains(&q))
            });
    }
    source
        .trim()
        .rsplit_once(':')
        .and_then(|(file, line)| {
            let line = line.split('-').next()?.parse::<usize>().ok()?;
            let path = Path::new(file);
            if path.components().any(|p| p.as_os_str() == ".git") || line == 0 {
                return Some(false);
            }
            let root = root.canonicalize().ok()?;
            let target = root.join(path).canonicalize().ok()?;
            if path.is_absolute() || !target.starts_with(&root) {
                return Some(false);
            }
            let ext = target.extension().and_then(|s| s.to_str()).unwrap_or("");
            Some(match ext {
                "md" | "mdx" | "rst" | "txt" | "adoc" => verify_quote(&root, file, line, quote),
                "rs" | "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => {
                    let text = std::fs::read_to_string(&target).ok()?;
                    line <= text.lines().count()
                        && crate::arch::quoted_comment(ext, &text, line, quote)
                }
                _ => false,
            })
        })
        .unwrap_or(false)
}

/// This check can supply written intent. Only the graph establishes whether
/// the edge exists and whether this change introduced it.
pub(super) fn pin(check: &mut Check) {
    check.holds = Holds::Yes;
    check.cause = Cause::Change;
    if check.intent == Intent::Stated && !check.quote_found {
        check.intent = Intent::None;
    }
    if check.reading == Reading::Open && !check.passage_found {
        check.reading = Reading::One;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_substantial_request_quotes_or_a_complete_short_request_verify() {
        let root = Path::new(".");
        assert!(!verified(root, "request", "e", Some("wire the dependency")));
        assert!(verified(
            root,
            "request",
            "wire the dependency",
            Some("please wire   the dependency")
        ));
        assert!(verified(root, "request", "do it", Some("do   it")));
    }
    #[test]
    fn esm_and_commonjs_comment_citations_verify() {
        let dir = tempfile::tempdir().unwrap();
        for ext in ["mts", "cts", "mjs", "cjs"] {
            let file = format!("api.{ext}");
            std::fs::write(dir.path().join(&file), "// Keep this intentional dependency.").unwrap();
            assert!(verified(
                dir.path(),
                &format!("{file}:1"),
                "Keep this intentional dependency.",
                None
            ));
        }
    }
}
