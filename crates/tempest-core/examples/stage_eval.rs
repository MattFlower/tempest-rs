//! Measure one stage of Change Review (the check, the reading question or
//! the harm question) with another agent,
//! model or effort, on findings that saved reviews already have
//! (`AI_DOCS/change-review.md`, "Measuring one stage").
//!
//! ```text
//! cargo run --release -p tempest-core --example stage_eval -- \
//!     --reports DIR/reports --cases cases.json --repo LIMITLESS --labels labels.json \
//!     --out OUT [--agent claude|codex|antigravity] [--model M] [--effort E] \
//!     [--stage check|reading|harm] [--ids id,id] [--jobs N] [--grade-only]
//!     [--compare OTHER_OUT]
//! ```
//!
//! For each saved report it rebuilds the case's scratch repository, asks the
//! checker about the findings the report's own checker was asked about, in
//! the same batches, and places each by the check's answers alone. With
//! `--stage reading` or `--stage harm` it keeps the saved check's answers
//! and asks only that question, about the findings the saved check sent to
//! it, and records each answer (`one`/`open`, `serious`/`limited`/`unrated`). What each
//! run printed and cost is saved in `OUT/runs`, so a stopped run resumes and
//! `--grade-only` regrades without running anything. The grade counts the
//! placements by what each finding was judged to be, the recorded defects
//! that reach Fix, and the cost; `--compare` says how often two outputs put
//! a finding in the same place.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tempest_core::change_review::eval::{self, EvalCase, Labels, Truth};
use tempest_core::change_review::replay::{self, BatchRun, HarmReplayMode, SavedStageRun};
use tempest_core::change_review::scope::ChangeScope;
use tempest_core::change_review::settings::RunSettings;
use tempest_core::change_review::{Finding, ReviewReport, Tier};
use tempest_core::config::{AppConfig, PathResolver};
use tempest_core::pr::understanding::{AgentContext, ProcessRunner, ReviewAgentKind};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Check,
    Reading,
    Harm,
}

impl Stage {
    fn as_str(self) -> &'static str {
        match self {
            Stage::Check => "check",
            Stage::Reading => "reading",
            Stage::Harm => "harm",
        }
    }

    /// What a finding's answer can be at this stage, as recorded.
    fn columns(self) -> &'static [&'static str] {
        match self {
            Stage::Check => &["fix", "ask", "follow_up", "withheld", "unanswered"],
            Stage::Reading => &["one", "open", "unanswered"],
            Stage::Harm => &["serious", "limited", "unrated", "unanswered"],
        }
    }

    /// The findings of a saved report this stage asks about.
    fn asked(self, report: &ReviewReport) -> Vec<&Finding> {
        match self {
            Stage::Check => replay::checked(&report.findings),
            Stage::Reading => replay::to_read(&report.findings),
            Stage::Harm => {
                replay::harm_plan(report).items.into_iter().map(|item| item.finding).collect()
            }
        }
    }
}

struct Options {
    stage: Stage,
    reports: PathBuf,
    cases: PathBuf,
    repo: PathBuf,
    labels: PathBuf,
    out: PathBuf,
    agent: ReviewAgentKind,
    settings: RunSettings,
    ids: Vec<String>,
    jobs: usize,
    grade_only: bool,
    compare: Option<PathBuf>,
}

fn options() -> Result<Options, String> {
    let mut args = std::env::args().skip(1);
    let (mut reports, mut cases, mut repo, mut labels, mut out) = (None, None, None, None, None);
    let mut options = Options {
        stage: Stage::Check,
        reports: PathBuf::new(),
        cases: PathBuf::new(),
        repo: PathBuf::new(),
        labels: PathBuf::new(),
        out: PathBuf::new(),
        agent: ReviewAgentKind::Claude,
        settings: RunSettings::default(),
        ids: Vec::new(),
        jobs: 2,
        grade_only: false,
        compare: None,
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--reports" => reports = Some(PathBuf::from(value()?)),
            "--cases" => cases = Some(PathBuf::from(value()?)),
            "--repo" => repo = Some(PathBuf::from(value()?)),
            "--labels" => labels = Some(PathBuf::from(value()?)),
            "--out" => out = Some(PathBuf::from(value()?)),
            "--agent" => {
                options.agent = match value()?.as_str() {
                    "claude" => ReviewAgentKind::Claude,
                    "codex" => ReviewAgentKind::Codex,
                    "antigravity" => ReviewAgentKind::Antigravity,
                    other => {
                        return Err(format!(
                            "--agent is claude, codex or antigravity, not '{other}'"
                        ));
                    }
                }
            }
            "--stage" => {
                options.stage = match value()?.as_str() {
                    "check" => Stage::Check,
                    "reading" => Stage::Reading,
                    "harm" => Stage::Harm,
                    other => {
                        return Err(format!("--stage is check, reading or harm, not '{other}'"));
                    }
                }
            }
            "--model" => options.settings.model = Some(value()?),
            "--effort" => options.settings.effort = Some(value()?),
            "--ids" => options.ids = value()?.split(',').map(|id| id.trim().to_owned()).collect(),
            "--jobs" => {
                options.jobs = value()?.parse().map_err(|_| "--jobs takes a number".to_owned())?
            }
            "--grade-only" => options.grade_only = true,
            "--compare" => options.compare = Some(PathBuf::from(value()?)),
            other => return Err(format!("unknown flag {other}")),
        }
    }
    let need =
        |what: Option<PathBuf>, flag: &str| what.ok_or_else(|| format!("{flag} is required"));
    options.reports = need(reports, "--reports")?;
    options.cases = need(cases, "--cases")?;
    options.repo = need(repo, "--repo")?;
    options.labels = need(labels, "--labels")?;
    options.out = need(out, "--out")?;
    options.jobs = options.jobs.max(1);
    Ok(options)
}

fn sh(dir: &Path, script: &str) -> Result<(), String> {
    let output = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!("`{script}` failed: {}", String::from_utf8_lossy(&output.stderr).trim()))
}

/// As `review_eval` makes it: the case's base as `main`, its head one commit
/// on top, and `evals/` removed.
fn scratch_repository(repo: &Path, case: &EvalCase, dir: &Path) -> Result<(), String> {
    let commit = "git -c user.name=eval -c user.email=eval@example.invalid commit -q --no-verify";
    let tree = |sha: &str| {
        if !sha.chars().all(|c| c.is_ascii_hexdigit()) || sha.is_empty() {
            return Err(format!("'{sha}' is not a commit id"));
        }
        Ok(format!(
            "git -C '{repo}' cat-file -e '{sha}^{{commit}}' && find . -mindepth 1 -maxdepth 1 ! -name .git -exec rm -rf {{}} + && git -C '{repo}' archive {sha} > ../tree.tar && tar -x -f ../tree.tar && rm -f ../tree.tar && rm -rf evals && git add -A",
            repo = repo.display()
        ))
    };
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    sh(dir, "git init -q -b main")?;
    sh(dir, &format!("{} && {commit} -m base", tree(&case.base)?))?;
    sh(dir, &format!("git checkout -q -b change && {} && {commit} -m change", tree(&case.head)?))
}

/// What one report's findings got: the runs, and where each finding went.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    report: String,
    case: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<HarmReplayMode>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    expected_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mismatches: Vec<String>,
    runs: Vec<BatchRun>,
    /// Final finding id to its answer (for the check a tier: `fix`, `ask`,
    /// `follow_up`, `withheld`), or `unanswered`.
    placed: BTreeMap<String, String>,
}

impl Saved {
    fn as_view(&self) -> SavedStageRun<'_> {
        SavedStageRun {
            report: &self.report,
            stage: self.stage.as_deref(),
            mode: self.mode,
            expected_ids: &self.expected_ids,
            mismatches: &self.mismatches,
            runs: &self.runs,
            placed: &self.placed,
        }
    }
}

fn answer_name<T: Serialize>(answer: Option<T>) -> String {
    answer
        .and_then(|answer| serde_json::to_value(answer).ok())
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unanswered".to_owned())
}

fn run_one(options: &Options, report_file: &Path, case: &EvalCase) -> Result<Saved, String> {
    let report: ReviewReport =
        serde_json::from_slice(&std::fs::read(report_file).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let name = report_file.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let harm_plan = if options.stage == Stage::Harm {
        let plan = replay::harm_plan(&report);
        if !plan.mismatches.is_empty() {
            return Err(format!("harm replay mismatch: {}", plan.mismatches.join("; ")));
        }
        Some(plan)
    } else {
        None
    };
    let case_dir = options.out.join("work").join(&name);
    let _ = std::fs::remove_dir_all(&case_dir);
    let dir = case_dir.join("repo");
    scratch_repository(&options.repo, case, &dir)?;
    let scope = ChangeScope::collect(&dir, Path::new("git"), Some("main"))?;
    let request = Some(case.input.prompt.as_str()).filter(|prompt| !prompt.trim().is_empty());
    let (config, resolver) = (AppConfig::default(), PathResolver::default());
    let context = AgentContext {
        config: &config,
        resolver: &resolver,
        secrets: None,
        runner: &ProcessRunner,
    };
    let (agent, settings) = (options.agent, &options.settings);
    let (mode, expected_ids, runs, placed) = match options.stage {
        Stage::Check => {
            let findings = replay::checked(&report.findings);
            let expected_ids = findings.iter().map(|finding| finding.id.clone()).collect();
            let runs = replay::check(&context, &scope, request, &findings, agent, settings);
            let answers = replay::answers(&runs, &scope, request);
            let placed = findings
                .iter()
                .map(|finding| {
                    let tier: Option<Tier> = answers
                        .get(&finding.id)
                        .and_then(|check| replay::placement(finding, check));
                    (finding.id.clone(), answer_name(tier))
                })
                .collect();
            (None, expected_ids, runs, placed)
        }
        Stage::Reading => {
            let findings = replay::to_read(&report.findings);
            let expected_ids = findings.iter().map(|finding| finding.id.clone()).collect();
            let runs = replay::reading(&context, &scope, request, &findings, agent, settings);
            let answers = replay::readings(&runs);
            let placed = findings
                .iter()
                .map(|finding| (finding.id.clone(), answer_name(answers.get(&finding.id))))
                .collect();
            (None, expected_ids, runs, placed)
        }
        Stage::Harm => {
            let plan = harm_plan.as_ref().expect("harm plan built above");
            let runs = replay::harm_for_plan(&context, &scope, plan, agent, settings);
            let answers = replay::harms(&runs);
            let placed = plan
                .items
                .iter()
                .map(|item| (item.finding_id.clone(), answer_name(answers.get(&item.finding_id))))
                .collect();
            (Some(plan.mode), plan.finding_ids(), runs, placed)
        }
    };
    let _ = std::fs::remove_dir_all(&case_dir);
    Ok(Saved {
        report: name,
        case: case.id.clone(),
        stage: Some(options.stage.as_str().to_owned()),
        mode,
        expected_ids,
        mismatches: Vec::new(),
        runs,
        placed,
    })
}

fn saved_path(out: &Path, report: &str) -> PathBuf {
    out.join("runs").join(format!("{report}.json"))
}

fn load_saved(out: &Path) -> (BTreeMap<String, Saved>, Vec<String>) {
    let mut loaded = BTreeMap::new();
    let mut errors = Vec::new();
    let Ok(entries) = std::fs::read_dir(out.join("runs")) else { return (loaded, errors) };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        match std::fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).map_err(|e| e.to_string()))
        {
            Ok(saved) => {
                loaded.insert(saved.report.clone(), saved);
            }
            Err(error) => {
                errors.push(format!("{}: could not read saved run: {error}", path.display()));
            }
        }
    }
    (loaded, errors)
}

fn grade(options: &Options, cases: &BTreeMap<String, EvalCase>, labels: &Labels) -> usize {
    let (saved, mut mismatches) = load_saved(&options.out);
    // Truth by place, as counts.
    let places = options.stage.columns();
    let mut table: BTreeMap<(Truth, &str), usize> = BTreeMap::new();
    let (mut required_fix, mut required_checked, mut required_total) = (0, 0, 0);
    let (mut usd, mut priced, mut batches, mut failed, mut ms) =
        (0.0, 0usize, 0usize, 0usize, 0u64);
    let (mut output_tokens, mut models) = (0u64, std::collections::BTreeSet::new());
    let (mut exact_reports, mut reconstructed_reports) = (0usize, 0usize);
    for (name, run) in &saved {
        let Some(case) = cases.get(&run.case) else {
            mismatches.push(format!("{name}: case '{}' missing from --cases", run.case));
            continue;
        };
        let bytes = match std::fs::read(options.reports.join(format!("{name}.json"))) {
            Ok(bytes) => bytes,
            Err(error) => {
                mismatches.push(format!("{name}: report missing from --reports ({error})"));
                continue;
            }
        };
        let report: ReviewReport = match serde_json::from_slice(&bytes) {
            Ok(report) => report,
            Err(error) => {
                mismatches.push(format!("{name}: report is not valid JSON ({error})"));
                continue;
            }
        };
        let judged = labels.get(&case.id).map(Vec::as_slice).unwrap_or_default();
        let checked: Vec<&Finding> = if options.stage == Stage::Harm {
            let plan = replay::harm_plan(&report);
            match plan.mode {
                HarmReplayMode::Exact => exact_reports += 1,
                HarmReplayMode::Reconstructed => reconstructed_reports += 1,
            }
            mismatches.extend(replay::validate_harm_saved(&plan, &run.as_view()));
            plan.items.into_iter().map(|item| item.finding).collect()
        } else {
            let findings = options.stage.asked(&report);
            let expected_ids: Vec<String> = findings.iter().map(|f| f.id.clone()).collect();
            mismatches.extend(replay::validate_stage_placed(
                options.stage.as_str(),
                &expected_ids,
                &run.as_view(),
            ));
            findings
        };
        for finding in &checked {
            let place = run.placed.get(&finding.id).map(String::as_str).unwrap_or("unanswered");
            let place = places.iter().find(|p| **p == place).copied().unwrap_or("unanswered");
            *table.entry((eval::truth_of(case, judged, finding), place)).or_default() += 1;
        }
        for (index, defect) in case.defects.iter().enumerate() {
            if !defect.required {
                continue;
            }
            required_total += 1;
            let matching: Vec<&&Finding> = checked
                .iter()
                .filter(|finding| eval::is_defect(case, judged, finding, index))
                .collect();
            if !matching.is_empty() {
                required_checked += 1;
            }
            if matching
                .iter()
                .any(|finding| run.placed.get(&finding.id).is_some_and(|p| p == "fix"))
            {
                required_fix += 1;
            }
        }
        for batch in &run.runs {
            batches += 1;
            failed += usize::from(batch.error.is_some());
            ms += batch.ms;
            if let Some(cost) = batch.cost.usd {
                usd += cost;
                priced += 1;
            }
            output_tokens += batch.cost.output_tokens;
            models.extend(batch.cost.models.iter().cloned());
        }
    }
    let count = |truth: Truth, place: &str| table.get(&(truth, place)).copied().unwrap_or(0);
    if options.stage == Stage::Harm {
        println!(
            "{} reports ({exact_reports} exact, {reconstructed_reports} reconstructed), {batches} batches ({failed} failed)",
            saved.len()
        );
    } else {
        println!("{} reports, {batches} batches ({failed} failed)", saved.len());
    }
    let header: Vec<String> = places.iter().map(|place| format!("{place:>10}")).collect();
    println!("{:<26}{}", "", header.join(""));
    for truth in Truth::ALL {
        let row: Vec<String> =
            places.iter().map(|place| format!("{:>10}", count(truth, place))).collect();
        println!("{:<26}{}", truth.label(), row.join(""));
    }
    for place in places {
        let all: usize = Truth::ALL.iter().map(|truth| count(*truth, place)).sum();
        let judged = all - count(Truth::Unjudged, place);
        let brought = count(Truth::Serious, place) + count(Truth::Small, place);
        println!(
            "{place}: {all}; a defect the change brought: {brought} ({}% of {judged} judged)",
            (brought * 100).checked_div(judged).unwrap_or(0)
        );
    }
    if options.stage == Stage::Check {
        let fix: usize = Truth::ALL.iter().map(|truth| count(*truth, "fix")).sum();
        let genuine = count(Truth::Serious, "fix") + count(Truth::Small, "fix");
        let judged_fix = fix - count(Truth::Unjudged, "fix");
        println!(
            "Fix: {fix}, {genuine} genuine ({}% of judged); judgement calls {}, older {}, not defects {}",
            (genuine * 100).checked_div(judged_fix).unwrap_or(0),
            count(Truth::Debatable, "fix"),
            count(Truth::PreExisting, "fix"),
            count(Truth::NotADefect, "fix"),
        );
        println!(
            "Serious defects under Fix: {} of {} checked",
            count(Truth::Serious, "fix"),
            places.iter().map(|place| count(Truth::Serious, place)).sum::<usize>()
        );
        println!(
            "Required defects under Fix: {required_fix} of {required_checked} checked ({required_total} in the cases)"
        );
    }
    print_cost(usd, priced, output_tokens, ms, batches, &models);
    mismatches.extend(compare(options, &saved));
    if !mismatches.is_empty() {
        eprintln!(
            "Detected {} replay/comparison mismatch(es); refusing to treat this score as complete:",
            mismatches.len()
        );
        for mismatch in &mismatches {
            eprintln!("  - {mismatch}");
        }
    }
    mismatches.len()
}

fn print_cost(
    usd: f64,
    priced: usize,
    output_tokens: u64,
    ms: u64,
    batches: usize,
    models: &std::collections::BTreeSet<String>,
) {
    println!(
        "Cost: ${usd:.2} over {priced} priced batches; {output_tokens} output tokens; {:.0} s a batch; models {:?}",
        ms as f64 / batches.max(1) as f64 / 1000.0,
        models
    );
}

fn compare(options: &Options, saved: &BTreeMap<String, Saved>) -> Vec<String> {
    let Some(other) = &options.compare else {
        return Vec::new();
    };
    let (theirs, mut mismatches) = load_saved(other);
    let here_views: BTreeMap<String, SavedStageRun<'_>> =
        saved.iter().map(|(k, v)| (k.clone(), v.as_view())).collect();
    let there_views: BTreeMap<String, SavedStageRun<'_>> =
        theirs.iter().map(|(k, v)| (k.clone(), v.as_view())).collect();
    let comparison = replay::compare_stage_runs(&here_views, &there_views);
    mismatches.extend(comparison.mismatches);
    if !mismatches.is_empty() {
        println!(
            "Against {}: MISMATCH ({} issue(s); overlapping agreement {}/{} is incomplete)",
            other.display(),
            mismatches.len(),
            comparison.same,
            comparison.both
        );
        return mismatches;
    }
    println!(
        "Against {}: same place for {} of {}",
        other.display(),
        comparison.same,
        comparison.both
    );
    for ((from, to), n) in comparison.moves {
        println!("  {from} there, {to} here: {n}");
    }
    Vec::new()
}

fn main() {
    let options = match options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let read = |path: &Path| {
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    };
    let cases: BTreeMap<String, EvalCase> = eval::load_cases(&read(&options.cases))
        .expect("cases")
        .into_iter()
        // Held-out cases are never loaded.
        .filter(|case| !case.held_out())
        .map(|case| (case.id.clone(), case))
        .collect();
    let labels = eval::load_labels(&read(&options.labels)).expect("labels");
    let run_failures = Mutex::new(0usize);
    if !options.grade_only {
        let _ = std::fs::create_dir_all(options.out.join("runs"));
        let mut queue: VecDeque<(PathBuf, EvalCase)> = std::fs::read_dir(&options.reports)
            .expect("reports")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .filter_map(|path| {
                let stem = path.file_stem()?.to_string_lossy().into_owned();
                let id = stem.split('.').next()?.to_owned();
                let case = cases.get(&id)?.clone();
                let wanted = options.ids.is_empty() || options.ids.contains(&id);
                (wanted && !saved_path(&options.out, &stem).exists()).then_some((path, case))
            })
            .collect();
        queue.make_contiguous().sort_by(|a, b| a.0.cmp(&b.0));
        println!("{} reports to replay, {} at a time.", queue.len(), options.jobs);
        let queue = Mutex::new(queue);
        std::thread::scope(|threads| {
            for _ in 0..options.jobs {
                threads.spawn(|| {
                    while let Some((path, case)) = queue.lock().unwrap().pop_front() {
                        let stem =
                            path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                        match run_one(&options, &path, &case) {
                            Ok(saved) => {
                                let failed =
                                    saved.runs.iter().filter(|r| r.error.is_some()).count();
                                let mode = saved
                                    .mode
                                    .map(|m| format!(" [{}]", m.as_str()))
                                    .unwrap_or_default();
                                let json = serde_json::to_vec_pretty(&saved).expect("json");
                                let _ = std::fs::write(saved_path(&options.out, &stem), json);
                                println!("{stem}{mode}: asked ({failed} batches failed)");
                            }
                            Err(error) => {
                                *run_failures.lock().unwrap() += 1;
                                eprintln!("{stem}: {error}");
                            }
                        }
                    }
                });
            }
        });
    }
    let mismatches = grade(&options, &cases, &labels);
    if mismatches > 0 || *run_failures.lock().unwrap() > 0 {
        std::process::exit(1);
    }
}
