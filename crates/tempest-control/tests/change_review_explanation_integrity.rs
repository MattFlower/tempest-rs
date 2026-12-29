use serde_json::{Value, json};
use tempest_control::{format, review};
use tempest_core::change_review::{
    Cause, Check, CitationProvenance, Consequence, Finding, Harm, Holds, Intent, Origin, Reading,
    ReviewReport, ReviewerRun, Severity, Tier, Trigger,
};

fn base_report(findings: Vec<Finding>) -> ReviewReport {
    ReviewReport {
        schema_version: 2,
        id: "cr-present-1".to_owned(),
        worktree: "/tmp/worktree".to_owned(),
        repository: Some("/tmp/repo".to_owned()),
        base_name: "main".to_owned(),
        base: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        head: "fedcba9876543210fedcba9876543210fedcba98".to_owned(),
        created_at_ms: 1_700_000_000_000,
        files_changed: 2,
        additions: 10,
        deletions: 3,
        reviewers: vec![ReviewerRun {
            agent: "Claude".to_owned(),
            summary: "Checked diff.".to_owned(),
            reported: findings.len(),
            error: None,
            model: None,
            effort: None,
        }],
        focused: None,
        checker: Some("Claude".to_owned()),
        stages: None,
        request: Some("Preserve compatibility.".to_owned()),
        invoked_by: Some("cli".to_owned()),
        reviewed_tree: None,
        round: None,
        harm_stage: None,
        findings,
        notes: Vec::new(),
    }
}

fn ask_finding(id: &str, title: &str, check: Check) -> Finding {
    Finding {
        architecture: false,
        id: id.to_owned(),
        tier: Tier::Ask,
        severity: Severity::Major,
        title: title.to_owned(),
        file: "src/lib.rs".to_owned(),
        line: 12,
        failure_scenario: "Reachable input hits branch.".to_owned(),
        consequence: Consequence::WrongResult,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: "fn run() {}".to_owned(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned()],
        corroborated: false,
        grounded: true,
        why: "Ask owner.".to_owned(),
        withheld_as: None,
        check: Some(check),
        carried: None,
    }
}

#[test]
fn cli_and_json_present_omitted_harm_why_and_all_citation_provenances_cleanly() {
    let findings = vec![
        ask_finding(
            "F1",
            "Request quote with omitted serious explanation",
            Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::Stated,
                quote: "Preserve compatibility.".to_owned(),
                source: "request".to_owned(),
                quote_found: true,
                quote_provenance: Some(CitationProvenance::Request),
                why: "Matches request.".to_owned(),
                harm: Harm::Serious,
                harm_why: String::new(),
                ..Default::default()
            },
        ),
        ask_finding(
            "F2",
            "Base file quote",
            Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::Stated,
                quote: "Existing base note.".to_owned(),
                source: "docs/design.md:4".to_owned(),
                quote_found: true,
                quote_provenance: Some(CitationProvenance::Base),
                why: "In base doc.".to_owned(),
                harm: Harm::Limited,
                ..Default::default()
            },
        ),
        ask_finding(
            "F3",
            "Reviewed-only quote",
            Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::Stated,
                quote: "New branch note.".to_owned(),
                source: "docs/design.md:20".to_owned(),
                quote_found: true,
                quote_provenance: Some(CitationProvenance::ReviewedOnly),
                why: "In reviewed doc.".to_owned(),
                harm: Harm::Limited,
                ..Default::default()
            },
        ),
        ask_finding(
            "F4",
            "Removed base quote",
            Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::Stated,
                quote: "Deleted base note.".to_owned(),
                source: "src/old.rs:3".to_owned(),
                quote_found: true,
                quote_provenance: Some(CitationProvenance::BaseRemoved),
                why: "Was in base.".to_owned(),
                harm: Harm::Limited,
                ..Default::default()
            },
        ),
        ask_finding(
            "F5",
            "Combined diff span quote",
            Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::Stated,
                quote: "old line new line".to_owned(),
                source: "src/span.rs:4".to_owned(),
                quote_found: true,
                quote_provenance: Some(CitationProvenance::DiffSpan),
                why: "Matched diff rows.".to_owned(),
                harm: Harm::Limited,
                ..Default::default()
            },
        ),
        ask_finding(
            "F6",
            "Base unavailable quote",
            Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::Stated,
                quote: "Verified without base.".to_owned(),
                source: "src/new.rs:1".to_owned(),
                quote_found: true,
                quote_provenance: Some(CitationProvenance::BaseUnavailable),
                why: "Found on disk.".to_owned(),
                harm: Harm::Limited,
                ..Default::default()
            },
        ),
        ask_finding(
            "F7",
            "Unavailable external reading passage",
            Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::None,
                reading: Reading::Open,
                passage: "External context.".to_owned(),
                passage_source: "/external/research/notes.md:9".to_owned(),
                passage_found: false,
                passage_provenance: Some(CitationProvenance::Unavailable),
                other_reading: "External note allows this behavior.".to_owned(),
                why: "Open reading.".to_owned(),
                harm: Harm::Limited,
                ..Default::default()
            },
        ),
        ask_finding(
            "F8",
            "Unverified worktree reading passage",
            Check {
                holds: Holds::Yes,
                cause: Cause::Change,
                intent: Intent::None,
                reading: Reading::Open,
                passage: "Mismatched quote.".to_owned(),
                passage_source: "src/lib.rs:5".to_owned(),
                passage_found: false,
                passage_provenance: Some(CitationProvenance::Unverified),
                other_reading: "Another reading.".to_owned(),
                why: "Open reading.".to_owned(),
                harm: Harm::Limited,
                ..Default::default()
            },
        ),
        Finding {
            tier: Tier::FollowUp,
            ..ask_finding(
                "F9",
                "Serious follow-up with omitted explanation",
                Check {
                    holds: Holds::Yes,
                    cause: Cause::Before,
                    intent: Intent::None,
                    why: "Older issue.".to_owned(),
                    harm: Harm::Serious,
                    harm_why: String::new(),
                    ..Default::default()
                },
            )
        },
    ];

    let report = base_report(findings);
    let cli = format::change_review(&report, false);
    assert!(cli.contains("     Written in request.\n"), "{cli}");
    assert!(cli.contains("     Serious if left\n"), "{cli}");
    assert!(!cli.contains("Serious if left:"), "{cli}");
    assert!(cli.contains("Written in docs/design.md:4 (already present at base)."), "{cli}");
    assert!(
        cli.contains(
            "Written in docs/design.md:20 (only found in the reviewed version at this path)."
        ),
        "{cli}"
    );
    assert!(
        cli.contains("Written in src/old.rs:3 (present at base; removed in the reviewed version)."),
        "{cli}"
    );
    assert!(
        cli.contains(
            "Matched across diff lines in src/span.rs:4 (not found intact in base or the reviewed file alone)."
        ),
        "{cli}"
    );
    assert!(cli.contains("Written in src/new.rs:1 (could not compare with base)."), "{cli}");
    assert!(
        cli.contains(
            "Said to be written in /external/research/notes.md:9; that source was unavailable here, so it could not be checked. Read another way, the code is right: External note allows this behavior."
        ),
        "{cli}"
    );
    assert!(
        cli.contains(
            "Said to be written in src/lib.rs:5; the quotation was not found there, so check it. Read another way, the code is right: Another reading."
        ),
        "{cli}"
    );
    assert!(
        cli.contains(
            "F9 src/lib.rs:12 — Serious follow-up with omitted explanation (serious if left)"
        ),
        "{cli}"
    );

    let out = review::report_json(&report, false);
    assert_eq!(out["ask"], 8);
    assert_eq!(out["followUps"][0]["id"], "F9");
    assert_eq!(out["followUps"][0]["serious"], true);
    let json_findings = out["review"]["findings"].as_array().unwrap();
    assert_eq!(json_findings[0]["check"]["quoteProvenance"], "request");
    assert_eq!(json_findings[0]["check"]["harm"], "serious");
    assert_eq!(json_findings[0]["check"]["harmWhy"], "");
    assert_eq!(json_findings[1]["check"]["quoteProvenance"], "base");
    assert_eq!(json_findings[2]["check"]["quoteProvenance"], "reviewed_only");
    assert_eq!(json_findings[3]["check"]["quoteProvenance"], "base_removed");
    assert_eq!(json_findings[4]["check"]["quoteProvenance"], "diff_span");
    assert_eq!(json_findings[5]["check"]["quoteProvenance"], "base_unavailable");
    assert_eq!(json_findings[6]["check"]["passageProvenance"], "unavailable");
    assert_eq!(json_findings[7]["check"]["passageProvenance"], "unverified");
}

#[test]
fn cli_and_json_handle_legacy_saved_report_without_provenance_fields() {
    let legacy: ReviewReport = serde_json::from_value(json!({
        "schemaVersion": 1,
        "id": "cr-old",
        "worktree": "/tmp/worktree",
        "baseName": "main",
        "base": "aaaa",
        "head": "bbbb",
        "createdAtMs": 0,
        "filesChanged": 1,
        "additions": 1,
        "deletions": 0,
        "reviewers": [{ "agent": "Claude", "summary": "", "reported": 1 }],
        "findings": [{
            "id": "F1",
            "tier": "ask",
            "severity": "major",
            "title": "Legacy Ask",
            "file": "src/lib.rs",
            "line": 1,
            "failureScenario": "Legacy scenario.",
            "consequence": "wrong_result",
            "trigger": "normal_use",
            "origin": "introduced",
            "evidence": "fn f() {}",
            "rule": "",
            "security": false,
            "reviewers": ["Claude"],
            "corroborated": false,
            "grounded": true,
            "why": "Intent stated.",
            "check": {
                "holds": "yes",
                "cause": "change",
                "intent": "stated",
                "quote": "Keep behavior.",
                "source": "src/lib.rs:1",
                "quoteFound": true,
                "why": "Comment says so.",
                "harm": "serious",
                "harmWhy": ""
            }
        }],
        "notes": []
    }))
    .unwrap();

    let cli = format::change_review(&legacy, false);
    assert!(cli.lines().any(|line| line == "     Written in src/lib.rs:1."), "{cli}");
    assert!(cli.lines().any(|line| line == "     Serious if left"), "{cli}");
    assert!(!cli.contains("Serious if left:"), "{cli}");

    let out = review::report_json(&legacy, false);
    assert_eq!(out["review"]["findings"][0]["check"].get("quoteProvenance"), None::<&Value>);
}

#[test]
fn cli_and_json_filter_stale_peer_ids_when_showing_an_unsanitized_saved_report() {
    let report = base_report(vec![ask_finding(
        "F1",
        "Saved legacy ask with stale peer ID",
        Check {
            holds: Holds::Yes,
            cause: Cause::Change,
            intent: Intent::Stated,
            quote: "Keep behavior.".to_owned(),
            source: "src/lib.rs:1".to_owned(),
            quote_found: true,
            why: "Comment says so.".to_owned(),
            harm: Harm::Serious,
            harm_why: "Same exposure as F10.".to_owned(),
            ..Default::default()
        },
    )]);

    let cli = format::change_review(&report, false);
    assert!(cli.lines().any(|line| line == "     Serious if left"), "{cli}");
    assert!(!cli.contains("Serious if left:"), "{cli}");
    assert!(!cli.contains("Same exposure as F10"), "{cli}");

    let out = review::report_json(&report, false);
    assert_eq!(out["review"]["findings"][0]["check"]["harm"], "serious");
    assert_eq!(out["review"]["findings"][0]["check"]["harmWhy"], "");
}
