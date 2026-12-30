//! Jujutsu, for the VCS view: the log with its graph, making and
//! reshaping changes, bookmarks, and what a change did to its files.
//!
//! Every function runs `jj` and blocks.

use std::path::Path;

use super::git_changes::{ChangeType, FileDiff};
use super::{Tool, VcsError};
use crate::files::infer_language;

/// One revision in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    pub change_id: String,
    pub commit_id: String,
    /// The description's first line.
    pub description: String,
    pub author: String,
    pub email: String,
    /// As jj words it: "3 hours ago".
    pub timestamp: String,
    pub bookmarks: Vec<String>,
    /// The workspaces whose working copy this is.
    pub working_copies: Vec<String>,
    /// This workspace's working copy.
    pub is_working_copy: bool,
    pub is_empty: bool,
    pub is_immutable: bool,
    /// The graph drawn before the revision on its own line.
    pub node_graph_prefix: String,
    /// The graph-only lines that follow it, down to the next revision.
    pub trailing_graph_lines: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Log {
    pub revisions: Vec<Revision>,
    /// The change this workspace is on, if it is in the log.
    pub current_change_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub change_type: ChangeType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bookmark {
    pub name: String,
    /// `None` for a local bookmark.
    pub remote: Option<String>,
    pub is_tracked: bool,
}

/// What restoring a file would change, pinned to the exact commit IDs
/// read for the preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorePreview {
    pub diff: FileDiff,
    /// Full commit ID of the target revision when the preview was read.
    pub target_commit_id: String,
    /// Full commit ID of the source revision when the preview was read.
    pub source_commit_id: String,
}

/// One line per revision, between marker characters, so the graph jj
/// draws before it can be told apart from the fields.
const LOG_TEMPLATE: &str = concat!(
    r#""\x02" ++ "#,
    r#"change_id.short() ++ "\x00" ++ "#,
    r#"commit_id.short() ++ "\x00" ++ "#,
    r#"description.first_line() ++ "\x00" ++ "#,
    r#"author.name() ++ "\x00" ++ "#,
    r#"author.email() ++ "\x00" ++ "#,
    r#"author.timestamp().ago() ++ "\x00" ++ "#,
    r#"bookmarks.map(|b| b.name()).join(",") ++ "\x00" ++ "#,
    // Not `working_copies()`: that is empty in a repository with a
    // single workspace, and names other workspaces' copies too.
    r#"if(self.current_working_copy(), "true", "false") ++ "\x00" ++ "#,
    r#"if(self.empty(), "true", "false") ++ "\x00" ++ "#,
    r#"if(self.immutable(), "true", "false") ++ "\x03""#,
);

/// What the log shows unless told otherwise: this branch of work, back
/// to where it left trunk.
pub const DEFAULT_REVSET: &str = "heads(::@ & ::trunk())..@";

/// The revset behind "Recent Revisions".
pub const RECENT_REVSET: &str = "present(@) | ancestors(immutable_heads().., 2) | trunk()";

/// Split a revset of the form `A..B` into its two ends, so that the
/// range's combined changes can be shown. `B` defaults to `@`. `None`
/// when the revset is not such a range (`::` and `...` are other things).
pub fn parse_revset_bounds(revset: &str) -> Option<(String, String)> {
    let trimmed = revset.trim();
    let bytes = trimmed.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'.' && bytes[index + 1] == b'.' {
            if bytes.get(index + 2) == Some(&b'.') {
                index += 3;
                continue;
            }
            let from = trimmed[..index].trim();
            let to = trimmed[index + 2..].trim();
            if !from.is_empty() {
                return Some((from.to_owned(), if to.is_empty() { "@" } else { to }.to_owned()));
            }
        }
        index += 1;
    }
    None
}

const BOOKMARK_TEMPLATE: &str =
    r#"name ++ "\x00" ++ if(remote, remote, "") ++ "\x00" ++ if(tracked, "true", "false") ++ "\n""#;

/// One record per changed file, carrying the status character and the exact
/// repo-relative path without trimming spaces or formatting renames as `{a => b}`.
pub(crate) const CHANGED_FILES_TEMPLATE: &str = r#"status_char ++ "\x00" ++ path ++ "\x03""#;

const WORKSPACE_LIST_TEMPLATE: &str =
    r#"name ++ "\x00" ++ target.change_id() ++ "\x00" ++ target.commit_id() ++ "\n""#;

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceTarget {
    name: String,
    change_id: String,
    commit_id: Option<String>,
}

pub(crate) fn is_unsupported_template_flag(err: &VcsError) -> bool {
    let msg = err.0.as_str();
    (msg.contains("'-T'") || msg.contains("'--template'"))
        && (msg.contains("unexpected argument") || msg.contains("wasn't expected"))
}

fn decode_jj_quoted_string(after_open_quote: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = after_open_quote.char_indices();
    while let Some((idx, c)) = chars.next() {
        match c {
            '"' => return Some((out, &after_open_quote[idx + 1..])),
            '\\' => match chars.next()?.1 {
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'n' => out.push('\n'),
                '0' => out.push('\0'),
                'e' => out.push('\x1b'),
                'x' => {
                    let hi = chars.next()?.1.to_digit(16)?;
                    let lo = chars.next()?.1.to_digit(16)?;
                    out.push(char::from((hi * 16 + lo) as u8));
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

/// Decode a single Jujutsu `RefSymbol` formatted by `jj` templates (bare
/// identifier or double-quoted string with `jj` backslash escapes).
pub(crate) fn parse_ref_symbol(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Some(quoted) = trimmed.strip_prefix('"') else {
        return Some(trimmed.to_owned());
    };
    let (name, rest) = decode_jj_quoted_string(quoted)?;
    rest.trim().is_empty().then_some(name)
}

/// Split one line of default `jj workspace list` output into its decoded
/// workspace name and the text following `:`. Handles both older Jujutsu
/// (`name: <change-id> ...`) and Jujutsu 0.45+ (`name (current): <path> <change-id> ...`),
/// including double-quoted workspace names with spaces, colons, or `(current)`.
pub(crate) fn split_workspace_line(line: &str) -> Option<(String, &str)> {
    let line = line.trim_start();
    if let Some(quoted) = line.strip_prefix('"') {
        let (name, rest) = decode_jj_quoted_string(quoted)?;
        let rest = rest.trim_start();
        let rest = rest.strip_prefix("(current)").map(str::trim_start).unwrap_or(rest);
        let after_colon = rest.strip_prefix(':')?;
        return (!name.is_empty()).then_some((name, after_colon));
    }
    let (before_colon, after_colon) = line.split_once(':')?;
    let name = before_colon.trim();
    let name = name.strip_suffix(" (current)").unwrap_or(name).trim_end();
    (!name.is_empty()).then(|| (name.to_owned(), after_colon))
}

fn is_jj_change_id_token(token: &str) -> bool {
    token.len() >= 8 && token.bytes().all(|b| matches!(b, b'k'..=b'z'))
}

fn is_hex_commit_token(token: &str) -> bool {
    token.len() >= 6 && token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Parse `jj workspace list -T WORKSPACE_LIST_TEMPLATE` output
/// (`<RefSymbol>\0<change_id>\0<commit_id>\n`).
fn parse_workspace_list_template(output: &str) -> Vec<WorkspaceTarget> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\0');
            let raw_name = parts.next()?;
            let change_id = parts.next()?.trim();
            let commit_id = parts.next().map(str::trim).filter(|id| !id.is_empty());
            let name = parse_ref_symbol(raw_name)?;
            (!name.is_empty() && !change_id.is_empty()).then(|| WorkspaceTarget {
                name,
                change_id: change_id.to_owned(),
                commit_id: commit_id.map(str::to_owned),
            })
        })
        .collect()
}

/// Each workspace's name and the change it is on, from `jj workspace list`
/// (`name: changeid commitid description`, or `name (current): <path> changeid commitid ...`
/// in Jujutsu 0.44+).
pub fn parse_workspace_list(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let (name, rest) = split_workspace_line(line)?;
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            let is_path_start =
                |tok: &str| tok == "." || tok == ".." || tok.contains('/') || tok.contains('\\');
            let is_pair = |i: usize| {
                i + 1 < tokens.len()
                    && is_jj_change_id_token(tokens[i])
                    && is_hex_commit_token(tokens[i + 1])
            };
            // Pre-0.44 lines have no leading workspace path and start directly
            // with `<change_id> ...`, even when abbreviated shorter than 8 chars.
            let change_id = if let Some(&first) = tokens.first()
                && !is_path_start(first)
            {
                Some(first)
            } else if let Some(idx) = (1..tokens.len().saturating_sub(1)).find(|&i| is_pair(i)) {
                Some(tokens[idx])
            } else {
                tokens.iter().copied().find(|tok| !is_path_start(tok))
            }?;
            Some((name, change_id.to_owned()))
        })
        .collect()
}

/// Read `jj log` output made with [`LOG_TEMPLATE`], graph and all.
/// `workspaces` are names and change ids, matched by prefix: the two
/// commands abbreviate ids to different lengths.
pub fn parse_log(output: &str, workspaces: &[(String, String)]) -> Log {
    let targets: Vec<WorkspaceTarget> = workspaces
        .iter()
        .map(|(name, change_id)| WorkspaceTarget {
            name: name.clone(),
            change_id: change_id.clone(),
            commit_id: None,
        })
        .collect();
    parse_log_with_targets(output, &targets)
}

fn parse_log_with_targets(output: &str, workspaces: &[WorkspaceTarget]) -> Log {
    let mut log = Log::default();
    let mut trailing: Vec<String> = Vec::new();
    for line in output.split('\n') {
        let fields = line.find('\u{2}').and_then(|start| {
            let end = line.find('\u{3}').filter(|end| *end > start)?;
            Some((&line[..start], &line[start + 1..end]))
        });
        let Some((graph, data)) = fields else {
            trailing.push(line.to_owned());
            continue;
        };
        // The graph lines gathered so far belong to the revision before.
        match log.revisions.last_mut() {
            Some(previous) => previous.trailing_graph_lines = std::mem::take(&mut trailing),
            None => trailing.clear(),
        }
        let parts: Vec<&str> = data.split('\0').collect();
        if parts.len() < 10 {
            continue;
        }
        let change_id = parts[0].to_owned();
        let commit_id = parts[1].to_owned();
        let revision = Revision {
            working_copies: workspaces
                .iter()
                .filter(|ws| match ws.commit_id.as_deref() {
                    // Match by commit ID when known so divergent commits sharing
                    // a change ID never both receive the same workspace badge.
                    Some(ws_commit) => {
                        !commit_id.is_empty()
                            && (commit_id.starts_with(ws_commit)
                                || ws_commit.starts_with(&commit_id))
                    }
                    None => {
                        change_id.starts_with(ws.change_id.as_str())
                            || ws.change_id.starts_with(&change_id)
                    }
                })
                .map(|ws| ws.name.clone())
                .collect(),
            commit_id,
            description: parts[2].to_owned(),
            author: parts[3].to_owned(),
            email: parts[4].to_owned(),
            timestamp: parts[5].to_owned(),
            bookmarks: parts[6]
                .split(',')
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
            is_working_copy: parts[7] == "true",
            is_empty: parts[8] == "true",
            is_immutable: parts[9].trim() == "true",
            node_graph_prefix: graph.to_owned(),
            trailing_graph_lines: Vec::new(),
            change_id,
        };
        if revision.is_working_copy {
            log.current_change_id = revision.change_id.clone();
        }
        log.revisions.push(revision);
    }
    // The split leaves an empty piece after the final newline.
    while trailing.last().is_some_and(String::is_empty) {
        trailing.pop();
    }
    if let Some(last) = log.revisions.last_mut() {
        last.trailing_graph_lines = trailing;
    }
    log
}

fn change_type_from_status(status: &str) -> ChangeType {
    match status {
        "A" => ChangeType::Added,
        "D" => ChangeType::Deleted,
        "R" => ChangeType::Renamed,
        "C" => ChangeType::Copied,
        _ => ChangeType::Modified,
    }
}

/// Read `jj diff --summary`: `M path`, `A path`, `D path`, `R {old => new}`.
pub fn parse_changed_files(output: &str) -> Vec<ChangedFile> {
    output
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            let (status, path) = line.split_once(' ')?;
            Some(ChangedFile {
                path: path.trim().to_owned(),
                change_type: change_type_from_status(status),
            })
        })
        .collect()
}

/// Read `jj diff -T` output made with [`CHANGED_FILES_TEMPLATE`], preserving
/// exact paths (including trailing whitespace, newlines, and rename targets).
pub fn parse_changed_files_template(output: &str) -> Vec<ChangedFile> {
    output
        .split('\u{3}')
        .filter(|record| !record.is_empty())
        .filter_map(|record| {
            let (status, path) = record.split_once('\0')?;
            (!path.is_empty()).then(|| ChangedFile {
                path: path.to_owned(),
                change_type: change_type_from_status(status),
            })
        })
        .collect()
}

/// Read `jj bookmark list` output made with [`BOOKMARK_TEMPLATE`]. A
/// bookmark listed locally and on a remote is kept once, as the local one.
pub fn parse_bookmarks(output: &str) -> Vec<Bookmark> {
    let mut bookmarks: Vec<Bookmark> = Vec::new();
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.split('\0');
        let (Some(name), Some(remote), Some(tracked)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let bookmark = Bookmark {
            name: name.to_owned(),
            remote: (!remote.is_empty()).then(|| remote.to_owned()),
            is_tracked: tracked.trim() == "true",
        };
        match bookmarks.iter_mut().find(|existing| existing.name == bookmark.name) {
            Some(existing) if existing.remote.is_some() && bookmark.remote.is_none() => {
                *existing = bookmark
            }
            Some(_) => {}
            None => bookmarks.push(bookmark),
        }
    }
    bookmarks
}

/// Jujutsu for one workspace.
pub struct JjChanges<'a> {
    tool: &'a Tool,
    workspace: &'a Path,
}

impl<'a> JjChanges<'a> {
    pub fn new(tool: &'a Tool, workspace: &'a Path) -> Self {
        Self { tool, workspace }
    }

    fn run(&self, args: &[&str]) -> Result<String, VcsError> {
        self.tool.run(args, self.workspace)
    }

    /// Run something whose failure is a message for the user.
    fn op(&self, args: &[&str]) -> Result<(), String> {
        let output = self.tool.output(args, self.workspace).map_err(|error| error.0)?;
        if output.code != 0 {
            return Err(output.stderr.trim().to_owned());
        }
        Ok(())
    }

    /// The log for a revset, with the graph jj draws for it.
    pub fn log(&self, revset: Option<&str>) -> Result<Log, VcsError> {
        let revset = revset.filter(|revset| !revset.trim().is_empty()).unwrap_or(DEFAULT_REVSET);
        let output = self.run(&["log", "--color=never", "-r", revset, "-T", LOG_TEMPLATE])?;
        // Without the workspace list the log is still worth showing.
        let workspaces = match self.run(&[
            "--no-pager",
            "--color=never",
            "workspace",
            "list",
            "--ignore-working-copy",
            "-T",
            WORKSPACE_LIST_TEMPLATE,
        ]) {
            Ok(list) => parse_workspace_list_template(&list),
            Err(err) if is_unsupported_template_flag(&err) => self
                .run(&["--no-pager", "--color=never", "workspace", "list", "--ignore-working-copy"])
                .map(|list| {
                    parse_workspace_list(&list)
                        .into_iter()
                        .map(|(name, change_id)| WorkspaceTarget {
                            name,
                            change_id,
                            commit_id: None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        Ok(parse_log_with_targets(&output, &workspaces))
    }

    /// A revision's whole description, not just its first line.
    pub fn description(&self, revision: &str) -> Result<String, VcsError> {
        self.run(&["log", "--no-graph", "--color=never", "-r", revision, "-T", "description"])
            .map(|text| text.trim_end().to_owned())
    }

    /// Start a new change on top of the given revisions (or of this one).
    pub fn new_change(&self, parents: &[String]) -> Result<(), String> {
        let mut args = vec!["new"];
        args.extend(parents.iter().map(String::as_str));
        self.op(&args)
    }

    pub fn fetch(&self, remote: Option<&str>, all_remotes: bool) -> Result<(), String> {
        let mut args = vec!["git", "fetch"];
        match remote {
            _ if all_remotes => args.push("--all-remotes"),
            Some(remote) => args.extend(["--remote", remote]),
            None => {}
        }
        self.op(&args)
    }

    pub fn push(&self, bookmark: Option<&str>, all_tracked: bool) -> Result<(), String> {
        let mut args = vec!["git", "push"];
        match bookmark {
            // Tracked ones only. `--all` would also publish bookmarks that
            // have never been pushed, which is not what "all tracked" says.
            _ if all_tracked => args.push("--tracked"),
            Some(bookmark) => args.extend(["-b", bookmark]),
            None => {}
        }
        self.op(&args)
    }

    pub fn undo(&self) -> Result<(), String> {
        self.op(&["undo"])
    }

    pub fn describe(&self, revision: &str, description: &str) -> Result<(), String> {
        self.op(&["describe", revision, "-m", description])
    }

    pub fn abandon(&self, revision: &str) -> Result<(), String> {
        self.op(&["abandon", revision])
    }

    /// Make a revision the working copy.
    pub fn edit(&self, revision: &str) -> Result<(), String> {
        self.op(&["edit", revision])
    }

    pub fn rebase(&self, revision: &str, destination: &str) -> Result<(), String> {
        self.op(&["rebase", "-r", revision, "-d", destination])
    }

    /// Point a bookmark at a revision, and optionally track it on origin.
    pub fn set_bookmark(&self, revision: &str, name: &str, track: bool) -> Result<(), String> {
        self.op(&["bookmark", "set", name, "-r", revision])?;
        if track {
            // A bookmark the remote does not have yet cannot be tracked;
            // it will be once it is pushed.
            match self.op(&["bookmark", "track", &format!("{name}@origin")]) {
                Err(error)
                    if !error.contains("not found")
                        && !error.contains("No such")
                        && !error.contains("doesn't exist") =>
                {
                    return Err(error);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Take a file's contents in one revision from another.
    pub fn restore(&self, target: &str, source: &str, file_path: &str) -> Result<(), String> {
        // The path exactly, as a quoted fileset after `--`: a name like
        // `--restore-descendants` or `glob:*` must be neither an option
        // nor a pattern. With no file named at all, jj restores every one.
        self.op(&["restore", "--from", source, "--to", target, "--", &exact_file(file_path)])
    }

    /// Resolve a revision to its full commit ID.
    pub fn commit_id(&self, revision: &str) -> Result<String, String> {
        let output = self
            .tool
            .output(
                &["log", "--no-graph", "--color=never", "-r", revision, "-T", "commit_id"],
                self.workspace,
            )
            .map_err(|error| error.0)?;
        if output.code != 0 {
            let err = output.stderr.trim();
            return Err(if err.is_empty() {
                format!(
                    "Could not resolve revision {}",
                    crate::redact::without_secrets_in_path(revision)
                )
            } else {
                err.to_owned()
            });
        }
        let id = output.stdout.trim();
        if id.is_empty() {
            return Err(format!(
                "Revision {} matched no commit",
                crate::redact::without_secrets_in_path(revision)
            ));
        }
        Ok(id.to_owned())
    }

    /// Restore a file from a previewed commit snapshot, refusing atomically in
    /// the same `jj restore` command if the target revision was rewritten after
    /// the preview was loaded.
    pub fn restore_checked(
        &self,
        target: &str,
        expected_target_commit_id: &str,
        source_commit_id: &str,
        file_path: &str,
    ) -> Result<(), String> {
        let pinned_target = format!("({target}) & ({expected_target_commit_id})");
        self.restore(&pinned_target, source_commit_id, file_path).map_err(|error| {
            if error.contains("didn't resolve to any revisions") {
                "Target revision changed since the preview was loaded. Review the updated preview before restoring."
                    .to_owned()
            } else {
                error
            }
        })
    }

    /// The files a revision changed.
    pub fn changed_files(&self, revision: &str) -> Result<Vec<ChangedFile>, VcsError> {
        self.run(&["diff", "--color=never", "-r", revision, "-T", CHANGED_FILES_TEMPLATE])
            .map(|out| parse_changed_files_template(&out))
    }

    /// The files that differ between two revisions.
    pub fn range_changed_files(&self, from: &str, to: &str) -> Result<Vec<ChangedFile>, VcsError> {
        self.run(&[
            "diff",
            "--color=never",
            "--from",
            from,
            "--to",
            to,
            "-T",
            CHANGED_FILES_TEMPLATE,
        ])
        .map(|out| parse_changed_files_template(&out))
    }

    /// A file as it is in a revision; empty if it is not there.
    fn show(&self, revision: &str, file_path: &str) -> String {
        self.show_checked(revision, file_path).unwrap_or_default()
    }

    /// A file as it is in a revision, treating a missing path as empty text
    /// while surfacing any other `jj file show` failure.
    fn show_checked(&self, revision: &str, file_path: &str) -> Result<String, String> {
        let output = self
            .tool
            .output(&["file", "show", "-r", revision, "--", &exact_file(file_path)], self.workspace)
            .map_err(|error| error.0)?;
        if output.code == 0 {
            return Ok(output.stdout);
        }
        let stderr = output.stderr.trim();
        if stderr.contains("No such path") {
            return Ok(String::new());
        }
        Err(if stderr.is_empty() {
            format!(
                "Could not read {} at {}",
                crate::redact::without_secrets_in_path(file_path),
                crate::redact::without_secrets_in_path(revision)
            )
        } else {
            stderr.to_owned()
        })
    }

    fn diff_between(&self, from: &str, to: &str, file_path: &str) -> FileDiff {
        FileDiff {
            original_content: self.show(from, file_path),
            modified_content: self.show(to, file_path),
            file_path: file_path.to_owned(),
            language: infer_language(file_path),
        }
    }

    /// A file's two sides in a revision: its parent's, and its own.
    pub fn file_diff(&self, revision: &str, file_path: &str) -> FileDiff {
        self.diff_between(&format!("{revision}-"), revision, file_path)
    }

    /// A file's two sides between two revisions.
    pub fn range_file_diff(&self, from: &str, to: &str, file_path: &str) -> FileDiff {
        self.diff_between(from, to, file_path)
    }

    /// What restoring a file would do: as it is in the target, and as the
    /// source would make it.
    pub fn restore_preview(&self, target: &str, source: &str, file_path: &str) -> FileDiff {
        self.diff_between(target, source, file_path)
    }

    /// What restoring a file would do, pinned to the exact target and source
    /// commit IDs and surfacing read errors instead of treating them as empty.
    pub fn restore_preview_checked(
        &self,
        target: &str,
        source: &str,
        file_path: &str,
    ) -> Result<RestorePreview, String> {
        let target_commit_id = self.commit_id(target)?;
        let source_commit_id = self.commit_id(source)?;
        let original_content = self.show_checked(&target_commit_id, file_path)?;
        let modified_content = self.show_checked(&source_commit_id, file_path)?;
        Ok(RestorePreview {
            diff: FileDiff {
                original_content,
                modified_content,
                file_path: file_path.to_owned(),
                language: infer_language(file_path),
            },
            target_commit_id,
            source_commit_id,
        })
    }

    /// Local and remote bookmarks, each name once.
    pub fn bookmarks(&self) -> Vec<Bookmark> {
        self.run(&["bookmark", "list", "--all-remotes", "-T", BOOKMARK_TEMPLATE])
            .map(|out| parse_bookmarks(&out))
            .unwrap_or_default()
    }
}

/// A path from the workspace's root as a fileset that means that file
/// and nothing else.
pub fn exact_file(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    format!("root-file:\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PathResolver;
    use std::process::Command;

    #[test]
    fn the_log_is_parsed_with_its_graph() {
        let row = |graph: &str, fields: &[&str]| format!("{graph}\u{2}{}\u{3}", fields.join("\0"));
        let output = [
            row(
                "@  ",
                &[
                    "kkmpptxz",
                    "aaa111",
                    "Work in progress",
                    "Ann",
                    "ann@example.com",
                    "2 minutes ago",
                    "",
                    "true",
                    "false",
                    "false",
                ],
            ),
            "│".to_owned(),
            row(
                "○  ",
                &[
                    "zzzzyyyy",
                    "bbb222",
                    "Add the thing",
                    "Ann",
                    "ann@example.com",
                    "1 hour ago",
                    "feature,wip",
                    "false",
                    "false",
                    "false",
                ],
            ),
            "│ ~  (elided revisions)".to_owned(),
            "├─╯".to_owned(),
            row(
                "◆  ",
                &[
                    "qqqqqqqq",
                    "ccc333",
                    "",
                    "Bob",
                    "bob@example.com",
                    "2 days ago",
                    "main",
                    "false",
                    "true",
                    "true",
                ],
            ),
            "│".to_owned(),
            "~".to_owned(),
            String::new(),
        ]
        .join("\n");
        let workspaces = vec![
            ("default".to_owned(), "kkmpptxzrsvw".to_owned()),
            ("other".to_owned(), "zzzz".to_owned()),
        ];
        let log = parse_log(&output, &workspaces);
        assert_eq!(log.current_change_id, "kkmpptxz");
        assert_eq!(log.revisions.len(), 3);

        let top = &log.revisions[0];
        assert_eq!(
            (top.node_graph_prefix.as_str(), top.description.as_str()),
            ("@  ", "Work in progress")
        );
        assert!(top.is_working_copy && !top.is_empty && !top.is_immutable);
        assert_eq!(top.working_copies, ["default"], "ids of different lengths match by prefix");
        assert_eq!(top.trailing_graph_lines, ["│"]);

        let middle = &log.revisions[1];
        assert_eq!(middle.bookmarks, ["feature", "wip"]);
        assert_eq!(middle.working_copies, ["other"]);
        assert_eq!(middle.trailing_graph_lines, ["│ ~  (elided revisions)", "├─╯"]);

        let bottom = &log.revisions[2];
        assert!(bottom.is_immutable && bottom.is_empty && bottom.description.is_empty());
        assert_eq!(bottom.bookmarks, ["main"]);
        assert_eq!(bottom.trailing_graph_lines, ["│", "~"]);
        assert_eq!(parse_log("", &[]), Log::default());

        // Divergent commits share a change ID but have distinct commit IDs; only
        // the commit checked out by the workspace gets its badge.
        let divergent_output = [
            row(
                "@  ",
                &[
                    "kkmpptxz",
                    "aaa11111",
                    "First divergent",
                    "Alice",
                    "alice@example.com",
                    "1 minute ago",
                    "",
                    "true",
                    "false",
                    "false",
                ],
            ),
            row(
                "○  ",
                &[
                    "kkmpptxz",
                    "bbb22222",
                    "Second divergent",
                    "Alice",
                    "alice@example.com",
                    "1 minute ago",
                    "",
                    "false",
                    "false",
                    "false",
                ],
            ),
        ]
        .join("\n");
        let divergent_targets =
            parse_workspace_list_template("feature\0kkmpptxzrsvw\0aaa111119999\n");
        let divergent_log = parse_log_with_targets(&divergent_output, &divergent_targets);
        assert_eq!(divergent_log.revisions[0].working_copies, ["feature"]);
        assert!(divergent_log.revisions[1].working_copies.is_empty());
    }

    #[test]
    fn range_revsets_are_split_into_their_ends() {
        let bounds = |revset: &str| parse_revset_bounds(revset);
        let pair = |from: &str, to: &str| Some((from.to_owned(), to.to_owned()));
        assert_eq!(bounds(DEFAULT_REVSET), pair("heads(::@ & ::trunk())", "@"));
        assert_eq!(bounds(" main..feature "), pair("main", "feature"));
        assert_eq!(bounds("trunk().."), pair("trunk()", "@"));
        assert_eq!(bounds("::@"), None);
        assert_eq!(bounds("a...b"), None);
        assert_eq!(bounds("..@"), None);
        assert_eq!(
            bounds(RECENT_REVSET),
            pair("present(@) | ancestors(immutable_heads()", ", 2) | trunk()")
        );
    }

    #[test]
    fn summaries_workspaces_and_bookmarks_are_parsed() {
        let files =
            parse_changed_files("M src/a.rs\nA new file.rs\nD gone.rs\nR {old => new}.rs\n\n");
        let shown: Vec<String> =
            files.iter().map(|file| format!("{:?} {}", file.change_type, file.path)).collect();
        assert_eq!(
            shown,
            [
                "Modified src/a.rs",
                "Added new file.rs",
                "Deleted gone.rs",
                "Renamed {old => new}.rs"
            ]
        );

        let workspaces = parse_workspace_list(
            "default: kkmpptxz aaa111 (no description set)\n\
             fix-login: zzzzyyyy bbb222 Fix: the login\n\
             short-id: wxyz deadbeef refer to nkktsxox 4fbd0b6e\n",
        );
        assert_eq!(
            workspaces,
            [
                ("default".to_owned(), "kkmpptxz".to_owned()),
                ("fix-login".to_owned(), "zzzzyyyy".to_owned()),
                ("short-id".to_owned(), "wxyz".to_owned()),
            ]
        );

        // Jujutsu 0.45+ format with `(current)` and workspace root paths (including spaces,
        // short ID-shaped path words, and descriptions that begin with two IDs).
        let modern_workspaces = parse_workspace_list(
            "default (current): . kkmpptxz aaa111 (no description set)\n\
             \"with space\": ../ws/with space zzzzyyyy bbb222 Fix: the login\n\
             feature: ../ws/topic wxyz dead kkmpptxz 1a2b3c4d Fix login\n\
             desc-ids (current): . kkmpptxz aaa111 nkktsxox deadbeef fixes login\n\
             \"foo (current)\" (current): . nkktsxox 4fbd0b6e (empty)\n",
        );
        assert_eq!(
            modern_workspaces,
            [
                ("default".to_owned(), "kkmpptxz".to_owned()),
                ("with space".to_owned(), "zzzzyyyy".to_owned()),
                ("feature".to_owned(), "kkmpptxz".to_owned()),
                ("desc-ids".to_owned(), "kkmpptxz".to_owned()),
                ("foo (current)".to_owned(), "nkktsxox".to_owned()),
            ]
        );

        let templated_workspaces = parse_workspace_list_template(
            "default\0kkmpptxzrsvw\0aaa11111\n\"with space\"\0zzzzyyyy1234\0bbb22222\n\"a\\\"b\\\\c\"\0nkktsxox\n",
        );
        assert_eq!(
            templated_workspaces,
            [
                WorkspaceTarget {
                    name: "default".to_owned(),
                    change_id: "kkmpptxzrsvw".to_owned(),
                    commit_id: Some("aaa11111".to_owned()),
                },
                WorkspaceTarget {
                    name: "with space".to_owned(),
                    change_id: "zzzzyyyy1234".to_owned(),
                    commit_id: Some("bbb22222".to_owned()),
                },
                WorkspaceTarget {
                    name: r#"a"b\c"#.to_owned(),
                    change_id: "nkktsxox".to_owned(),
                    commit_id: None,
                },
            ]
        );

        let bookmarks = parse_bookmarks(
            "main\0origin\0true\nmain\0\0false\nfeature\0\0false\nremote-only\0origin\0false\n",
        );
        assert_eq!(
            bookmarks,
            [
                Bookmark { name: "main".into(), remote: None, is_tracked: false },
                Bookmark { name: "feature".into(), remote: None, is_tracked: false },
                Bookmark {
                    name: "remote-only".into(),
                    remote: Some("origin".into()),
                    is_tracked: false
                },
            ]
        );
    }

    #[test]
    fn a_file_is_named_exactly() {
        assert_eq!(exact_file("src/a b.rs"), "root-file:\"src/a b.rs\"");
        assert_eq!(exact_file("--restore-descendants"), "root-file:\"--restore-descendants\"");
        assert_eq!(exact_file("a\"b\\c"), "root-file:\"a\\\"b\\\\c\"");
        assert_eq!(exact_file("line1\nline2\t.txt "), "root-file:\"line1\\nline2\\t.txt \"");
    }

    #[test]
    fn structured_changed_files_preserve_exact_paths() {
        let output = "A\0draft.txt \u{3}R\0dir/new.rs\u{3}M\0line1\nline2.txt\u{3}";
        let files = parse_changed_files_template(output);
        assert_eq!(
            files,
            [
                ChangedFile { path: "draft.txt ".into(), change_type: ChangeType::Added },
                ChangedFile { path: "dir/new.rs".into(), change_type: ChangeType::Renamed },
                ChangedFile { path: "line1\nline2.txt".into(), change_type: ChangeType::Modified },
            ]
        );
    }

    #[test]
    fn checked_restore_preview_pins_commits_and_exact_paths() {
        let resolver = PathResolver::default();
        if resolver.resolve("jj", None).is_err() {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let done = Command::new("jj")
            .args(["git", "init", "--colocate"])
            .current_dir(root)
            .env("JJ_USER", "Tester")
            .env("JJ_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(done.status.success());
        let tool = Tool::new("jj", None, resolver);
        let changes = JjChanges::new(&tool, root);

        std::fs::write(root.join("draft.txt"), "plain v1\n").unwrap();
        std::fs::write(root.join("draft.txt "), "spaced v1\n").unwrap();
        std::fs::write(root.join("old.txt"), "renamed content\n").unwrap();
        changes.describe("@", "v1").unwrap();
        let v1 = changes.log(Some("@")).unwrap().current_change_id;

        changes.new_change(&[]).unwrap();
        std::fs::write(root.join("draft.txt"), "plain v2\n").unwrap();
        std::fs::write(root.join("draft.txt "), "spaced v2\n").unwrap();
        std::fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
        let current = changes.log(Some("@")).unwrap().current_change_id;

        let files = changes.changed_files(&current).unwrap();
        assert!(files.iter().any(|f| f.path == "draft.txt "));
        assert!(files.iter().any(|f| f.path == "draft.txt"));
        assert!(
            files.iter().any(|f| f.path == "new.txt" && f.change_type == ChangeType::Renamed),
            "renames carry the exact repo-relative path, not {{old => new}}: {files:?}"
        );

        // Preview errors surface instead of masquerading as empty files.
        assert!(changes.restore_preview_checked(&current, "no-such-rev", "draft.txt").is_err());

        // Previewing the trailing-space file only targets that file.
        let preview = changes.restore_preview_checked(&current, &v1, "draft.txt ").unwrap();
        assert_eq!(preview.diff.original_content, "spaced v2\n");
        assert_eq!(preview.diff.modified_content, "spaced v1\n");

        // Editing the working copy after preview makes restore_checked refuse.
        std::fs::write(root.join("draft.txt "), "unseen terminal edit\n").unwrap();
        let refused = changes.restore_checked(
            &current,
            &preview.target_commit_id,
            &preview.source_commit_id,
            "draft.txt ",
        );
        assert!(refused.is_err(), "stale target commit must be rejected");
        assert_eq!(
            std::fs::read_to_string(root.join("draft.txt ")).unwrap(),
            "unseen terminal edit\n"
        );

        // Re-previewing after the edit succeeds and restores only the trailing-space file.
        let fresh = changes.restore_preview_checked(&current, &v1, "draft.txt ").unwrap();
        changes
            .restore_checked(
                &current,
                &fresh.target_commit_id,
                &fresh.source_commit_id,
                "draft.txt ",
            )
            .unwrap();
        assert_eq!(std::fs::read_to_string(root.join("draft.txt ")).unwrap(), "spaced v1\n");
        assert_eq!(std::fs::read_to_string(root.join("draft.txt")).unwrap(), "plain v2\n");
    }

    #[test]
    fn restoring_a_strangely_named_file_restores_only_that_file() {
        let resolver = PathResolver::default();
        if resolver.resolve("jj", None).is_err() {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let done = Command::new("jj")
            .args(["git", "init", "--colocate"])
            .current_dir(root)
            .env("JJ_USER", "Tester")
            .env("JJ_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(done.status.success());
        let tool = Tool::new("jj", None, resolver);
        let changes = JjChanges::new(&tool, root);
        let names = ["--restore-descendants", "glob:*", "plain.txt"];
        for name in names {
            std::fs::write(root.join(name), "first\n").unwrap();
        }
        changes.describe("@", "first").unwrap();
        changes.new_change(&[]).unwrap();
        for name in names {
            std::fs::write(root.join(name), "second\n").unwrap();
        }
        let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
        changes.restore("@", "@-", "--restore-descendants").unwrap();
        assert_eq!(read("--restore-descendants"), "first\n");
        assert_eq!(
            (read("glob:*"), read("plain.txt")),
            ("second\n".to_owned(), "second\n".to_owned())
        );
        changes.restore("@", "@-", "glob:*").unwrap();
        assert_eq!(
            (read("glob:*"), read("plain.txt")),
            ("first\n".to_owned(), "second\n".to_owned())
        );
        // And each can be read back for a diff.
        assert_eq!(changes.file_diff("@", "plain.txt").original_content, "first\n");
    }

    #[test]
    fn a_real_repository_is_logged_changed_and_undone() {
        let resolver = PathResolver::default();
        if resolver.resolve("jj", None).is_err() {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let jj = |args: &[&str]| {
            let done = Command::new("jj")
                .args(args)
                .current_dir(root)
                .env("JJ_USER", "Tester")
                .env("JJ_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        jj(&["git", "init", "--colocate"]);
        let tool = Tool::new("jj", None, resolver);
        let changes = JjChanges::new(&tool, root);

        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        changes.describe("@", "First change\n\nWith a body.").unwrap();
        assert_eq!(changes.description("@").unwrap(), "First change\n\nWith a body.");
        changes.new_change(&[]).unwrap();
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join("b.txt"), "new\n").unwrap();

        let log = changes.log(Some("all()")).unwrap();
        let first = log
            .revisions
            .iter()
            .find(|revision| revision.description == "First change")
            .unwrap()
            .clone();
        let current =
            log.revisions.iter().find(|revision| revision.is_working_copy).unwrap().clone();
        assert_eq!(log.current_change_id, current.change_id);
        assert_eq!(current.working_copies, ["default"]);
        assert!(current.node_graph_prefix.contains('@'));
        assert!(!current.is_empty && current.description.is_empty());
        assert!(log.revisions.last().unwrap().is_immutable, "the root commit");

        // What the working copy changed, and the two sides of one file.
        let mut files = changes.changed_files("@").unwrap();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            files,
            [
                ChangedFile { path: "a.txt".into(), change_type: ChangeType::Modified },
                ChangedFile { path: "b.txt".into(), change_type: ChangeType::Added },
            ]
        );
        let diff = changes.file_diff("@", "a.txt");
        assert_eq!(
            (diff.original_content.as_str(), diff.modified_content.as_str()),
            ("one\n", "one\ntwo\n")
        );
        let added = changes.file_diff("@", "b.txt");
        assert_eq!(
            (added.original_content.as_str(), added.modified_content.as_str()),
            ("", "new\n")
        );
        let range = changes.range_changed_files(&first.change_id, "@").unwrap();
        assert_eq!(range.len(), 2);
        assert_eq!(
            changes.range_file_diff(&first.change_id, "@", "a.txt").modified_content,
            "one\ntwo\n"
        );

        // Bookmarks.
        changes.set_bookmark(&first.change_id, "feature", false).unwrap();
        assert_eq!(
            changes.bookmarks(),
            [Bookmark { name: "feature".into(), remote: None, is_tracked: false }]
        );
        let log = changes.log(Some("all()")).unwrap();
        assert_eq!(
            log.revisions.iter().find(|r| r.change_id == first.change_id).unwrap().bookmarks,
            ["feature"]
        );

        // Restoring a file from the parent, with a preview of what it will do.
        let preview = changes.restore_preview("@", &first.change_id, "a.txt");
        assert_eq!(
            (preview.original_content.as_str(), preview.modified_content.as_str()),
            ("one\ntwo\n", "one\n")
        );
        changes.restore("@", &first.change_id, "a.txt").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one\n");
        changes.undo().unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one\ntwo\n");

        // Editing an earlier change, and coming back.
        changes.edit(&first.change_id).unwrap();
        assert!(!root.join("b.txt").exists());
        changes.edit(&current.change_id).unwrap();
        assert!(root.join("b.txt").exists());

        // Abandoning the working copy leaves a fresh empty one on its parent.
        changes.abandon("@").unwrap();
        assert!(!root.join("b.txt").exists());
        // Failures carry jj's own words.
        assert!(changes.edit("no-such-revision").unwrap_err().contains("no-such-revision"));
        assert!(changes.log(Some("this is not a revset(")).is_err());
    }

    #[test]
    fn silent_fallbacks_hide_sign_ins_in_operands() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fail_shim = dir.path().join("jj-fail");
        std::fs::write(&fail_shim, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&fail_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let empty_shim = dir.path().join("jj-empty");
        std::fs::write(&empty_shim, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&empty_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let resolver = crate::config::PathResolver::default();
        let fail_tool = Tool::new("jj", Some(fail_shim.display().to_string()), resolver.clone());
        let fail_changes = JjChanges::new(&fail_tool, dir.path());

        let commit_err = fail_changes.commit_id("https://build:s3cret@forge.test/rev").unwrap_err();
        assert!(!commit_err.contains("s3cret"), "{commit_err}");
        assert!(commit_err.contains("https://…@forge.test/rev"), "{commit_err}");

        let show_err = fail_changes
            .show_checked(
                "https://revu:revp@forge.test/rev",
                "docs/https:/build:s3cret@forge.test/a.txt",
            )
            .unwrap_err();
        assert!(!show_err.contains("s3cret"), "{show_err}");
        assert!(!show_err.contains("revp"), "{show_err}");
        assert!(show_err.contains("https:/…@forge.test/a.txt"), "{show_err}");
        assert!(show_err.contains("https://…@forge.test/rev"), "{show_err}");

        let empty_tool = Tool::new("jj", Some(empty_shim.display().to_string()), resolver);
        let empty_changes = JjChanges::new(&empty_tool, dir.path());
        let empty_err = empty_changes.commit_id("https://build:s3cret@forge.test/rev").unwrap_err();
        assert!(!empty_err.contains("s3cret"), "{empty_err}");
        assert!(empty_err.contains("https://…@forge.test/rev"), "{empty_err}");
    }
}
