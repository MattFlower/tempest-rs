//! Measure Change Review on changes whose defects are known
//! (`AI_DOCS/change-review.md`, "Measuring it").
//!
//! ```text
//! cargo run --release -p tempest-core --example review_eval -- \
//!     --cases ~/code/limitless/evals/review/cases.json --repo ~/code/limitless --out DIR \
//!     [--split dev|legacy] [--kind real|clean] [--ids id,id] [--limit N] \
//!     [--repeats N] [--jobs N] [--agent claude|codex|antigravity]... \
//!     [--raw codex-review|claude-code-review] \
//!     [--labels FILE] [--repairs FILE] [--capture-pairs] [--grade-only]
//! ```
//!
//! `--labels` names a file of judgements (`eval::Judgement`), by case id:
//! what a claim about a case turned out to be when someone read the code.
//! With it, findings are also counted by that.
//!
//! `--repairs` links an offline executable repair outcomes file
//! (`eval_repairs::RepairOutcomesFile`, `schemaVersion: 1`) by stable identifiers
//! (`caseId`, `repeat`, optional `reportId`, `defectIndex`, `findingIds`),
//! reporting baseline failure, positive control, post-repair status (including
//! partial multi-path coverage), unrelated regressions, and missing evidence
//! separately from review credit. Tempest never executes repository-supplied
//! checks.
//!
//! `--capture-pairs` opts into dev-only private capture of accepted reviewer
//! pairs (original slots, winning lead, individual grounding, and private
//! scenario text mapped to final post-settlement finding IDs) under
//! `DIR/captures/<case_id>.<repeat>.json` (mode `0600`). Off by default; fails
//! closed outside `dev` split or when combined with `--raw`.
//!
//! `--raw` measures an agent's own review command instead of Change Review:
//! it is run on the case as shipped (no request, no prompt of ours), and what
//! it reports is graded as what it would have fixed: its lowest ratings
//! (Codex P3; Claude "nit") stand for withheld, everything else for Fix.
//!
//! Every review runs two real agents for several minutes: `--limit` and
//! `--ids` keep a run small, and a run that is stopped picks up where it left
//! off, since each report is saved in `DIR/reports` as it finishes.
//! `--grade-only` grades what is saved without running anything.
//!
//! Each case is reviewed in a scratch repository made from the two commits
//! alone, with the `evals` folder removed: the reviewers cannot read the
//! answers, or the later commits that fixed the defects.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use tempest_core::change_review::eval::{self, CaseKind, CreditStatus, EvalCase, LevelEvidence};
use tempest_core::change_review::{
    self, EvalCaptureConfig, EvalPairCapture, ReviewReport, ReviewRequest, eval_capture,
    eval_repairs,
};
use tempest_core::config::{AppConfig, PathResolver, Paths};
use tempest_core::pr::understanding::{AgentContext, ProcessRunner, ReviewAgentKind};

#[derive(Default)]
struct Options {
    cases: PathBuf,
    repo: PathBuf,
    out: PathBuf,
    split: Option<String>,
    kind: Option<CaseKind>,
    ids: Vec<String>,
    limit: Option<usize>,
    repeats: usize,
    jobs: usize,
    agents: Vec<ReviewAgentKind>,
    raw: Option<Raw>,
    /// Judgements of what findings turned out to be.
    labels: Option<PathBuf>,
    /// Offline executable repair outcomes to link by stable identifiers.
    repairs: Option<PathBuf>,
    /// Opt-in dev-only capture of accepted reviewer pairs into `out/captures/`.
    capture_pairs: bool,
    grade_only: bool,
}

/// An agent's own review command.
#[derive(Clone, Copy)]
enum Raw {
    CodexReview,
    ClaudeCodeReview,
}

fn options() -> Result<Options, String> {
    let mut options = Options { repeats: 1, jobs: 1, ..Default::default() };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        let number =
            |text: String| text.parse::<usize>().map_err(|_| format!("'{text}' is not a number"));
        match flag.as_str() {
            "--cases" => options.cases = value()?.into(),
            "--repo" => options.repo = value()?.into(),
            "--out" => options.out = value()?.into(),
            "--split" => options.split = Some(value()?),
            "--kind" => {
                options.kind = Some(match value()?.as_str() {
                    "real" => CaseKind::Real,
                    "clean" => CaseKind::Clean,
                    other => return Err(format!("--kind is real or clean, not '{other}'")),
                })
            }
            "--ids" => options.ids = value()?.split(',').map(str::to_owned).collect(),
            "--limit" => options.limit = Some(number(value()?)?),
            "--repeats" => options.repeats = number(value()?)?.max(1),
            "--jobs" => options.jobs = number(value()?)?.clamp(1, 4),
            "--agent" => options.agents.push(match value()?.as_str() {
                "claude" => ReviewAgentKind::Claude,
                "codex" => ReviewAgentKind::Codex,
                "antigravity" => ReviewAgentKind::Antigravity,
                other => {
                    return Err(format!("--agent is claude, codex or antigravity, not '{other}'"));
                }
            }),
            "--raw" => {
                options.raw = Some(match value()?.as_str() {
                    "codex-review" => Raw::CodexReview,
                    "claude-code-review" => Raw::ClaudeCodeReview,
                    other => return Err(format!("Unknown --raw '{other}'")),
                })
            }
            "--labels" => options.labels = Some(PathBuf::from(value()?)),
            "--repairs" => options.repairs = Some(PathBuf::from(value()?)),
            "--capture-pairs" => options.capture_pairs = true,
            "--grade-only" => options.grade_only = true,
            other => return Err(format!("Unknown option {other}")),
        }
    }
    for (name, path) in [("--cases", &options.cases), ("--out", &options.out)] {
        if path.as_os_str().is_empty() {
            return Err(format!("{name} is required"));
        }
    }
    if !options.grade_only && options.repo.as_os_str().is_empty() {
        return Err("--repo is required".to_owned());
    }
    if options.capture_pairs && options.raw.is_some() {
        return Err("--capture-pairs cannot be combined with --raw".to_owned());
    }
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

/// A repository holding the case's base as `main` and its head as one
/// commit on top, and nothing else of where they came from.
fn scratch_repository(repo: &Path, case: &EvalCase, dir: &Path) -> Result<(), String> {
    let commit = "git -c user.name=eval -c user.email=eval@example.invalid commit -q --no-verify";
    let tree = |sha: &str| {
        if !sha.chars().all(|c| c.is_ascii_hexdigit()) || sha.is_empty() {
            return Err(format!("'{sha}' is not a commit id"));
        }
        // Everything but .git goes, then the commit's files come in. The
        // commit is checked for first: a pipe hides `git archive` failing,
        // and what is left then is an empty tree that reads as "the change
        // deletes everything".
        Ok(format!(
            "git -C '{repo}' cat-file -e '{sha}^{{commit}}' && find . -mindepth 1 -maxdepth 1 ! -name .git -exec rm -rf {{}} + && git -C '{repo}' archive {sha} > ../tree.tar && tar -x -f ../tree.tar && rm -f ../tree.tar && rm -rf evals && git add -A",
            repo = repo.display()
        ))
    };
    // The repository is a folder inside the case's own, which also holds
    // the archive while it is unpacked.
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    sh(dir, "git init -q -b main")?;
    sh(dir, &format!("{} && {commit} -m base", tree(&case.base)?))?;
    sh(dir, &format!("git checkout -q -b change && {} && {commit} -m change", tree(&case.head)?))
}

/// Whether a review of this case is under way in another run on the same
/// folder: its scratch folder is there and was made in the last hour.
fn claimed(options: &Options, id: &str, repeat: usize) -> bool {
    let dir = options.out.join("work").join(format!("{id}.{repeat}"));
    std::fs::metadata(dir)
        .and_then(|meta| meta.modified())
        .is_ok_and(|made| made.elapsed().is_ok_and(|age| age.as_secs() < 3600))
}

fn report_path(out: &Path, id: &str, repeat: usize) -> PathBuf {
    out.join("reports").join(format!("{id}.{repeat}.json"))
}

fn capture_path(out: &Path, id: &str, repeat: usize) -> PathBuf {
    out.join(eval_capture::CAPTURES_SUBDIR).join(format!("{id}.{repeat}.json"))
}

fn resolve_abs(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|error| format!("Cannot resolve current directory: {error}"))?
            .join(path))
    }
}

/// Fail closed when `--capture-pairs` would write into the source `--repo`
/// checkout or a real Tempest config/data directory.
fn validate_capture_isolation(options: &Options) -> Result<(), String> {
    let eval_dir = resolve_abs(&options.out)?;
    eval_capture::validate_eval_dir(&eval_dir)?;
    let probe = EvalCaptureConfig {
        eval_dir,
        split: eval_capture::ALLOWED_CAPTURE_SPLIT.to_owned(),
        case_id: "probe".to_owned(),
        repeat: 1,
    };
    let default_paths = Paths::from_env();
    probe.validate_outside("Tempest's data directory", default_paths.root())?;
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let config_root = PathBuf::from(home).join(".config");
        for name in ["tempest", "tempest3-dev"] {
            probe.validate_outside("Tempest's data directory", &config_root.join(name))?;
        }
    }
    if !options.repo.as_os_str().is_empty() {
        let repo_abs = resolve_abs(&options.repo)?;
        probe.validate_outside("the source --repo checkout", &repo_abs)?;
        if let Ok(output) = Command::new("git")
            .args(["-C"])
            .arg(&repo_abs)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            && output.status.success()
        {
            let toplevel = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !toplevel.is_empty() {
                probe.validate_outside("the source --repo checkout", Path::new(&toplevel))?;
            }
        }
    }
    Ok(())
}

/// Fail closed if `--capture-pairs` is requested on an output directory that
/// already contains saved reports without valid matching pair captures.
fn verify_existing_captures(options: &Options, cases: &[EvalCase]) -> Result<(), String> {
    let mut problems = Vec::new();
    for case in cases {
        for repeat in 1..=options.repeats {
            let rpath = report_path(&options.out, &case.id, repeat);
            if !rpath.exists() {
                continue;
            }
            let report: ReviewReport = match std::fs::read(&rpath)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<ReviewReport>(&bytes).ok())
            {
                Some(report) if !report.id.is_empty() => report,
                _ => {
                    problems.push(format!(
                        "{} #{repeat}: existing report is unreadable or has an empty id",
                        case.id
                    ));
                    continue;
                }
            };
            let cpath = capture_path(&options.out, &case.id, repeat);
            let meta = match std::fs::symlink_metadata(&cpath) {
                Ok(meta) => meta,
                Err(_) => {
                    problems.push(format!(
                        "{} #{repeat}: existing report ({}) has no matching capture file",
                        case.id, report.id
                    ));
                    continue;
                }
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                problems.push(format!(
                    "{} #{repeat}: capture path is not a regular non-symlink file",
                    case.id
                ));
                continue;
            }
            let capture: EvalPairCapture = match std::fs::read(&cpath)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            {
                Some(capture) => capture,
                None => {
                    problems.push(format!(
                        "{} #{repeat}: capture file is unreadable or invalid JSON",
                        case.id
                    ));
                    continue;
                }
            };
            if capture.schema_version != eval_capture::PAIR_CAPTURE_SCHEMA_VERSION
                || capture.split != eval_capture::ALLOWED_CAPTURE_SPLIT
                || capture.case_id != case.id
                || capture.repeat != repeat
                || capture.report_id != report.id
            {
                problems.push(format!(
                    "{} #{repeat}: capture metadata does not match existing report ({})",
                    case.id, report.id
                ));
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(format!(
        "--capture-pairs refused: existing reports lack matching pair captures (use a fresh --out directory or remove the uncaptured reports):\n  - {}",
        problems.join("\n  - ")
    ))
}

fn format_level_evidence(level: &LevelEvidence) -> String {
    let status = match level.status {
        CreditStatus::Named => "named",
        CreditStatus::LocationOnly => "location_only",
        CreditStatus::Missed => "missed",
    };
    if level.finding_ids.is_empty() {
        status.to_owned()
    } else {
        format!("{status}[{}]", level.finding_ids.join(","))
    }
}

fn review(options: &Options, case: &EvalCase, repeat: usize) -> Result<ReviewReport, String> {
    let case_dir = options.out.join("work").join(format!("{}.{repeat}", case.id));
    let _ = std::fs::remove_dir_all(&case_dir);
    let dir = case_dir.join("repo");
    scratch_repository(&options.repo, case, &dir)?;
    if let Some(raw) = options.raw {
        let reviewed = raw_review(raw, &case_dir, &dir);
        let _ = std::fs::remove_dir_all(&case_dir);
        return reviewed;
    }
    let (config, resolver) = (AppConfig::default(), PathResolver::default());
    let context = AgentContext {
        config: &config,
        resolver: &resolver,
        secrets: None,
        runner: &ProcessRunner,
    };
    let eval_capture = if options.capture_pairs {
        Some(EvalCaptureConfig {
            eval_dir: resolve_abs(&options.out)?,
            split: case.split_name().to_owned(),
            case_id: case.id.clone(),
            repeat,
        })
    } else {
        None
    };
    let request = ReviewRequest {
        base: Some("main"),
        request: Some(case.input.prompt.as_str()).filter(|prompt| !prompt.trim().is_empty()),
        reviewers: options.agents.clone(),
        id: None,
        // The cases have no fix rounds: every run is of the whole change.
        full: true,
        eval_capture,
        ..Default::default()
    };
    let reviewed =
        change_review::run_review(&context, &Paths::new(options.out.join("data")), &dir, &request);
    let _ = std::fs::remove_dir_all(&case_dir);
    reviewed
}

/// Run a command in `dir`, its output going to a file, for at most twenty
/// minutes.
fn run_to_file(dir: &Path, program: &str, args: &[&str], out: &Path) -> Result<String, String> {
    let file = std::fs::File::create(out).map_err(|error| error.to_string())?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(file)
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| format!("Cannot start {program}: {error}"))?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait().map_err(|error| error.to_string())? {
            Some(status) if status.success() => break,
            Some(status) => return Err(format!("{program} ended with {status}")),
            None if started.elapsed() > std::time::Duration::from_secs(20 * 60) => {
                let _ = child.kill();
                return Err(format!("{program} took more than twenty minutes"));
            }
            None => std::thread::sleep(std::time::Duration::from_millis(500)),
        }
    }
    std::fs::read_to_string(out).map_err(|error| error.to_string())
}

/// `(file, line, title, tier)` for each finding in `codex review`'s output:
/// `- [P2] Title — /path/to/file.rs:960-960`.
fn codex_findings(output: &str, repo: &Path) -> Vec<(String, usize, String, &'static str)> {
    let mut findings = Vec::new();
    for line in output.lines() {
        let Some(rest) = line.strip_prefix("- [P") else { continue };
        let Some((priority, rest)) = rest.split_once("] ") else { continue };
        let Some((title, place)) = rest.rsplit_once(" — ") else { continue };
        let (path, lines) = place.rsplit_once(':').unwrap_or((place, "0"));
        let first = lines.split('-').next().and_then(|n| n.trim().parse().ok()).unwrap_or(0);
        let path = Path::new(path.trim());
        let path = path.strip_prefix(repo).unwrap_or(path).to_string_lossy().into_owned();
        let tier = match priority {
            "0" | "1" => "fix",
            "2" => "fix",
            _ => "withheld",
        };
        findings.push((path, first, title.trim().to_owned(), tier));
    }
    findings
}

/// The same for Claude's `/code-review`, which answers with a JSON list.
fn claude_findings(
    output: &str,
    repo: &Path,
) -> Result<Vec<(String, usize, String, &'static str)>, String> {
    let (Some(from), Some(to)) = (output.find('['), output.rfind(']')) else {
        // Prose and no list: it found nothing to report.
        return Ok(Vec::new());
    };
    let list: Vec<serde_json::Value> = serde_json::from_str(&output[from..=to])
        .map_err(|error| format!("/code-review's answer could not be read: {error}"))?;
    Ok(list
        .iter()
        .map(|finding| {
            let text = |key: &str| finding[key].as_str().unwrap_or_default().to_owned();
            let path = text("file");
            let path = Path::new(&path);
            let path = path.strip_prefix(repo).unwrap_or(path).to_string_lossy().into_owned();
            let tier = match text("severity").to_lowercase().as_str() {
                "nit" | "low" | "minor" | "trivial" | "style" => "withheld",
                "important" | "critical" | "blocker" | "high" | "major" => "fix",
                _ => "fix",
            };
            (path, finding["line"].as_u64().unwrap_or(0) as usize, text("summary"), tier)
        })
        .collect())
}

/// What an agent's own review command reports, as a report to grade.
fn raw_review(raw: Raw, case_dir: &Path, repo: &Path) -> Result<ReviewReport, String> {
    let out = case_dir.join("raw-output.txt");
    let (agent, findings) = match raw {
        Raw::CodexReview => {
            let printed = run_to_file(repo, "codex", &["review", "--base", "main"], &out)?;
            ("codex review", codex_findings(&printed, repo))
        }
        Raw::ClaudeCodeReview => {
            let args = ["-p", "/code-review medium main", "--permission-mode", "plan"];
            let printed = run_to_file(repo, "claude", &args, &out)?;
            ("claude /code-review", claude_findings(&printed, repo)?)
        }
    };
    let reported = findings.len();
    let findings: Vec<serde_json::Value> = findings
        .into_iter()
        .enumerate()
        .map(|(index, (file, line, title, tier))| {
            serde_json::json!({
                "id": format!("F{}", index + 1), "tier": tier, "severity": "major",
                "title": title, "file": file, "line": line, "failureScenario": "",
                "consequence": "unclear", "trigger": "unclear", "origin": "unclear",
                "evidence": "", "rule": "", "security": false, "reviewers": [agent],
                "corroborated": false, "grounded": false, "why": "as the command rated it",
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({
        "schemaVersion": 1, "id": change_review::new_review_id(),
        "worktree": repo.to_string_lossy(), "baseName": "main", "base": "", "head": "",
        "createdAtMs": 0, "filesChanged": 0, "additions": 0, "deletions": 0,
        "reviewers": [{ "agent": agent, "summary": "", "reported": reported }],
        "findings": findings, "notes": [],
    }))
    .map_err(|error| error.to_string())
}

fn run(options: &Options, cases: &[EvalCase]) {
    let mut queue = VecDeque::new();
    for case in cases {
        for repeat in 1..=options.repeats {
            if !report_path(&options.out, &case.id, repeat).exists() {
                queue.push_back((case, repeat));
            }
        }
    }
    eprintln!("{} reviews to run, {} at a time.", queue.len(), options.jobs);
    let queue = Mutex::new(queue);
    std::thread::scope(|threads| {
        for _ in 0..options.jobs {
            threads.spawn(|| {
                loop {
                    let Some((case, repeat)) = queue.lock().unwrap().pop_front() else { return };
                    let path = report_path(&options.out, &case.id, repeat);
                    // Another run on the same folder may have reviewed it
                    // since, or be reviewing it now.
                    if path.exists() || claimed(options, &case.id, repeat) {
                        continue;
                    }
                    match review(options, case, repeat) {
                        Ok(report) => {
                            let json = serde_json::to_vec_pretty(&report).unwrap_or_default();
                            let saved = std::fs::create_dir_all(path.parent().unwrap())
                                .and_then(|()| std::fs::write(&path, json));
                            match saved {
                                Ok(()) => eprintln!("{} #{repeat}: reviewed", case.id),
                                Err(error) => {
                                    eprintln!("{} #{repeat}: not saved: {error}", case.id)
                                }
                            }
                        }
                        // Not saved, so the next run tries it again.
                        Err(error) => eprintln!("{} #{repeat}: failed: {error}", case.id),
                    }
                }
            });
        }
    });
}

fn main() {
    let options = options().unwrap_or_else(|error| {
        eprintln!("{error}\nSee the top of crates/tempest-core/examples/review_eval.rs.");
        std::process::exit(2);
    });
    let cases = std::fs::read_to_string(&options.cases)
        .map_err(|error| format!("Cannot read {}: {error}", options.cases.display()))
        .and_then(|text| eval::load_cases(&text))
        .unwrap_or_else(|error| {
            eprintln!("{error}");
            std::process::exit(1);
        });
    let mut cases: Vec<EvalCase> = cases
        .into_iter()
        .filter(|case| options.split.as_deref().is_none_or(|split| case.split_name() == split))
        .filter(|case| options.kind.is_none_or(|kind| case.kind == kind))
        .filter(|case| options.ids.is_empty() || options.ids.contains(&case.id))
        .collect();
    if let Some(limit) = options.limit {
        cases.truncate(limit);
    }
    if options.capture_pairs {
        if let Some(non_dev) = cases.iter().find(|case| case.split_name() != "dev") {
            eprintln!(
                "--capture-pairs refused: case '{}' has split '{}' (only 'dev' is allowed)",
                non_dev.id,
                non_dev.split_name()
            );
            std::process::exit(2);
        }
        if let Err(error) = validate_capture_isolation(&options) {
            eprintln!("{error}");
            std::process::exit(2);
        }
        if let Err(error) = verify_existing_captures(&options, &cases) {
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
    if !options.grade_only {
        run(&options, &cases);
    }

    let slots = eval::load_report_slots(&options.out.join("reports"), &cases, options.repeats);
    let labels = match &options.labels {
        None => eval::Labels::new(),
        Some(path) => {
            match std::fs::read_to_string(path)
                .map_err(|error| format!("Cannot read {}: {error}", path.display()))
                .and_then(|text| eval::load_labels(&text))
            {
                Ok(labels) => labels,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(2);
                }
            }
        }
    };
    let (grades, summary) = eval::grade_slots(&cases, options.repeats, &labels, &slots);
    for grade in &grades {
        let repeat = grade.repeat.map_or_else(String::new, |r| format!(" #{r}"));
        println!(
            "{:<12}{:<4} {:<5} required {} | under fix {} ({}n/{}l) shown {} ({}n/{}l) reported {} ({}n/{}l) || fix {} shown {} (at nothing known {}) withheld {}{}",
            grade.id,
            repeat,
            if grade.clean { "clean" } else { "real" },
            grade.required,
            grade.found_fix,
            grade.credit.fix.named,
            grade.credit.fix.location_only,
            grade.found_shown,
            grade.credit.shown.named,
            grade.credit.shown.location_only,
            grade.found_reported,
            grade.credit.reported.named,
            grade.credit.reported.location_only,
            grade.fix,
            grade.shown,
            grade.shown_unmatched,
            grade.withheld,
            if grade.reviewers_failed > 0 { "  (a reviewer did not finish)" } else { "" },
        );
        for defect in &grade.required_defects {
            println!(
                "  defect #{}: fix={} shown={} reported={}",
                defect.defect_index,
                format_level_evidence(&defect.fix),
                format_level_evidence(&defect.shown),
                format_level_evidence(&defect.reported),
            );
        }
    }
    for missing in &summary.missing_reports {
        let detail =
            missing.detail.as_deref().map_or_else(String::new, |text| format!(" ({text})"));
        println!(
            "{:<12} #{:<2} {:<5} MISSING [{}]{} required {}",
            missing.case_id,
            missing.repeat,
            if missing.clean { "clean" } else { "real" },
            missing.reason.as_str(),
            detail,
            missing.required,
        );
    }
    println!("\n{}", summary.text());
    let repairs = match &options.repairs {
        None => None,
        Some(path) => {
            let outcomes = match std::fs::read_to_string(path)
                .map_err(|error| format!("Cannot read {}: {error}", path.display()))
                .and_then(|text| eval_repairs::load_repair_outcomes(&text))
            {
                Ok(outcomes) => outcomes,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(2);
                }
            };
            let finding_ids = eval_repairs::report_finding_id_map(&slots);
            let linked = eval_repairs::link_repair_outcomes(
                &grades,
                &summary.missing_reports,
                &finding_ids,
                &outcomes,
            );
            println!("\n{}", linked.text());
            Some(linked)
        }
    };
    let mut summary_doc = serde_json::json!({ "summary": summary, "grades": grades });
    if let Some(repairs) = repairs {
        summary_doc["repairs"] = serde_json::to_value(repairs).unwrap();
    }
    let saved = serde_json::to_vec_pretty(&summary_doc)
        .map_err(|error| error.to_string())
        .and_then(|json| {
            std::fs::create_dir_all(&options.out)
                .and_then(|()| std::fs::write(options.out.join("summary.json"), json))
                .map_err(|e| e.to_string())
        });
    if let Err(error) = saved {
        eprintln!("The summary was not saved: {error}");
    }
}
