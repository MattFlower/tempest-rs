//! Synthetic offline tests for `examples/pair_evidence.rs`.
//!
//! Covers positive end-to-end flows across Fix/Ask/Follow-up/Withheld tiers,
//! pending Ask context, subset source retention, zero-pair captures
//! (`skipped` and `model`), mismatched/stale/truncated inputs, malformed
//! replies (including repeated JSON object keys inside `reply` and `rawReply`),
//! cryptographic digest provenance, private `0700`/`0600` output handling,
//! atomic `--out` no-overwrite guarantees, and sensitive-log redaction.

#[allow(dead_code)]
#[path = "../examples/pair_evidence.rs"]
mod pair_evidence;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pair_evidence::{
    AuthorizationScopeRule, ExpectedIdentity, ExtractedPairEvidenceFile, IngestedPairEvidenceFile,
    JOINT_VERIFY_PROMPT, NonSensitiveSummary, PAIR_EVIDENCE_SCHEMA_VERSION, PairSelection,
    ResearchExclusionReason, SavedVerifierResultFile, SelectionMode, VERIFIER_CONTRACT_VERSION,
    VerifierAnswerEntry, VerifierJobFile, VerifierReplyEnvelope, VerifierVerdict,
    export_verifier_job, extract_visible_pairs, format_summary, ingest_verifier_result,
    read_private_json, run_with_args, write_private_json,
};
use tempest_core::change_review::eval_capture::{
    CAPTURES_SUBDIR, CapturedPair, CapturedPairSide, EvalPairCapture, PAIR_CAPTURE_SCHEMA_VERSION,
};
use tempest_core::change_review::snapshot::{ReviewSnapshot, SnapshotFile};
use tempest_core::change_review::{
    Cause, Check, CitationProvenance, Consequence, Finding, FocusedRun, Harm, Holds, Intent,
    Origin, REPORT_SCHEMA_VERSION, ReviewReport, ReviewerRun, Round, Severity, Tier, Trigger,
    WithheldAs,
};

const BASE_SHA: &str = "1111111111111111111111111111111111111111";
const HEAD_SHA: &str = "2222222222222222222222222222222222222222";
const REPORT_ID: &str = "cr-synth-pair-001";

const POLLER_SRC: &str = "\
pub fn poll_mergeability(state: &mut State, ok: bool) -> bool {
    if state.pending_ci {
        return false;
    }
    if ok {
        state.stale_warning = None;
        state.attempts = 0;
        return true;
    }
    state.attempts += 1;
    state.attempts >= 3
}
";

const CACHE_SRC: &str = "\
pub fn evict_oldest(entries: &mut Vec<String>, limit: usize) {
    if entries.len() > limit {
        entries.remove(0);
    }
}
";

const HELPER_SRC: &str = "\
pub fn format_warning(msg: &str) -> String {
    format!(\"warning: {msg}\")
}
";

struct SyntheticFixture {
    capture: EvalPairCapture,
    report: ReviewReport,
    snapshot: ReviewSnapshot,
}

fn make_check(holds: Holds, cause: Cause, intent: Intent) -> Check {
    Check { holds, cause, intent, why: "checked against code".to_owned(), ..Default::default() }
}

fn full_round(new_findings: usize) -> Round {
    Round {
        number: 1,
        full_because: Some("full review requested".to_owned()),
        previous: None,
        fix_files: 0,
        fix_additions: 0,
        fix_deletions: 0,
        resolved: 0,
        still_open: 0,
        new_findings,
    }
}

fn base_fixture() -> SyntheticFixture {
    // Final settled report order:
    // F1: Fix pair (research candidate, same file src/poller.rs, preSortId F2, lead Codex)
    // F2: Fix pair (non-research: security=true, same file src/cache.rs, preSortId F1, lead Claude)
    // F3: Ask pair (pending owner decision on src/poller.rs, preSortId F3, lead Claude)
    // F4: FollowUp pair (visible non-Fix on src/helper.rs, preSortId F4, lead Codex)
    // F5: Withheld pair (excluded from emitted pairs/sources, preSortId F5)
    let f1_lead = CapturedPairSide {
        reviewer: 1,
        agent: "Codex".to_owned(),
        slot: 0,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: "src/poller.rs".to_owned(),
        line: 2,
        title: "CANARY_LEAD_TITLE Early return skips mergeability request".to_owned(),
        failure_scenario:
            "CANARY_LEAD_SCENARIO When pending_ci is true, poll_mergeability returns before retrying."
                .to_owned(),
    };
    let f1_other = CapturedPairSide {
        reviewer: 0,
        agent: "Claude".to_owned(),
        slot: 0,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: "src/poller.rs".to_owned(),
        line: 6,
        title: "CANARY_OTHER_TITLE Early return leaves stale warning visible".to_owned(),
        failure_scenario:
            "CANARY_OTHER_SCENARIO Even when ok is true, pending_ci returns before clearing stale_warning."
                .to_owned(),
    };

    let f2_lead = CapturedPairSide {
        reviewer: 0,
        agent: "Claude".to_owned(),
        slot: 1,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: "src/cache.rs".to_owned(),
        line: 2,
        title: "Cache limit allows sensitive burst".to_owned(),
        failure_scenario: "evict_oldest only removes one entry when over limit.".to_owned(),
    };
    let f2_other = CapturedPairSide {
        reviewer: 1,
        agent: "Codex".to_owned(),
        slot: 1,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: "src/cache.rs".to_owned(),
        line: 3,
        title: "Single eviction leaves cache unbounded".to_owned(),
        failure_scenario: "Calling evict_oldest once does not shrink by multiple items.".to_owned(),
    };

    let f3_lead = CapturedPairSide {
        reviewer: 0,
        agent: "Claude".to_owned(),
        slot: 2,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: "src/poller.rs".to_owned(),
        line: 10,
        title: "Attempts increment on every failed poll".to_owned(),
        failure_scenario: "Repeated failed polls increment attempts without backoff.".to_owned(),
    };
    let f3_other = CapturedPairSide {
        reviewer: 1,
        agent: "Codex".to_owned(),
        slot: 2,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: "src/poller.rs".to_owned(),
        line: 11,
        title: "Threshold triggers on third poll".to_owned(),
        failure_scenario: "attempts >= 3 fires immediately on the third failure.".to_owned(),
    };

    let f4_lead = CapturedPairSide {
        reviewer: 1,
        agent: "Codex".to_owned(),
        slot: 3,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: "src/helper.rs".to_owned(),
        line: 2,
        title: "Older warning formatter omits prefix escaping".to_owned(),
        failure_scenario: "format_warning interpolates raw message text unchanged.".to_owned(),
    };
    let f4_other = CapturedPairSide {
        reviewer: 0,
        agent: "Claude".to_owned(),
        slot: 3,
        grounded: true,
        shown: true,
        severity: "major".to_owned(),
        focused: false,
        file: "src/helper.rs".to_owned(),
        line: 2,
        title: "Warning formatter passes control characters".to_owned(),
        failure_scenario: "Control characters in msg are returned directly.".to_owned(),
    };

    let f5_lead = CapturedPairSide {
        reviewer: 0,
        agent: "Claude".to_owned(),
        slot: 4,
        grounded: true,
        shown: false,
        severity: "minor".to_owned(),
        focused: false,
        file: "src/withheld_only.rs".to_owned(),
        line: 1,
        title: "Minor naming nit".to_owned(),
        failure_scenario: "Variable name could be clearer.".to_owned(),
    };
    let f5_other = CapturedPairSide {
        reviewer: 1,
        agent: "Codex".to_owned(),
        slot: 4,
        grounded: true,
        shown: false,
        severity: "minor".to_owned(),
        focused: false,
        file: "src/withheld_only.rs".to_owned(),
        line: 1,
        title: "Minor style nit".to_owned(),
        failure_scenario: "Consider renaming variable.".to_owned(),
    };

    let f1 = Finding {
        architecture: false,
        id: "F1".to_owned(),
        tier: Tier::Fix,
        severity: Severity::Major,
        title: f1_lead.title.clone(),
        file: f1_lead.file.clone(),
        line: f1_lead.line,
        failure_scenario: f1_lead.failure_scenario.clone(),
        consequence: Consequence::WrongResult,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: "if state.pending_ci { return false; }".to_owned(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned(), "Codex".to_owned()],
        corroborated: true,
        grounded: true,
        why: "two reviewers found it independently".to_owned(),
        withheld_as: None,
        check: Some(make_check(Holds::Yes, Cause::Change, Intent::None)),
        carried: None,
    };

    let f2 = Finding {
        architecture: false,
        id: "F2".to_owned(),
        tier: Tier::Fix,
        severity: Severity::Major,
        title: f2_lead.title.clone(),
        file: f2_lead.file.clone(),
        line: f2_lead.line,
        failure_scenario: f2_lead.failure_scenario.clone(),
        consequence: Consequence::SecretLeak,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: "if entries.len() > limit".to_owned(),
        rule: String::new(),
        security: true,
        focused: false,
        reviewers: vec!["Claude".to_owned(), "Codex".to_owned()],
        corroborated: true,
        grounded: true,
        why: "two reviewers found it independently".to_owned(),
        withheld_as: None,
        check: Some(make_check(Holds::Yes, Cause::Change, Intent::None)),
        carried: None,
    };

    let mut f3_check = make_check(Holds::Yes, Cause::Change, Intent::Stated);
    f3_check.quote = "Keep repeated poll threshold at 3".to_owned();
    f3_check.source = "request".to_owned();
    f3_check.quote_found = true;
    f3_check.quote_provenance = Some(CitationProvenance::Request);
    f3_check.harm = Harm::Limited;
    f3_check.harm_why = "May send extra mergeability checks.".to_owned();

    let f3 = Finding {
        architecture: false,
        id: "F3".to_owned(),
        tier: Tier::Ask,
        severity: Severity::Major,
        title: f3_lead.title.clone(),
        file: f3_lead.file.clone(),
        line: f3_lead.line,
        failure_scenario: f3_lead.failure_scenario.clone(),
        consequence: Consequence::LostWork,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: "state.attempts >= 3".to_owned(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned(), "Codex".to_owned()],
        corroborated: true,
        grounded: true,
        why: "stated intent in request".to_owned(),
        withheld_as: None,
        check: Some(f3_check),
        carried: None,
    };

    let f4 = Finding {
        architecture: false,
        id: "F4".to_owned(),
        tier: Tier::FollowUp,
        severity: Severity::Major,
        title: f4_lead.title.clone(),
        file: f4_lead.file.clone(),
        line: f4_lead.line,
        failure_scenario: f4_lead.failure_scenario.clone(),
        consequence: Consequence::WrongResult,
        trigger: Trigger::NormalUse,
        origin: Origin::PreExisting,
        evidence: "format!(\"warning: {msg}\")".to_owned(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned(), "Codex".to_owned()],
        corroborated: true,
        grounded: true,
        why: "pre-existing defect".to_owned(),
        withheld_as: None,
        check: Some(make_check(Holds::Yes, Cause::Before, Intent::None)),
        carried: None,
    };

    let f5 = Finding {
        architecture: false,
        id: "F5".to_owned(),
        tier: Tier::Withheld,
        severity: Severity::Minor,
        title: f5_lead.title.clone(),
        file: f5_lead.file.clone(),
        line: f5_lead.line,
        failure_scenario: f5_lead.failure_scenario.clone(),
        consequence: Consequence::Nuisance,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: String::new(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned(), "Codex".to_owned()],
        corroborated: true,
        grounded: true,
        why: "minor".to_owned(),
        withheld_as: Some(WithheldAs::Minor),
        check: None,
        carried: None,
    };

    let capture = EvalPairCapture {
        schema_version: PAIR_CAPTURE_SCHEMA_VERSION,
        case_id: "synth-001".to_owned(),
        repeat: 1,
        split: "dev".to_owned(),
        report_id: REPORT_ID.to_owned(),
        base: BASE_SHA.to_owned(),
        head: HEAD_SHA.to_owned(),
        reviewers: ["Claude".to_owned(), "Codex".to_owned()],
        pairing_mode: "model".to_owned(),
        reviewer_finding_counts: [5, 5],
        accepted_pairs: vec![
            // Deliberately out of final order and with swapped preSortId vs findingId.
            CapturedPair {
                slot_a: 1,
                slot_b: 1,
                lead_reviewer: 0,
                lead_agent: "Claude".to_owned(),
                pre_sort_id: "F1".to_owned(),
                finding_id: "F2".to_owned(),
                final_tier: "fix".to_owned(),
                side_a: f2_lead,
                side_b: f2_other,
            },
            CapturedPair {
                slot_a: 0,
                slot_b: 0,
                lead_reviewer: 1,
                lead_agent: "Codex".to_owned(),
                pre_sort_id: "F2".to_owned(),
                finding_id: "F1".to_owned(),
                final_tier: "fix".to_owned(),
                side_a: f1_other,
                side_b: f1_lead,
            },
            CapturedPair {
                slot_a: 2,
                slot_b: 2,
                lead_reviewer: 0,
                lead_agent: "Claude".to_owned(),
                pre_sort_id: "F3".to_owned(),
                finding_id: "F3".to_owned(),
                final_tier: "ask".to_owned(),
                side_a: f3_lead,
                side_b: f3_other,
            },
            CapturedPair {
                slot_a: 3,
                slot_b: 3,
                lead_reviewer: 1,
                lead_agent: "Codex".to_owned(),
                pre_sort_id: "F4".to_owned(),
                finding_id: "F4".to_owned(),
                final_tier: "follow_up".to_owned(),
                side_a: f4_other,
                side_b: f4_lead,
            },
            CapturedPair {
                slot_a: 4,
                slot_b: 4,
                lead_reviewer: 0,
                lead_agent: "Claude".to_owned(),
                pre_sort_id: "F5".to_owned(),
                finding_id: "F5".to_owned(),
                final_tier: "withheld".to_owned(),
                side_a: f5_lead,
                side_b: f5_other,
            },
        ],
    };

    let report = ReviewReport {
        schema_version: REPORT_SCHEMA_VERSION,
        id: REPORT_ID.to_owned(),
        worktree: "/tmp/synthetic-worktree-never-write-here".to_owned(),
        repository: None,
        base_name: "main".to_owned(),
        base: BASE_SHA.to_owned(),
        head: HEAD_SHA.to_owned(),
        created_at_ms: 1_700_000_000_000,
        files_changed: 3,
        additions: 20,
        deletions: 4,
        reviewers: vec![
            ReviewerRun {
                agent: "Claude".to_owned(),
                summary: "checked".to_owned(),
                reported: 5,
                error: None,
                model: None,
                effort: None,
            },
            ReviewerRun {
                agent: "Codex".to_owned(),
                summary: "checked".to_owned(),
                reported: 5,
                error: None,
                model: None,
                effort: None,
            },
        ],
        focused: None,
        checker: Some("Claude".to_owned()),
        stages: None,
        request: Some(
            "CANARY_REQUEST Restore mergeability polling and clear stale warnings. Keep repeated poll threshold at 3."
                .to_owned(),
        ),
        invoked_by: Some("cli".to_owned()),
        reviewed_tree: None,
        round: Some(full_round(3)),
        harm_stage: None,
        findings: vec![f1, f2, f3, f4, f5],
        notes: Vec::new(),
    };

    let mut files = BTreeMap::new();
    files.insert(
        "src/poller.rs".to_owned(),
        SnapshotFile { content: POLLER_SRC.to_owned(), truncated: false },
    );
    files.insert(
        "src/cache.rs".to_owned(),
        SnapshotFile { content: CACHE_SRC.to_owned(), truncated: false },
    );
    files.insert(
        "src/helper.rs".to_owned(),
        SnapshotFile { content: HELPER_SRC.to_owned(), truncated: false },
    );
    // src/withheld_only.rs deliberately omitted to prove withheld pairs do not require snapshot files.

    let snapshot = ReviewSnapshot {
        review_id: REPORT_ID.to_owned(),
        worktree: "/tmp/synthetic-worktree-never-write-here".to_owned(),
        base: BASE_SHA.to_owned(),
        head: HEAD_SHA.to_owned(),
        diff_text: String::new(),
        diff_truncated: false,
        files,
    };

    SyntheticFixture { capture, report, snapshot }
}

fn write_eval_dir(root: &Path, fx: &SyntheticFixture) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let eval_dir = root.join("eval-run");
    let stem = format!("{}.{}.json", fx.capture.case_id, fx.capture.repeat);
    let capture_path = eval_dir.join(CAPTURES_SUBDIR).join(&stem);
    let report_path = eval_dir.join("reports").join(&stem);
    let snapshot_path = eval_dir
        .join("data")
        .join("change-reviews")
        .join(format!("{}.snapshot.json", fx.report.id));
    for path in [&capture_path, &report_path, &snapshot_path] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    std::fs::write(&capture_path, serde_json::to_vec_pretty(&fx.capture).unwrap()).unwrap();
    std::fs::write(&report_path, serde_json::to_vec_pretty(&fx.report).unwrap()).unwrap();
    std::fs::write(&snapshot_path, serde_json::to_vec_pretty(&fx.snapshot).unwrap()).unwrap();
    (eval_dir, capture_path, report_path, snapshot_path)
}

fn saved_envelope(
    job: &VerifierJobFile,
    answers: Vec<VerifierAnswerEntry>,
) -> SavedVerifierResultFile {
    SavedVerifierResultFile {
        schema_version: PAIR_EVIDENCE_SCHEMA_VERSION,
        verifier_contract_version: VERIFIER_CONTRACT_VERSION.to_owned(),
        case_id: job.case_id.clone(),
        repeat: job.repeat,
        report_id: job.report_id.clone(),
        snapshot_digest: job.snapshot_digest.clone(),
        job_digest: job.job_digest.clone(),
        run_label: Some("synth-run-1".to_owned()),
        model: Some("synthetic-verifier".to_owned()),
        raw_reply: None,
        reply: Some(VerifierReplyEnvelope { answers }),
    }
}

#[test]
fn positive_end_to_end_cli_and_visibility_across_all_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let fx = base_fixture();
    let (eval_dir, _, _, _) = write_eval_dir(dir.path(), &fx);

    let out_dir = dir.path().join("private-out");
    let extract_out = out_dir.join("extracted.json");
    let job_out = out_dir.join("job.json");
    let result_in = out_dir.join("saved-result.json");
    let ingested_out = out_dir.join("ingested.json");

    // 1. CLI `extract` via `--eval-dir` + `--summary-json`.
    let (summary, stdout) = run_with_args([
        "extract",
        "--eval-dir",
        eval_dir.to_str().unwrap(),
        "--case",
        "synth-001",
        "--repeat",
        "1",
        "--out",
        extract_out.to_str().unwrap(),
        "--summary-json",
    ])
    .expect("extract should succeed");

    // Non-sensitive stdout never leaks private text.
    for canary in
        ["CANARY_LEAD_TITLE", "CANARY_OTHER_SCENARIO", "CANARY_REQUEST", "poll_mergeability"]
    {
        assert!(!stdout.contains(canary), "stdout leaked {canary}: {stdout}");
    }
    let parsed_summary: NonSensitiveSummary = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed_summary, summary);
    assert_eq!(summary.diagnostics.total_accepted_pairs, 5);
    assert_eq!(summary.diagnostics.visible_pairs, 4);
    assert_eq!(summary.diagnostics.fix_pairs, 2);
    assert_eq!(summary.diagnostics.ask_pairs, 1);
    assert_eq!(summary.diagnostics.follow_up_pairs, 1);
    assert_eq!(summary.diagnostics.withheld_pairs, 1);
    assert_eq!(summary.diagnostics.research_candidates, 1);
    assert_eq!(summary.diagnostics.non_research_visible_pairs, 3);
    assert_eq!(summary.diagnostics.research_candidates_with_same_file_pending_ask, 1);
    assert_eq!(summary.diagnostics.exclusion_counts.not_fix, 2);
    assert_eq!(summary.diagnostics.exclusion_counts.security, 1);

    let extracted: ExtractedPairEvidenceFile = read_private_json(&extract_out, "extract").unwrap();
    let ids: Vec<&str> = extracted.pairs.iter().map(|p| p.finding_id.as_str()).collect();
    assert_eq!(ids, vec!["F1", "F2", "F3", "F4"]);
    assert_eq!(extracted.pairs[0].pre_sort_id, "F2");
    assert_eq!(extracted.pairs[0].lead.agent, "Codex");
    assert_eq!(extracted.pairs[0].other.agent, "Claude");
    assert!(extracted.pairs[0].eligibility.is_research_candidate);
    assert_eq!(extracted.pairs[0].authorization.scope_rule, AuthorizationScopeRule::LeadFixOnly);
    assert!(!extracted.pairs[0].authorization.secondary_evidence_grants_authority);
    assert!(!extracted.pairs[0].authorization.edits_applied);
    assert_eq!(extracted.pairs[0].authorization.same_file_pending_ask_ids, vec!["F3"]);

    // Ask pair F3 carries selfAskContext; FollowUp pair F4 is visible non-Fix.
    assert_eq!(extracted.pairs[2].tier, Tier::Ask);
    assert!(extracted.pairs[2].self_ask_context.is_some());
    assert!(extracted.pairs[2].authorization.pending_owner_decision);
    assert!(!extracted.pairs[2].eligibility.is_research_candidate);
    assert_eq!(extracted.pairs[3].tier, Tier::FollowUp);
    assert_eq!(
        extracted.pairs[3].authorization.scope_rule,
        AuthorizationScopeRule::FollowUpOwnerChoice
    );
    assert!(extracted.pairs[3].authorization.pending_owner_decision);
    assert!(!extracted.pairs[3].eligibility.is_research_candidate);

    // 2. CLI `export-verifier` includes all visible tiers (Fix, Ask, Follow-up).
    let (job_summary, job_stdout) = run_with_args([
        "export-verifier",
        "--eval-dir",
        eval_dir.to_str().unwrap(),
        "--case",
        "synth-001",
        "--out",
        job_out.to_str().unwrap(),
    ])
    .expect("export-verifier should succeed");
    assert!(!job_stdout.contains("CANARY_"), "{job_stdout}");
    assert_eq!(job_summary.job_keys_count, Some(4));

    let job: VerifierJobFile = read_private_json(&job_out, "job").unwrap();
    assert_eq!(job.key_order, vec!["K1", "K2", "K3", "K4"]);
    assert!(job.prompt.starts_with(JOINT_VERIFY_PROMPT));
    assert_eq!(job.payload.sources.len(), 3);

    // 3. CLI `ingest-verifier` with all four verdict classes.
    let saved = saved_envelope(
        &job,
        vec![
            VerifierAnswerEntry {
                key: "K1".to_owned(),
                verdict: VerifierVerdict::Additional,
                reason: "CANARY_REASON Early return skips clearing stale_warning on ok=true."
                    .to_owned(),
                test: "CANARY_TEST Call poll_mergeability(pending_ci=true, ok=true) and assert stale_warning is None."
                    .to_owned(),
                file: "src/poller.rs".to_owned(),
                quote: "state.stale_warning = None;".to_owned(),
            },
            VerifierAnswerEntry {
                key: "K2".to_owned(),
                verdict: VerifierVerdict::Covered,
                reason: "Both accounts point to single-item removal in evict_oldest.".to_owned(),
                test: String::new(),
                file: "src/cache.rs".to_owned(),
                quote: "entries.remove(0);".to_owned(),
            },
            VerifierAnswerEntry {
                key: "K3".to_owned(),
                verdict: VerifierVerdict::Additional,
                reason: "Ask-tier finding has an additional boundary observation on attempts."
                    .to_owned(),
                test: "Poll three times and inspect threshold transition.".to_owned(),
                file: "src/poller.rs".to_owned(),
                quote: "state.attempts >= 3".to_owned(),
            },
            VerifierAnswerEntry {
                key: "K4".to_owned(),
                verdict: VerifierVerdict::Uncertain,
                reason: "Supplied context does not specify control-character escaping.".to_owned(),
                test: String::new(),
                file: String::new(),
                quote: String::new(),
            },
        ],
    );
    write_private_json(&result_in, None, &saved).unwrap();

    let (ing_summary, ing_stdout) = run_with_args([
        "ingest-verifier",
        "--eval-dir",
        eval_dir.to_str().unwrap(),
        "--case",
        "synth-001",
        "--job",
        job_out.to_str().unwrap(),
        "--verifier-result",
        result_in.to_str().unwrap(),
        "--out",
        ingested_out.to_str().unwrap(),
    ])
    .expect("ingest-verifier should succeed");

    for canary in ["CANARY_REASON", "CANARY_TEST", "CANARY_LEAD_TITLE", "stale_warning"] {
        assert!(!ing_stdout.contains(canary), "stdout leaked {canary}: {ing_stdout}");
    }
    let vdiag = ing_summary.verifier_diagnostics.as_ref().unwrap();
    assert_eq!(vdiag.pairs_in_job, 4);
    assert_eq!(vdiag.pairs_not_in_job, 0);
    assert_eq!(vdiag.research_candidates_in_job, 1);
    assert_eq!(vdiag.non_research_in_job, 3);
    assert_eq!(vdiag.verdicts.additional, 2);
    assert_eq!(vdiag.verdicts.covered, 1);
    assert_eq!(vdiag.verdicts.uncertain, 1);
    assert_eq!(vdiag.research_candidate_verdicts.additional, 1);
    assert_eq!(vdiag.non_research_verdicts.additional, 1);
    // Only qualifying Fix candidate F1 is marked for study; Ask pair F3 is NOT.
    assert_eq!(vdiag.marked_for_study_count, 1);

    let ingested: IngestedPairEvidenceFile = read_private_json(&ingested_out, "ingested").unwrap();
    let arms1 = ingested.pairs[0].comparison_arms.as_ref().unwrap();
    assert!(arms1.marked_for_study);
    assert!(arms1.eligible_for_fix_comparison);
    assert!(arms1.differs_from_lead_only);
    assert!(arms1.lead_only.additional_test.is_none());
    assert!(arms1.lead_only.additional_reason.is_none());
    assert!(arms1.lead_plus_test.additional_test.is_some());
    assert!(arms1.lead_plus_test.additional_reason.is_none());
    assert!(arms1.lead_plus_test_and_reason.additional_test.is_some());
    assert!(arms1.lead_plus_test_and_reason.additional_reason.is_some());
    assert_eq!(ingested.pairs[0].pair.lead, extracted.pairs[0].lead);
    assert_eq!(ingested.pairs[0].pair.authorization, extracted.pairs[0].authorization);

    // Ask pair F3 stays Ask and is NOT marked for study or Fix comparison.
    let arms3 = ingested.pairs[2].comparison_arms.as_ref().unwrap();
    assert_eq!(ingested.pairs[2].pair.tier, Tier::Ask);
    assert!(arms3.pending_owner_decision);
    assert!(!arms3.marked_for_study);
    assert!(!arms3.eligible_for_fix_comparison);
}

#[test]
fn zero_pair_captures_both_skipped_and_model_are_extractable() {
    let unpaired_fix = Finding {
        architecture: false,
        id: "F1".to_owned(),
        tier: Tier::Fix,
        severity: Severity::Major,
        title: "Single-reviewer bug".to_owned(),
        file: "src/poller.rs".to_owned(),
        line: 2,
        failure_scenario: "Single reviewer observed a bug.".to_owned(),
        consequence: Consequence::WrongResult,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: "if state.pending_ci".to_owned(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned()],
        corroborated: false,
        grounded: true,
        why: "one reviewer only".to_owned(),
        withheld_as: None,
        check: Some(make_check(Holds::Yes, Cause::Change, Intent::None)),
        carried: None,
    };
    let unpaired_ask = Finding {
        id: "F2".to_owned(),
        tier: Tier::Ask,
        title: "Single-reviewer pending ask".to_owned(),
        check: Some(make_check(Holds::Yes, Cause::Change, Intent::Stated)),
        ..unpaired_fix.clone()
    };

    let make_zero_fx = |pairing_mode: &str, counts: [usize; 2], findings: Vec<Finding>| {
        let capture = EvalPairCapture {
            schema_version: PAIR_CAPTURE_SCHEMA_VERSION,
            case_id: "synth-zero".to_owned(),
            repeat: 1,
            split: "dev".to_owned(),
            report_id: "cr-synth-zero".to_owned(),
            base: BASE_SHA.to_owned(),
            head: HEAD_SHA.to_owned(),
            reviewers: ["Claude".to_owned(), "Codex".to_owned()],
            pairing_mode: pairing_mode.to_owned(),
            reviewer_finding_counts: counts,
            accepted_pairs: Vec::new(),
        };
        let report = ReviewReport {
            schema_version: REPORT_SCHEMA_VERSION,
            id: "cr-synth-zero".to_owned(),
            worktree: "/tmp/synthetic-zero-wt".to_owned(),
            repository: None,
            base_name: "main".to_owned(),
            base: BASE_SHA.to_owned(),
            head: HEAD_SHA.to_owned(),
            created_at_ms: 1_700_000_000_000,
            files_changed: 1,
            additions: 4,
            deletions: 1,
            reviewers: vec![
                ReviewerRun {
                    agent: "Claude".to_owned(),
                    summary: String::new(),
                    reported: counts[0],
                    error: None,
                    model: None,
                    effort: None,
                },
                ReviewerRun {
                    agent: "Codex".to_owned(),
                    summary: String::new(),
                    reported: counts[1],
                    error: None,
                    model: None,
                    effort: None,
                },
            ],
            focused: None,
            checker: Some("Claude".to_owned()),
            stages: None,
            request: Some("Clean check".to_owned()),
            invoked_by: Some("cli".to_owned()),
            reviewed_tree: None,
            round: Some(full_round(findings.len())),
            harm_stage: None,
            findings,
            notes: Vec::new(),
        };
        let snapshot = ReviewSnapshot {
            review_id: "cr-synth-zero".to_owned(),
            worktree: "/tmp/synthetic-zero-wt".to_owned(),
            base: BASE_SHA.to_owned(),
            head: HEAD_SHA.to_owned(),
            diff_text: String::new(),
            diff_truncated: false,
            files: BTreeMap::new(),
        };
        (capture, report, snapshot)
    };

    // Case 1a: skipped with zero pairs ([2, 0] with unpaired Fix + Ask).
    let (cap_skip, rep_skip, snap_skip) =
        make_zero_fx("skipped", [2, 0], vec![unpaired_fix.clone(), unpaired_ask.clone()]);
    let ext_skip =
        extract_visible_pairs(&cap_skip, &rep_skip, &snap_skip, &ExpectedIdentity::default())
            .expect("skipped-with-zero capture must extract");
    assert_eq!(ext_skip.provenance.pairing_mode, "skipped");
    assert!(ext_skip.pairs.is_empty());
    assert!(ext_skip.sources.is_empty());
    assert_eq!(ext_skip.diagnostics.total_accepted_pairs, 0);
    assert_eq!(ext_skip.diagnostics.visible_pairs, 0);
    assert_eq!(ext_skip.diagnostics.pending_ask_findings_in_report, 1);
    assert_eq!(ext_skip.pending_asks.len(), 1);
    assert!(export_verifier_job(&ext_skip, &PairSelection::AllVisible).is_err());

    // Case 1b: skipped with zero pairs ([0, 0] clean review).
    let (cap_clean, rep_clean, snap_clean) = make_zero_fx("skipped", [0, 0], Vec::new());
    let ext_clean =
        extract_visible_pairs(&cap_clean, &rep_clean, &snap_clean, &ExpectedIdentity::default())
            .expect("skipped-with-zero clean capture must extract");
    assert!(ext_clean.pairs.is_empty());
    assert!(ext_clean.pending_asks.is_empty());

    // Case 2: model pairing ran with zero accepted pairs ([2, 2]).
    let (cap_model, rep_model, snap_model) =
        make_zero_fx("model", [2, 2], vec![unpaired_fix, unpaired_ask]);
    let ext_model =
        extract_visible_pairs(&cap_model, &rep_model, &snap_model, &ExpectedIdentity::default())
            .expect("model-with-zero capture must extract");
    assert_eq!(ext_model.provenance.pairing_mode, "model");
    assert!(ext_model.pairs.is_empty());
    assert!(ext_model.sources.is_empty());
    assert_eq!(ext_model.diagnostics.total_accepted_pairs, 0);
    assert_eq!(ext_model.diagnostics.visible_pairs, 0);
    assert_eq!(ext_model.diagnostics.pending_ask_findings_in_report, 1);
    assert!(export_verifier_job(&ext_model, &PairSelection::AllVisible).is_err());

    // Consistency guard: pairingMode == "skipped" with non-empty accepted_pairs fails closed.
    let mut bad_skip = base_fixture();
    bad_skip.capture.pairing_mode = "skipped".to_owned();
    assert!(
        extract_visible_pairs(
            &bad_skip.capture,
            &bad_skip.report,
            &bad_skip.snapshot,
            &ExpectedIdentity::default(),
        )
        .is_err()
    );
}

#[test]
fn subset_export_retains_all_visible_paired_files_and_binds_permutation_digest() {
    let fx = base_fixture();
    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();

    let job = export_verifier_job(
        &extracted,
        &PairSelection::ExplicitFindingIds(vec!["F4".to_owned(), "F1".to_owned()]),
    )
    .unwrap();
    assert_eq!(job.selection_mode, SelectionMode::ExplicitFindingIds);
    assert_eq!(job.key_order, vec!["K1", "K2"]);
    assert_eq!(job.mapping.get("K1").map(String::as_str), Some("F4"));
    assert_eq!(job.mapping.get("K2").map(String::as_str), Some("F1"));
    // src/cache.rs (from F2, outside the subset) MUST still be retained in sources.
    let source_keys: Vec<&str> = job.payload.sources.keys().map(String::as_str).collect();
    assert_eq!(source_keys, vec!["src/cache.rs", "src/helper.rs", "src/poller.rs"]);

    // Reversed permutation shares snapshotDigest but produces a distinct jobDigest.
    let rev = export_verifier_job(
        &extracted,
        &PairSelection::ExplicitFindingIds(vec!["F1".to_owned(), "F4".to_owned()]),
    )
    .unwrap();
    assert_eq!(job.snapshot_digest, rev.snapshot_digest);
    assert_ne!(job.job_digest, rev.job_digest);

    // Cross-file quote inside another visible paired file is accepted and flagged transparently.
    let saved = saved_envelope(
        &job,
        vec![
            VerifierAnswerEntry {
                key: "K1".to_owned(),
                verdict: VerifierVerdict::Unsupported,
                reason: "Escaping would change the formatting policy.".to_owned(),
                test: String::new(),
                file: "src/helper.rs".to_owned(),
                quote: "format!(\"warning: {msg}\")".to_owned(),
            },
            VerifierAnswerEntry {
                key: "K2".to_owned(),
                verdict: VerifierVerdict::Additional,
                reason: "Cross-file helper evidence shows warning format interaction.".to_owned(),
                test: "Call poll_mergeability with pending_ci=true and ok=true.".to_owned(),
                file: "src/cache.rs".to_owned(),
                quote: "entries.remove(0);".to_owned(),
            },
        ],
    );
    let ingested = ingest_verifier_result(&extracted, &job, &saved).unwrap();
    assert_eq!(ingested.verifier_diagnostics.pairs_in_job, 2);
    assert_eq!(ingested.verifier_diagnostics.pairs_not_in_job, 2);
    assert_eq!(ingested.verifier_diagnostics.additional_quote_in_pair_files, 0);
    assert_eq!(ingested.verifier_diagnostics.additional_quote_in_other_visible_paired_file, 1);
    let f1 = ingested.pairs.iter().find(|p| p.pair.finding_id == "F1").unwrap();
    assert!(!f1.secondary_evidence.as_ref().unwrap().quote_in_pair_files);
    let f2 = ingested.pairs.iter().find(|p| p.pair.finding_id == "F2").unwrap();
    assert!(!f2.in_verifier_job);
    assert!(f2.secondary_evidence.is_none());
}

#[test]
fn out_refuses_any_preexisting_file_and_preserves_every_byte() {
    let dir = tempfile::tempdir().unwrap();
    let fx = base_fixture();
    let (eval_dir, capture_path, report_path, snapshot_path) = write_eval_dir(dir.path(), &fx);

    // Create a synthetic grade file and a synthetic exported verifier job file.
    let grade_path = eval_dir.join("summary.json");
    let grade_bytes = b"{\"sentinel\":\"original-grade-bytes-must-survive\"}\n".to_vec();
    std::fs::write(&grade_path, &grade_bytes).unwrap();

    let job_dir = dir.path().join("jobs");
    let job_path = job_dir.join("job.json");
    run_with_args([
        "export-verifier",
        "--eval-dir",
        eval_dir.to_str().unwrap(),
        "--case",
        "synth-001",
        "--out",
        job_path.to_str().unwrap(),
    ])
    .expect("initial job export");

    let original_capture = std::fs::read(&capture_path).unwrap();
    let original_report = std::fs::read(&report_path).unwrap();
    let original_snapshot = std::fs::read(&snapshot_path).unwrap();
    let original_job = std::fs::read(&job_path).unwrap();

    // Attempt to point `--out` at each pre-existing artifact: every one MUST fail
    // closed and preserve every single byte!
    for (label, target, expected_bytes) in [
        ("report", &report_path, &original_report),
        ("capture", &capture_path, &original_capture),
        ("snapshot", &snapshot_path, &original_snapshot),
        ("grade", &grade_path, &grade_bytes),
        ("job", &job_path, &original_job),
    ] {
        let err = run_with_args([
            "extract",
            "--eval-dir",
            eval_dir.to_str().unwrap(),
            "--case",
            "synth-001",
            "--out",
            target.to_str().unwrap(),
        ])
        .expect_err(&format!("--out must refuse existing {label} file"));
        assert!(err.contains("already exists"), "unexpected error for {label}: {err}");
        assert_eq!(
            std::fs::read(target).unwrap(),
            *expected_bytes,
            "existing {label} file bytes were modified"
        );
        // No leftover `.tmp-*` files in target's parent directory.
        for entry in std::fs::read_dir(target.parent().unwrap()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".tmp-"), "leftover temp file {name} in {label} dir");
        }
    }
}

#[test]
fn refuses_repeated_json_object_keys_in_reply_raw_reply_and_job() {
    let dir = tempfile::tempdir().unwrap();
    let fx = base_fixture();
    let (eval_dir, _, _, _) = write_eval_dir(dir.path(), &fx);

    let out_dir = dir.path().join("out");
    let job_path = out_dir.join("job.json");
    run_with_args([
        "export-verifier",
        "--eval-dir",
        eval_dir.to_str().unwrap(),
        "--case",
        "synth-001",
        "--candidates-only",
        "--out",
        job_path.to_str().unwrap(),
    ])
    .unwrap();
    let job: VerifierJobFile = read_private_json(&job_path, "job").unwrap();

    // 1. Repeated `"verdict"` key directly inside `reply` JSON object on disk
    //    (must fail before any map collapses `"unsupported"` into `"additional"`).
    let dup_reply_path = out_dir.join("dup-reply.json");
    let dup_reply_json = format!(
        r#"{{
  "schemaVersion": 1,
  "verifierContractVersion": "{VERIFIER_CONTRACT_VERSION}",
  "caseId": "{}",
  "repeat": {},
  "reportId": "{}",
  "snapshotDigest": "{}",
  "jobDigest": "{}",
  "reply": {{
    "answers": [
      {{
        "key": "K1",
        "verdict": "unsupported",
        "verdict": "additional",
        "reason": "Early return skips clearing stale_warning.",
        "test": "Call poll_mergeability with pending_ci=true and ok=true.",
        "file": "src/poller.rs",
        "quote": "state.stale_warning = None;"
      }}
    ]
  }}
}}"#,
        job.case_id, job.repeat, job.report_id, job.snapshot_digest, job.job_digest
    );
    std::fs::write(&dup_reply_path, dup_reply_json).unwrap();
    let err = run_with_args([
        "ingest-verifier",
        "--eval-dir",
        eval_dir.to_str().unwrap(),
        "--case",
        "synth-001",
        "--job",
        job_path.to_str().unwrap(),
        "--verifier-result",
        dup_reply_path.to_str().unwrap(),
        "--out",
        out_dir.join("should-not-exist-1.json").to_str().unwrap(),
    ])
    .expect_err("repeated verdict key inside reply must be refused");
    assert!(err.contains("invalid verifier result JSON"), "{err}");
    assert!(!out_dir.join("should-not-exist-1.json").exists());

    // 2. Repeated `"verdict"` key inside `rawReply` string.
    let dup_raw_reply = SavedVerifierResultFile {
        schema_version: PAIR_EVIDENCE_SCHEMA_VERSION,
        verifier_contract_version: VERIFIER_CONTRACT_VERSION.to_owned(),
        case_id: job.case_id.clone(),
        repeat: job.repeat,
        report_id: job.report_id.clone(),
        snapshot_digest: job.snapshot_digest.clone(),
        job_digest: job.job_digest.clone(),
        run_label: None,
        model: None,
        raw_reply: Some(
            r#"{"answers":[{"key":"K1","verdict":"unsupported","verdict":"additional","reason":"r","test":"t","file":"src/poller.rs","quote":"state.stale_warning = None;"}]}"#
                .to_owned(),
        ),
        reply: None,
    };
    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();
    assert!(
        ingest_verifier_result(&extracted, &job, &dup_raw_reply).is_err(),
        "repeated verdict key inside rawReply must be refused"
    );

    // 3. Repeated `"answers"` key inside `rawReply` string.
    let dup_answers_raw = SavedVerifierResultFile {
        raw_reply: Some(
            r#"{"answers":[],"answers":[{"key":"K1","verdict":"additional","reason":"r","test":"t","file":"src/poller.rs","quote":"state.stale_warning = None;"}]}"#
                .to_owned(),
        ),
        ..dup_raw_reply.clone()
    };
    assert!(
        ingest_verifier_result(&extracted, &job, &dup_answers_raw).is_err(),
        "repeated answers key inside rawReply must be refused"
    );

    // 4. Repeated `"K1"` key inside `VerifierJobFile.mapping` rejected by `OrderedMap`.
    let raw_job_text = std::fs::read_to_string(&job_path).unwrap();
    let dup_job_text = raw_job_text.replacen("\"K1\": \"F1\"", "\"K1\": \"F1\", \"K1\": \"F1\"", 1);
    let dup_job_path = out_dir.join("dup-job.json");
    std::fs::write(&dup_job_path, dup_job_text).unwrap();
    assert!(
        read_private_json::<VerifierJobFile>(&dup_job_path, "verifier job").is_err(),
        "repeated key in job mapping must be refused"
    );
}

#[test]
fn refuses_mismatched_stale_truncated_malformed_and_bad_quote_inputs() {
    // Non-dev split refused.
    let mut fx = base_fixture();
    fx.capture.split = "heldout".to_owned();
    assert!(
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .is_err()
    );

    // Re-review refused.
    let mut fx = base_fixture();
    fx.report.round = Some(Round {
        number: 2,
        full_because: None,
        previous: Some("cr-prev".to_owned()),
        ..Default::default()
    });
    assert!(
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .is_err()
    );

    // Pre-sort IDs substituted for final settled IDs refused (no fuzzy matching).
    let mut fx = base_fixture();
    fx.capture.accepted_pairs[0].finding_id = "F1".to_owned();
    fx.capture.accepted_pairs[1].finding_id = "F2".to_owned();
    assert!(
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .is_err()
    );

    // Mismatched snapshot head refused.
    let mut fx = base_fixture();
    fx.snapshot.head = "3333333333333333333333333333333333333333".to_owned();
    assert!(
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .is_err()
    );

    // Truncated visible paired file refused.
    let mut fx = base_fixture();
    fx.snapshot.files.get_mut("src/cache.rs").unwrap().truncated = true;
    assert!(
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .is_err()
    );

    // Missing visible paired file refused.
    let mut fx = base_fixture();
    fx.snapshot.files.remove("src/helper.rs");
    assert!(
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .is_err()
    );

    // Selecting a withheld finding ID fails closed.
    let fx = base_fixture();
    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();
    assert!(
        export_verifier_job(&extracted, &PairSelection::ExplicitFindingIds(vec!["F5".to_owned()]))
            .is_err()
    );

    let job = export_verifier_job(&extracted, &PairSelection::ResearchCandidates).unwrap();
    let valid_entry = VerifierAnswerEntry {
        key: "K1".to_owned(),
        verdict: VerifierVerdict::Additional,
        reason: "Early return skips clearing stale_warning.".to_owned(),
        test: "Call poll_mergeability with pending_ci=true and ok=true.".to_owned(),
        file: "src/poller.rs".to_owned(),
        quote: "state.stale_warning = None;".to_owned(),
    };

    // Valid rawReply succeeds.
    let mut valid_raw = saved_envelope(&job, vec![valid_entry.clone()]);
    valid_raw.raw_reply = Some(serde_json::to_string(valid_raw.reply.as_ref().unwrap()).unwrap());
    valid_raw.reply = None;
    assert!(ingest_verifier_result(&extracted, &job, &valid_raw).is_ok());

    // Stale jobDigest refused.
    let mut bad_digest = saved_envelope(&job, vec![valid_entry.clone()]);
    bad_digest.job_digest = "sha256:0000".to_owned();
    assert!(ingest_verifier_result(&extracted, &job, &bad_digest).is_err());

    // Snapshot content drift after export refused.
    let mut drifted = base_fixture();
    drifted.snapshot.files.get_mut("src/poller.rs").unwrap().content.push_str("// drift\n");
    let drifted_ext = extract_visible_pairs(
        &drifted.capture,
        &drifted.report,
        &drifted.snapshot,
        &ExpectedIdentity::default(),
    )
    .unwrap();
    assert!(
        ingest_verifier_result(
            &drifted_ext,
            &job,
            &saved_envelope(&job, vec![valid_entry.clone()])
        )
        .is_err()
    );

    // Extra field inside rawReply rejected by deny_unknown_fields.
    let mut extra_field = valid_raw.clone();
    extra_field.raw_reply = Some(
        r#"{"answers":[{"key":"K1","verdict":"additional","reason":"r","test":"t","file":"src/poller.rs","quote":"state.stale_warning = None;","extra":"nope"}]}"#
            .to_owned(),
    );
    assert!(ingest_verifier_result(&extracted, &job, &extra_field).is_err());

    // Non-additional verdict with non-empty test refused.
    let mut bad_test = valid_entry.clone();
    bad_test.verdict = VerifierVerdict::Covered;
    assert!(
        ingest_verifier_result(&extracted, &job, &saved_envelope(&job, vec![bad_test])).is_err()
    );

    // Additional verdict with blank test refused.
    let mut blank_test = valid_entry.clone();
    blank_test.test = "   ".to_owned();
    assert!(
        ingest_verifier_result(&extracted, &job, &saved_envelope(&job, vec![blank_test])).is_err()
    );

    // Quote < 12 chars refused.
    let mut short_quote = valid_entry.clone();
    short_quote.quote = "if ok {".to_owned();
    assert!(
        ingest_verifier_result(&extracted, &job, &saved_envelope(&job, vec![short_quote])).is_err()
    );

    // Non-contiguous ellipsis quote refused.
    let mut ellipsis_quote = valid_entry.clone();
    ellipsis_quote.quote = "if state.pending_ci ... state.attempts >= 3".to_owned();
    assert!(
        ingest_verifier_result(&extracted, &job, &saved_envelope(&job, vec![ellipsis_quote]))
            .is_err()
    );

    // File not in supplied sources refused.
    let mut wrong_file = valid_entry.clone();
    wrong_file.file = "src/not_supplied.rs".to_owned();
    assert!(
        ingest_verifier_result(&extracted, &job, &saved_envelope(&job, vec![wrong_file])).is_err()
    );

    // Uncertain with file but empty quote refused.
    let half_uncertain = VerifierAnswerEntry {
        key: "K1".to_owned(),
        verdict: VerifierVerdict::Uncertain,
        reason: "Insufficient context.".to_owned(),
        test: String::new(),
        file: "src/poller.rs".to_owned(),
        quote: String::new(),
    };
    assert!(
        ingest_verifier_result(&extracted, &job, &saved_envelope(&job, vec![half_uncertain]))
            .is_err()
    );

    // Malformed rawReply error does not leak sensitive canary text.
    let mut malformed = valid_raw;
    malformed.raw_reply = Some("{ CANARY_MALFORMED_SECRET bad json".to_owned());
    let err = ingest_verifier_result(&extracted, &job, &malformed).unwrap_err();
    assert!(!err.contains("CANARY_MALFORMED_SECRET"), "{err}");
}

#[test]
fn tracks_all_research_candidate_exclusion_reasons() {
    let mut fx = base_fixture();
    // Make F1 fail checked_holds_yes, grounded, and different_files simultaneously
    // to verify every exclusion reason and diagnostic counter.
    fx.report.findings[0].check = Some(make_check(Holds::Unsure, Cause::Change, Intent::None));
    fx.report.findings[0].grounded = false;
    fx.capture.accepted_pairs[1].side_a.grounded = false;
    fx.capture.accepted_pairs[1].side_b.grounded = false;
    fx.capture.accepted_pairs[1].side_a.file = "src/helper.rs".to_owned();

    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();
    let p1 = &extracted.pairs[0];
    assert!(!p1.eligibility.is_research_candidate);
    assert_eq!(
        p1.eligibility.exclusion_reasons,
        vec![
            ResearchExclusionReason::NotCheckedHoldsYes,
            ResearchExclusionReason::NotGrounded,
            ResearchExclusionReason::DifferentFiles,
        ]
    );
    assert_eq!(extracted.diagnostics.research_candidates, 0);
    assert_eq!(extracted.diagnostics.exclusion_counts.not_checked_holds_yes, 1);
    assert_eq!(extracted.diagnostics.exclusion_counts.not_grounded, 1);
    assert_eq!(extracted.diagnostics.exclusion_counts.different_files, 1);
    assert_eq!(extracted.diagnostics.exclusion_counts.security, 1);
    assert_eq!(extracted.diagnostics.exclusion_counts.not_fix, 2);
}

#[test]
fn private_permissions_symlink_refusal_worktree_guard_and_debug_redaction() {
    let fx = base_fixture();
    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();

    let dbg = format!("{extracted:?}");
    for canary in
        ["CANARY_LEAD_TITLE", "CANARY_OTHER_SCENARIO", "CANARY_REQUEST", "poll_mergeability"]
    {
        assert!(!dbg.contains(canary), "Debug leaked {canary}: {dbg}");
    }

    let dir = tempfile::tempdir().unwrap();
    let out_file = dir.path().join("private-dir").join("extracted.json");
    write_private_json(&out_file, Some(Path::new(&fx.report.worktree)), &extracted)
        .expect("private write");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = std::fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
        let dir_mode =
            std::fs::metadata(out_file.parent().unwrap()).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);

        // Symlinked output directory refused.
        let real_target = dir.path().join("real-target");
        std::fs::create_dir_all(&real_target).unwrap();
        let sym_dir = dir.path().join("sym-dir");
        std::os::unix::fs::symlink(&real_target, &sym_dir).unwrap();
        assert!(write_private_json(&sym_dir.join("out.json"), None, &extracted).is_err());

        // Symlinked input file refused.
        let sym_in = dir.path().join("sym-in.json");
        std::os::unix::fs::symlink(&out_file, &sym_in).unwrap();
        assert!(read_private_json::<ExtractedPairEvidenceFile>(&sym_in, "extract").is_err());
    }

    // Writing into the reviewed worktree is refused.
    let wt_out = Path::new(&fx.report.worktree).join("private-dir").join("x.json");
    assert!(write_private_json(&wt_out, Some(Path::new(&fx.report.worktree)), &extracted).is_err());
}

#[test]
fn enforces_exact_quote_length_bounds_and_explicit_file_cli_flags() {
    let mut fx = base_fixture();
    let long_line = format!("let exact_241 = \"{}\";\n", "x".repeat(245));
    fx.snapshot.files.get_mut("src/poller.rs").unwrap().content.push_str(&long_line);

    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();
    let job = export_verifier_job(&extracted, &PairSelection::ResearchCandidates).unwrap();

    let make_quote_attempt = |quote: &str| {
        saved_envelope(
            &job,
            vec![VerifierAnswerEntry {
                key: "K1".to_owned(),
                verdict: VerifierVerdict::Covered,
                reason: "Boundary quote check.".to_owned(),
                test: String::new(),
                file: "src/poller.rs".to_owned(),
                quote: quote.to_owned(),
            }],
        )
    };

    // 11 chars -> refused; 12 chars -> accepted.
    assert!(
        ingest_verifier_result(&extracted, &job, &make_quote_attempt(&"x".repeat(11))).is_err()
    );
    assert!(ingest_verifier_result(&extracted, &job, &make_quote_attempt(&"x".repeat(12))).is_ok());
    // 240 chars -> accepted; 241 chars -> refused.
    assert!(
        ingest_verifier_result(&extracted, &job, &make_quote_attempt(&"x".repeat(240))).is_ok()
    );
    assert!(
        ingest_verifier_result(&extracted, &job, &make_quote_attempt(&"x".repeat(241))).is_err()
    );

    // Explicit `--capture --report --snapshot` CLI flags + case/repeat assertions.
    let dir = tempfile::tempdir().unwrap();
    let (_, capture_path, report_path, snapshot_path) = write_eval_dir(dir.path(), &fx);
    let out_file = dir.path().join("explicit-out").join("extracted.json");
    let (summary, _) = run_with_args([
        "extract",
        "--capture",
        capture_path.to_str().unwrap(),
        "--report",
        report_path.to_str().unwrap(),
        "--snapshot",
        snapshot_path.to_str().unwrap(),
        "--case",
        "synth-001",
        "--repeat",
        "1",
        "--out",
        out_file.to_str().unwrap(),
    ])
    .expect("explicit file flags should succeed");
    assert_eq!(summary.case_id, "synth-001");
    assert_eq!(summary.diagnostics.visible_pairs, 4);

    // Mismatched `--case` assertion with explicit flags fails closed.
    let err = run_with_args([
        "extract",
        "--capture",
        capture_path.to_str().unwrap(),
        "--report",
        report_path.to_str().unwrap(),
        "--snapshot",
        snapshot_path.to_str().unwrap(),
        "--case",
        "wrong-case",
        "--out",
        dir.path().join("explicit-out").join("should-not-write.json").to_str().unwrap(),
    ])
    .expect_err("mismatched --case must fail closed");
    assert!(err.contains("caseId"), "{err}");
    assert!(!dir.path().join("explicit-out").join("should-not-write.json").exists());
}

#[test]
fn refuses_stale_result_when_pending_ask_text_changes() {
    let fx = base_fixture();
    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();
    // Export a job selecting only Fix candidate F1 (Ask F3 is NOT in `items`,
    // only in extracted context / `pendingAsks` / `sameFilePendingAsks`).
    let job = export_verifier_job(&extracted, &PairSelection::ResearchCandidates).unwrap();
    let saved = saved_envelope(
        &job,
        vec![VerifierAnswerEntry {
            key: "K1".to_owned(),
            verdict: VerifierVerdict::Additional,
            reason: "Early return skips clearing stale_warning.".to_owned(),
            test: "Call poll_mergeability with pending_ci=true and ok=true.".to_owned(),
            file: "src/poller.rs".to_owned(),
            quote: "state.stale_warning = None;".to_owned(),
        }],
    );
    assert!(ingest_verifier_result(&extracted, &job, &saved).is_ok());

    // Change only the pending Ask finding F3's quote/why text while keeping its
    // findingId, request, pair accounts, and snapshot source bytes identical.
    let mut stale_fx = base_fixture();
    stale_fx.report.findings[2].check.as_mut().unwrap().harm_why =
        "Updated owner-facing Ask rationale.".to_owned();
    let stale_extracted = extract_visible_pairs(
        &stale_fx.capture,
        &stale_fx.report,
        &stale_fx.snapshot,
        &ExpectedIdentity::default(),
    )
    .unwrap();
    let rebuilt_job =
        export_verifier_job(&stale_extracted, &PairSelection::ResearchCandidates).unwrap();
    assert_eq!(rebuilt_job.snapshot_digest, job.snapshot_digest);
    assert_eq!(rebuilt_job.prompt, job.prompt);
    assert_ne!(rebuilt_job.job_digest, job.job_digest);

    let err = ingest_verifier_result(&stale_extracted, &job, &saved)
        .expect_err("changed pending Ask text must invalidate old jobDigest");
    assert!(err.contains("jobDigest"), "{err}");
}

#[test]
fn refuses_existing_nonprivate_output_dir_without_chmod() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fx = base_fixture();
        let extracted = extract_visible_pairs(
            &fx.capture,
            &fx.report,
            &fx.snapshot,
            &ExpectedIdentity::default(),
        )
        .unwrap();

        let shared_dir = dir.path().join("shared-755");
        std::fs::create_dir(&shared_dir).unwrap();
        std::fs::set_permissions(&shared_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let target = shared_dir.join("extracted.json");
        let err = write_private_json(&target, None, &extracted)
            .expect_err("existing 0755 directory must be refused");
        assert!(err.contains("not private"), "{err}");
        assert!(!target.exists());
        let mode_after = std::fs::metadata(&shared_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after, 0o755, "existing directory mode must stay intact");

        // Pre-existing private 0700 directory is accepted cleanly.
        let private_dir = dir.path().join("private-700");
        std::fs::create_dir(&private_dir).unwrap();
        std::fs::set_permissions(&private_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ok_target = private_dir.join("extracted.json");
        write_private_json(&ok_target, None, &extracted).expect("existing 0700 dir accepted");
        assert_eq!(std::fs::metadata(&ok_target).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn credits_focused_pass_count_only_to_the_focused_reviewer() {
    let mut fx = base_fixture();
    // Claude reported 5, Codex reported 4 + 1 focused pass = [5, 5].
    fx.report.reviewers[0].reported = 5;
    fx.report.reviewers[1].reported = 4;
    fx.report.focused = Some(FocusedRun {
        agent: "Codex".to_owned(),
        reported: 1,
        error: None,
        model: None,
        effort: None,
    });
    assert!(
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .is_ok(),
        "focused finding attributed to Codex ([5, 5]) should validate"
    );

    // Misattributing the focused count to Claude ([6, 4]) has the same total (10)
    // and satisfies lower bounds (>= 5 and >= 4), but MUST fail closed.
    let mut misattributed = fx;
    misattributed.capture.reviewer_finding_counts = [6, 4];
    let err = extract_visible_pairs(
        &misattributed.capture,
        &misattributed.report,
        &misattributed.snapshot,
        &ExpectedIdentity::default(),
    )
    .expect_err("focused finding credited to wrong reviewer must be refused");
    assert!(err.contains("reviewerFindingCounts"), "{err}");
}

#[test]
fn refuses_multiline_output_filename_and_sanitizes_summary_path() {
    let dir = tempfile::tempdir().unwrap();
    let fx = base_fixture();
    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();

    let bad_out = dir.path().join("private-out").join("evidence.json\nmarked_for_study=99");
    let err = write_private_json(&bad_out, None, &extracted)
        .expect_err("newline in output basename must be refused");
    assert!(err.contains("invalid file name"), "{err}");

    let summary = NonSensitiveSummary {
        artifact_kind: extracted.artifact_kind.clone(),
        schema_version: PAIR_EVIDENCE_SCHEMA_VERSION,
        case_id: extracted.provenance.case_id.clone(),
        repeat: extracted.provenance.repeat,
        report_id: extracted.provenance.report_id.clone(),
        snapshot_digest: extracted.provenance.snapshot_digest.clone(),
        job_digest: None,
        selection_mode: None,
        job_keys_count: None,
        diagnostics: extracted.diagnostics.clone(),
        verifier_diagnostics: None,
        output_path: "/private/tmp/a\nmarked_for_study=99/evidence.json".to_owned(),
    };
    let text = format_summary(&summary, false).unwrap();
    let out_lines: Vec<&str> = text.lines().filter(|l| l.starts_with("out=")).collect();
    assert_eq!(out_lines.len(), 1);
    assert_eq!(text.lines().count(), 3, "text summary must not gain spurious lines:\n{text}");
    assert!(!text.lines().any(|l| l.starts_with("marked_for_study=")), "{text}");

    // Tab vs literal `\t` in directory names must stay distinct in text summaries.
    let mut tab_summary = summary.clone();
    tab_summary.output_path = "/private/tmp/run\t1/evidence.json".to_owned();
    let mut literal_summary = summary;
    literal_summary.output_path = "/private/tmp/run\\t1/evidence.json".to_owned();
    assert_ne!(
        format_summary(&tab_summary, false).unwrap(),
        format_summary(&literal_summary, false).unwrap(),
    );
}

#[test]
fn validation_errors_and_debug_output_never_echo_private_values_or_filenames() {
    let fx = base_fixture();

    // F4: Debug output on extracted and ingested artifacts must NOT print snapshot filenames.
    let extracted =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap();
    let ext_dbg = format!("{extracted:?}");
    for path in ["src/poller.rs", "src/cache.rs", "src/helper.rs"] {
        assert!(!ext_dbg.contains(path), "extracted Debug leaked filename {path}: {ext_dbg}");
    }
    let job = export_verifier_job(&extracted, &PairSelection::ResearchCandidates).unwrap();
    let saved = saved_envelope(
        &job,
        vec![VerifierAnswerEntry {
            key: "K1".to_owned(),
            verdict: VerifierVerdict::Additional,
            reason: "Early return skips clearing stale_warning.".to_owned(),
            test: "Call poll_mergeability with pending_ci=true and ok=true.".to_owned(),
            file: "src/poller.rs".to_owned(),
            quote: "state.stale_warning = None;".to_owned(),
        }],
    );
    let ingested = ingest_verifier_result(&extracted, &job, &saved).unwrap();
    let ing_dbg = format!("{ingested:?}");
    for path in ["src/poller.rs", "src/cache.rs", "src/helper.rs"] {
        assert!(!ing_dbg.contains(path), "ingested Debug leaked filename {path}: {ing_dbg}");
    }

    // F2 & F3: Untrusted split, preSortId, findingId, and --finding-ids values must never be echoed.
    let mut bad_split = base_fixture();
    bad_split.capture.split = "CANARY_SPLIT_SECRET".to_owned();
    let err = extract_visible_pairs(
        &bad_split.capture,
        &bad_split.report,
        &bad_split.snapshot,
        &ExpectedIdentity::default(),
    )
    .unwrap_err();
    assert!(!err.contains("CANARY_SPLIT_SECRET"), "{err}");

    let mut bad_presort = base_fixture();
    bad_presort.capture.accepted_pairs[0].pre_sort_id = "CANARY_PRESORT_SECRET".to_owned();
    bad_presort.capture.accepted_pairs[1].pre_sort_id = "CANARY_PRESORT_SECRET".to_owned();
    let err = extract_visible_pairs(
        &bad_presort.capture,
        &bad_presort.report,
        &bad_presort.snapshot,
        &ExpectedIdentity::default(),
    )
    .unwrap_err();
    assert!(!err.contains("CANARY_PRESORT_SECRET"), "{err}");

    let mut bad_finding_id = base_fixture();
    bad_finding_id.capture.accepted_pairs[0].finding_id = "CANARY_FINDING_ID_SECRET".to_owned();
    let err = extract_visible_pairs(
        &bad_finding_id.capture,
        &bad_finding_id.report,
        &bad_finding_id.snapshot,
        &ExpectedIdentity::default(),
    )
    .unwrap_err();
    assert!(!err.contains("CANARY_FINDING_ID_SECRET"), "{err}");

    let err = export_verifier_job(
        &extracted,
        &PairSelection::ExplicitFindingIds(vec!["CANARY_PASTED_TITLE_SECRET".to_owned()]),
    )
    .unwrap_err();
    assert!(!err.contains("CANARY_PASTED_TITLE_SECRET"), "{err}");

    let err = export_verifier_job(
        &extracted,
        &PairSelection::ExplicitFindingIds(vec![
            "CANARY_DUP_ID_SECRET".to_owned(),
            "CANARY_DUP_ID_SECRET".to_owned(),
        ]),
    )
    .unwrap_err();
    assert!(!err.contains("CANARY_DUP_ID_SECRET"), "{err}");
}

#[cfg(unix)]
fn run_git_sh(dir: &Path, script: &str) -> String {
    let out = std::process::Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .expect("run sh");
    assert!(
        out.status.success(),
        "script failed: {script}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg(unix)]
fn install_stand_in_agent(
    bin_dir: &Path,
    state_dir: &Path,
    name: &str,
    review_json: &serde_json::Value,
    pairing_json: &serde_json::Value,
    check_json: &serde_json::Value,
    reading_json: &serde_json::Value,
) {
    use std::os::unix::fs::PermissionsExt;

    let root = state_dir.display().to_string();
    std::fs::write(format!("{root}/{name}.review"), review_json.to_string()).unwrap();
    std::fs::write(format!("{root}/{name}.pairing"), pairing_json.to_string()).unwrap();
    std::fs::write(format!("{root}/{name}.check"), check_json.to_string()).unwrap();
    std::fs::write(format!("{root}/{name}.reading"), reading_json.to_string()).unwrap();
    std::fs::write(format!("{root}/{name}.empty"), r#"{"findings":[]}"#).unwrap();

    let script = format!(
        "#!/bin/sh\n\
         prompt=$(/bin/cat)\n\
         case \"$prompt\" in\n\
         'Two reviewers reviewed'*) /bin/cat '{root}/{name}.pairing' ;;\n\
         'You are doing one focused pass'*) /bin/cat '{root}/{name}.empty' ;;\n\
         'You are deciding which review findings'*) /bin/cat '{root}/{name}.check' ;;\n\
         'You are helping order'*) /bin/cat '{root}/{name}.empty' ;;\n\
         'You are checking whether an edit'*) /bin/cat '{root}/{name}.empty' ;;\n\
         'You are helping decide which review findings'*) /bin/cat '{root}/{name}.reading' ;;\n\
         *) /bin/cat '{root}/{name}.review' ;;\n\
         esac\n"
    );
    let path = bin_dir.join(name);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn dev_capture_path_preserves_different_file_unchanged_secondary_source_for_native_extraction() {
    use serde_json::json;
    use tempest_core::change_review::{self, EvalCaptureConfig, ReviewRequest, snapshot};
    use tempest_core::config::{AppConfig, PathResolver, Paths};
    use tempest_core::pr::understanding::{AgentContext, ProcessRunner};

    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(repo_dir.join("src")).unwrap();

    let unchanged_caller_src = "\
pub fn call_poller(state: &mut State) -> bool {
    poll_mergeability(state, true)
}
";
    let withheld_only_src = "\
pub fn minor_style_helper() -> usize { 0 }
";

    // Base commit: all four files exist.
    std::fs::write(repo_dir.join("src/poller.rs"), "pub fn poll_mergeability() -> bool { true }\n")
        .unwrap();
    std::fs::write(repo_dir.join("src/cache.rs"), "pub fn evict_oldest() {}\n").unwrap();
    std::fs::write(repo_dir.join("src/unchanged_caller.rs"), unchanged_caller_src).unwrap();
    std::fs::write(repo_dir.join("src/withheld_only.rs"), withheld_only_src).unwrap();
    run_git_sh(
        &repo_dir,
        "git init -q -b main && git add -A && git -c user.name=t -c user.email=t@example.invalid commit -q -m base",
    );

    // Feature branch: only src/poller.rs and src/cache.rs change;
    // src/unchanged_caller.rs and src/withheld_only.rs remain UNCHANGED.
    run_git_sh(&repo_dir, "git checkout -q -b change");
    std::fs::write(repo_dir.join("src/poller.rs"), POLLER_SRC).unwrap();
    std::fs::write(repo_dir.join("src/cache.rs"), CACHE_SRC).unwrap();
    run_git_sh(
        &repo_dir,
        "git add src/poller.rs src/cache.rs && git -c user.name=t -c user.email=t@example.invalid commit -q -m change",
    );
    let repo_root = std::fs::canonicalize(&repo_dir).unwrap();

    let agent_dir = tmp.path().join("agents");
    let bin_dir = agent_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Pair 0 (different-file Fix): Codex (lead, grounded) cites changed src/poller.rs;
    // Claude (non-lead, ungrounded) cites UNCHANGED src/unchanged_caller.rs with caused_by_file src/poller.rs.
    // Pair 1 (same-file Fix, independent eligible research candidate): both cite changed src/cache.rs.
    // Pair 2 (Withheld): both cite UNCHANGED src/withheld_only.rs as a minor style nit.
    let claude_review = json!({
        "summary": "Reviewed change and callers.",
        "findings": [
            {
                "title": "Poll early return affects unchanged caller",
                "file": "src/unchanged_caller.rs", "line": 2,
                "caused_by_file": "src/poller.rs", "caused_by_line": 2,
                "failure_scenario": "Calling call_poller while pending_ci is true skips clearing stale_warning.",
                "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
                "evidence": "ungrounded secondary quote", "rule": "", "security": false
            },
            {
                "title": "Cache eviction removes only one entry",
                "file": "src/cache.rs", "line": 3,
                "caused_by_file": "src/cache.rs", "caused_by_line": 3,
                "failure_scenario": "evict_oldest leaves multiple excess entries when entries.len() > limit + 1.",
                "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
                "evidence": "entries.remove(0);", "rule": "", "security": false
            },
            {
                "title": "Minor naming nit in withheld helper",
                "file": "src/withheld_only.rs", "line": 1,
                "caused_by_file": "src/poller.rs", "caused_by_line": 2,
                "failure_scenario": "Style nit only.",
                "consequence": "style", "trigger": "normal_use", "origin": "introduced",
                "evidence": "minor_style_helper", "rule": "", "security": false
            }
        ]
    });
    let codex_review = json!({
        "summary": "Reviewed diff.",
        "findings": [
            {
                "title": "Early return skips mergeability update",
                "file": "src/poller.rs", "line": 2,
                "caused_by_file": "src/poller.rs", "caused_by_line": 2,
                "failure_scenario": "When pending_ci is true, poll_mergeability returns false before updating state.",
                "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
                "evidence": "if state.pending_ci {", "rule": "", "security": false
            },
            {
                "title": "Single eviction leaves cache over limit",
                "file": "src/cache.rs", "line": 2,
                "caused_by_file": "src/cache.rs", "caused_by_line": 2,
                "failure_scenario": "evict_oldest only removes one item per call instead of trimming down to limit.",
                "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
                "evidence": "if entries.len() > limit {", "rule": "", "security": false
            },
            {
                "title": "Minor style nit in withheld helper",
                "file": "src/withheld_only.rs", "line": 1,
                "caused_by_file": "src/poller.rs", "caused_by_line": 2,
                "failure_scenario": "Style nit only.",
                "consequence": "style", "trigger": "normal_use", "origin": "introduced",
                "evidence": "minor_style_helper", "rule": "", "security": false
            }
        ]
    });
    let pairs = json!({
        "pairs": [
            { "a": "A1", "b": "B1" },
            { "a": "A2", "b": "B2" },
            { "a": "A3", "b": "B3" }
        ]
    });
    let checks = json!({
        "findings": [
            { "key": "F1", "holds": "yes", "cause": "change", "intent": "none", "why": "confirmed" },
            { "key": "F2", "holds": "yes", "cause": "change", "intent": "none", "why": "confirmed" }
        ]
    });
    let readings = json!({
        "findings": [
            { "key": "F1", "reading": "one" },
            { "key": "F2", "reading": "one" }
        ]
    });
    install_stand_in_agent(
        &bin_dir,
        &agent_dir,
        "claude",
        &claude_review,
        &pairs,
        &checks,
        &readings,
    );
    install_stand_in_agent(
        &bin_dir,
        &agent_dir,
        "codex",
        &codex_review,
        &json!({ "pairs": [] }),
        &json!({ "findings": [] }),
        &json!({ "findings": [] }),
    );

    let config = AppConfig::default();
    let mut search_path = vec![bin_dir.clone()];
    if let Some(sys_path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&sys_path) {
            if dir.join("git").is_file() {
                search_path.push(dir);
                break;
            }
        }
    }
    let resolver = PathResolver::with_search_path(
        std::env::join_paths(&search_path).unwrap().to_string_lossy().into_owned(),
    );
    let context = AgentContext {
        config: &config,
        resolver: &resolver,
        secrets: None,
        runner: &ProcessRunner,
    };

    // 1. Live / non-capture review snapshot remains unchanged (omits unchanged secondary-only & withheld-only files).
    let live_data = tmp.path().join("live-data");
    let live_report = change_review::run_review(
        &context,
        &Paths::new(live_data.clone()),
        &repo_root,
        &ReviewRequest {
            base: Some("main"),
            id: Some("cr-live-unchanged"),
            full: true,
            ..Default::default()
        },
    )
    .unwrap();
    let live_snap = snapshot::load_snapshot(&Paths::new(live_data), &live_report.id).unwrap();
    assert!(!live_snap.files.contains_key("src/unchanged_caller.rs"));
    assert!(!live_snap.files.contains_key("src/withheld_only.rs"));

    // 2. Actual dev capture path (matching review_eval --capture-pairs directory layout).
    let eval_dir = tmp.path().join("eval-out");
    std::fs::create_dir_all(&eval_dir).unwrap();
    let eval_dir = std::fs::canonicalize(&eval_dir).unwrap();
    let eval_data = eval_dir.join("data");

    let captured_report = change_review::run_review(
        &context,
        &Paths::new(eval_data.clone()),
        &repo_root,
        &ReviewRequest {
            base: Some("main"),
            id: Some("cr-dev-cap-native"),
            full: true,
            eval_capture: Some(EvalCaptureConfig {
                eval_dir: eval_dir.clone(),
                split: "dev".to_owned(),
                case_id: "case-diff-sec".to_owned(),
                repeat: 1,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(live_report.findings, captured_report.findings);

    // Save report into review_eval's reports/<case>.<repeat>.json layout and run NATIVE pair_evidence!
    std::fs::create_dir_all(eval_dir.join("reports")).unwrap();
    std::fs::write(
        eval_dir.join("reports/case-diff-sec.1.json"),
        serde_json::to_vec_pretty(&captured_report).unwrap(),
    )
    .unwrap();

    // Confirm saved snapshot has exact bytes for unchanged secondary-only file and omits withheld-only.
    let saved_snap = snapshot::load_snapshot(&Paths::new(eval_data), &captured_report.id).unwrap();
    assert_eq!(
        saved_snap.files.get("src/unchanged_caller.rs").unwrap().content,
        unchanged_caller_src
    );
    assert!(!saved_snap.files.contains_key("src/withheld_only.rs"));

    // Run native `pair_evidence extract` and `export-verifier --candidates-only`!
    let out_dir = tmp.path().join("private-out");
    let extracted_out = out_dir.join("extracted.json");
    let (extract_summary, _) = run_with_args(&[
        "extract".to_owned(),
        "--eval-dir".to_owned(),
        eval_dir.to_string_lossy().into_owned(),
        "--case".to_owned(),
        "case-diff-sec".to_owned(),
        "--repeat".to_owned(),
        "1".to_owned(),
        "--out".to_owned(),
        extracted_out.to_string_lossy().into_owned(),
    ])
    .expect("native pair_evidence extract should succeed with preserved secondary source");
    assert_eq!(extract_summary.diagnostics.visible_pairs, 2);
    assert_eq!(extract_summary.diagnostics.withheld_pairs, 1);
    assert_eq!(extract_summary.diagnostics.visible_paired_files_count, 3);
    assert_eq!(extract_summary.diagnostics.research_candidates, 1);

    let extracted: ExtractedPairEvidenceFile =
        read_private_json(&extracted_out, "extracted").unwrap();
    assert_eq!(extracted.sources.get("src/poller.rs").map(String::as_str), Some(POLLER_SRC));
    assert_eq!(extracted.sources.get("src/cache.rs").map(String::as_str), Some(CACHE_SRC));
    assert_eq!(
        extracted.sources.get("src/unchanged_caller.rs").map(String::as_str),
        Some(unchanged_caller_src)
    );
    assert!(!extracted.sources.contains_key("src/withheld_only.rs"));

    let diff_pair = extracted.pairs.iter().find(|p| p.lead.file == "src/poller.rs").unwrap();
    assert_eq!(diff_pair.other.file, "src/unchanged_caller.rs");
    assert!(!diff_pair.eligibility.is_research_candidate);
    assert!(
        diff_pair.eligibility.exclusion_reasons.contains(&ResearchExclusionReason::DifferentFiles)
    );

    let same_pair = extracted.pairs.iter().find(|p| p.lead.file == "src/cache.rs").unwrap();
    assert_eq!(same_pair.other.file, "src/cache.rs");
    assert!(same_pair.eligibility.is_research_candidate);

    // Export verifier job for eligible research candidates: retains ALL 3 visible paired sources.
    let job_out = out_dir.join("job.json");
    let (job_summary, _) = run_with_args(&[
        "export-verifier".to_owned(),
        "--eval-dir".to_owned(),
        eval_dir.to_string_lossy().into_owned(),
        "--case".to_owned(),
        "case-diff-sec".to_owned(),
        "--repeat".to_owned(),
        "1".to_owned(),
        "--candidates-only".to_owned(),
        "--out".to_owned(),
        job_out.to_string_lossy().into_owned(),
    ])
    .expect("native pair_evidence export-verifier should succeed");
    assert_eq!(job_summary.job_keys_count, Some(1));
    let job: VerifierJobFile = read_private_json(&job_out, "job").unwrap();
    assert_eq!(job.payload.sources.len(), 3);
    assert!(job.payload.sources.contains_key("src/unchanged_caller.rs"));
    assert!(!job.payload.sources.contains_key("src/withheld_only.rs"));
}

#[cfg(unix)]
#[test]
fn offline_capture_helper_restores_missing_secondary_source_and_preserves_fail_closed_limits() {
    use tempest_core::change_review::snapshot::augment_snapshot_for_eval_capture;

    const FILE_CAP_BYTES: usize = 512 * 1024;

    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("source-repo");
    std::fs::create_dir_all(repo_dir.join("src")).unwrap();

    let hist_secondary = "pub fn hist_caller() -> usize { 101 }\n";
    let oversized_secondary = "z".repeat(FILE_CAP_BYTES + 64);

    std::fs::write(repo_dir.join("src/poller.rs"), POLLER_SRC).unwrap();
    std::fs::write(repo_dir.join("src/cache.rs"), CACHE_SRC).unwrap();
    std::fs::write(repo_dir.join("src/helper.rs"), HELPER_SRC).unwrap();
    std::fs::write(repo_dir.join("src/unchanged_secondary.rs"), hist_secondary).unwrap();
    std::fs::write(repo_dir.join("src/oversized_secondary.rs"), &oversized_secondary).unwrap();
    std::fs::write(repo_dir.join("src/filtered_secondary.cfg"), "SECRET=do-not-archive\n").unwrap();
    std::fs::write(repo_dir.join(".gitattributes"), "src/filtered_secondary.cfg filter=redact\n")
        .unwrap();
    std::os::unix::fs::symlink("unchanged_secondary.rs", repo_dir.join("src/symlink_secondary.rs"))
        .unwrap();
    run_git_sh(
        &repo_dir,
        "git init -q -b main && git add -A && git -c user.name=t -c user.email=t@example.invalid commit -q -m reviewed",
    );
    let reviewed_tree = run_git_sh(&repo_dir, "git rev-parse HEAD^{tree}").trim().to_owned();
    let commit_oid = run_git_sh(&repo_dir, "git rev-parse HEAD").trim().to_owned();

    // Advance the repo and dirty the working copy with conflicting bytes and conflicting
    // .gitattributes: augment_snapshot_for_eval_capture(Some(&reviewed_tree)) must strictly
    // read the recorded tree OID and ignore conflicting working-copy bytes/attributes!
    std::fs::write(repo_dir.join("src/unchanged_secondary.rs"), "LIVE_HEAD_MUST_NOT_BE_USED\n")
        .unwrap();
    std::fs::remove_file(repo_dir.join(".gitattributes")).unwrap();
    run_git_sh(
        &repo_dir,
        "git add -A && git -c user.name=t -c user.email=t@example.invalid commit -q -m newer",
    );
    std::fs::write(repo_dir.join("src/unchanged_secondary.rs"), "CONFLICTING_DIRTY_BYTES\n")
        .unwrap();
    std::fs::write(repo_dir.join(".gitattributes"), "src/unchanged_secondary.rs filter=redact\n")
        .unwrap();

    // Build a pre-fix saved (capture, report, snapshot) where a visible pair's non-lead side
    // cites unchanged src/unchanged_secondary.rs, which is MISSING from snapshot.files.
    let set_non_lead_file = |fx: &mut SyntheticFixture, path: &str| {
        let pair = &mut fx.capture.accepted_pairs[0];
        if pair.lead_reviewer == 0 {
            pair.side_b.file = path.to_owned();
        } else {
            pair.side_a.file = path.to_owned();
        }
    };
    let mut fx = base_fixture();
    set_non_lead_file(&mut fx, "src/unchanged_secondary.rs");
    assert!(!fx.snapshot.files.contains_key("src/unchanged_secondary.rs"));

    // Before augmentation: native pair_evidence rightly refuses the entire review.
    let err =
        extract_visible_pairs(&fx.capture, &fx.report, &fx.snapshot, &ExpectedIdentity::default())
            .unwrap_err();
    assert!(err.contains("missing from snapshot"), "{err}");

    // Missing reviewed_tree, arbitrary refs, and commit OIDs fail closed.
    for bad in [None, Some("HEAD"), Some("main"), Some(commit_oid.as_str())] {
        let mut snap_copy = fx.snapshot.clone();
        assert!(
            augment_snapshot_for_eval_capture(&repo_dir, bad, &fx.capture, &mut snap_copy).is_err(),
            "bad={bad:?}"
        );
        assert!(!snap_copy.files.contains_key("src/unchanged_secondary.rs"));
    }

    // Exercise the actual capture helper bound to the recorded reviewedTree OID.
    let mut augmented_snap = fx.snapshot.clone();
    augment_snapshot_for_eval_capture(
        &repo_dir,
        Some(&reviewed_tree),
        &fx.capture,
        &mut augmented_snap,
    )
    .unwrap();
    assert_eq!(
        augmented_snap.files.get("src/unchanged_secondary.rs").unwrap().content,
        hist_secondary
    );
    assert!(!augmented_snap.files.contains_key("src/withheld_only.rs"));

    // Native extraction now succeeds cleanly!
    let extracted = extract_visible_pairs(
        &fx.capture,
        &fx.report,
        &augmented_snap,
        &ExpectedIdentity::default(),
    )
    .unwrap();
    assert_eq!(
        extracted.sources.get("src/unchanged_secondary.rs").map(String::as_str),
        Some(hist_secondary)
    );
    assert!(!extracted.sources.contains_key("src/withheld_only.rs"));

    // Safeguard failure modes: clean-filtered, symlink, missing/deleted, and oversized (>512 KiB)
    // secondary files — including pre-populated entries from finding augmentation — MUST still
    // cause native pair_evidence extraction to fail closed.
    for (bad_path, pre_populate, expected_err) in [
        ("src/filtered_secondary.cfg", false, "missing from snapshot"),
        ("src/filtered_secondary.cfg", true, "missing from snapshot"),
        ("src/symlink_secondary.rs", false, "missing from snapshot"),
        ("src/symlink_secondary.rs", true, "missing from snapshot"),
        ("src/does_not_exist.rs", false, "missing from snapshot"),
        ("src/does_not_exist.rs", true, "missing from snapshot"),
        ("src/oversized_secondary.rs", false, "truncated in snapshot"),
    ] {
        let mut bad_fx = base_fixture();
        set_non_lead_file(&mut bad_fx, bad_path);
        let mut snap_copy = bad_fx.snapshot.clone();
        if pre_populate {
            snap_copy.files.insert(
                bad_path.to_owned(),
                SnapshotFile { content: "prepopulated-from-head\n".to_owned(), truncated: false },
            );
        }
        augment_snapshot_for_eval_capture(
            &repo_dir,
            Some(&reviewed_tree),
            &bad_fx.capture,
            &mut snap_copy,
        )
        .unwrap();
        let err = extract_visible_pairs(
            &bad_fx.capture,
            &bad_fx.report,
            &snap_copy,
            &ExpectedIdentity::default(),
        )
        .unwrap_err();
        assert!(err.contains(expected_err), "path={bad_path} pre={pre_populate}: {err}");
    }
}
