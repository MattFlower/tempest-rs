//! Materialize only pre-case history. Never attach the source Git object store.
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};
pub fn checked(out: Output) -> Result<Vec<u8>, String> {
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!("command exited {}: {}", out.status, String::from_utf8_lossy(&out.stderr)))
    }
}
pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out =
        Command::new("git").current_dir(dir).args(args).output().map_err(|e| e.to_string())?;
    String::from_utf8(checked(out)?).map_err(|e| e.to_string())
}
pub fn commit(dir: &Path, msg: &str, date: Option<&str>) -> Result<(), String> {
    git(dir, &["add", "-A"])?;
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args([
        "-c",
        "user.name=Gardener Eval",
        "-c",
        "user.email=eval@localhost",
        "-c",
        "commit.gpgSign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        msg,
    ]);
    if let Some(d) = date {
        cmd.env("GIT_AUTHOR_DATE", d).env("GIT_COMMITTER_DATE", d);
    }
    checked(cmd.output().map_err(|e| e.to_string())?).map(|_| ())
}
const EXCLUDE: [&str; 2] = [":(exclude).tempest", ":(exclude)evals"];
pub fn create(repo: &Path, rev: &str, dest: &Path) -> Result<(), String> {
    create_with_limit(repo, rev, dest, 200)
}
fn create_with_limit(repo: &Path, rev: &str, dest: &Path, limit: usize) -> Result<(), String> {
    let sha =
        git(repo, &["rev-parse", "--verify", "--end-of-options", &format!("{rev}^{{commit}}")])?;
    let sha = sha.trim();
    let history = git(
        repo,
        &["rev-list", "--first-parent", &format!("--max-count={limit}"), "--reverse", sha],
    )?;
    let commits: Vec<_> = history.lines().collect();
    let first = *commits.first().ok_or("Missing base history")?;
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let archive = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    // Check archive and extraction independently. An absent object cannot turn
    // into a successful empty snapshot through a pipeline exit status.
    git(
        repo,
        &[
            "archive",
            "-o",
            archive.path().to_str().unwrap(),
            first,
            "--",
            ".",
            EXCLUDE[0],
            EXCLUDE[1],
        ],
    )?;
    checked(
        Command::new("tar")
            .arg("-xf")
            .arg(archive.path())
            .arg("-C")
            .arg(dest)
            .output()
            .map_err(|e| e.to_string())?,
    )?;
    git(dest, &["init", "-q", "-b", "main"])?;
    git(dest, &["add", "-f", "--", "."])?;
    // Anchor historical churn at the case revision. Preserve the intervals
    // between commits so an older fixture still has its original 90-day cohort.
    let timestamp = |oid: &str| -> Result<i64, String> {
        git(repo, &["show", "-s", "--format=%ct", oid])?
            .trim()
            .parse::<i64>()
            .map_err(|e| e.to_string())
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    let offset = now - timestamp(sha)?;
    let truncated = git(repo, &["rev-list", "--parents", "-n", "1", first])?
        .split_whitespace()
        .nth(1)
        .is_some();
    let seed_days = if truncated {
        let policy = format!("{sha}:.tempest/architecture.toml");
        let window = git(repo, &["show", &policy])
            .ok()
            .and_then(|s| tempest_core::arch::config::ArchitectureConfig::parse(&s).ok())
            .map_or(90, |c| c.gardener.hotspot_window_days);
        i64::try_from(window).unwrap_or(i64::MAX).saturating_add(1).max(400)
    } else {
        0
    };
    let mut previous = None;
    for oid in commits {
        if let Some(prev) = previous {
            let patch = tempfile::tempfile().map_err(|e| e.to_string())?;
            let out = Command::new("git")
                .current_dir(repo)
                .args([
                    "diff",
                    "--binary",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--full-index",
                    "--no-renames",
                    prev,
                    oid,
                    "--",
                    ".",
                    EXCLUDE[0],
                    EXCLUDE[1],
                ])
                .stdout(patch.try_clone().map_err(|e| e.to_string())?)
                .output()
                .map_err(|e| e.to_string())?;
            checked(out)?;
            use std::io::{Seek, SeekFrom};
            let mut patch = patch;
            patch.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            checked(
                Command::new("git")
                    .current_dir(dest)
                    .args(["apply", "--allow-empty", "--index", "--binary", "-"])
                    .stdin(Stdio::from(patch))
                    .output()
                    .map_err(|e| e.to_string())?,
            )?;
        }
        let mut time = timestamp(oid)? + offset;
        if previous.is_none() && truncated {
            time = time.min(now.saturating_sub(seed_days.saturating_mul(86400)).max(1));
        }
        let date = format!("@{time} +0000");
        let msg = git(repo, &["show", "-s", "--format=%B", oid])?;
        commit(dest, msg.trim(), Some(date.trim()))?;
        previous = Some(oid);
    }
    // Restore policy and baseline only, after stripping all eval labels.
    for p in [".tempest/architecture.toml", ".tempest/ratchet.json"] {
        let obj = format!("{sha}:{p}");
        if !git(repo, &["ls-tree", sha, "--", p])?.is_empty() {
            let data = git(repo, &["show", &obj])?;
            fs::create_dir_all(dest.join(".tempest")).map_err(|e| e.to_string())?;
            fs::write(dest.join(p), data).map_err(|e| e.to_string())?;
        }
    }
    if !dest.join(".tempest/architecture.toml").exists() {
        tempest_core::arch::init::initialize(dest, None, &Default::default(), None)?;
    }
    commit(dest, "Architecture baseline for evaluation", None)?;
    git(dest, &["checkout", "--detach", "-q", "HEAD"])?;
    if !git(dest, &["remote"])?.trim().is_empty() {
        return Err("Evaluation snapshot has a remote".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_seed_is_outside_recent_churn_when_history_was_truncated() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("input");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        fs::create_dir_all(repo.join(".tempest")).unwrap();
        fs::write(
            repo.join(".tempest/architecture.toml"),
            "version=1\nmodules=[]\n[gardener]\nhotspot_window_days=800",
        )
        .unwrap();
        fs::write(repo.join("legacy.ts"), "export {};").unwrap();
        commit(&repo, "legacy", None).unwrap();
        for n in 1..=2 {
            fs::write(repo.join("new.ts"), format!("export const x={n};")).unwrap();
            commit(&repo, "recent", None).unwrap();
        }
        let dest = t.path().join("replay");
        create_with_limit(&repo, "HEAD", &dest, 2).unwrap();
        assert!(
            git(&dest, &["log", "--since=800 days ago", "--format=%H", "--", "legacy.ts"])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            git(&dest, &["log", "--since=800 days ago", "--format=%H", "--", "new.ts"])
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
