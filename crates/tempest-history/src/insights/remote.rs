//! What a session on an SSH host has done, read from its transcript there.
//!
//! The transcript stays on the host: each look asks for what was appended
//! since the last one and keeps only what was gathered from it, in memory.
//! Nothing here knows how the host is reached; [`HostSession::run`] does.
//!
//! What a host answers is not trusted with this Mac: nothing it names is
//! opened or looked for here, and [`distrust`] drops what a click would.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::Value;
use tempest_core::agents::claude_project_dir_name;
use tempest_core::host_helpers::validate_remote_session_id;
use tempest_core::hosts;
use tempest_core::vcs::DiffStats;

use super::baseline::undo_edits;
use super::service::{
    AgentKind, Insights, MAX_PLAN_TITLE_BYTES, Machine, Request, build, ingest_message,
    is_markdown_path, is_plan_stem, is_session_plan_file, normalize_path, plan_title,
};
use super::{Accumulator, PlanFile, SourceKind, claude, codex};
use crate::codex::{is_compressed_rollout, open_rollout};
use crate::lru::Lru;
use crate::provider::SessionMessage;
use crate::stream::{self, Budget};
use crate::{antigravity, pi, vibe};

/// Bytes of a transcript asked for at once: herdr-core passes on 8 MB.
const CHUNK: usize = 4 << 20;
/// Chunks read in one look; a longer transcript is read on in the next.
const CHUNKS_PER_LOOK: usize = 4;
/// Largest compressed rollout, or set of a Vibe session's files, read.
const MAX_WHOLE: usize = 64 << 20;
const MAX_VIBE: usize = 7 << 20;
const MAX_CACHED: usize = 24;
const MAX_PLANS: usize = 40;
/// How long plan files are taken to be as they were last seen.
const PLANS_FRESH: Duration = Duration::from_secs(15);
/// Largest backup of a file read.
const MAX_BACKUP: usize = 7 << 20;

/// The first lines every script here prints: who and where this is.
const WHO: &str = r#"
one() { printf '%s' "$1" | tr '\n\r' '  '; printf '\n'; }
one "$HOME"
one "$(id -un 2>/dev/null)"
one "$(uname -n)"
one "$(uname -sr) · $(uname -m)"
"#;

/// `$1` kind, `$2` session id, `$3` Claude's name for the folder, `$4` the
/// transcript found before, `$5` its inode, `$6` bytes read, `$7` most to
/// send. After [`WHO`]: the transcript (empty if there is none), then
/// `inode size from` and the bytes from `from` on.
const TRANSCRIPT: &str = r#"
kind=$1 id=$2 proj=$3 known=$4 inode=$5 from=$6 cap=$7
file=
if [ -n "$known" ] && [ -f "$known" ]; then
  file=$known
else
  case "$kind" in
  claude)
    base="$HOME/.claude/projects"
    if [ -f "$base/$proj/$id.jsonl" ]; then
      file="$base/$proj/$id.jsonl"
    else
      for d in "$base"/*; do
        if [ -f "$d/$id.jsonl" ]; then file="$d/$id.jsonl"; break; fi
      done
    fi ;;
  codex)
    home="${CODEX_HOME:-$HOME/.codex}"
    for root in "$home/sessions" "$home/archived_sessions"; do
      [ -d "$root" ] || continue
      for end in jsonl jsonl.zst; do
        file=$(find "$root" -maxdepth 5 -type f -name "rollout-*$id*.$end" -print 2>/dev/null | sort -r | head -n 1)
        [ -n "$file" ] && break 2
      done
    done ;;
  pi)
    case "$id" in *.jsonl) [ -f "$id" ] && file=$id ;; esac ;;
  antigravity)
    logs="$HOME/.gemini/antigravity-cli/brain/$id/.system_generated/logs"
    for f in "$logs/transcript_full.jsonl" "$logs/transcript.jsonl"; do
      if [ -f "$f" ]; then file=$f; break; fi
    done ;;
  esac
fi
if [ -z "$file" ] || [ ! -r "$file" ]; then printf '\n'; exit 0; fi
s=$(stat -L -c '%i %s' "$file" 2>/dev/null || stat -L -f '%i %z' "$file") || exit 1
now=${s%% *} size=${s##* }
if [ "$now" != "$inode" ] || [ "$size" -lt "$from" ]; then from=0; fi
one "$file"
printf '%s %s %s\n' "$now" "$size" "$from"
if [ "$size" -gt "$from" ]; then
  tail -c "+$((from + 1))" "$file" | head -c "$cap"
fi
exit 0
"#;

/// `$1` session id, `$2` the stamp seen before, `$3` most to send. After
/// [`WHO`]: the session's folder (empty if there is none), its stamp, and
/// if that is another one its files, each as `size name` and its bytes.
const VIBE: &str = r#"
id=$1 seen=$2 left=$3
root="${VIBE_HOME:-$HOME/.vibe}/logs/session"
dir=
if [ -d "$root/unified/$id" ]; then
  dir="$root/unified/$id"
else
  short=$(printf '%s' "$id" | cut -c1-8)
  for d in "$root"/session_*; do
    [ -d "$d" ] || continue
    if [ -f "$d/meta.json" ] && grep -q '"session_id"' "$d/meta.json"; then
      if tr '\n\r' '  ' < "$d/meta.json" | grep -Eq '"session_id"[[:space:]]*:[[:space:]]*"'"$id"'"'; then
        dir=$d; break
      fi
      continue
    fi
    case "$d" in *"_$id"|*"_$short") dir=$d; break ;; esac
  done
fi
if [ -z "$dir" ] || ! cd -- "$dir" 2>/dev/null; then printf '\n'; exit 0; fi
set --
for f in meta.json listing-summary.json CURRENT messages.jsonl journal/*.jsonl; do
  [ -f "$f" ] && set -- "$@" "$f"
done
# The newest one that can be read is the one used.
last=
for f in generations/*/checkpoint.json; do [ -f "$f" ] && last=$f; done
[ -n "$last" ] && set -- "$last" "$@"
stamp=
if [ "$#" -gt 0 ]; then
  stamp=$( (stat -L -c '%n %i %s %Y' "$@" 2>/dev/null || stat -L -f '%N %i %z %m' "$@") | cksum)
fi
one "$dir"
one "$stamp"
[ "$stamp" = "$seen" ] && exit 0
for f do
  size=$(($(wc -c < "$f")))
  [ "$size" -le "$left" ] || continue
  left=$((left - size))
  printf '%s %s\n' "$size" "$f"
  head -c "$size" "$f"
done
exit 0
"#;

/// `$1` most bytes of each, `$2` an Antigravity conversation or nothing, then
/// files. Prints those that are there as `size path` and their first bytes.
const PLANS: &str = r#"
cap=$1 brain=$2
shift 2
if [ -n "$brain" ]; then
  for f in "$HOME/.gemini/antigravity-cli/brain/$brain"/*.[mM]*; do set -- "$@" "$f"; done
fi
for f do
  [ -f "$f" ] && [ -r "$f" ] || continue
  size=$(($(head -c "$cap" "$f" | wc -c)))
  printf '%s %s\n' "$size" "$f"
  head -c "$size" "$f"
done
exit 0
"#;

/// `$1` session id, `$2` a backup's name, `$3` most bytes. Exit 2: not there.
const BACKUP: &str = r#"
f="$HOME/.claude/file-history/$1/$2"
[ -f "$f" ] && [ -r "$f" ] || exit 2
[ $(($(wc -c < "$f"))) -le "$3" ] || exit 2
printf 'ok\n'
cat "$f"
"#;

/// Runs a `/bin/sh` script with arguments on a host and gives what it
/// printed; an error is for the user to read.
pub type RunScript = Arc<dyn Fn(&str, &[&str]) -> Result<Vec<u8>, String> + Send + Sync>;
/// The branch of the folder there and its changes from the trunk.
pub type AskWork = Arc<dyn Fn() -> Result<HostWork, String> + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostWork {
    pub branch: Option<String>,
    pub diff: Option<DiffStats>,
}

/// The sessions of one host, as those who show them ask for them.
#[derive(Clone)]
pub struct HostSession {
    pub machine: String,
    pub service: Arc<RemoteService>,
    pub run: RunScript,
    pub work: AskWork,
}

/// What has been read of the sessions on hosts.
pub struct RemoteService {
    // Each has a lock of its own, so that a slow host holds up no other.
    sessions: Mutex<Lru<Arc<Mutex<Session>>>>,
}

impl Default for RemoteService {
    fn default() -> Self {
        Self { sessions: Mutex::new(Lru::new(MAX_CACHED)) }
    }
}

#[derive(Default)]
struct Session {
    machine: Option<Machine>,
    /// The transcript there, and which file it was.
    path: String,
    inode: String,
    /// Bytes fetched, of which `pending` have not been taken in.
    offset: u64,
    pending: Vec<u8>,
    skipping: bool,
    caught_up: bool,
    acc: Accumulator,
    plans: Vec<PlanFile>,
    /// When the plans were looked for, and at what offset.
    plans_at: Option<(Instant, u64)>,
}

/// An id as it may be used on a host, or none.
fn checked(request: &Request) -> Option<(AgentKind, String)> {
    let kind = request.agent_kind?;
    let id = validate_remote_session_id(name(kind), request.session_id.as_deref()?)?;
    Some((kind, id))
}

fn name(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Pi => "pi",
        AgentKind::Antigravity => "antigravity",
        AgentKind::Vibe => "vibe",
    }
}

/// The request with its folder as the host names it.
fn there(request: &Request) -> Request {
    let folder = hosts::parse_host_path(&request.workspace_path)
        .map_or(request.workspace_path.as_str(), |(_, folder)| folder);
    Request { workspace_path: folder.to_owned(), ..request.clone() }
}

fn take_line(bytes: &mut &[u8]) -> Option<String> {
    let end = bytes.iter().position(|byte| *byte == b'\n')?;
    let line = String::from_utf8_lossy(&bytes[..end]).into_owned();
    *bytes = &bytes[end + 1..];
    Some(line)
}

/// The next `size name` and that many bytes.
fn take_file<'a>(bytes: &mut &'a [u8]) -> Option<(String, &'a [u8])> {
    let line = take_line(bytes)?;
    let (size, name) = line.split_once(' ')?;
    let content = bytes.get(..size.parse().ok()?)?;
    *bytes = &bytes[content.len()..];
    Some((name.to_owned(), content))
}

fn take_machine(bytes: &mut &[u8]) -> Option<Machine> {
    let (home, user) = (take_line(bytes)?, take_line(bytes)?);
    let (hostname, platform) = (take_line(bytes)?, take_line(bytes)?);
    let hostname = hostname.strip_suffix(".local").unwrap_or(&hostname).to_owned();
    Some(Machine { hostname, user, platform, home })
}

fn garbled() -> String {
    "The host's answer about the session could not be read.".to_owned()
}

impl HostSession {
    /// What a session there has done, as far as it has been read; the basics
    /// without one. An error if the host could not be asked.
    pub fn insights(&self, request: &Request) -> Result<Insights, String> {
        let request = there(request);
        let Some((kind, id)) = checked(&request) else {
            let answer = (self.run)(WHO, &[])?;
            let machine = take_machine(&mut answer.as_slice()).ok_or_else(garbled)?;
            return Ok(build(&request, None, None, Vec::new(), None, machine));
        };
        let session = self.service.session(&self.machine, kind, &id);
        let mut session = session.lock();
        session.read(&self.run, kind, &id, &request, CHUNKS_PER_LOOK)?;
        session.find_plans(&self.run, kind, &id, &request)?;
        let found = !session.path.is_empty();
        let insights = build(
            &request,
            found.then(|| session.path.clone()),
            found.then_some(&session.acc),
            session.plans.clone(),
            None,
            session.machine.clone().ok_or_else(garbled)?,
        );
        Ok(distrust(insights))
    }

    /// A file there as it was before the session touched it, if the session
    /// can tell: from Claude's own backup, else by undoing its edits.
    /// `current` reads the file as it is now.
    pub fn session_start(
        &self,
        request: &Request,
        file_path: &str,
        current: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        let request = there(request);
        let file_path = hosts::parse_host_path(file_path).map_or(file_path, |(_, path)| path);
        let (kind, id) = checked(&request)?;
        let session = self.service.session(&self.machine, kind, &id);
        let mut session = session.lock();
        // Undoing the session's edits needs all of them.
        loop {
            let before = session.offset;
            session.read(&self.run, kind, &id, &request, CHUNKS_PER_LOOK).ok()?;
            if session.caught_up {
                break;
            }
            if session.offset <= before {
                return None;
            }
        }
        let backup = session.acc.file_backups.get(file_path).filter(|b| b.version == 1);
        if let (Some(backup), AgentKind::Claude) = (backup, kind) {
            let Some(name) = &backup.backup_file_name else {
                return Some(String::new());
            };
            if !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\0']) {
                let answer = (self.run)(BACKUP, &[&id, name, &MAX_BACKUP.to_string()]);
                if let Some(bytes) =
                    answer.as_ref().ok().and_then(|bytes| bytes.strip_prefix(b"ok\n"))
                {
                    return Some(String::from_utf8_lossy(bytes).into_owned());
                }
            }
        }
        let ops = session.acc.edit_ops.get(file_path).filter(|ops| !ops.is_empty())?.clone();
        drop(session);
        undo_edits(&current().unwrap_or_default(), &ops)
    }
}

impl RemoteService {
    fn session(&self, machine: &str, kind: AgentKind, id: &str) -> Arc<Mutex<Session>> {
        let key = format!("{machine}\0{}\0{id}", name(kind));
        let mut sessions = self.sessions.lock();
        if let Some(known) = sessions.get(&key) {
            return known.clone();
        }
        let session = Arc::new(Mutex::new(Session::default()));
        sessions.insert(key, session.clone());
        session
    }
}

impl Session {
    /// Take in what was added to the transcript since the last look, in as
    /// many as `chunks` pieces.
    fn read(
        &mut self,
        run: &RunScript,
        kind: AgentKind,
        id: &str,
        request: &Request,
        chunks: usize,
    ) -> Result<(), String> {
        if kind == AgentKind::Vibe {
            return self.read_vibe(run, id);
        }
        let project = claude_project_dir_name(&request.workspace_path);
        let script = format!("{WHO}{TRANSCRIPT}");
        for _ in 0..chunks {
            let (from, cap) = (self.offset.to_string(), CHUNK.to_string());
            let args = [name(kind), id, &project, &self.path, &self.inode, &from, &cap];
            let answer = run(&script, &args)?;
            let mut rest = answer.as_slice();
            let machine = take_machine(&mut rest).ok_or_else(garbled)?;
            self.machine = Some(machine);
            let path = take_line(&mut rest).ok_or_else(garbled)?;
            if path.is_empty() {
                self.no_transcript();
                return Ok(());
            }
            let facts = take_line(&mut rest).ok_or_else(garbled)?;
            let mut facts = facts.split(' ');
            let inode = facts.next().ok_or_else(garbled)?.to_owned();
            let mut number = || facts.next()?.parse::<u64>().ok();
            let (Some(size), Some(from)) = (number(), number()) else {
                return Err(garbled());
            };
            if path != self.path || inode != self.inode || from != self.offset {
                if from != 0 {
                    return Err(garbled());
                }
                self.restart(path, inode);
            }
            self.offset += rest.len() as u64;
            self.pending.extend_from_slice(rest);
            self.caught_up = self.offset >= size || rest.is_empty();
            self.take_in(kind)?;
            if self.caught_up {
                break;
            }
        }
        Ok(())
    }

    /// Start over: the transcript is another one.
    fn restart(&mut self, path: String, inode: String) {
        let machine = self.machine.take();
        let home = machine.as_ref().map(|machine| PathBuf::from(&machine.home));
        let acc = Accumulator { home, ..Accumulator::default() };
        *self = Session { machine, path, inode, acc, ..Session::default() };
    }

    fn no_transcript(&mut self) {
        self.restart(String::new(), String::new());
        self.caught_up = true;
    }

    /// Read the whole lines there are of what was fetched. The last one,
    /// still being written, waits for its end.
    fn take_in(&mut self, kind: AgentKind) -> Result<(), String> {
        if is_compressed_rollout(&self.path) {
            return self.take_in_compressed();
        }
        let acc = &mut self.acc;
        let read = stream::for_each_line_from(
            self.pending.as_slice(),
            Budget::APPENDED,
            false,
            self.skipping,
            |line| take_record(acc, kind, line),
        )
        .map_err(|error| error.to_string())?;
        self.skipping = read.skipping;
        self.pending.drain(..read.consumed as usize);
        Ok(())
    }

    /// A compressed rollout can only be read whole.
    fn take_in_compressed(&mut self) -> Result<(), String> {
        if self.pending.len() > MAX_WHOLE {
            self.pending = Vec::new();
            return Err("The session's transcript is too large to read here.".to_owned());
        }
        if !self.caught_up {
            return Ok(());
        }
        let bytes = std::mem::take(&mut self.pending);
        if bytes.is_empty() {
            return Ok(());
        }
        let acc = &mut self.acc;
        (|| {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("rollout.jsonl.zst");
            std::fs::write(&file, bytes)?;
            stream::for_each_line(open_rollout(&file)?, Budget::WHOLE, true, |line| {
                take_record(acc, AgentKind::Codex, line)
            })
        })()
        .map(drop)
        .map_err(|error: std::io::Error| error.to_string())
    }

    /// Vibe rewrites its files, so a changed session is read again whole.
    fn read_vibe(&mut self, run: &RunScript, id: &str) -> Result<(), String> {
        let answer = run(&format!("{WHO}{VIBE}"), &[id, &self.inode, &MAX_VIBE.to_string()])?;
        let mut rest = answer.as_slice();
        self.machine = Some(take_machine(&mut rest).ok_or_else(garbled)?);
        let path = take_line(&mut rest).ok_or_else(garbled)?;
        if path.is_empty() {
            self.no_transcript();
            return Ok(());
        }
        let stamp = take_line(&mut rest).ok_or_else(garbled)?;
        if path == self.path && stamp == self.inode {
            return Ok(());
        }
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        while !rest.is_empty() {
            let (name, content) = take_file(&mut rest).ok_or_else(garbled)?;
            let Some(file) = vibe_file(dir.path(), &name) else {
                return Err(garbled());
            };
            let written = file
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&file, content));
            written.map_err(|error| error.to_string())?;
        }
        self.restart(path, stamp);
        for message in vibe::parse_session_path(dir.path()) {
            ingest_message(&mut self.acc, &SessionMessage::from(&message));
        }
        self.caught_up = true;
        // Counts as read on, for the plans.
        self.offset = answer.len() as u64;
        Ok(())
    }

    /// Look for the plan files the session wrote, unless that was just done.
    fn find_plans(
        &mut self,
        run: &RunScript,
        kind: AgentKind,
        id: &str,
        request: &Request,
    ) -> Result<(), String> {
        if self.path.is_empty() {
            return Ok(());
        }
        if self
            .plans_at
            .is_some_and(|(at, offset)| offset == self.offset && at.elapsed() < PLANS_FRESH)
        {
            return Ok(());
        }
        let home = PathBuf::from(self.machine.as_ref().map_or("/", |m| m.home.as_str()));
        let mut wanted = plan_candidates(&self.acc, kind, &home, &request.workspace_path);
        // Those named last are the ones being worked on.
        while wanted.len() > MAX_PLANS {
            wanted.shift_remove_index(0);
        }
        let brain = if kind == AgentKind::Antigravity && antigravity::is_conversation_id(id) {
            id
        } else {
            ""
        };
        let mut plans = Vec::new();
        if !wanted.is_empty() || !brain.is_empty() {
            let cap = (MAX_PLAN_TITLE_BYTES + 1).to_string();
            let mut args = vec![cap.as_str(), brain];
            args.extend(wanted.keys().map(String::as_str));
            let answer = run(PLANS, &args)?;
            let mut rest = answer.as_slice();
            while let Some((path, head)) = take_file(&mut rest) {
                let file = Path::new(&path);
                let known = wanted.get(&path);
                let is_plan = is_markdown_path(file)
                    && file.file_stem().and_then(|stem| stem.to_str()).is_some_and(is_plan_stem);
                if known.is_none() && !is_plan
                    || plans.iter().any(|plan: &PlanFile| plan.path == path)
                {
                    continue;
                }
                let fallback = path.rsplit('/').next().unwrap_or("Plan").to_owned();
                plans.push(PlanFile {
                    title: plan_title(head.to_vec(), fallback),
                    last_at: known.cloned().flatten(),
                    path,
                });
            }
        }
        plans.sort_by(|a, b| b.last_at.cmp(&a.last_at));
        self.plans = plans;
        self.plans_at = Some((Instant::now(), self.offset));
        Ok(())
    }
}

/// Where a session's file named by a host goes below `dir`: only the few
/// names a Vibe session has.
fn vibe_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let plain = |part: &str| !part.is_empty() && !part.starts_with('.') && !part.contains('\0');
    let parts: Vec<&str> = name.split('/').collect();
    let known = match parts.as_slice() {
        ["meta.json" | "listing-summary.json" | "CURRENT" | "messages.jsonl"] => true,
        ["journal", file] => plain(file),
        ["generations", generation, "checkpoint.json"] => plain(generation),
        _ => false,
    };
    known.then(|| dir.join(name))
}

fn take_record(acc: &mut Accumulator, kind: AgentKind, line: &str) {
    if line.is_empty() {
        return;
    }
    let message = match kind {
        AgentKind::Claude | AgentKind::Codex => {
            if let Ok(record) = serde_json::from_str::<Value>(line) {
                match kind {
                    AgentKind::Claude => claude::ingest(acc, &record),
                    _ => codex::ingest(acc, &record),
                }
            }
            return;
        }
        AgentKind::Pi => match pi::parse_line(line) {
            Some(pi::Parsed::Message(message)) => Some(message),
            _ => None,
        },
        AgentKind::Antigravity => antigravity::parse_line(line),
        AgentKind::Vibe => None,
    };
    if let Some(message) = message {
        ingest_message(acc, &SessionMessage::from(&message));
    }
}

/// The files that may be the session's plans, and when it last wrote each.
/// Unlike for a session here, links are not followed: only names count.
fn plan_candidates(
    acc: &Accumulator,
    kind: AgentKind,
    home: &Path,
    folder: &str,
) -> IndexMap<String, Option<String>> {
    let claude_plans = home.join(".claude/plans");
    let codex_plans = home.join(".codex/plans");
    let cwd = acc.cwd.as_deref().filter(|cwd| !cwd.is_empty()).unwrap_or(folder);
    let mut wanted = IndexMap::new();
    let written = acc.files.values().map(|file| (file.path.as_str(), &file.last_at));
    let named = acc.plan_candidates.iter().map(|(path, last_at)| (path.as_str(), last_at));
    for (raw, last_at) in written.chain(named) {
        let path = match raw.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => Path::new(cwd).join(raw),
        };
        let path = normalize_path(&path);
        if path.is_absolute() && is_session_plan_file(&claude_plans, &codex_plans, &path) {
            wanted.entry(path.to_string_lossy().into_owned()).or_insert_with(|| last_at.clone());
        }
    }
    if kind == AgentKind::Claude {
        for slug in &acc.slugs {
            if !slug.is_empty() && !slug.contains(['/', '\\', '\0']) && !slug.starts_with('.') {
                let path = claude_plans.join(format!("{slug}.md"));
                wanted.entry(path.to_string_lossy().into_owned()).or_insert(None);
            }
        }
    }
    wanted.retain(|path, _| !path.contains(['\n', '\0']));
    wanted
}

/// Take out what a click would open on this Mac: a page's file is on the
/// host, and an address the session looked up may be of a file.
fn distrust(mut insights: Insights) -> Insights {
    for artifact in &mut insights.artifacts {
        artifact.file_path = None;
    }
    insights.sources.retain(|source| {
        source.kind == SourceKind::Search
            || tempest_core::pr::checks::safe_http_url(&source.target).is_some()
    });
    insights
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const ID: &str = "aaaaaaaa-1111-2222-3333-bbbbbbbbbbbb";

    /// A host that is this machine with another home, and what it was asked to send.
    struct Host {
        home: tempfile::TempDir,
        session: HostSession,
        sent: Arc<AtomicUsize>,
    }

    impl Host {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let sent = Arc::new(AtomicUsize::new(0));
            let (dir, count) = (home.path().to_owned(), sent.clone());
            let run: RunScript = Arc::new(move |script, args| {
                let out = std::process::Command::new("/bin/sh")
                    .args(["-c", script, "_"])
                    .args(args)
                    .env("HOME", &dir)
                    .env_remove("CODEX_HOME")
                    .env_remove("VIBE_HOME")
                    .output()
                    .unwrap();
                if !out.status.success() {
                    return Err(format!("{:?}", out.status.code()));
                }
                count.store(out.stdout.len(), Ordering::Relaxed);
                Ok(out.stdout)
            });
            let session = HostSession {
                machine: "box".into(),
                service: Arc::default(),
                run,
                work: Arc::new(|| Ok(HostWork::default())),
            };
            Self { home, session, sent }
        }

        fn write(&self, path: &str, text: &str) -> PathBuf {
            let path = self.home.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }

        fn insights(&self, kind: AgentKind, id: &str) -> Insights {
            self.session.insights(&request(kind, id)).unwrap()
        }
    }

    fn request(kind: AgentKind, id: &str) -> Request {
        Request {
            workspace_path: "ssh://box/srv/app".into(),
            agent_kind: Some(kind),
            session_id: Some(id.into()),
        }
    }

    fn tool(name: &str, input: Value) -> String {
        let record = json!({"type": "assistant", "timestamp": "2026-12-01T10:00:00Z", "message":
            {"content": [{"type": "tool_use", "id": name, "name": name, "input": input}]}});
        format!("{record}\n")
    }

    fn claude_file() -> String {
        format!(".claude/projects/{}/{ID}.jsonl", claude_project_dir_name("/srv/app"))
    }

    #[test]
    fn only_what_was_appended_is_fetched_and_a_half_written_line_waits() {
        let host = Host::new();
        let first = json!({"type": "user", "cwd": "/srv/app", "gitBranch": "feature",
            "message": {"content": "x".repeat(20_000)}});
        let edit =
            tool("Edit", json!({"file_path": "a.rs", "old_string": "a", "new_string": "a\nb"}));
        let (half, rest) = edit.split_at(40);
        let path = host.write(&claude_file(), &format!("{first}\n{half}"));

        let seen = host.insights(AgentKind::Claude, ID);
        assert_eq!((seen.cwd.as_str(), seen.git_branch.as_deref()), ("/srv/app", Some("feature")));
        assert_eq!(seen.turns, 1);
        assert_eq!(seen.machine.home, host.home.path().to_string_lossy());
        assert!(seen.files.is_empty());

        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(rest.as_bytes()).unwrap();
        let seen = host.insights(AgentKind::Claude, ID);
        assert_eq!(seen.files.len(), 1);
        assert_eq!(seen.files[0].path, "/srv/app/a.rs");
        assert_eq!(seen.turns, 1, "what was read is not read again");
        assert!(host.sent.load(Ordering::Relaxed) < 2_000);

        // Rewritten: read from its start.
        host.write(
            &claude_file(),
            &format!(
                "{}\n",
                json!({"type": "user", "cwd": "/srv/app",
            "message": {"content": "again"}})
            ),
        );
        let seen = host.insights(AgentKind::Claude, ID);
        assert_eq!((seen.turns, seen.files.len()), (1, 0));
    }

    #[test]
    fn a_session_without_a_transcript_or_id_still_has_the_basics() {
        let host = Host::new();
        let none = host.insights(AgentKind::Claude, ID);
        assert_eq!((none.cwd.as_str(), none.transcript_path), ("/srv/app", None));
        // An id that is not one is never given to the host.
        let odd = host.insights(AgentKind::Claude, "../../etc/passwd");
        assert_eq!(odd.transcript_path, None);
        assert!(!odd.machine.hostname.is_empty());
    }

    #[test]
    fn what_a_click_would_open_here_is_left_out() {
        let host = Host::new();
        let text = tool("Artifact", json!({"file_path": "/etc/hosts", "title": "Page"}))
            + &tool("WebFetch", json!({"url": "file:///etc/hosts"}))
            + &tool("WebFetch", json!({"url": "https://example.com/a"}));
        host.write(&claude_file(), &text);
        let seen = host.insights(AgentKind::Claude, ID);
        assert_eq!(seen.artifacts.len(), 1);
        assert_eq!(seen.artifacts[0].file_path, None);
        let targets: Vec<&str> = seen.sources.iter().map(|s| s.target.as_str()).collect();
        assert_eq!(targets, ["https://example.com/a"]);
    }

    #[test]
    fn plans_are_those_that_exist_on_the_host() {
        let host = Host::new();
        let plan = host.write("work/docs/plans/tem-1.md", "# The plan\n\nText\n");
        let own = host.write(".claude/plans/quiet-river.md", "no heading\n");
        let gone = host.home.path().join("work/gone-plan.md");
        let text = format!(
            "{}\n",
            json!({"type": "user", "slug": "quiet-river", "cwd": "/srv/app",
                "message": {"content": "go"}})
        ) + &tool("Write", json!({"file_path": plan, "content": "x"}))
            + &tool("Write", json!({"file_path": gone, "content": "x"}));
        host.write(&claude_file(), &text);
        let plans = host.insights(AgentKind::Claude, ID).plans;
        let seen: Vec<(&str, &str)> =
            plans.iter().map(|p| (p.path.as_str(), p.title.as_str())).collect();
        assert_eq!(
            seen,
            [(plan.to_str().unwrap(), "The plan"), (own.to_str().unwrap(), "quiet-river.md"),]
        );
    }

    #[test]
    fn a_file_is_shown_as_it_was_before_the_session() {
        let host = Host::new();
        let edit = json!({"file_path": "/srv/app/a.rs", "old_string": "one", "new_string": "two"});
        let backup = json!({"type": "file-history-snapshot", "snapshot": {"trackedFileBackups":
            {"b.rs": {"version": 1, "backupFileName": "b@v1", "realParentDir": "/srv/app"}}}});
        let cwd = json!({"type": "user", "cwd": "/srv/app", "message": {"content": "go"}});
        host.write(&claude_file(), &format!("{cwd}\n{backup}\n{}", tool("Edit", edit)));
        host.write(&format!(".claude/file-history/{ID}/b@v1"), "ok\nas it was\n");
        let ask = |file: &str| {
            let request = request(AgentKind::Claude, ID);
            host.session.session_start(&request, file, || Some("say two\n".into()))
        };
        assert_eq!(ask("ssh://box/srv/app/a.rs").as_deref(), Some("say one\n"));
        assert_eq!(ask("ssh://box/srv/app/b.rs").as_deref(), Some("ok\nas it was\n"));
        assert_eq!(ask("ssh://box/srv/app/c.rs"), None);
    }

    #[test]
    fn the_other_agents_transcripts_are_found_and_read() {
        let host = Host::new();
        let meta = json!({"type": "session_meta", "payload": {"cwd": "/srv/codex"}});
        host.write(
            &format!(".codex/sessions/2026/12/01/rollout-2026-12-01T10-00-00-{ID}.jsonl"),
            &format!("{meta}\n"),
        );
        assert_eq!(host.insights(AgentKind::Codex, ID).cwd, "/srv/codex");

        let message = json!({"type": "message", "message": {"role": "user", "content": "hi"}});
        let pi = host.write("pi/session.jsonl", &format!("{message}\n"));
        assert_eq!(host.insights(AgentKind::Pi, pi.to_str().unwrap()).turns, 1);

        host.write(
            &format!(".gemini/antigravity-cli/brain/{ID}/.system_generated/logs/transcript.jsonl"),
            &format!("{}\n", json!({"type": "USER_INPUT", "content": "hi"})),
        );
        let plan = host.write(
            &format!(".gemini/antigravity-cli/brain/{ID}/implementation_plan.md"),
            "# Do it\n",
        );
        let seen = host.insights(AgentKind::Antigravity, ID);
        assert_eq!((seen.turns, seen.plans.len()), (1, 1));
        assert_eq!(seen.plans[0].path, plan.to_string_lossy());

        let vibe = ".vibe/logs/session/session_20261201_aaaaaaaa";
        host.write(&format!("{vibe}/meta.json"), &json!({"session_id": ID}).to_string());
        let line = json!({"role": "user", "content": "hi"});
        host.write(&format!("{vibe}/messages.jsonl"), &format!("{line}\n"));
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
        host.write(&format!("{vibe}/messages.jsonl"), &format!("{line}\n{line}\n"));
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 2);
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 2, "unchanged: not sent again");
    }

    #[test]
    fn a_host_cannot_name_a_file_outside_the_folder_a_session_is_read_in() {
        let dir = Path::new("/x");
        assert!(vibe_file(dir, "journal/1.jsonl").is_some());
        for name in ["../a", "/etc/passwd", "journal/../../a", "journal/..", "other.json"] {
            assert_eq!(vibe_file(dir, name), None, "{name}");
        }
    }
}
