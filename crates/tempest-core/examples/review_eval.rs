//! Measure Change Review on changes whose defects are known
//! (`AI_DOCS/change-review.md`, "Measuring it").
//!
//! ```text
//! cargo run --release -p tempest-core --example review_eval -- \
//!     --cases ~/code/limitless/evals/review/cases.json --repo ~/code/limitless --out DIR \
//!     [--split dev|legacy] [--kind real|clean] [--ids id,id] [--limit N] \
//!     [--repeats N] [--jobs N] [--agent claude|codex]... [--grade-only]
//! ```
//!
//! Every review runs two real agents for several minutes: `--limit` and
//! `--ids` keep a run small, and a run that is stopped picks up where it left
//! off, since each report is saved in `DIR/reports` as it finishes.
//! `--grade-only` grades what is saved without running anything.
//!
//! Each case is reviewed in a scratch repository made from the two commits
//! alone, with the `evals` folder removed: the reviewers cannot read the
//! answers, or the later commits that fixed the defects.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use tempest_core::change_review::eval::{self, CaseKind, EvalCase};
use tempest_core::change_review::{self, ReviewReport, ReviewRequest};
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
    grade_only: bool,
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
                other => return Err(format!("--agent is claude or codex, not '{other}'")),
            }),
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

fn report_path(out: &Path, id: &str, repeat: usize) -> PathBuf {
    out.join("reports").join(format!("{id}.{repeat}.json"))
}

fn review(options: &Options, case: &EvalCase, repeat: usize) -> Result<ReviewReport, String> {
    let case_dir = options.out.join("work").join(format!("{}.{repeat}", case.id));
    let _ = std::fs::remove_dir_all(&case_dir);
    let dir = case_dir.join("repo");
    scratch_repository(&options.repo, case, &dir)?;
    let (config, resolver) = (AppConfig::default(), PathResolver::default());
    let context = AgentContext {
        config: &config,
        resolver: &resolver,
        secrets: None,
        runner: &ProcessRunner,
    };
    let request = ReviewRequest {
        base: Some("main"),
        request: Some(case.input.prompt.as_str()).filter(|prompt| !prompt.trim().is_empty()),
        reviewers: options.agents.clone(),
        id: None,
    };
    let reviewed =
        change_review::run_review(&context, &Paths::new(options.out.join("data")), &dir, &request);
    let _ = std::fs::remove_dir_all(&case_dir);
    reviewed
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
    if !options.grade_only {
        run(&options, &cases);
    }

    let mut reports: BTreeMap<String, Vec<ReviewReport>> = BTreeMap::new();
    for case in &cases {
        for repeat in 1..=options.repeats {
            let saved = std::fs::read(report_path(&options.out, &case.id, repeat))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<ReviewReport>(&bytes).ok());
            if let Some(report) = saved {
                reports.entry(case.id.clone()).or_default().push(report);
            }
        }
    }
    let (grades, summary) = eval::grade_all(&cases, &reports);
    for grade in &grades {
        println!(
            "{:<12} {:<5} required {} | must-fix {} shown {} reported {} || must fix {} shown {} (at nothing known {}) withheld {}{}",
            grade.id,
            if grade.clean { "clean" } else { "real" },
            grade.required,
            grade.found_must_fix,
            grade.found_shown,
            grade.found_reported,
            grade.must_fix,
            grade.shown,
            grade.shown_unmatched,
            grade.withheld,
            if grade.reviewers_failed > 0 { "  (a reviewer did not finish)" } else { "" },
        );
    }
    println!("\n{}", summary.text());
    let saved =
        serde_json::to_vec_pretty(&serde_json::json!({ "summary": summary, "grades": grades }))
            .map_err(|error| error.to_string())
            .and_then(|json| {
                std::fs::write(options.out.join("summary.json"), json).map_err(|e| e.to_string())
            });
    if let Err(error) = saved {
        eprintln!("The summary was not saved: {error}");
    }
}
