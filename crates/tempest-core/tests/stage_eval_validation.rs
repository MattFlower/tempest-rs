//! Offline regression tests for Change Review stage replay validation and
//! `stage_eval` CLI comparison behavior (#6 and #7).

#[allow(dead_code)]
#[path = "../examples/stage_eval.rs"]
mod stage_eval_cli;

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use tempest_core::change_review::replay::{
    BatchRun, HarmInputRecord, HarmReplayMode, HarmStageRecord,
};
use tempest_core::change_review::{
    Cause, Check, Consequence, Finding, Harm, Holds, Intent, Origin, REPORT_SCHEMA_VERSION,
    Reading, ReviewReport, Severity, Tier, Trigger,
};

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn synthetic_finding(id: &str, tier: Tier, check: Option<Check>) -> Finding {
    Finding {
        architecture: false,
        id: id.to_owned(),
        tier,
        severity: Severity::Major,
        title: format!("Synthetic defect {id}"),
        file: "src/app.rs".to_owned(),
        line: 14,
        failure_scenario: format!("Failure path for {id}"),
        consequence: Consequence::WrongResult,
        trigger: Trigger::NormalUse,
        origin: Origin::Introduced,
        evidence: "let value = compute();".to_owned(),
        rule: String::new(),
        security: false,
        focused: false,
        reviewers: vec!["Claude".to_owned()],
        corroborated: false,
        grounded: true,
        why: String::new(),
        withheld_as: None,
        check,
        carried: None,
    }
}

fn fix_check(why: &str) -> Check {
    Check {
        holds: Holds::Yes,
        cause: Cause::Change,
        intent: Intent::None,
        reading: Reading::One,
        why: why.to_owned(),
        harm: Harm::Unrated,
        harm_why: String::new(),
        ..Default::default()
    }
}

fn ask_check(why: &str) -> Check {
    Check {
        holds: Holds::Yes,
        cause: Cause::Change,
        intent: Intent::Stated,
        quote: "preserve existing format".to_owned(),
        source: "request".to_owned(),
        quote_found: true,
        why: why.to_owned(),
        harm: Harm::Serious,
        harm_why: "Silent corruption.".to_owned(),
        ..Default::default()
    }
}

fn follow_up_check(why: &str) -> Check {
    Check {
        holds: Holds::Yes,
        cause: Cause::Before,
        intent: Intent::None,
        why: why.to_owned(),
        harm: Harm::Limited,
        harm_why: String::new(),
        ..Default::default()
    }
}

fn synthetic_report(findings: Vec<Finding>, harm_stage: Option<HarmStageRecord>) -> ReviewReport {
    ReviewReport {
        schema_version: REPORT_SCHEMA_VERSION,
        id: "cr-stage-eval-test".to_owned(),
        worktree: "/tmp/synthetic-worktree".to_owned(),
        repository: None,
        base_name: "main".to_owned(),
        base: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        created_at_ms: 1,
        files_changed: 1,
        additions: 5,
        deletions: 2,
        reviewers: Vec::new(),
        focused: None,
        checker: Some("Claude".to_owned()),
        stages: None,
        request: Some("Fix parser edge cases.".to_owned()),
        invoked_by: None,
        reviewed_tree: None,
        round: None,
        harm_stage,
        findings,
        notes: Vec::new(),
    }
}

struct CliFixture {
    dir: tempfile::TempDir,
}

impl CliFixture {
    fn new(case_id: &str, report_name: &str, report: &ReviewReport) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cases = json!({
            "cases": [{
                "id": case_id,
                "kind": "clean",
                "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "split": "dev",
                "input": { "prompt": "Fix parser edge cases." },
                "defects": []
            }]
        });
        let labels = json!({ "cases": {} });
        write_json(&dir.path().join("cases.json"), &cases);
        write_json(&dir.path().join("labels.json"), &labels);
        write_json(
            &dir.path().join("reports").join(format!("{report_name}.json")),
            &serde_json::to_value(report).unwrap(),
        );
        Self { dir }
    }

    fn write_run(&self, out_name: &str, report_name: &str, payload: &Value) {
        write_json(
            &self.dir.path().join(out_name).join("runs").join(format!("{report_name}.json")),
            payload,
        );
    }

    fn run_grade_only(
        &self,
        stage: &str,
        out_name: &str,
        compare_name: Option<&str>,
    ) -> (i32, String, String) {
        let mut args = vec![
            "--reports".to_owned(),
            self.dir.path().join("reports").to_string_lossy().into_owned(),
            "--cases".to_owned(),
            self.dir.path().join("cases.json").to_string_lossy().into_owned(),
            "--repo".to_owned(),
            self.dir.path().to_string_lossy().into_owned(),
            "--labels".to_owned(),
            self.dir.path().join("labels.json").to_string_lossy().into_owned(),
            "--out".to_owned(),
            self.dir.path().join(out_name).to_string_lossy().into_owned(),
            "--stage".to_owned(),
            stage.to_owned(),
            "--grade-only".to_owned(),
        ];
        if let Some(compare) = compare_name {
            args.push("--compare".to_owned());
            args.push(self.dir.path().join(compare).to_string_lossy().into_owned());
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = stage_eval_cli::run_cli_with_io(args, &mut stdout, &mut stderr);
        (
            code,
            String::from_utf8(stdout).expect("utf8 stdout"),
            String::from_utf8(stderr).expect("utf8 stderr"),
        )
    }
}

#[test]
fn saved_json_preserves_snake_case_expected_ids_and_accepts_camel_case_alias() {
    let saved = stage_eval_cli::Saved {
        report: "synth-1.1".to_owned(),
        case: "synth-1".to_owned(),
        stage: Some("check".to_owned()),
        mode: None,
        expected_ids: vec!["F1".to_owned(), "F2".to_owned()],
        mismatches: Vec::new(),
        runs: vec![BatchRun {
            asked: vec!["F1".to_owned(), "F2".to_owned()],
            ..Default::default()
        }],
        placed: BTreeMap::from([
            ("F1".to_owned(), "fix".to_owned()),
            ("F2".to_owned(), "ask".to_owned()),
        ]),
    };

    // On-disk serialization must preserve snake_case `expected_ids`.
    let serialized = serde_json::to_string(&saved).unwrap();
    assert!(serialized.contains("\"expected_ids\""), "expected snake_case key: {serialized}");
    assert!(!serialized.contains("\"expectedIds\""), "must not serialize camelCase: {serialized}");

    // Round-trip snake_case deserialization.
    let from_snake: stage_eval_cli::Saved = serde_json::from_str(&serialized).unwrap();
    assert_eq!(from_snake.expected_ids, vec!["F1", "F2"]);

    // Input alias: camelCase `expectedIds` deserializes into `expected_ids`.
    let camel_json = json!({
        "report": "synth-1.1",
        "case": "synth-1",
        "stage": "check",
        "expectedIds": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "fix", "F2": "ask" }
    });
    let from_camel: stage_eval_cli::Saved = serde_json::from_value(camel_json).unwrap();
    assert_eq!(from_camel.expected_ids, vec!["F1", "F2"]);

    // Legacy JSON without optional fields deserializes cleanly.
    let legacy_json = json!({
        "report": "synth-1.1",
        "case": "synth-1",
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "fix", "F2": "ask" }
    });
    let from_legacy: stage_eval_cli::Saved = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(from_legacy.stage, None);
    assert_eq!(from_legacy.mode, None);
    assert!(from_legacy.expected_ids.is_empty());
    assert!(from_legacy.mismatches.is_empty());
}

#[test]
fn cli_comparison_rejects_misleading_agreement_from_two_identical_partial_runs() {
    let report = synthetic_report(
        vec![
            synthetic_finding("F1", Tier::Fix, Some(fix_check("defect one"))),
            synthetic_finding("F2", Tier::Ask, Some(ask_check("defect two"))),
        ],
        None,
    );
    let fixture = CliFixture::new("case-partial", "case-partial.1", &report);

    // 1. Two identical partial runs with expected_ids recorded.
    let partial_new = json!({
        "report": "case-partial.1",
        "case": "case-partial",
        "stage": "check",
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F1"] }],
        "placed": { "F1": "fix" }
    });
    fixture.write_run("new-a", "case-partial.1", &partial_new);
    fixture.write_run("new-b", "case-partial.1", &partial_new);
    let (code, stdout, stderr) = fixture.run_grade_only("check", "new-a", Some("new-b"));
    assert_eq!(code, 1, "two identical partial runs must fail CLI with non-zero status");
    assert!(
        stdout.contains("MISMATCH") && stdout.contains("overlapping agreement 1/1 is incomplete"),
        "must not print unqualified 1/1 agreement:\n{stdout}"
    );
    assert!(
        stderr.contains("missing 1 expected finding(s): F2")
            && stderr.contains("other run: case-partial.1"),
        "stderr must report omissions on both runs:\n{stderr}"
    );

    // 2. Two identical partial legacy runs (absent expected_ids & stage):
    //    CLI must validate BOTH against report-derived inputs and refuse 1/1 agreement.
    let partial_legacy = json!({
        "report": "case-partial.1",
        "case": "case-partial",
        "runs": [{ "asked": ["F1"] }],
        "placed": { "F1": "fix" }
    });
    fixture.write_run("leg-a", "case-partial.1", &partial_legacy);
    fixture.write_run("leg-b", "case-partial.1", &partial_legacy);
    let (code, stdout, stderr) = fixture.run_grade_only("check", "leg-a", Some("leg-b"));
    assert_eq!(code, 1, "two identical partial legacy runs must fail CLI");
    assert!(
        stdout.contains("MISMATCH") && stdout.contains("overlapping agreement 1/1 is incomplete"),
        "legacy partial overlap must be labeled incomplete:\n{stdout}"
    );
    assert!(
        stderr
            .contains("other run: case-partial.1: saved run is missing 1 expected finding(s): F2"),
        "baseline legacy omission must be validated against report:\n{stderr}"
    );
}

#[test]
fn cli_comparison_validates_both_runs_and_catches_baseline_only_corruption() {
    let report = synthetic_report(
        vec![
            synthetic_finding("F1", Tier::Fix, Some(fix_check("defect one"))),
            synthetic_finding("F2", Tier::Fix, Some(fix_check("defect two"))),
        ],
        None,
    );
    let fixture = CliFixture::new("case-base", "case-base.1", &report);

    let clean = json!({
        "report": "case-base.1",
        "case": "case-base",
        "stage": "check",
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "fix", "F2": "fix" }
    });
    fixture.write_run("primary", "case-base.1", &clean);

    // 1. Baseline-only saved mismatch.
    let baseline_flagged = json!({
        "report": "case-base.1",
        "case": "case-base",
        "stage": "check",
        "expected_ids": ["F1", "F2"],
        "mismatches": ["corrupt baseline manifest"],
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "fix", "F2": "fix" }
    });
    fixture.write_run("base-flagged", "case-base.1", &baseline_flagged);
    let (code, stdout, stderr) = fixture.run_grade_only("check", "primary", Some("base-flagged"));
    assert_eq!(code, 1);
    assert!(
        stdout.contains("MISMATCH") && stdout.contains("overlapping agreement 2/2 is incomplete"),
        "{stdout}"
    );
    assert!(stderr.contains("corrupt baseline manifest"), "{stderr}");

    // 2. Baseline-only wrong batch key.
    let baseline_wrong_batch = json!({
        "report": "case-base.1",
        "case": "case-base",
        "stage": "check",
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F9"] }],
        "placed": { "F1": "fix", "F2": "fix" }
    });
    fixture.write_run("base-wrong", "case-base.1", &baseline_wrong_batch);
    let (code, stdout, stderr) = fixture.run_grade_only("check", "primary", Some("base-wrong"));
    assert_eq!(code, 1);
    assert!(stdout.contains("MISMATCH"), "{stdout}");
    assert!(
        stderr.contains("other run:") && stderr.contains("unexpected finding(s): F9"),
        "{stderr}"
    );

    // 3. Baseline-only duplicate batch ID.
    let baseline_dup = json!({
        "report": "case-base.1",
        "case": "case-base",
        "stage": "check",
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F1", "F2"] }],
        "placed": { "F1": "fix", "F2": "fix" }
    });
    fixture.write_run("base-dup", "case-base.1", &baseline_dup);
    let (code, _, stderr) = fixture.run_grade_only("check", "primary", Some("base-dup"));
    assert_eq!(code, 1);
    assert!(stderr.contains("duplicate finding(s): F1"), "{stderr}");

    // 4. Baseline-only reordered batch.
    let baseline_reordered = json!({
        "report": "case-base.1",
        "case": "case-base",
        "stage": "check",
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F2", "F1"] }],
        "placed": { "F1": "fix", "F2": "fix" }
    });
    fixture.write_run("base-reorder", "case-base.1", &baseline_reordered);
    let (code, _, stderr) = fixture.run_grade_only("check", "primary", Some("base-reorder"));
    assert_eq!(code, 1);
    assert!(stderr.contains("order") && stderr.contains("differs"), "{stderr}");

    // 5. Baseline-only contradictory camelCase `expectedIds`.
    let baseline_camel_bad = json!({
        "report": "case-base.1",
        "case": "case-base",
        "stage": "check",
        "expectedIds": ["F1", "F3"],
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "fix", "F2": "fix" }
    });
    fixture.write_run("base-camel-bad", "case-base.1", &baseline_camel_bad);
    let (code, _, stderr) = fixture.run_grade_only("check", "primary", Some("base-camel-bad"));
    assert_eq!(code, 1);
    assert!(stderr.contains("expected_ids mismatch"), "{stderr}");

    // 6. Missing baseline runs directory fails instead of silently comparing against empty.
    let (code, stdout, stderr) =
        fixture.run_grade_only("check", "primary", Some("nonexistent-baseline"));
    assert_eq!(code, 1);
    assert!(stdout.contains("MISMATCH"), "{stdout}");
    assert!(stderr.contains("could not read runs directory"), "{stderr}");

    // 7. Primary-only corruption with clean baseline must still refuse unqualified agreement.
    let (code, stdout, stderr) = fixture.run_grade_only("check", "base-flagged", Some("primary"));
    assert_eq!(code, 1);
    assert!(
        stdout.contains("MISMATCH") && stdout.contains("overlapping agreement 2/2 is incomplete"),
        "{stdout}"
    );
    assert!(stderr.contains("corrupt baseline manifest"), "{stderr}");
}

#[test]
fn cli_accepts_valid_legacy_camelcase_and_failed_batches_and_rejects_never_asked() {
    let report = synthetic_report(
        vec![
            synthetic_finding("F1", Tier::Fix, Some(fix_check("reading one"))),
            synthetic_finding("F2", Tier::Fix, Some(fix_check("reading two"))),
        ],
        None,
    );
    let fixture = CliFixture::new("case-valid", "case-valid.1", &report);

    // 1. Valid legacy comparison (both runs omit stage, mode, expected_ids, mismatches).
    let legacy_a = json!({
        "report": "case-valid.1",
        "case": "case-valid",
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "one", "F2": "open" }
    });
    let legacy_b = json!({
        "report": "case-valid.1",
        "case": "case-valid",
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "one", "F2": "one" }
    });
    fixture.write_run("leg-a", "case-valid.1", &legacy_a);
    fixture.write_run("leg-b", "case-valid.1", &legacy_b);
    let (code, stdout, stderr) = fixture.run_grade_only("reading", "leg-a", Some("leg-b"));
    assert_eq!(code, 0, "valid legacy comparison must succeed:\n{stderr}");
    assert!(stdout.contains("same place for 1 of 2"), "{stdout}");
    assert!(stdout.contains("one there, open here: 1"), "{stdout}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");

    // 2. Valid comparison where baseline uses camelCase `expectedIds`.
    let snake_run = json!({
        "report": "case-valid.1",
        "case": "case-valid",
        "stage": "reading",
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "one", "F2": "open" }
    });
    let camel_run = json!({
        "report": "case-valid.1",
        "case": "case-valid",
        "stage": "reading",
        "expectedIds": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "one", "F2": "open" }
    });
    fixture.write_run("snake", "case-valid.1", &snake_run);
    fixture.write_run("camel", "case-valid.1", &camel_run);
    let (code, stdout, stderr) = fixture.run_grade_only("reading", "snake", Some("camel"));
    assert_eq!(code, 0, "camelCase expectedIds alias should validate cleanly:\n{stderr}");
    assert!(stdout.contains("same place for 2 of 2"), "{stdout}");

    // 3. Failed batch (asked expected IDs, recorded unanswered) succeeds, whereas
    //    never-asked unanswered items fail.
    let failed_batch_run = json!({
        "report": "case-valid.1",
        "case": "case-valid",
        "stage": "reading",
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F2"], "error": "agent timed out" }],
        "placed": { "F1": "unanswered", "F2": "unanswered" }
    });
    fixture.write_run("failed-batch", "case-valid.1", &failed_batch_run);
    let (code, stdout, stderr) = fixture.run_grade_only("reading", "failed-batch", None);
    assert_eq!(code, 0, "failed batch covering expected IDs must remain valid:\n{stderr}");
    assert!(stdout.contains("1 batches (1 failed)"), "{stdout}");

    let never_asked_run = json!({
        "report": "case-valid.1",
        "case": "case-valid",
        "stage": "reading",
        "expected_ids": ["F1", "F2"],
        "runs": [],
        "placed": { "F1": "unanswered", "F2": "unanswered" }
    });
    fixture.write_run("never-asked", "case-valid.1", &never_asked_run);
    let (code, _, stderr) = fixture.run_grade_only("reading", "never-asked", None);
    assert_eq!(code, 1, "unanswered items never asked in any batch must fail CLI");
    assert!(
        stderr.contains("batch asked keys are missing 2 expected finding(s): F1, F2"),
        "{stderr}"
    );
}

#[test]
fn cli_comparison_keeps_exact_and_reconstructed_harm_semantics() {
    let findings = vec![
        synthetic_finding("F1", Tier::Ask, Some(ask_check("ask one"))),
        synthetic_finding("F2", Tier::FollowUp, Some(follow_up_check("fu two"))),
    ];
    let exact_report = synthetic_report(
        findings.clone(),
        Some(HarmStageRecord {
            inputs: vec![
                HarmInputRecord {
                    input_key: "F8".into(),
                    finding_id: "F1".into(),
                    batch: 0,
                    answered: true,
                },
                HarmInputRecord {
                    input_key: "F9".into(),
                    finding_id: "F2".into(),
                    batch: 0,
                    answered: false,
                },
            ],
            batch_size: Some(8),
            failed_batches: Vec::new(),
        }),
    );

    let exact_fixture = CliFixture::new("case-harm", "case-harm.1", &exact_report);
    let exact_a = json!({
        "report": "case-harm.1",
        "case": "case-harm",
        "stage": "harm",
        "mode": HarmReplayMode::Exact,
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F8", "F9"], "findingIds": ["F1", "F2"] }],
        "placed": { "F1": "serious", "F2": "limited" }
    });
    let exact_b_failed = json!({
        "report": "case-harm.1",
        "case": "case-harm",
        "stage": "harm",
        "mode": HarmReplayMode::Exact,
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F8", "F9"], "findingIds": ["F1", "F2"], "error": "timeout" }],
        "placed": { "F1": "unanswered", "F2": "unanswered" }
    });
    exact_fixture.write_run("exact-a", "case-harm.1", &exact_a);
    exact_fixture.write_run("exact-b", "case-harm.1", &exact_b_failed);
    let (code, stdout, stderr) = exact_fixture.run_grade_only("harm", "exact-a", Some("exact-b"));
    assert_eq!(code, 0, "exact harm comparison with mapped pre-sort keys must succeed:\n{stderr}");
    assert!(stdout.contains("1 exact, 0 reconstructed"), "{stdout}");
    assert!(stdout.contains("same place for 0 of 2"), "{stdout}");

    // Baseline exact harm run with wrong prompt keys fails CLI comparison.
    let bad_harm_keys = json!({
        "report": "case-harm.1",
        "case": "case-harm",
        "stage": "harm",
        "mode": HarmReplayMode::Exact,
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "serious", "F2": "limited" }
    });
    exact_fixture.write_run("exact-bad", "case-harm.1", &bad_harm_keys);
    let (code, stdout, stderr) = exact_fixture.run_grade_only("harm", "exact-a", Some("exact-bad"));
    assert_eq!(code, 1);
    assert!(stdout.contains("MISMATCH"), "{stdout}");
    assert!(stderr.contains("asked keys"), "{stderr}");

    // Reconstructed legacy harm report: both legacy-vs-legacy and current-reconstructed-vs-legacy succeed.
    let legacy_report = synthetic_report(findings, None);
    let legacy_fixture = CliFixture::new("case-harm-leg", "case-harm-leg.1", &legacy_report);
    let legacy_harm = json!({
        "report": "case-harm-leg.1",
        "case": "case-harm-leg",
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "serious", "F2": "limited" }
    });
    let current_reconstructed_harm = json!({
        "report": "case-harm-leg.1",
        "case": "case-harm-leg",
        "stage": "harm",
        "mode": HarmReplayMode::Reconstructed,
        "expected_ids": ["F1", "F2"],
        "runs": [{ "asked": ["F1", "F2"] }],
        "placed": { "F1": "serious", "F2": "limited" }
    });
    legacy_fixture.write_run("leg-a", "case-harm-leg.1", &legacy_harm);
    legacy_fixture.write_run("leg-b", "case-harm-leg.1", &legacy_harm);
    legacy_fixture.write_run("recon-cur", "case-harm-leg.1", &current_reconstructed_harm);
    let (code, stdout, stderr) = legacy_fixture.run_grade_only("harm", "leg-a", Some("leg-b"));
    assert_eq!(code, 0, "valid reconstructed legacy harm comparison must succeed:\n{stderr}");
    assert!(stdout.contains("0 exact, 1 reconstructed"), "{stdout}");
    assert!(stdout.contains("same place for 2 of 2"), "{stdout}");

    let (code, stdout, stderr) = legacy_fixture.run_grade_only("harm", "recon-cur", Some("leg-a"));
    assert_eq!(
        code, 0,
        "current reconstructed harm run compared with historical legacy harm run must succeed:\n{stderr}"
    );
    assert!(stdout.contains("same place for 2 of 2"), "{stdout}");
}

#[test]
fn cli_accepts_valid_empty_reading_runs() {
    // Report has no findings eligible for reading (`to_read` returns empty).
    let report = synthetic_report(
        vec![synthetic_finding("F1", Tier::Ask, Some(ask_check("stated intent ask")))],
        None,
    );
    let fixture = CliFixture::new("case-empty", "case-empty.1", &report);
    let empty_run = json!({
        "report": "case-empty.1",
        "case": "case-empty",
        "runs": [],
        "placed": {}
    });
    fixture.write_run("empty-a", "case-empty.1", &empty_run);
    fixture.write_run("empty-b", "case-empty.1", &empty_run);
    let (code, stdout, stderr) = fixture.run_grade_only("reading", "empty-a", Some("empty-b"));
    assert_eq!(code, 0, "valid empty reading runs must pass:\n{stderr}");
    assert!(stdout.contains("same place for 0 of 0"), "{stdout}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn cli_rejects_path_traversal_report_stems_and_inconsistent_saved_cases_on_either_side() {
    let dir = tempfile::tempdir().unwrap();
    let report_a = synthetic_report(
        vec![synthetic_finding("F1", Tier::Fix, Some(fix_check("defect in A")))],
        None,
    );
    let cases = json!({
        "cases": [
            {
                "id": "case-a",
                "kind": "real",
                "base": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "split": "dev",
                "input": { "prompt": "Case A." },
                "defects": [{
                    "file": "src/app.rs",
                    "lines": [14, 14],
                    "severity": "major",
                    "required": true,
                    "summary": "Real defect in A"
                }]
            },
            {
                "id": "case-b",
                "kind": "clean",
                "base": "cccccccccccccccccccccccccccccccccccccccc",
                "head": "dddddddddddddddddddddddddddddddddddddddd",
                "split": "dev",
                "input": { "prompt": "Case B." },
                "defects": []
            }
        ]
    });
    let labels = json!({ "cases": {} });
    write_json(&dir.path().join("cases.json"), &cases);
    write_json(&dir.path().join("labels.json"), &labels);
    write_json(
        &dir.path().join("reports").join("case-a.1.json"),
        &serde_json::to_value(&report_a).unwrap(),
    );
    // Decoy report placed outside `--reports` that a traversal stem must never read.
    write_json(&dir.path().join("escaped.1.json"), &serde_json::to_value(&report_a).unwrap());

    let run_cli = |out_name: &str, compare_name: Option<&str>| {
        let mut args = vec![
            "--reports".to_owned(),
            dir.path().join("reports").to_string_lossy().into_owned(),
            "--cases".to_owned(),
            dir.path().join("cases.json").to_string_lossy().into_owned(),
            "--repo".to_owned(),
            dir.path().to_string_lossy().into_owned(),
            "--labels".to_owned(),
            dir.path().join("labels.json").to_string_lossy().into_owned(),
            "--out".to_owned(),
            dir.path().join(out_name).to_string_lossy().into_owned(),
            "--stage".to_owned(),
            "check".to_owned(),
            "--grade-only".to_owned(),
        ];
        if let Some(compare) = compare_name {
            args.push("--compare".to_owned());
            args.push(dir.path().join(compare).to_string_lossy().into_owned());
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = stage_eval_cli::run_cli_with_io(args, &mut stdout, &mut stderr);
        (
            code,
            String::from_utf8(stdout).expect("utf8 stdout"),
            String::from_utf8(stderr).expect("utf8 stderr"),
        )
    };

    // 1. Report stem helper rejects path traversal / dot / empty stems, and CLI
    //    rejects a saved file whose internal report name does not match its stem.
    assert!(stage_eval_cli::is_single_report_stem("case-a.1"));
    assert!(!stage_eval_cli::is_single_report_stem("../escaped.1"));
    assert!(!stage_eval_cli::is_single_report_stem("sub/case-a.1"));
    assert!(!stage_eval_cli::is_single_report_stem(".hidden"));
    assert!(!stage_eval_cli::is_single_report_stem(""));

    let traversal_run = json!({
        "report": "../escaped.1",
        "case": "case-a",
        "stage": "check",
        "expected_ids": ["F1"],
        "runs": [{ "asked": ["F1"] }],
        "placed": { "F1": "fix" }
    });
    write_json(&dir.path().join("trav/runs/case-a.1.json"), &traversal_run);
    let (code, stdout, stderr) = run_cli("trav", None);
    assert_eq!(code, 1, "path-traversal report stem must fail");
    assert!(stderr.contains("does not match filename stem"), "{stderr}");
    // Must not grade the rejected run into Fix counts.
    assert!(stdout.contains("Fix: 0, 0 genuine"), "must skip grading invalid stem:\n{stdout}");

    // Saved file `case-a.1.json` claiming another valid report `case-b.1` cannot suppress case-a.
    let swapped_report_file = json!({
        "report": "case-b.1",
        "case": "case-b",
        "stage": "check",
        "expected_ids": ["F1"],
        "runs": [{ "asked": ["F1"] }],
        "placed": { "F1": "fix" }
    });
    write_json(&dir.path().join("swapped/runs/case-a.1.json"), &swapped_report_file);
    let (code, stdout, stderr) = run_cli("swapped", None);
    assert_eq!(code, 1, "mismatched filename stem vs saved report must fail");
    assert!(
        stderr.contains("saved report 'case-b.1' does not match filename stem 'case-a.1'"),
        "{stderr}"
    );
    assert!(stdout.contains("Fix: 0, 0 genuine"), "{stdout}");

    // 2. Saved run naming report `case-a.1` but valid different `case-b` is rejected
    //    before grading on the primary side.
    let valid_a = json!({
        "report": "case-a.1",
        "case": "case-a",
        "stage": "check",
        "expected_ids": ["F1"],
        "runs": [{ "asked": ["F1"] }],
        "placed": { "F1": "fix" }
    });
    let wrong_case = json!({
        "report": "case-a.1",
        "case": "case-b",
        "stage": "check",
        "expected_ids": ["F1"],
        "runs": [{ "asked": ["F1"] }],
        "placed": { "F1": "fix" }
    });
    write_json(&dir.path().join("good/runs/case-a.1.json"), &valid_a);
    write_json(&dir.path().join("bad-case/runs/case-a.1.json"), &wrong_case);

    let (code, stdout, stderr) = run_cli("bad-case", None);
    assert_eq!(code, 1, "mismatched saved case must fail");
    assert!(stderr.contains("saved case 'case-b' does not match report case 'case-a'"), "{stderr}");
    assert!(stdout.contains("Fix: 0, 0 genuine"), "must not grade wrong case truth:\n{stdout}");

    // 3. Same inconsistent saved case on the `--compare` side is also rejected.
    let (code, stdout, stderr) = run_cli("good", Some("bad-case"));
    assert_eq!(code, 1, "mismatched saved case on comparison side must fail");
    assert!(
        stdout.contains("MISMATCH") && stdout.contains("overlapping agreement 1/1 is incomplete"),
        "{stdout}"
    );
    assert!(
        stderr.contains(
            "other run: case-a.1: saved case 'case-b' does not match report case 'case-a'"
        ),
        "{stderr}"
    );

    // 4. Control sequences in saved mismatch diagnostics are escaped on stderr.
    let ansi_run = json!({
        "report": "case-a.1",
        "case": "case-a",
        "stage": "check",
        "expected_ids": ["F1"],
        "mismatches": ["before\u{001b}[2K\rafter"],
        "runs": [{ "asked": ["F1"] }],
        "placed": { "F1": "fix" }
    });
    write_json(&dir.path().join("ansi/runs/case-a.1.json"), &ansi_run);
    let (code, _, stderr) = run_cli("good", Some("ansi"));
    assert_eq!(code, 1);
    assert!(
        !stderr.contains('\u{001b}') && !stderr.contains('\r'),
        "control chars leaked: {stderr:?}"
    );
    assert!(stderr.contains("before\\u{1b}[2K\\rafter"), "{stderr}");

    // 5. Failed batch with a non-unanswered placement is rejected instead of credited.
    let failed_credited = json!({
        "report": "case-a.1",
        "case": "case-a",
        "stage": "check",
        "expected_ids": ["F1"],
        "runs": [{ "asked": ["F1"], "error": "timeout" }],
        "placed": { "F1": "fix" }
    });
    write_json(&dir.path().join("failed-credit/runs/case-a.1.json"), &failed_credited);
    let (code, _, stderr) = run_cli("failed-credit", None);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("failed batch 0 has non-unanswered placement 'fix' for 'F1'"),
        "{stderr}"
    );
}
