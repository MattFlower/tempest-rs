//! Searching inside session files with ripgrep.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use tempest_core::config::PathResolver;

/// Which files a search looks in.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options<'a> {
    /// Only files whose names match one of these.
    pub globs: &'a [&'a str],
    /// Look inside compressed files too.
    pub search_zip: bool,
    /// Look in hidden directories too.
    pub hidden: bool,
}

/// Finds the session files that mention a query.
pub struct Ripgrep {
    program: Option<PathBuf>,
}

impl Ripgrep {
    pub fn new(resolver: &PathResolver) -> Self {
        Self { program: resolver.resolve("rg", None).ok() }
    }

    /// A searcher that finds nothing, as when ripgrep is not installed.
    pub fn unavailable() -> Self {
        Self { program: None }
    }

    pub fn is_available(&self) -> bool {
        self.program.is_some()
    }

    /// The files under `dir` matching `glob` that contain `query`, whatever
    /// its case. The query is a regular expression, as ripgrep reads it.
    pub fn search(&self, query: &str, dir: &Path, glob: &str) -> Vec<String> {
        self.search_in(
            query,
            &[dir.to_path_buf()],
            &Options { globs: &[glob], ..Options::default() },
        )
    }

    /// The same over several directories; those that do not exist are
    /// left out.
    pub fn search_in(&self, query: &str, dirs: &[PathBuf], options: &Options) -> Vec<String> {
        let Some(program) = &self.program else {
            return Vec::new();
        };
        let dirs: Vec<&PathBuf> = dirs.iter().filter(|dir| dir.exists()).collect();
        if dirs.is_empty() {
            return Vec::new();
        }
        let mut command = Command::new(program);
        // Only the files' names are wanted: a matching line of a
        // transcript can run to megabytes, and is not ours to hold.
        command.args(["--files-with-matches", "-i"]);
        if options.hidden {
            command.arg("--hidden");
        }
        if options.search_zip {
            // ripgrep runs the decompressor it finds on the PATH, which an
            // app started from the Finder does not otherwise have.
            let own_dir = program.parent().map(|dir| dir.to_string_lossy().into_owned());
            let path = [own_dir.as_deref(), Some(tempest_core::config::resolved_path())]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(":");
            command.arg("--search-zip").env("PATH", path);
        }
        for glob in options.globs {
            command.args(["--glob", glob]);
        }
        let output = command
            .arg("--")
            .arg(query)
            .args(dirs)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match output {
            Ok(output) => {
                let names: BTreeSet<String> = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect();
                names.into_iter().collect()
            }
            Err(_) => Vec::new(),
        }
    }
}

/// The files named in ripgrep's `--json` output, each once, in order.
pub fn parse_matches(output: &str) -> Vec<String> {
    let paths: BTreeSet<String> = output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(|record| record.get("type").and_then(Value::as_str) == Some("match"))
        .filter_map(|record| {
            let path = record.get("data")?.get("path")?.get("text")?.as_str()?;
            (!path.is_empty()).then(|| path.to_owned())
        })
        .collect();
    paths.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn found(path: &str) -> String {
        json!({"type": "match", "data": {"path": {"text": path}, "lines": {"text": "x"}}})
            .to_string()
    }

    #[test]
    fn matches_name_their_files_once_each_in_order() {
        assert!(parse_matches("").is_empty());
        assert_eq!(parse_matches(&found("/a/s.jsonl")), ["/a/s.jsonl"]);
        let output = [
            json!({"type": "begin", "data": {"path": {"text": "/ignored.jsonl"}}}).to_string(),
            found("/z/last.jsonl"),
            found("/a/first.jsonl"),
            "{broken".to_owned(),
            String::new(),
            found("/a/first.jsonl"),
            json!({"type": "match", "data": {}}).to_string(),
            json!({"type": "match", "data": {"path": {"text": 3}}}).to_string(),
            json!({"type": "end", "data": {"path": {"text": "/ignored.jsonl"}}}).to_string(),
            json!({"type": "summary", "data": {}}).to_string(),
        ]
        .join("\n");
        assert_eq!(parse_matches(&output), ["/a/first.jsonl", "/z/last.jsonl"]);
    }

    #[test]
    fn files_are_searched_whatever_the_query_looks_like() {
        let ripgrep = Ripgrep::new(&PathResolver::default());
        if !ripgrep.is_available() {
            eprintln!("skipped: rg is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.jsonl"), "{\"text\": \"run --dangerous now\"}\n")
            .unwrap();
        std::fs::write(dir.path().join("two.jsonl"), "{\"text\": \"nothing here\"}\n").unwrap();
        std::fs::write(dir.path().join("three.txt"), "--dangerous\n").unwrap();
        // A query that starts with a dash is a pattern, not a flag.
        let hits = ripgrep.search("--dangerous", dir.path(), "*.jsonl");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].ends_with("one.jsonl"));
        assert_eq!(ripgrep.search("NOTHING", dir.path(), "*.jsonl").len(), 1, "case is ignored");
        assert!(ripgrep.search("absent", dir.path(), "*.jsonl").is_empty());
        assert!(ripgrep.search("x", &dir.path().join("missing"), "*.jsonl").is_empty());
        assert!(Ripgrep::unavailable().search("nothing", dir.path(), "*.jsonl").is_empty());
    }
}
