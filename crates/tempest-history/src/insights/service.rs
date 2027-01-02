//! Finding a session's transcript and keeping what was read from it, so
//! that asking again reads only what was appended since.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::Value;
use tempest_core::agents::claude_project_dir_name;
use tempest_core::config::{AppConfig, PathResolver, home_dir};

use super::baseline::undo_edits;
use super::{
    Accumulator, Artifact, ArtifactKind, ChangedFile, ContextKey, PlanFile, PullRequest, Source,
    antigravity, claude, codex, pi, vibe,
};
use crate::antigravity::transcript_paths_for;
use crate::claude_cache::file_stamp;
use crate::codex::{is_compressed_rollout, is_rollout_file, open_rollout};
use crate::lru::Lru;
use crate::provider::Aggregator;
use crate::stream::{self, Budget};

const CHARS_PER_TOKEN: f64 = 4.0;
const MAX_CACHED: usize = 24;
/// How long a transcript that was not found is not looked for again.
const MISS_TIME: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentKind {
    Claude,
    Codex,
    Pi,
    Antigravity,
    Vibe,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub workspace_path: String,
    pub agent_kind: Option<AgentKind>,
    /// Claude, Codex, Antigravity: the session's id. Pi: its file.
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextCategory {
    pub key: ContextKey,
    pub label: &'static str,
    pub tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextUsage {
    /// Tokens in the window as of the latest model call.
    pub used_tokens: u64,
    pub window_tokens: u64,
    /// Estimated from character counts and scaled to `used_tokens`.
    pub categories: Vec<ContextCategory>,
    pub compactions: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Machine {
    pub hostname: String,
    pub user: String,
    pub platform: String,
    /// The account's home folder there.
    pub home: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Insights {
    pub agent_kind: Option<AgentKind>,
    pub session_id: Option<String>,
    pub transcript_path: Option<String>,
    pub title: Option<String>,
    pub machine: Machine,
    pub cwd: String,
    pub git_branch: Option<String>,
    pub is_worktree: Option<bool>,
    pub additional_directories: Vec<String>,
    pub model: Option<String>,
    pub context: Option<ContextUsage>,
    /// Most recently changed first, as are artifacts and sources.
    pub files: Vec<ChangedFile>,
    /// Plan files written for this session, most recently updated first.
    pub plans: Vec<PlanFile>,
    pub artifacts: Vec<Artifact>,
    pub pull_requests: Vec<PullRequest>,
    pub sources: Vec<Source>,
    pub turns: u32,
    pub tool_calls: u32,
}

/// Result of a bounded baseline lookup for diffing a session file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoundedBaseline {
    /// File contents at the start of the agent session.
    SessionStart(String),
    /// File contents from the last commit (session-start baseline unavailable).
    Commit(String),
    /// No session or commit baseline could be determined.
    Unknown,
    /// The backup or baseline violated confinement or exceeded the byte limit.
    Unavailable(String),
}

/// A file as it was before a session changed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Baseline {
    /// Exactly as it was when the session began; empty if the session created it.
    SessionStart(String),
    /// The last committed version, which may include others' changes.
    Commit(String),
    Unknown,
}

struct CachedParse {
    kind: AgentKind,
    acc: Accumulator,
    /// How far into the file has been read.
    offset: u64,
    /// The file's size when last looked at.
    size: u64,
    mtime: u64,
    /// Whether the read stopped inside a line too long to keep.
    skipping: bool,
    /// Whether everything up to `size` has been read.
    caught_up: bool,
}

/// Where the rendered file of a shown page is, by its kind and id.
pub type ArtifactFile = Box<dyn Fn(ArtifactKind, &str) -> Option<String> + Send>;

pub struct Service {
    claude_dir: PathBuf,
    codex_dir: PathBuf,
    antigravity_brain: PathBuf,
    vibe_dir: PathBuf,
    artifact_file: Option<ArtifactFile>,
    cache: Lru<CachedParse>,
    transcript_paths: HashMap<(AgentKind, String), String>,
    misses: HashMap<(AgentKind, String), Instant>,
}

impl Service {
    /// `claude_dir` is `~/.claude`, `codex_dir` is `~/.codex`, and
    /// `antigravity_brain` is `~/.gemini/antigravity-cli/brain`.
    pub fn new(claude_dir: PathBuf, codex_dir: PathBuf, antigravity_brain: PathBuf) -> Self {
        Self {
            claude_dir,
            codex_dir,
            antigravity_brain,
            vibe_dir: crate::vibe::default_vibe_home(),
            artifact_file: None,
            cache: Lru::new(MAX_CACHED),
            transcript_paths: HashMap::new(),
            misses: HashMap::new(),
        }
    }

    pub fn with_vibe_dir(mut self, vibe_dir: PathBuf) -> Self {
        self.vibe_dir = vibe_dir;
        self
    }

    pub fn with_artifact_files(mut self, artifact_file: ArtifactFile) -> Self {
        self.artifact_file = Some(artifact_file);
        self
    }

    fn transcript_for(&mut self, request: &Request) -> Option<(AgentKind, String)> {
        let (kind, id) = (request.agent_kind?, request.session_id.as_deref()?);
        Some((kind, self.resolve_transcript(kind, id, &request.workspace_path)?))
    }

    /// What a session has done. Without a session, or when its
    /// transcript cannot be read, only the basics.
    pub fn insights(&mut self, aggregator: &Aggregator, request: &Request) -> Insights {
        let transcript = self.transcript_for(request);
        let path = transcript.as_ref().map(|(_, path)| path.clone());
        let parsed = transcript.and_then(|(kind, path)| self.parse(aggregator, kind, &path));
        let acc = parsed.as_ref().and_then(|path| self.cache.get(path)).map(|entry| &entry.acc);
        let plans =
            plan_files(&self.claude_dir, &self.codex_dir, &self.antigravity_brain, request, acc);
        build(request, path, acc, plans, self.artifact_file.as_ref(), machine().clone())
    }

    /// Pull request URLs recorded in a session's transcript, together with
    /// whether the read reached the end of the transcript (`true` when caught
    /// up to EOF; `false` when the transcript was missing, unreadable, or hit
    /// the per-read budget and needs another pass).
    pub fn pull_requests_checked(
        &mut self,
        aggregator: &Aggregator,
        request: &Request,
    ) -> (Vec<PullRequest>, bool) {
        let Some((kind, path)) = self.transcript_for(request) else {
            return (Vec::new(), false);
        };
        let Some(key) = self.parse(aggregator, kind, &path) else {
            return (Vec::new(), false);
        };
        let Some(entry) = self.cache.get(&key) else {
            return (Vec::new(), false);
        };
        (entry.acc.pull_requests.values().cloned().collect(), entry.caught_up)
    }

    /// A file as it was before the session touched it: from Claude's own
    /// backup, else by undoing the session's edits, else the last commit.
    pub fn file_baseline(
        &mut self,
        aggregator: &Aggregator,
        request: &Request,
        file_path: &str,
        config: &AppConfig,
        resolver: &PathResolver,
    ) -> Baseline {
        // Undoing the session's edits needs all of them: the transcript is
        // read to its end first, however many reads that takes.
        let parsed = self
            .transcript_for(request)
            .and_then(|(kind, path)| self.parse_to_end(aggregator, kind, &path));
        if let Some(acc) =
            parsed.as_ref().and_then(|path| self.cache.get(path)).map(|entry| &entry.acc)
        {
            let backup = acc.file_backups.get(file_path).filter(|backup| backup.version == 1);
            if let (Some(backup), Some(AgentKind::Claude), Some(session)) =
                (backup, request.agent_kind, &request.session_id)
            {
                match &backup.backup_file_name {
                    None => return Baseline::SessionStart(String::new()),
                    Some(name) => {
                        let file = self.claude_dir.join("file-history").join(session).join(name);
                        if let Ok(bytes) = std::fs::read(file) {
                            return Baseline::SessionStart(
                                String::from_utf8_lossy(&bytes).into_owned(),
                            );
                        }
                    }
                }
            }
            if let Some(ops) = acc.edit_ops.get(file_path).filter(|ops| !ops.is_empty()) {
                let current = std::fs::read(file_path)
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_default();
                if let Some(before) = undo_edits(&current, ops) {
                    return Baseline::SessionStart(before);
                }
            }
        }
        match tempest_core::vcs::committed_content(Path::new(file_path), config, resolver) {
            Some(committed) => Baseline::Commit(committed),
            None => Baseline::Unknown,
        }
    }

    /// Bounded, confinement-checked variant of [`Self::file_baseline`] for
    /// local diff viewers. Confines session backup paths strictly inside
    /// `<claude_dir>/file-history/<session>`, reuses caller-validated
    /// `current_content` for edit reversal instead of reopening `file_path`,
    /// and bounds both backup reads and VCS output to `max_bytes`.
    #[allow(clippy::too_many_arguments)]
    pub fn file_baseline_bounded(
        &mut self,
        aggregator: &Aggregator,
        request: &Request,
        file_path: &str,
        current_content: Option<&str>,
        max_bytes: u64,
        config: &AppConfig,
        resolver: &PathResolver,
    ) -> BoundedBaseline {
        let parsed = self
            .transcript_for(request)
            .and_then(|(kind, path)| self.parse_to_end(aggregator, kind, &path));
        if let Some(acc) =
            parsed.as_ref().and_then(|path| self.cache.get(path)).map(|entry| &entry.acc)
        {
            let backup = acc.file_backups.get(file_path).filter(|backup| backup.version == 1);
            if let (Some(backup), Some(AgentKind::Claude), Some(session)) =
                (backup, request.agent_kind, &request.session_id)
            {
                match &backup.backup_file_name {
                    None => return BoundedBaseline::SessionStart(String::new()),
                    Some(name) => {
                        let session_ok = !session.is_empty()
                            && !session.contains(['/', '\\', '\0'])
                            && session != "."
                            && session != "..";
                        if !session_ok {
                            return BoundedBaseline::Unavailable(
                                "Invalid session identifier for backup lookup.".to_owned(),
                            );
                        }
                        let rel = format!("file-history/{session}/{name}");
                        match tempest_core::diff_comments::read_contained_regular_file_optional_root(
                            &self.claude_dir,
                            &rel,
                            max_bytes,
                        ) {
                            Ok(tempest_core::diff_comments::ContainedFileRead::Contents(text)) => {
                                return BoundedBaseline::SessionStart(text);
                            }
                            Ok(tempest_core::diff_comments::ContainedFileRead::NotFound) => {}
                            Err(reason) => return BoundedBaseline::Unavailable(reason),
                        }
                    }
                }
            }
            if let Some(ops) = acc.edit_ops.get(file_path).filter(|ops| !ops.is_empty())
                && let Some(current) = current_content
            {
                let max_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
                match super::baseline::undo_edits_bounded(current, ops, max_usize) {
                    Ok(Some(before)) => return BoundedBaseline::SessionStart(before),
                    Ok(None) => {}
                    Err(reason) => return BoundedBaseline::Unavailable(reason),
                }
            }
        }
        match tempest_core::vcs::committed_content_bounded(
            Path::new(file_path),
            config,
            resolver,
            max_bytes,
        ) {
            Ok(Some(committed)) => BoundedBaseline::Commit(committed),
            Ok(None) => BoundedBaseline::Unknown,
            Err(reason) => BoundedBaseline::Unavailable(reason),
        }
    }

    /// The transcript of a session, if it can be found.
    pub fn resolve_transcript(
        &mut self,
        kind: AgentKind,
        session_id: &str,
        workspace_path: &str,
    ) -> Option<String> {
        let key = (kind, session_id.to_owned());
        if let Some(known) = self.transcript_paths.get(&key).filter(|path| Path::new(path).exists())
        {
            return Some(known.clone());
        }
        if self.misses.get(&key).is_some_and(|missed| missed.elapsed() < MISS_TIME) {
            return None;
        }
        let found = match kind {
            // Pi's session id is its transcript's path: only a transcript
            // will do, whatever a restored id says.
            AgentKind::Pi => {
                let path = Path::new(session_id);
                (path.extension().is_some_and(|extension| extension == "jsonl") && path.is_file())
                    .then(|| session_id.to_owned())
            }
            AgentKind::Claude => self.find_claude_transcript(session_id, workspace_path),
            AgentKind::Codex => self.find_codex_rollout(session_id),
            AgentKind::Antigravity => {
                let paths = transcript_paths_for(session_id, &self.antigravity_brain);
                [paths.full, paths.truncated]
                    .into_iter()
                    .find(|path| path.exists())
                    .map(|path| path.to_string_lossy().into_owned())
            }
            AgentKind::Vibe => self.find_vibe_transcript(session_id),
        };
        match &found {
            Some(path) => {
                self.transcript_paths.insert(key.clone(), path.clone());
                self.misses.remove(&key);
            }
            None => {
                self.misses.insert(key, Instant::now());
            }
        }
        found
    }

    fn find_vibe_transcript(&self, session_id: &str) -> Option<String> {
        crate::vibe::resolve_session_dir(&self.vibe_dir, session_id)
            .map(|path| path.to_string_lossy().into_owned())
    }

    fn find_claude_transcript(&self, session_id: &str, workspace_path: &str) -> Option<String> {
        // An id is a file name here: nothing that could leave the directory.
        if session_id.is_empty()
            || !session_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return None;
        }
        let projects = self.claude_dir.join("projects");
        let file = format!("{session_id}.jsonl");
        let own = projects.join(claude_project_dir_name(workspace_path)).join(&file);
        if own.exists() {
            return Some(own.to_string_lossy().into_owned());
        }
        // The workspace may have been renamed since: look in every project.
        std::fs::read_dir(&projects)
            .ok()?
            .flatten()
            .map(|dir| dir.path().join(&file))
            .find(|candidate| candidate.exists())
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// The newest rollout whose name holds the session's id.
    fn find_codex_rollout(&self, session_id: &str) -> Option<String> {
        if session_id.is_empty() {
            return None;
        }
        let newest_first = |dir: &Path| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names.reverse();
            names
        };
        let root = self.codex_dir.join("sessions");
        for year in newest_first(&root) {
            for month in newest_first(&root.join(&year)) {
                for day in newest_first(&root.join(&year).join(&month)) {
                    let dir = root.join(&year).join(&month).join(&day);
                    let hits: Vec<String> = newest_first(&dir)
                        .into_iter()
                        .filter(|name| is_rollout_file(name) && name.contains(session_id))
                        .collect();
                    // The plain one is quicker to read than the compressed.
                    let chosen =
                        hits.iter().find(|name| !is_compressed_rollout(name)).or(hits.first());
                    if let Some(name) = chosen {
                        return Some(dir.join(name).to_string_lossy().into_owned());
                    }
                }
            }
        }
        None
    }

    /// [`Self::parse`], again until all of the transcript has been read.
    fn parse_to_end(
        &mut self,
        aggregator: &Aggregator,
        kind: AgentKind,
        path: &str,
    ) -> Option<String> {
        let mut last_offset = None;
        loop {
            let key = self.parse(aggregator, kind, path)?;
            let entry = self.cache.get(&key)?;
            // A read that got no further would get no further again.
            if entry.caught_up || last_offset == Some(entry.offset) {
                return Some(key);
            }
            last_offset = Some(entry.offset);
        }
    }

    /// Read a transcript, or what was added to it since it was last
    /// read. Returns the cache key to find the result under.
    fn parse(&mut self, _aggregator: &Aggregator, kind: AgentKind, path: &str) -> Option<String> {
        let (mtime, size) = if kind == AgentKind::Vibe {
            crate::vibe::transcript_stamp(Path::new(path))?
        } else {
            file_stamp(Path::new(path))?
        };
        let known = self.cache.remove(path).filter(|entry| entry.kind == kind);
        if let Some(entry) =
            known.as_ref().filter(|entry| entry.size == size && entry.mtime == mtime)
        {
            let _ = entry;
            self.cache.insert(path.to_owned(), known?);
            return Some(path.to_owned());
        }
        // Claude, Codex, Pi and Antigravity append to their JSONL files, so
        // only the new lines need reading. A file smaller than when last looked
        // at was rewritten.
        let incremental = matches!(
            kind,
            AgentKind::Claude | AgentKind::Codex | AgentKind::Pi | AgentKind::Antigravity
        ) && !is_compressed_rollout(path);
        let mut entry = known
            .filter(|entry| incremental && size >= entry.size && entry.size >= entry.offset)
            .unwrap_or_else(|| CachedParse {
                kind,
                acc: Accumulator::default(),
                offset: 0,
                size: 0,
                mtime: 0,
                skipping: false,
                caught_up: false,
            });
        let antigravity_encoded = antigravity::is_truncated_transcript(path);
        let take = |acc: &mut Accumulator, line: &str| {
            if let Ok(record) = serde_json::from_str::<Value>(line) {
                match kind {
                    AgentKind::Claude => claude::ingest(acc, &record),
                    AgentKind::Codex => codex::ingest(acc, &record),
                    AgentKind::Pi => pi::ingest(acc, &record),
                    AgentKind::Antigravity => {
                        antigravity::ingest_with_encoded_args(acc, &record, antigravity_encoded)
                    }
                    AgentKind::Vibe => {}
                }
            }
        };
        // Whether all there is was read; if not, the rest is read next time.
        let mut caught_up = true;
        if incremental {
            let read = read_appended_lines_with_skips(
                Path::new(path),
                entry.offset,
                size,
                Budget::APPENDED,
                entry.skipping,
                |event| match event {
                    Some(line) => take(&mut entry.acc, line),
                    None if kind == AgentKind::Antigravity => {
                        entry.acc.clear_antigravity_pending();
                    }
                    None => {}
                },
            )?;
            entry.offset = read.offset;
            entry.skipping = read.skipping;
            caught_up = read.complete;
        } else if kind == AgentKind::Codex {
            let rollout = open_rollout(Path::new(path)).ok()?;
            stream::for_each_line(rollout, Budget::WHOLE, true, |line| {
                if !line.is_empty() {
                    take(&mut entry.acc, line);
                }
            })
            .ok()?;
            entry.offset = size;
        } else {
            vibe::ingest_session_files(&mut entry.acc, Path::new(path), true);
            entry.offset = size;
        }
        entry.size = size;
        entry.caught_up = caught_up;
        // A stamp no file has, so that the next look reads on.
        entry.mtime = if caught_up { mtime } else { 0 };
        self.cache.insert(path.to_owned(), entry);
        Some(path.to_owned())
    }
}

/// How far a read of appended lines got.
#[derive(Debug, PartialEq, Eq)]
struct Appended {
    /// Where the next read starts.
    offset: u64,
    /// Whether that is all there was.
    complete: bool,
    /// Whether it starts inside a line too long to keep.
    skipping: bool,
}

/// Hand each whole line between `offset` and `size` to `on_line`, as far
/// as `budget` goes. A line still being written waits for its end; one
/// longer than the budget allows is passed over, across reads if need be
/// (`skipping`: the read starts inside one).
#[cfg(test)]
fn read_appended_lines(
    path: &Path,
    offset: u64,
    size: u64,
    budget: Budget,
    skipping: bool,
    mut on_line: impl FnMut(&str),
) -> Option<Appended> {
    read_appended_lines_with_skips(path, offset, size, budget, skipping, |event| {
        if let Some(line) = event {
            on_line(line);
        }
    })
}

fn read_appended_lines_with_skips(
    path: &Path,
    offset: u64,
    size: u64,
    budget: Budget,
    skipping: bool,
    mut on_event: impl FnMut(Option<&str>),
) -> Option<Appended> {
    if size <= offset {
        return Some(Appended { offset, complete: true, skipping });
    }
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let lines = stream::for_each_line_from_with_skips(
        file.take(size - offset),
        budget,
        false,
        skipping,
        |event| match event {
            Some(line) if !line.is_empty() => on_event(Some(line)),
            Some(_) => {}
            None => on_event(None),
        },
    )
    .ok()?;
    Some(Appended {
        offset: offset + lines.consumed,
        complete: lines.complete,
        skipping: lines.skipping,
    })
}

/// How the context window is filled. Each kind of content is estimated
/// from its length and the estimates are fitted to the total the model
/// reported; what they do not account for is the system prompt.
pub fn context_usage(kind: Option<AgentKind>, acc: &Accumulator) -> Option<ContextUsage> {
    let used = acc.used_tokens.filter(|used| *used > 0)?;
    let estimate = |key: ContextKey| (acc.chars(key) as f64 / CHARS_PER_TOKEN).round();
    let conversation = &ContextKey::ALL[1..];
    let total: f64 = ContextKey::ALL.iter().map(|key| estimate(*key)).sum();
    let scale = if total > used as f64 { used as f64 / total } else { 1.0 };
    let mut tokens: Vec<(ContextKey, u64)> =
        conversation.iter().map(|key| (*key, (estimate(*key) * scale).round() as u64)).collect();
    let explained: u64 = tokens.iter().map(|(_, tokens)| tokens).sum();
    tokens.insert(0, (ContextKey::System, used.saturating_sub(explained)));
    let window_tokens = acc.window_tokens.or_else(|| {
        (kind == Some(AgentKind::Claude))
            .then(|| claude::context_window(acc.model.as_deref(), Some(used)))
    })?;
    Some(ContextUsage {
        used_tokens: used,
        window_tokens,
        categories: tokens
            .into_iter()
            .filter(|(_, tokens)| *tokens > 0)
            .map(|(key, tokens)| ContextCategory { key, label: key.label(), tokens })
            .collect(),
        compactions: acc.compactions,
    })
}

pub(crate) const MAX_PLAN_TITLE_BYTES: usize = 4096;

/// Plan files written for this session: session-edited plan markdown files,
/// Claude's `<claude_dir>/plans/<slug>.md`, and Antigravity's conversation
/// plan artifacts.
fn plan_files(
    claude_dir: &Path,
    codex_dir: &Path,
    antigravity_brain: &Path,
    request: &Request,
    acc: Option<&Accumulator>,
) -> Vec<PlanFile> {
    let claude_plans = resolve_dir_for_match(&claude_dir.join("plans"));
    let codex_plans = resolve_dir_for_match(&codex_dir.join("plans"));
    let mut found: IndexMap<PathBuf, (String, Option<String>)> = IndexMap::new();
    let mut record = |path: PathBuf, last_at: Option<String>, check_plan: bool| {
        if !path.is_file() {
            return;
        }
        let display = normalize_path(&path);
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| display.clone());
        if check_plan && !is_session_plan_file(&claude_plans, &codex_plans, &key) {
            return;
        }
        found.entry(key).or_insert_with(|| (display.to_string_lossy().into_owned(), last_at));
    };

    if let Some(acc) = acc {
        let base_cwd =
            acc.cwd.as_deref().filter(|cwd| !cwd.is_empty()).unwrap_or(&request.workspace_path);
        let resolve = |raw: &str| {
            let mut path = expand_home(raw);
            if !path.is_absolute() && !base_cwd.is_empty() {
                path = Path::new(base_cwd).join(path);
            }
            path
        };
        for file in acc.files.values() {
            record(resolve(&file.path), file.last_at.clone(), true);
        }
        for (raw, last_at) in &acc.plan_candidates {
            record(resolve(raw), last_at.clone(), true);
        }
        if request.agent_kind == Some(AgentKind::Claude) {
            for slug in &acc.slugs {
                if !slug.is_empty() && !slug.contains(['/', '\\', '\0']) && !slug.starts_with('.') {
                    record(claude_dir.join("plans").join(format!("{slug}.md")), None, false);
                }
            }
        }
    }

    if request.agent_kind == Some(AgentKind::Antigravity)
        && let Some(session_id) = request.session_id.as_deref()
        && crate::antigravity::is_conversation_id(session_id)
    {
        let brain_dir = antigravity_brain.join(session_id);
        if let Ok(entries) = std::fs::read_dir(&brain_dir) {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            paths.sort();
            for path in paths {
                let is_plan = is_markdown_path(&path)
                    && path.file_stem().and_then(|stem| stem.to_str()).is_some_and(is_plan_stem);
                if is_plan {
                    record(path, None, false);
                }
            }
        }
    }

    let mut plans: Vec<PlanFile> = found
        .into_values()
        .map(|(path, last_at)| {
            let title = read_plan_title(Path::new(&path));
            PlanFile { path, title, last_at }
        })
        .collect();
    plans.sort_by(|a, b| b.last_at.cmp(&a.last_at));
    plans
}

fn resolve_dir_for_match(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| normalize_path(dir))
}

/// The name Claude files a folder's transcripts under.
pub(crate) fn claude_project(folder: &str) -> String {
    claude_project_dir_name(folder)
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn is_session_plan_file(claude_plans: &Path, codex_plans: &Path, path: &Path) -> bool {
    if !is_markdown_path(path) {
        return false;
    }
    if path.starts_with(claude_plans) || path.starts_with(codex_plans) {
        return true;
    }
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if is_plan_stem(stem) {
        return true;
    }
    is_in_plans_dir(path) && !is_generic_doc_stem(stem)
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home_dir().join(rest),
        None => PathBuf::from(path),
    }
}

pub(crate) fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

pub(crate) fn is_plan_stem(stem: &str) -> bool {
    stem.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word.eq_ignore_ascii_case("plan"))
}

fn is_generic_doc_stem(stem: &str) -> bool {
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "readme" | "changelog" | "agents" | "claude" | "license" | "contributing"
    )
}

fn is_in_plans_dir(path: &Path) -> bool {
    path.parent().is_some_and(|parent| {
        parent.components().any(|component| {
            component.as_os_str().to_str().is_some_and(|s| s.eq_ignore_ascii_case("plans"))
        })
    })
}

fn strip_up_to_3_spaces(line: &str) -> Option<&str> {
    if line.starts_with('\t') {
        return None;
    }
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    (spaces <= 3).then(|| &line[spaces..])
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize)> {
    let rest = strip_up_to_3_spaces(line)?;
    let marker = *rest.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == marker).count();
    if len < 3 {
        return None;
    }
    if marker == b'`' && rest[len..].contains('`') {
        return None;
    }
    Some((marker, len))
}

fn is_closing_fence(line: &str, marker: u8, open_len: usize) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let len = rest.bytes().take_while(|&b| b == marker).count();
    len >= open_len && rest[len..].trim().is_empty()
}

fn parse_atx_heading(line: &str) -> Option<(u8, String)> {
    let rest = strip_up_to_3_spaces(line)?;
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let after = &rest[hashes..];
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let trimmed_after = after.trim();
    let stripped = trimmed_after.trim_end_matches('#');
    let heading = if stripped.len() < trimmed_after.len()
        && (stripped.is_empty() || stripped.ends_with([' ', '\t']))
    {
        stripped.trim()
    } else {
        trimmed_after
    };
    (!heading.is_empty()).then(|| (hashes as u8, heading.to_owned()))
}

fn parse_setext_underline(line: &str) -> Option<u8> {
    let rest = strip_up_to_3_spaces(line)?.trim_end();
    if rest.is_empty() {
        return None;
    }
    if rest.bytes().all(|b| b == b'=') {
        Some(1)
    } else if rest.bytes().all(|b| b == b'-') {
        Some(2)
    } else {
        None
    }
}

fn is_thematic_break(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let Some(marker) = rest.bytes().find(|b| !matches!(b, b' ' | b'\t')) else {
        return false;
    };
    if !matches!(marker, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for b in rest.bytes() {
        if b == marker {
            count += 1;
        } else if !matches!(b, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
}

/// Extract a readable title from the start of a plan Markdown file (bounded to
/// 4 KiB): the first H1 heading (ATX or Setext), else the first heading of any
/// level, else top-level YAML frontmatter `title:`, else the file name.
fn read_plan_title(path: &Path) -> String {
    let fallback = path.file_name().and_then(|name| name.to_str()).unwrap_or("Plan").to_owned();
    let Ok(file) = std::fs::File::open(path) else {
        return fallback;
    };
    let mut bytes = Vec::new();
    if file.take((MAX_PLAN_TITLE_BYTES + 1) as u64).read_to_end(&mut bytes).is_err() {
        return fallback;
    }
    plan_title(bytes, fallback)
}

/// [`read_plan_title`], given the first [`MAX_PLAN_TITLE_BYTES`] of the file
/// and one more if it has it.
pub(crate) fn plan_title(mut bytes: Vec<u8>, fallback: String) -> String {
    if bytes.len() > MAX_PLAN_TITLE_BYTES {
        bytes.truncate(MAX_PLAN_TITLE_BYTES);
        match bytes.iter().rposition(|&b| b == b'\n') {
            Some(last_nl) => bytes.truncate(last_nl),
            None => return fallback,
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let lines: Vec<&str> = text.lines().collect();

    let mut idx = 0;
    while idx < lines.len() && lines[idx].trim().is_empty() {
        idx += 1;
    }

    let mut frontmatter_title: Option<String> = None;
    if idx < lines.len() && lines[idx].trim() == "---" {
        if let Some(rel_end) =
            lines[idx + 1..].iter().position(|line| matches!(line.trim(), "---" | "..."))
        {
            let block = &lines[idx + 1..idx + 1 + rel_end];
            let looks_like_yaml = block.iter().any(|line| {
                !line.starts_with([' ', '\t', '#']) && !line.trim().is_empty() && line.contains(':')
            });
            if looks_like_yaml {
                for &line in block {
                    if frontmatter_title.is_none()
                        && !line.starts_with([' ', '\t'])
                        && let Some(rest) =
                            line.strip_prefix("title:").or_else(|| line.strip_prefix("Title:"))
                    {
                        let value = rest.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                        if !value.is_empty() {
                            frontmatter_title = Some(value.to_owned());
                        }
                    }
                }
                idx = idx + 1 + rel_end + 1;
            } else {
                idx += 1;
            }
        } else {
            idx += 1;
        }
    }

    let mut fence: Option<(u8, usize)> = None;
    let mut first_heading: Option<String> = None;
    let mut prev_paragraph: Option<String> = None;
    for &line in &lines[idx..] {
        if let Some((marker, open_len)) = fence {
            if is_closing_fence(line, marker, open_len) {
                fence = None;
            }
            prev_paragraph = None;
            continue;
        }
        if let Some(opened) = parse_opening_fence(line) {
            fence = Some(opened);
            prev_paragraph = None;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || strip_up_to_3_spaces(line).is_none() {
            prev_paragraph = None;
            continue;
        }
        if let Some(prev) = prev_paragraph.as_deref()
            && let Some(level) = parse_setext_underline(line)
        {
            if level == 1 {
                return prev.to_owned();
            }
            if first_heading.is_none() {
                first_heading = Some(prev.to_owned());
            }
            prev_paragraph = None;
            continue;
        }
        if let Some((level, heading)) = parse_atx_heading(line) {
            if level == 1 {
                return heading;
            }
            if first_heading.is_none() {
                first_heading = Some(heading);
            }
            prev_paragraph = None;
            continue;
        }
        if is_thematic_break(line) {
            prev_paragraph = None;
            continue;
        }
        prev_paragraph = Some(trimmed.to_owned());
    }
    first_heading.or(frontmatter_title).unwrap_or(fallback)
}

pub(crate) fn build(
    request: &Request,
    transcript_path: Option<String>,
    acc: Option<&Accumulator>,
    plans: Vec<PlanFile>,
    artifact_file: Option<&ArtifactFile>,
    machine: Machine,
) -> Insights {
    fn recent_first<T>(items: &mut [T], last_at: impl Fn(&T) -> &Option<String>) {
        items.sort_by(|a, b| last_at(b).cmp(last_at(a)));
    }
    let mut files: Vec<ChangedFile> =
        acc.map(|acc| acc.files.values().cloned().collect()).unwrap_or_default();
    recent_first(&mut files, |file| &file.last_at);
    // A page whose id never arrived was not shown.
    let mut artifacts: Vec<Artifact> = acc
        .into_iter()
        .flat_map(|acc| acc.artifacts.values())
        .filter(|artifact| artifact.kind == ArtifactKind::Published || artifact.id.is_some())
        .map(|artifact| match (&artifact.id, artifact.kind) {
            (_, ArtifactKind::Published) | (None, _) => artifact.clone(),
            (Some(id), kind) => Artifact {
                file_path: artifact_file.and_then(|file| file(kind, id)),
                ..artifact.clone()
            },
        })
        .collect();
    recent_first(&mut artifacts, |artifact| &artifact.last_at);
    let mut sources: Vec<Source> =
        acc.map(|acc| acc.sources.values().cloned().collect()).unwrap_or_default();
    recent_first(&mut sources, |source| &source.last_at);
    let cwd = acc.and_then(|acc| acc.cwd.clone());
    Insights {
        agent_kind: request.agent_kind,
        session_id: request.session_id.clone(),
        transcript_path,
        title: acc.and_then(|acc| acc.title.clone()),
        machine,
        additional_directories: acc
            .map(|acc| {
                acc.additional_dirs
                    .iter()
                    .filter(|dir| Some(*dir) != cwd.as_ref())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
        cwd: cwd.unwrap_or_else(|| request.workspace_path.clone()),
        git_branch: acc.and_then(|acc| acc.git_branch.clone()),
        is_worktree: acc.and_then(|acc| acc.is_worktree),
        model: acc.and_then(|acc| acc.model.clone()),
        context: acc.and_then(|acc| context_usage(request.agent_kind, acc)),
        files,
        plans,
        artifacts,
        pull_requests: acc
            .map(|acc| acc.pull_requests.values().cloned().collect())
            .unwrap_or_default(),
        sources,
        turns: acc.map_or(0, |acc| acc.turns),
        tool_calls: acc.map_or(0, |acc| acc.tool_calls),
    }
}

/// This computer, as the panel names it. Asked once.
fn machine() -> &'static Machine {
    static MACHINE: OnceLock<Machine> = OnceLock::new();
    MACHINE.get_or_init(|| {
        let run = |program: &str, args: &[&str]| {
            std::process::Command::new(program)
                .args(args)
                .output()
                .ok()
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
                .unwrap_or_default()
        };
        let hostname = run("hostname", &[]);
        let release = run("uname", &["-r"]);
        let system = if cfg!(target_os = "macos") {
            format!("macOS (Darwin {release})")
        } else {
            format!("{} {release}", std::env::consts::OS)
        };
        Machine {
            hostname: hostname.strip_suffix(".local").unwrap_or(&hostname).to_owned(),
            user: std::env::var("USER").unwrap_or_default(),
            platform: format!("{system} · {}", std::env::consts::ARCH),
            home: home_dir().to_string_lossy().into_owned(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::insights::{FileEditOp, SourceKind};
    use serde_json::json;
    use std::io::Write;

    fn assistant(content: Value, usage: Option<Value>) -> Value {
        let mut record = json!({"type": "assistant", "timestamp": "2026-11-29T10:00:00Z",
                                "message": {"model": "claude-opus-5-5", "content": content}});
        if let Some(usage) = usage {
            record["message"]["usage"] = usage;
        }
        record
    }

    fn tool_use(id: &str, name: &str, input: Value) -> Value {
        json!({"type": "tool_use", "id": id, "name": name, "input": input})
    }

    fn tool_result(id: &str, content: &str) -> Value {
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": content}]}})
    }

    fn claude_acc(records: &[Value]) -> Accumulator {
        let mut acc = Accumulator::default();
        records.iter().for_each(|record| claude::ingest(&mut acc, record));
        acc
    }

    const MARKDOWN_ID: &str = "1fabbd5c-62c8-40fe-82d7-9d68c781cbc2";

    #[test]
    fn a_claude_transcript_yields_its_environment_and_what_it_made() {
        let acc = claude_acc(&[
            json!({"type": "user", "cwd": "/repo", "gitBranch": "feature", "message": {"content": "Fix the bug"}}),
            json!({"type": "attachment", "attachment": {"type": "environment", "snapshot":
                {"workingDirectory": "/repo", "isWorktree": true, "additionalWorkingDirectories": ["/docs", {"path": "/repo"}]}},
                "rendered": [{"content": "x".repeat(400)}]}),
            json!({"type": "user", "message": {"content": "<command-name>/add-dir</command-name>\n<command-args>/extra</command-args>"}}),
            assistant(
                json!([
                    tool_use(
                        "e1",
                        "Edit",
                        json!({"file_path": "src/a.ts", "old_string": "a\nb", "new_string": "a\nb\nc"})
                    ),
                    tool_use(
                        "w1",
                        "Write",
                        json!({"file_path": "/repo/b.md", "content": "one\ntwo\n"})
                    ),
                    tool_use(
                        "f1",
                        "WebFetch",
                        json!({"url": "https://example.com/docs", "prompt": "?"})
                    ),
                    tool_use("s1", "WebSearch", json!({"query": "bun zstd"})),
                    tool_use(
                        "m1",
                        "mcp__tempest__show_markdown",
                        json!({"title": "Design", "markdown": "# hi"})
                    ),
                    tool_use("p1", "Bash", json!({"command": "gh pr create --fill"})),
                    tool_use("a1", "Artifact", json!({"file_path": "/tmp/report.html"})),
                ]),
                Some(
                    json!({"input_tokens": 10, "cache_read_input_tokens": 5000, "cache_creation_input_tokens": 90, "output_tokens": 100}),
                ),
            ),
            tool_result(
                "m1",
                &format!("Markdown displayed. markdown_id: {MARKDOWN_ID} — pass this back"),
            ),
            tool_result("p1", "https://github.com/owner/repo/pull/42\n"),
            tool_result(
                "a1",
                "Published /tmp/report.html at https://claude.ai/artifact/AbC123 (Version 1)",
            ),
            tool_result("w1", "File created successfully at: /repo/b.md"),
            assistant(
                json!([tool_use(
                    "m2",
                    "mcp__tempest__show_markdown",
                    json!({"title": "Design v2", "markdown_id": MARKDOWN_ID, "markdown": "#"})
                )]),
                None,
            ),
            json!({"type": "custom-title", "customTitle": "Bug hunt"}),
        ]);
        assert_eq!(
            (acc.cwd.as_deref(), acc.git_branch.as_deref()),
            (Some("/repo"), Some("feature"))
        );
        assert_eq!((acc.is_worktree, acc.title.as_deref()), (Some(true), Some("Bug hunt")));
        assert_eq!(acc.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(acc.additional_dirs, ["/docs", "/extra"]);
        assert_eq!((acc.turns, acc.tool_calls, acc.used_tokens), (1, 8, Some(5200)));
        assert_eq!(acc.chars(ContextKey::Attachments), 400);

        let edited = &acc.files["/repo/src/a.ts"];
        assert_eq!((edited.edits, edited.added, edited.removed), (1, 3, 2));
        assert_eq!(edited.last_at.as_deref(), Some("2026-11-29T10:00:00Z"));
        let written = &acc.files["/repo/b.md"];
        assert_eq!((written.added, written.removed), (2, 0));
        // The result said the Write made the file.
        assert_eq!(acc.edit_ops["/repo/b.md"], [FileEditOp::Write { created: Some(true) }]);

        let sources: Vec<(SourceKind, &str)> =
            acc.sources.values().map(|s| (s.kind, s.target.as_str())).collect();
        assert_eq!(
            sources,
            [(SourceKind::Fetch, "https://example.com/docs"), (SourceKind::Search, "bun zstd")]
        );
        assert_eq!(acc.artifacts.len(), 2);
        let markdown = acc.artifacts.values().find(|a| a.kind == ArtifactKind::Markdown).unwrap();
        assert_eq!(
            (markdown.id.as_deref(), markdown.title.as_str(), markdown.updates),
            (Some(MARKDOWN_ID), "Design v2", 2)
        );
        let published = acc.artifacts.values().find(|a| a.kind == ArtifactKind::Published).unwrap();
        assert_eq!(
            (published.url.as_deref(), published.title.as_str()),
            (Some("https://claude.ai/artifact/AbC123"), "report")
        );
        let prs: Vec<&PullRequest> = acc.pull_requests.values().collect();
        assert_eq!(
            prs,
            [&PullRequest {
                url: "https://github.com/owner/repo/pull/42".into(),
                repo: "owner/repo".into(),
                number: 42
            }]
        );
    }

    #[test]
    fn what_does_not_count_is_left_out() {
        // A directory added with `~` and named in full is one directory.
        let mut dirs = Accumulator::default();
        dirs.add_directory("~/code/x");
        dirs.add_directory(&tempest_core::config::home_dir().join("code/x").to_string_lossy());
        assert_eq!(dirs.additional_dirs.len(), 1);
        // A link from a command that did not create a pull request.
        let acc = claude_acc(&[
            assistant(json!([tool_use("b", "Bash", json!({"command": "gh pr list"}))]), None),
            tool_result("b", "https://github.com/o/r/pull/1"),
        ]);
        assert!(acc.pull_requests.is_empty());
        // A subagent's work.
        let mut side = assistant(
            json!([tool_use("x", "Write", json!({"file_path": "/a", "content": ""}))]),
            None,
        );
        side["isSidechain"] = json!(true);
        assert!(claude_acc(&[side]).files.is_empty());
        // A publish that was refused, and an asset upload.
        let acc = claude_acc(&[
            assistant(
                json!([
                    tool_use("a", "Artifact", json!({"file_path": "/x.html"})),
                    tool_use("u", "Artifact", json!({"file_path": "/i.png", "asset": true}))
                ]),
                None,
            ),
            tool_result("a", "Publishing was refused."),
        ]);
        assert!(acc.artifacts.is_empty());
        // Compaction empties the conversation and keeps the counters.
        let mut acc =
            claude_acc(&[json!({"type": "user", "message": {"content": "x".repeat(4000)}})]);
        acc.add_chars(ContextKey::System, 10);
        claude::ingest(&mut acc, &json!({"type": "system", "subtype": "compact_boundary"}));
        assert_eq!((acc.chars(ContextKey::User), acc.chars(ContextKey::System)), (0, 10));
        assert_eq!((acc.compactions, acc.turns), (1, 1));
    }

    #[test]
    fn artifacts_published_through_the_claude_artifacts_server_are_listed() {
        // Results as the server gives them: JSON, then a note.
        let published = |id: &str, title: &str, version: &str| {
            let answer = json!({"slug": "dc76", "title": title, "version": version,
                "url": "https://claude.ai/artifact/UDyEucAu3QWdTsvYkjQ1aE"});
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id,
                "content": [{"type": "text", "text": answer.to_string()},
                            {"type": "text", "text": "Once this session's watch connects…"}]}]}})
        };
        let acc = claude_acc(&[
            assistant(
                json!([tool_use(
                    "p1",
                    "mcp__claude-artifacts__publish_files",
                    json!({"title": "Feature \"Priorities\"", "files": [
                        {"as": "style.css", "path": "/s/style.css"},
                        {"as": "index.html", "path": "/s/index.html"}]})
                )]),
                None,
            ),
            published("p1", "Feature \"Priorities\"", "1"),
            // A republish passes no title; a rename takes the result's.
            assistant(
                json!([tool_use(
                    "p2",
                    "mcp__claude-artifacts__edit_version",
                    json!({"slug": "dc76", "base_version": "1", "edits": []})
                )]),
                None,
            ),
            published("p2", "Feature Priorities, revised", "2"),
            assistant(
                json!([
                    tool_use(
                        "p3",
                        "mcp__claude-artifacts__publish_version",
                        json!({"title": "Other", "content": "<!DOCTYPE html>"})
                    ),
                    tool_use("r1", "mcp__claude-artifacts__read_artifact", json!({"slug": "dc76"}))
                ]),
                None,
            ),
            tool_result("p3", "Publishing was refused."),
            tool_result("r1", "https://claude.ai/artifact/Elsewhere"),
        ]);
        let artifacts: Vec<_> = acc.artifacts.values().collect();
        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        let artifact = artifacts[0];
        assert_eq!(artifact.kind, ArtifactKind::Published);
        assert_eq!(
            artifact.url.as_deref(),
            Some("https://claude.ai/artifact/UDyEucAu3QWdTsvYkjQ1aE")
        );
        assert_eq!(artifact.title, "Feature Priorities, revised");
        assert_eq!(artifact.file_path.as_deref(), Some("/s/index.html"));
        assert_eq!(artifact.updates, 2);
        // The title is unescaped.
        let acc = claude_acc(&[
            assistant(
                json!([tool_use("p", "mcp__claude-artifacts__publish_version", json!({}))]),
                None,
            ),
            published("p", "Feature \"Priorities\"", "1"),
        ]);
        assert_eq!(acc.artifacts.values().next().unwrap().title, "Feature \"Priorities\"");
    }

    #[test]
    fn claudes_oldest_backup_of_a_file_is_kept() {
        let backup = |version: u64, name: Value| {
            json!({"type": "file-history-snapshot", "snapshot": {"trackedFileBackups": {
            "src/a.ts": {"version": version, "backupFileName": name, "realParentDir": "/repo/src"}}}})
        };
        let acc = claude_acc(&[
            backup(2, json!("abc@v2")),
            backup(1, json!("abc@v1")),
            backup(3, json!("abc@v3")),
        ]);
        assert_eq!(
            acc.file_backups["/repo/src/a.ts"],
            crate::insights::FileBackup { version: 1, backup_file_name: Some("abc@v1".into()) }
        );
        let created = claude_acc(&[
            json!({"type": "file-history-snapshot", "snapshot": {"trackedFileBackups": {"/n.ts": {"version": 1, "backupFileName": null}}}}),
        ]);
        assert_eq!(created.file_backups["/n.ts"].backup_file_name, None);
    }

    #[test]
    fn a_codex_rollout_yields_its_model_patches_and_searches() {
        let patch = "*** Begin Patch\n*** Update File: src/x.ts\n@@\n-old\n+new\n+more\n keep\n*** Add File: y.md\n+hello\n*** End Patch";
        let records = [
            json!({"type": "session_meta", "payload": {"cwd": "/work", "git": {"branch": "main"}, "runtime_workspace_roots": ["/work", "/other"], "base_instructions": {"text": "sys"}}}),
            json!({"type": "turn_context", "payload": {"cwd": "/work", "model": "gpt-6"}}),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": "hi"}}),
            json!({"type": "response_item", "timestamp": "t1", "payload": {"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch", "input": patch}}),
            json!({"type": "response_item", "payload": {"type": "function_call", "call_id": "c2", "name": "shell", "arguments": "{\"command\": [\"bash\", \"-lc\", \"gh pr create -f\"]}"}}),
            json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c2", "output": "https://github.com/a/b/pull/7"}}),
            json!({"type": "response_item", "payload": {"type": "web_search_call", "action": {"type": "search", "query": "zstd frames"}}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "<environment_context>x</environment_context>"}]}}),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"last_token_usage": {"input_tokens": 9000, "output_tokens": 100}, "model_context_window": 258400}}}),
        ];
        let mut acc = Accumulator::default();
        records.iter().for_each(|record| codex::ingest(&mut acc, record));
        assert_eq!(
            (acc.model.as_deref(), acc.git_branch.as_deref()),
            (Some("gpt-6"), Some("main"))
        );
        assert_eq!(acc.additional_dirs, ["/other"]);
        assert_eq!((acc.used_tokens, acc.window_tokens, acc.turns), (Some(9100), Some(258_400), 1));
        assert_eq!(acc.chars(ContextKey::System), 3);
        assert!(acc.chars(ContextKey::Attachments) > 0 && acc.chars(ContextKey::User) == 0);
        let updated = &acc.files["/work/src/x.ts"];
        assert_eq!(
            (updated.added, updated.removed, updated.last_at.as_deref()),
            (2, 1, Some("t1"))
        );
        assert_eq!((acc.files["/work/y.md"].added, acc.files["/work/y.md"].removed), (1, 0));
        assert_eq!(acc.pull_requests.keys().collect::<Vec<_>>(), ["https://github.com/a/b/pull/7"]);
        assert_eq!(
            acc.sources.values().map(|s| s.target.as_str()).collect::<Vec<_>>(),
            ["zstd frames"]
        );
        // The patch's hunks undo to the text that was there.
        assert_eq!(
            undo_edits("new\nmore\nkeep\nrest", &acc.edit_ops["/work/src/x.ts"]).as_deref(),
            Some("old\nkeep\nrest")
        );
        assert_eq!(acc.edit_ops["/work/y.md"], [FileEditOp::Create]);
    }

    #[test]
    fn the_window_is_split_to_match_the_reported_total() {
        let mut acc = Accumulator { used_tokens: Some(10_000), ..Default::default() };
        acc.add_chars(ContextKey::User, 4000);
        acc.add_chars(ContextKey::ToolResults, 8000);
        let usage = context_usage(Some(AgentKind::Claude), &acc).unwrap();
        assert_eq!(usage.window_tokens, 200_000);
        assert_eq!(usage.categories.iter().map(|c| c.tokens).sum::<u64>(), 10_000);
        // What the conversation does not account for is the system prompt.
        assert_eq!(
            (usage.categories[0].key, usage.categories[0].tokens),
            (ContextKey::System, 7000)
        );
        assert_eq!(usage.categories[0].label, "System prompt & tools");

        // An estimate above the total is scaled down to it.
        let mut over = Accumulator { used_tokens: Some(1000), ..Default::default() };
        over.add_chars(ContextKey::ToolResults, 40_000);
        let usage = context_usage(Some(AgentKind::Claude), &over).unwrap();
        assert_eq!(usage.categories.iter().map(|c| c.tokens).sum::<u64>(), 1000);

        let big = Accumulator { used_tokens: Some(350_000), ..Default::default() };
        assert_eq!(context_usage(Some(AgentKind::Claude), &big).unwrap().window_tokens, 1_000_000);
        assert_eq!(claude::context_window(Some("claude-opus-5-5[1M]"), Some(10)), 1_000_000);
        // No reported total, or no known window: nothing to show.
        assert_eq!(context_usage(Some(AgentKind::Claude), &Accumulator::default()), None);
        assert_eq!(context_usage(Some(AgentKind::Pi), &big), None);
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }

        fn service(&self) -> Service {
            let root = self.dir.path();
            Service::new(root.join("claude"), root.join("codex"), root.join("brain"))
        }

        fn claude_session(&self, project: &str, id: &str, records: &[Value]) -> PathBuf {
            let dir = self.dir.path().join("claude/projects").join(project);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{id}.jsonl"));
            let text: String = records.iter().map(|record| format!("{record}\n")).collect();
            std::fs::write(&path, text).unwrap();
            path
        }
    }

    fn request(kind: AgentKind, id: Option<&str>, workspace: &str) -> Request {
        Request {
            workspace_path: workspace.into(),
            agent_kind: Some(kind),
            session_id: id.map(str::to_owned),
        }
    }

    const SESSION: &str = "3a775b03-a148-4148-910b-ca3f6597109a";

    #[test]
    fn a_transcript_is_found_and_only_what_was_appended_is_read() {
        let fixture = Fixture::new();
        let file = fixture.claude_session(
            "-ws-proj",
            SESSION,
            &[json!({"type": "user", "cwd": "/ws/proj", "message": {"content": "hello"}})],
        );
        let (mut service, aggregator) = (fixture.service(), Aggregator::default());
        let ask = request(AgentKind::Claude, Some(SESSION), "/ws/proj");
        let first = service.insights(&aggregator, &ask);
        assert_eq!(first.transcript_path.as_deref(), Some(file.to_string_lossy().as_ref()));
        assert_eq!((first.turns, first.files.len(), first.cwd.as_str()), (1, 0, "/ws/proj"));
        assert!(!first.machine.hostname.is_empty());

        // A line still being written waits for its end.
        let edit = format!(
            "{}\n",
            assistant(
                json!([tool_use(
                    "w",
                    "Write",
                    json!({"file_path": "/ws/proj/n.ts", "content": "x"})
                )]),
                None
            )
        );
        let mut append = std::fs::File::options().append(true).open(&file).unwrap();
        append.write_all(&edit.as_bytes()[..20]).unwrap();
        assert!(service.insights(&aggregator, &ask).files.is_empty());
        append.write_all(&edit.as_bytes()[20..]).unwrap();
        let second = service.insights(&aggregator, &ask);
        assert_eq!(
            second.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["/ws/proj/n.ts"]
        );
        assert_eq!(second.turns, 1, "the first line was not read twice");

        // Found from another workspace too, and not at all by a name that is not an id.
        assert!(
            service
                .insights(&aggregator, &request(AgentKind::Claude, Some(SESSION), "/renamed"))
                .transcript_path
                .is_some()
        );
        assert_eq!(service.resolve_transcript(AgentKind::Claude, "../x", "/ws/proj"), None);
        // A file that was rewritten shorter is read afresh.
        std::fs::write(
            &file,
            format!("{}\n", json!({"type": "user", "message": {"content": "again"}})),
        )
        .unwrap();
        let third = service.insights(&aggregator, &ask);
        assert_eq!((third.turns, third.files.len()), (1, 0));
    }

    #[test]
    fn other_agents_and_no_session_at_all() {
        let fixture = Fixture::new();
        let id = "01a1c29b-39e3-7a03-aee0-b677795f610f";
        let day = fixture.dir.path().join("codex/sessions/2026/11/09");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join(format!("rollout-2026-11-09T18-18-35-{id}.jsonl")),
            format!(
                "{}\n",
                json!({"type": "turn_context", "payload": {"cwd": "/c", "model": "gpt-6"}})
            ),
        )
        .unwrap();
        let (mut service, mut aggregator) = (fixture.service(), Aggregator::default());
        let codex = service.insights(&aggregator, &request(AgentKind::Codex, Some(id), "/c"));
        assert_eq!((codex.model.as_deref(), codex.cwd.as_str()), (Some("gpt-6"), "/c"));

        let none = service.insights(&aggregator, &request(AgentKind::Claude, None, "/ws"));
        assert_eq!(
            (none.cwd.as_str(), &none.context, &none.transcript_path),
            ("/ws", &None, &None)
        );
        let missing = service
            .insights(&aggregator, &request(AgentKind::Claude, Some("no-such-session"), "/ws"));
        assert_eq!((missing.turns, missing.transcript_path), (0, None));

        // Pi is read incrementally from its JSONL transcript: assistant text
        // mentions are ignored while `gh pr create` tool results are recorded.
        let pi_dir = fixture.dir.path().join("pi/sessions/--ws--");
        std::fs::create_dir_all(&pi_dir).unwrap();
        let pi_file = pi_dir.join("s.jsonl");
        let lines = [
            json!({"type": "session", "cwd": "/ws"}),
            json!({"type": "message", "message": {"role": "user", "content": "Edit it"}}),
            json!({"type": "message", "timestamp": "t", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "Mentioned https://github.com/o/r/pull/8"},
                {"type": "toolCall", "id": "w1", "name": "write", "arguments": {"path": "/ws/a.rs", "content": "a\nb\n"}},
                {"type": "toolCall", "id": "b1", "name": "bash", "arguments": {"command": "gh pr create --fill"}}]}}),
            json!({"type": "message", "message": {
                "role": "toolResult", "toolCallId": "b1", "toolName": "bash",
                "content": [{"type": "text", "text": "https://github.com/o/r/pull/9\n"}],
                "isError": false}}),
        ];
        std::fs::write(&pi_file, lines.iter().map(|l| format!("{l}\n")).collect::<String>())
            .unwrap();
        let resolver = PathResolver::default();
        aggregator.register(Box::new(crate::pi_store::PiStore::new(
            fixture.dir.path().join("pi/sessions"),
            fixture.dir.path().join("pi-cache.json"),
            &resolver,
        )));
        let pi = service.insights(
            &aggregator,
            &request(AgentKind::Pi, Some(&pi_file.to_string_lossy()), "/ws"),
        );
        assert_eq!((pi.turns, pi.tool_calls, pi.pull_requests.len()), (1, 2, 1));
        assert_eq!(pi.pull_requests[0].url, "https://github.com/o/r/pull/9");
        assert_eq!((pi.files[0].path.as_str(), pi.files[0].added), ("/ws/a.rs", 2));
    }

    #[test]
    fn shown_pages_need_their_id_and_get_their_file() {
        let fixture = Fixture::new();
        let (id, page) =
            ("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "11111111-2222-3333-4444-555555555555");
        fixture.claude_session(
            "-p",
            id,
            &[
                assistant(
                    json!([
                        tool_use(
                            "t1",
                            "mcp__tempest__show_webpage",
                            json!({"title": "Mock", "html": "<p>"})
                        ),
                        tool_use(
                            "t2",
                            "mcp__tempest__show_webpage",
                            json!({"title": "Pending", "html": "<p>"})
                        ),
                    ]),
                    None,
                ),
                tool_result("t1", &format!("Webpage displayed. page_id: {page} — pass")),
            ],
        );
        let wanted = page.to_owned();
        let mut service = fixture.service().with_artifact_files(Box::new(move |kind, id| {
            (kind == ArtifactKind::Webpage && id == wanted).then(|| "/previews/x.html".to_owned())
        }));
        let found =
            service.insights(&Aggregator::default(), &request(AgentKind::Claude, Some(id), "/p"));
        assert_eq!(found.artifacts.len(), 1, "the one whose result never came is dropped");
        let artifact = &found.artifacts[0];
        assert_eq!(
            (artifact.title.as_str(), artifact.id.as_deref(), artifact.file_path.as_deref()),
            ("Mock", Some(page), Some("/previews/x.html"))
        );
    }

    #[test]
    fn a_files_baseline_comes_from_the_best_source_there_is() {
        let fixture = Fixture::new();
        let work = fixture.dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let path = |name: &str| work.join(name).to_string_lossy().into_owned();
        let (backed, edited, lost) = (path("backed.txt"), path("edited.txt"), path("lost.txt"));
        std::fs::write(&backed, "after").unwrap();
        std::fs::write(&edited, "one THREE").unwrap();
        std::fs::write(&lost, "rewritten").unwrap();
        fixture.claude_session(
            "-w",
            SESSION,
            &[
                json!({"type": "file-history-snapshot", "snapshot": {"trackedFileBackups": {(backed.as_str()): {"version": 1, "backupFileName": "h@v1"}}}}),
                assistant(json!([
                    tool_use("a", "Edit", json!({"file_path": backed, "old_string": "before", "new_string": "after"})),
                    tool_use("b", "Edit", json!({"file_path": edited, "old_string": "two", "new_string": "THREE"})),
                    tool_use("c", "Write", json!({"file_path": lost, "content": "rewritten"})),
                ]), None),
                tool_result("c", &format!("The file {lost} has been updated.")),
            ],
        );
        let history = fixture.dir.path().join("claude/file-history").join(SESSION);
        std::fs::create_dir_all(&history).unwrap();
        std::fs::write(history.join("h@v1"), "exactly before").unwrap();

        let (mut service, aggregator) = (fixture.service(), Aggregator::default());
        let (config, resolver) = (AppConfig::default(), PathResolver::default());
        let ask = request(AgentKind::Claude, Some(SESSION), "/w");
        let mut baseline =
            |file: &str| service.file_baseline(&aggregator, &ask, file, &config, &resolver);
        // Claude's own first backup.
        assert_eq!(baseline(&backed), Baseline::SessionStart("exactly before".into()));
        // Else the session's edits, undone.
        assert_eq!(baseline(&edited), Baseline::SessionStart("one two".into()));
        // An overwrite cannot be undone, and nothing is committed here.
        assert_eq!(baseline(&lost), Baseline::Unknown);
        assert_eq!(baseline(&path("untouched.txt")), Baseline::Unknown);
    }

    #[test]
    fn appended_lines_over_the_budget_are_read_over_several_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "aaaa\nbbbb\ncccc\ndd").unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        let budget = Budget { bytes: 11, line: 100 };
        let mut seen = Vec::new();
        let mut read = |offset, skipping| {
            let read = read_appended_lines(&path, offset, size, budget, skipping, |line| {
                seen.push(line.to_owned())
            })
            .unwrap();
            (read.offset, read.complete, read.skipping)
        };
        assert_eq!(read(0, false), (10, false, false));
        // The rest, and the line still being written waits.
        assert_eq!(read(10, false), (15, true, false));
        assert_eq!(read(15, false), (15, true, false));
        assert_eq!(seen, ["aaaa", "bbbb", "cccc"]);

        // A line longer than a whole read is passed over across reads,
        // and what follows it is read.
        let long = format!("{}\nnext\n", "x".repeat(40));
        std::fs::write(&path, &long).unwrap();
        let size = long.len() as u64;
        let budget = Budget { bytes: 16, line: 8 };
        let (mut offset, mut skipping, mut after) = (0, false, Vec::new());
        for _ in 0..10 {
            let read = read_appended_lines(&path, offset, size, budget, skipping, |line| {
                after.push(line.to_owned())
            })
            .unwrap();
            (offset, skipping) = (read.offset, read.skipping);
            if read.complete {
                break;
            }
        }
        assert_eq!((offset, after), (size, vec!["next".to_owned()]));
    }

    #[test]
    fn plan_files_are_found_across_claude_antigravity_and_session_edits() {
        let fixture = Fixture::new();
        let ws = fixture.dir.path().join("ws");
        std::fs::create_dir_all(ws.join("docs/plans")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        let claude_plans = fixture.dir.path().join("claude/plans");
        std::fs::create_dir_all(&claude_plans).unwrap();

        let slug_plan = claude_plans.join("quiet-river.md");
        std::fs::write(&slug_plan, "# Move Linear Issue\n\nDetails.\n").unwrap();
        let doc_plan = ws.join("docs/plans/tem-17.md");
        std::fs::write(
            &doc_plan,
            "---\ntitle: \"Frontmatter Title\"\n---\n\n## Implementation Steps ##\n",
        )
        .unwrap();
        let named_plan = ws.join("implementation_plan.md");
        std::fs::write(&named_plan, "Plain notes without a heading.\n").unwrap();
        let readme = ws.join("README.md");
        std::fs::write(&readme, "# Repo\n").unwrap();
        let explanation = ws.join("docs/explanation.md");
        std::fs::write(&explanation, "# Explanation\n").unwrap();
        let plans_readme = ws.join("docs/plans/README.md");
        std::fs::write(&plans_readme, "# Plans index\n").unwrap();
        let code_file = ws.join("src/plan.rs");
        std::fs::write(&code_file, "fn main() {}\n").unwrap();

        let ws_str = ws.to_string_lossy().into_owned();
        let project = claude_project_dir_name(&ws_str);
        fixture.claude_session(
            &project,
            "sess-plans",
            &[
                json!({"type": "user", "slug": "quiet-river", "cwd": ws_str, "message": {"content": "plan"}}),
                json!({
                    "type": "assistant",
                    "timestamp": "2026-12-07T10:00:00Z",
                    "message": {
                        "model": "claude-opus-4-6",
                        "content": [
                            tool_use("w1", "Write", json!({"file_path": slug_plan.to_string_lossy(), "content": "# Move Linear Issue\n"})),
                            tool_use("w2", "Write", json!({"file_path": readme.to_string_lossy(), "content": "# Repo\n"})),
                            tool_use("w3", "Write", json!({"file_path": explanation.to_string_lossy(), "content": "# Explanation\n"})),
                            tool_use("w4", "Write", json!({"file_path": plans_readme.to_string_lossy(), "content": "# Plans index\n"})),
                            tool_use("w5", "Write", json!({"file_path": code_file.to_string_lossy(), "content": "fn main() {}\n"})),
                        ]
                    }
                }),
                json!({
                    "type": "assistant",
                    "timestamp": "2026-12-07T10:05:00Z",
                    "message": {
                        "model": "claude-opus-4-6",
                        "content": [
                            tool_use("w6", "Write", json!({"file_path": doc_plan.to_string_lossy(), "content": "## Implementation Steps ##\n"})),
                            tool_use("w7", "Write", json!({"file_path": named_plan.to_string_lossy(), "content": "Plain notes\n"})),
                        ]
                    }
                }),
            ],
        );

        let (mut service, aggregator) = (fixture.service(), Aggregator::default());
        let insights =
            service.insights(&aggregator, &request(AgentKind::Claude, Some("sess-plans"), &ws_str));

        // Slug plan is deduplicated with the Write edit, and non-plan files are left out.
        assert_eq!(insights.plans.len(), 3);
        assert_eq!(insights.plans[0].path, doc_plan.to_string_lossy());
        assert_eq!(insights.plans[0].title, "Implementation Steps");
        assert_eq!(insights.plans[1].path, named_plan.to_string_lossy());
        assert_eq!(insights.plans[1].title, "implementation_plan.md");
        assert_eq!(insights.plans[2].path, slug_plan.to_string_lossy());
        assert_eq!(insights.plans[2].title, "Move Linear Issue");
        assert_eq!(insights.plans[2].last_at.as_deref(), Some("2026-12-07T10:00:00Z"));

        // Claude plan discovered from slug alone (no Write tool call recorded).
        let slug_only_plan = claude_plans.join("calm-brook.md");
        std::fs::write(&slug_only_plan, "---\ntitle: 'Calm Brook Plan'\n---\n\nBody.\n").unwrap();
        fixture.claude_session(
            &project,
            "sess-slug-only",
            &[json!({"type": "user", "slug": "calm-brook", "cwd": ws_str, "message": {"content": "go"}})],
        );
        let slug_only = service
            .insights(&aggregator, &request(AgentKind::Claude, Some("sess-slug-only"), &ws_str));
        assert_eq!(slug_only.plans.len(), 1);
        assert_eq!(slug_only.plans[0].path, slug_only_plan.to_string_lossy());
        assert_eq!(slug_only.plans[0].title, "Calm Brook Plan");

        // Antigravity plan discovered in its brain directory (task.md excluded).
        let conv_id = "0199aabb-ccdd-7eef-8011-223344556677";
        let brain = fixture.dir.path().join("brain").join(conv_id);
        std::fs::create_dir_all(&brain).unwrap();
        let agy_plan = brain.join("implementation_plan.md");
        std::fs::write(&agy_plan, "# Antigravity Plan\n").unwrap();
        std::fs::write(brain.join("task.md"), "# Tasks\n").unwrap();
        let agy =
            service.insights(&aggregator, &request(AgentKind::Antigravity, Some(conv_id), &ws_str));
        assert_eq!(agy.plans.len(), 1);
        assert_eq!(agy.plans[0].path, agy_plan.to_string_lossy());
        assert_eq!(agy.plans[0].title, "Antigravity Plan");

        // Deleting the file removes it from the reported plans.
        std::fs::remove_file(&agy_plan).unwrap();
        let agy_after =
            service.insights(&aggregator, &request(AgentKind::Antigravity, Some(conv_id), &ws_str));
        assert!(agy_after.plans.is_empty());
    }

    #[test]
    fn plan_discovery_handles_shell_writes_patch_renames_name_separators_and_dotdot() {
        let fixture = Fixture::new();
        let ws = fixture.dir.path().join("ws");
        std::fs::create_dir_all(ws.join("docs/plans")).unwrap();
        std::fs::create_dir_all(ws.join("plans")).unwrap();

        let shell_plan = ws.join("docs/plans/migration.md");
        std::fs::write(&shell_plan, "# Migration Plan\n").unwrap();
        let tee_plan = ws.join("docs/plans/rollout.md");
        std::fs::write(&tee_plan, "# Rollout Plan\n").unwrap();
        let moved_plan = ws.join("docs/plans/final.md");
        std::fs::write(&moved_plan, "# Final Plan\n").unwrap();
        let spaced_plan = ws.join("docs/Implementation Plan.md");
        std::fs::write(&spaced_plan, "# Spaced Plan\n").unwrap();
        let dotted_plan = ws.join("docs/migration.plan.md");
        std::fs::write(&dotted_plan, "# Dotted Plan\n").unwrap();
        let escaped_notes = ws.join("notes.md");
        std::fs::write(&escaped_notes, "# Ordinary Notes\n").unwrap();

        let ws_str = ws.to_string_lossy().into_owned();
        let project = claude_project_dir_name(&ws_str);
        let dotdot_notes = format!("{ws_str}/plans/../notes.md");
        fixture.claude_session(
            &project,
            "sess-edge",
            &[
                json!({"type": "user", "cwd": ws_str, "message": {"content": "work"}}),
                json!({
                    "type": "assistant",
                    "timestamp": "2026-12-07T11:00:00Z",
                    "message": {
                        "model": "claude-opus-4-6",
                        "content": [
                            tool_use("b1", "Bash", json!({"command": "cat <<'EOF' > docs/plans/migration.md\n# Migration Plan\n> docs/plans/fake-in-heredoc.md\nEOF"})),
                            tool_use("b2", "Bash", json!({"command": "printf '# Rollout Plan\\n' | tee -a docs/plans/rollout.md"})),
                            tool_use("p1", "apply_patch", json!({"input": "*** Begin Patch\n*** Update File: docs/plans/draft.md\n*** Move to: docs/plans/final.md\n@@\n-old\n+new\n*** End Patch"})),
                            tool_use("w1", "Write", json!({"file_path": spaced_plan.to_string_lossy(), "content": "# Spaced Plan\n"})),
                            tool_use("w2", "Write", json!({"file_path": dotted_plan.to_string_lossy(), "content": "# Dotted Plan\n"})),
                            tool_use("w3", "Write", json!({"file_path": dotdot_notes, "content": "# Ordinary Notes\n"})),
                        ]
                    }
                }),
            ],
        );

        let (mut service, aggregator) = (fixture.service(), Aggregator::default());
        let insights =
            service.insights(&aggregator, &request(AgentKind::Claude, Some("sess-edge"), &ws_str));
        let titles: Vec<&str> = insights.plans.iter().map(|p| p.title.as_str()).collect();
        assert!(titles.contains(&"Migration Plan"), "{titles:?}");
        assert!(titles.contains(&"Rollout Plan"), "{titles:?}");
        assert!(titles.contains(&"Final Plan"), "{titles:?}");
        assert!(titles.contains(&"Spaced Plan"), "{titles:?}");
        assert!(titles.contains(&"Dotted Plan"), "{titles:?}");
        // `/ws/plans/../notes.md` resolves to `/ws/notes.md` and is NOT a plan.
        assert!(!titles.contains(&"Ordinary Notes"), "{titles:?}");
        assert_eq!(titles.len(), 5, "{titles:?}");
    }

    #[test]
    fn read_plan_title_handles_boundaries_rules_frontmatter_fences_and_setext() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, content: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, content).unwrap();
            p
        };

        // Multi-byte UTF-8 emoji cut across the 4 KiB boundary must not yield U+FFFD.
        let mut boundary = "x".repeat(4092);
        boundary.push_str("\n# \u{1f604} rollout\n");
        let p = write("boundary.md", &boundary);
        assert_eq!(read_plan_title(&p), "boundary.md");

        // Leading horizontal rule (without or with a second rule) does not hide H1.
        let p = write("rule.md", "---\n\n# Deployment plan\n\nRoll out in stages.\n");
        assert_eq!(read_plan_title(&p), "Deployment plan");
        let p = write("two-rules.md", "---\n\n# Deployment plan\n\n---\n");
        assert_eq!(read_plan_title(&p), "Deployment plan");

        // Nested YAML metadata does not override top-level title.
        let p = write(
            "nested-fm.md",
            "---\nowner:\n  title: Team lead\ntitle: Deployment plan\n---\nBody without headings.\n",
        );
        assert_eq!(read_plan_title(&p), "Deployment plan");

        // Backticks inside tilde fence and 4-space indented code lines are skipped.
        let p = write("fences.md", "~~~~markdown\n```\n# Example only\n~~~~\n# Deployment plan\n");
        assert_eq!(read_plan_title(&p), "Deployment plan");
        let p = write("indented.md", "    # Example only\n\n# Deployment plan\n");
        assert_eq!(read_plan_title(&p), "Deployment plan");

        // Setext underlined H1 beats a later ATX H2.
        let p = write("setext.md", "Deployment plan\n===============\n\n## Rollback\n");
        assert_eq!(read_plan_title(&p), "Deployment plan");

        // Trailing `#` without preceding whitespace is kept (e.g. `C#`).
        let p = write("csharp.md", "# C#\n");
        assert_eq!(read_plan_title(&p), "C#");
    }
}
