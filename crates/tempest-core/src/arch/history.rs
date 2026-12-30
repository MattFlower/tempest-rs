//! File churn and co-change on trunk. Count all paths in a commit before
//! filtering to source files so a bulk update cannot become a strong signal.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use super::graph::Graph;

#[derive(Default)]
pub(super) struct History {
    pub touches: BTreeMap<String, BTreeSet<usize>>,
    pub non_bulk: BTreeMap<String, usize>,
    pub together: BTreeMap<(String, String), usize>,
}

impl History {
    pub fn collect(root: &Path, graph: &Graph, days: usize) -> Result<Self, String> {
        let run = |args: &[&str]| {
            Command::new("git").current_dir(root).args(args).output().map_err(|e| e.to_string())
        };
        if !root.ancestors().any(|p| p.join(".git").exists()) {
            return Ok(Self::default());
        }
        let tracked = run(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])?;
        let upstream = String::from_utf8_lossy(&tracked.stdout);
        let mut rev = None;
        for name in
            [upstream.trim(), "main", "master", "HEAD"].into_iter().filter(|s| !s.is_empty())
        {
            let out = run(&["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])?;
            if out.status.success() {
                rev = Some(String::from_utf8(out.stdout).map_err(|e| e.to_string())?);
                break;
            }
        }
        let Some(rev) = rev else { return Ok(Self::default()) };
        let out = run(&[
            "log",
            "--no-merges",
            "--no-renames",
            &format!("--since={days} days ago"),
            "--format=%x00%H",
            "-z",
            "--name-only",
            "--relative",
            rev.trim(),
            "--",
        ])?;
        if !out.status.success() {
            return Err(crate::redact::without_secrets_in_output(&String::from_utf8_lossy(
                &out.stderr,
            )));
        }
        let mut history = Self::default();
        let mut id = 0;
        let mut files = BTreeSet::new();
        let mut expect_id = false;
        let mut first_path = false;
        for token in out.stdout.split(|&b| b == 0) {
            if token.is_empty() {
                if !files.is_empty() {
                    history.record(id, &files, graph);
                    files.clear();
                }
                expect_id = true;
                continue;
            }
            if expect_id {
                id += 1;
                expect_id = false;
                first_path = true;
                continue;
            }
            let bytes = if first_path { token.strip_prefix(b"\n").unwrap_or(token) } else { token };
            first_path = false;
            files.insert(bytes);
        }
        if !files.is_empty() {
            history.record(id, &files, graph);
        }
        Ok(history)
    }

    fn record(&mut self, id: usize, files: &BTreeSet<&[u8]>, graph: &Graph) {
        let source: Vec<_> = files
            .iter()
            .filter_map(|f| std::str::from_utf8(f).ok())
            .filter(|f| graph.files.contains_key(*f))
            .collect();
        for &f in &source {
            self.touches.entry(f.into()).or_default().insert(id);
        }
        if files.len() > 30 {
            return;
        }
        for (i, &a) in source.iter().enumerate() {
            *self.non_bulk.entry(a.into()).or_default() += 1;
            for &b in &source[i + 1..] {
                *self.together.entry((a.into(), b.into())).or_default() += 1;
            }
        }
    }
}
