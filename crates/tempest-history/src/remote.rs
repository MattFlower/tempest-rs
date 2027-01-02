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

use crate::codex::{is_compressed_rollout, open_compressed};
use crate::insights::baseline::undo_edits;
use crate::insights::service::{
    AgentKind, Insights, MAX_PLAN_TITLE_BYTES, Machine, Request, build, claude_project,
    is_markdown_path, is_plan_stem, is_session_plan_file, normalize_path, plan_title,
};
use crate::insights::{
    Accumulator, PlanFile, PullRequest, SourceKind, antigravity as insights_antigravity, claude,
    codex, pi as insights_pi, vibe as insights_vibe,
};
use crate::lru::Lru;
use crate::stream::{self, Budget};
use crate::{antigravity, vibe};

/// Bytes of a transcript asked for at once: herdr-core passes on 8 MB.
const CHUNK: usize = 4 << 20;
/// Chunks read in one look; a longer transcript is read on in the next.
const CHUNKS_PER_LOOK: usize = 4;
/// Largest compressed rollout, or set of a Vibe session's files, read.
const MAX_WHOLE: usize = 64 << 20;
/// Checkpoints of a Vibe session asked for at once, the newest first: it may be
/// half written, and older ones are asked for only if none of these is any use.
const CHECKPOINTS: usize = 3;
/// How often a look begins again when a Vibe session's files were replaced.
const VIBE_TRIES: usize = 3;
/// Most parts of files asked for at once.
const MAX_PARTS: usize = 200;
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
# Antigravity's full transcript may come after the other.
if [ -n "$known" ] && [ -f "$known" ] && [ "$kind" != antigravity ]; then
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
        file=$(find "$root" -maxdepth 5 -type f -name "rollout-????-??-??T??-??-??-$id.$end" -print 2>/dev/null | sort -r | head -n 1)
        [ -n "$file" ] && break 2
      done
    done ;;
  pi)
    case "$id" in *.jsonl) [ -f "$id" ] && file=$id ;; esac ;;
  antigravity)
    logs="$HOME/.gemini/antigravity-cli/brain/$id/.system_generated/logs"
    for f in "$logs/transcript_full.jsonl" "$logs/transcript.jsonl"; do
      if [ -f "$f" ] && [ -r "$f" ]; then file=$f; break; fi
    done ;;
  esac
fi
if [ -z "$file" ] || [ ! -r "$file" ]; then printf '\n'; exit 0; fi
s=$(stat -L -c '%i %s' "$file" 2>/dev/null || stat -L -f '%i %z' "$file") || exit 1
now=${s%% *} size=${s##* }
# Read whole, so another one if it was written to at all.
case "$file" in *.zst)
  now=$now-$( (stat -L -c '%y' "$file" 2>/dev/null || stat -L -f '%Fm' "$file") | cksum | tr ' ' '-') ;;
esac
if [ "$now" != "$inode" ] || [ "$size" -lt "$from" ]; then from=0; fi
one "$file"
printf '%s %s %s\n' "$now" "$size" "$from"
if [ "$size" -gt "$from" ]; then
  tail -c "+$((from + 1))" "$file" | head -c "$cap"
fi
exit 0
"#;

/// `$1` session id, `$2` the folder found before, `$3` the stamp seen before,
/// `$4` most to send. After [`WHO`]: the session's folder, its stamp and, if
/// that is another one, its files as `inode size name`, checkpoints last and the
/// newest last of them. Without a folder: an empty line, and of those that may
/// be it the `meta.json` and the `listing-summary.json`, each as `size folder`
/// and its bytes, for [`pick_vibe`].
const VIBE: &str = r#"
id=$1 dir=$2 seen=$3 cap=$4
root="${VIBE_HOME:-$HOME/.vibe}/logs/session"
size() { if [ -f "$1" ]; then printf '%s' $(($(wc -c < "$1"))); else printf 0; fi; }
if [ -d "$root/unified/$id" ]; then dir="$root/unified/$id"; fi
if [ -z "$dir" ] || ! cd -- "$dir" 2>/dev/null; then
  printf '\n'
  short=$(printf '%s' "$id" | cut -c1-8)
  for d in "$root"/session_*; do
    [ -d "$d" ] || continue
    case "$d" in
    *"_$id"|*"_$short") ;;
    *) grep -Eqs -e "$id" -e '"session_id"[[:space:]]*:[[:space:]]*"[^"]*\\' "$d/meta.json" "$d/listing-summary.json" || continue ;;
    esac
    a=$(size "$d/meta.json") b=$(size "$d/listing-summary.json")
    # One too large to send does not keep the other from telling.
    [ "$a" -le "$cap" ] || a=0
    [ $((a + b)) -le "$cap" ] || b=0
    cap=$((cap - a - b))
    printf '%s %s\n' "$a" "$d"
    [ "$a" -eq 0 ] || head -c "$a" "$d/meta.json"
    printf '%s %s\n' "$b" "$d"
    [ "$b" -eq 0 ] || head -c "$b" "$d/listing-summary.json"
  done
  exit 0
fi
set --
for f in meta.json listing-summary.json CURRENT messages.jsonl journal/*.jsonl generations/*/checkpoint.json; do
  [ -f "$f" ] && set -- "$@" "$f"
done
stamp=
if [ "$#" -gt 0 ]; then
  stamp=$( (stat -L -c '%n %i %s %y %z' "$@" 2>/dev/null || stat -L -f '%N %i %z %Fm %Fc' "$@") | cksum)
fi
one "$dir"
one "$stamp"
[ "$stamp" = "$seen" ] && exit 0
[ "$#" -eq 0 ] || stat -L -c '%i %s %n' "$@" 2>/dev/null || stat -L -f '%i %z %N' "$@"
exit 0
"#;

/// `$1` a session's folder, then `inode size from length name` of each part
/// wanted. After [`WHO`]: the parts, up to one that is no longer there, and
/// after the last of a file the `cksum` of its first `size` bytes: a file that
/// only grew still has them, and one written over between two parts does not.
const VIBE_PARTS: &str = r#"
cd -- "$1" 2>/dev/null || exit 0
shift
while [ "$#" -ge 5 ]; do
  s=$(stat -L -c '%i %s' "$5" 2>/dev/null || stat -L -f '%i %z' "$5" 2>/dev/null) || exit 0
  [ "${s%% *}" = "$1" ] && [ "${s##* }" -ge "$2" ] || exit 0
  tail -c "+$(($3 + 1))" "$5" | head -c "$4"
  [ "$(($3 + $4))" -lt "$2" ] || head -c "$2" "$5" | cksum
  shift 5
done
exit 0
"#;

/// `$1` an Antigravity conversation. The Markdown files in its folder.
const BRAIN: &str = r#"
for f in "$HOME/.gemini/antigravity-cli/brain/$1"/*.[mM]*; do
  [ -f "$f" ] && printf '%s\n' "$f"
done
exit 0
"#;

/// `$1` most bytes of each, then files. Prints those that are there as
/// `size path` and their first bytes.
const PLANS: &str = r#"
cap=$1
shift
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

/// A folder on a host, and how to ask that host about the sessions in it.
#[derive(Clone)]
pub struct HostSession {
    pub machine: String,
    /// Which machine that name leads to now: the name can be given to another.
    pub identity: String,
    /// The folder as the host names it.
    pub folder: String,
    pub service: Arc<RemoteService>,
    /// A session id (after the agent it is of) as it may be given to a script
    /// there, or none.
    pub check_id: fn(&str, &str) -> Option<String>,
    pub run: RunScript,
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
    /// A Vibe folder that does not say whose it is.
    by_name: bool,
    machine: Option<Machine>,
    /// The transcript there, and which file it was.
    path: String,
    inode: String,
    /// Bytes fetched, of which `pending` have not been taken in.
    offset: u64,
    pending: Vec<u8>,
    /// Why what was fetched of a compressed rollout could not be read.
    broken: Option<String>,
    skipping: bool,
    caught_up: bool,
    acc: Accumulator,
    plans: Vec<PlanFile>,
    /// When the plans were looked for, and at what offset.
    plans_at: Option<(Instant, u64)>,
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

fn too_large() -> String {
    "The session is too large to read from here.".to_owned()
}

impl HostSession {
    /// The request with its folder as the host names it.
    fn there(&self, request: &Request) -> Request {
        Request { workspace_path: self.folder.clone(), ..request.clone() }
    }

    /// An id as it may be used on the host, or none.
    fn checked(&self, request: &Request) -> Option<(AgentKind, String)> {
        let kind = request.agent_kind?;
        let id = (self.check_id)(name(kind), request.session_id.as_deref()?)?;
        Some((kind, id))
    }

    /// What there is to say without asking the host.
    pub fn basics(&self, request: &Request) -> Insights {
        let machine = Machine { hostname: self.machine.clone(), ..Machine::default() };
        build(&self.there(request), None, None, Vec::new(), None, machine)
    }

    /// What a session there has done, as far as it has been read; the basics
    /// without one. An error if the host could not be asked.
    pub fn insights(&self, request: &Request) -> Result<Insights, String> {
        let request = self.there(request);
        let Some((kind, id)) = self.checked(&request) else {
            let answer = (self.run)(WHO, &[])?;
            let machine = take_machine(&mut answer.as_slice()).ok_or_else(garbled)?;
            return Ok(build(&request, None, None, Vec::new(), None, machine));
        };
        let session = self.service.session(&self.identity, kind, &id);
        let mut session = session.lock();
        session.read(&self.run, kind, &id, &request, CHUNKS_PER_LOOK)?;
        // Without an answer they are those of the last look, and asked for in the next.
        let _ = session.find_plans(&self.run, kind, &id, &request);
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

    /// Pull request URLs opened by a session on the host, together with whether
    /// the transcript read reached EOF. Skips plan-file discovery.
    pub fn pull_requests_checked(
        &self,
        request: &Request,
    ) -> Result<(Vec<PullRequest>, bool), String> {
        let request = self.there(request);
        let Some((kind, id)) = self.checked(&request) else {
            return Ok((Vec::new(), false));
        };
        let session = self.service.session(&self.identity, kind, &id);
        let mut session = session.lock();
        session.read(&self.run, kind, &id, &request, CHUNKS_PER_LOOK)?;
        if session.path.is_empty() {
            return Ok((Vec::new(), false));
        }
        Ok((session.acc.pull_requests.values().cloned().collect(), session.caught_up))
    }

    /// A file there (as the host names it) as it was before the session touched it, if the session
    /// can tell: from Claude's own backup, else by undoing its edits.
    /// `current` reads the file as it is now.
    pub fn session_start(
        &self,
        request: &Request,
        file_path: &str,
        current: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        let request = self.there(request);
        let (kind, id) = self.checked(&request)?;
        let session = self.service.session(&self.identity, kind, &id);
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
    fn session(&self, identity: &str, kind: AgentKind, id: &str) -> Arc<Mutex<Session>> {
        let key = format!("{identity}\0{}\0{id}", name(kind));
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
            return self.read_vibe(run, id, &request.workspace_path);
        }
        let project = claude_project(&request.workspace_path);
        let script = format!("{WHO}{TRANSCRIPT}");
        for _ in 0..chunks {
            let (from, cap) = (self.offset.to_string(), CHUNK.to_string());
            let args = [name(kind), id, &project, &self.path, &self.inode, &from, &cap];
            let answer = run(&script, &args)?;
            let mut rest = answer.as_slice();
            let machine = take_machine(&mut rest).ok_or_else(garbled)?;
            if self.is_another(machine) {
                self.forget(&request.workspace_path);
                continue;
            }
            let path = take_line(&mut rest).ok_or_else(garbled)?;
            if path.is_empty() {
                self.no_transcript(&request.workspace_path);
                return Ok(());
            }
            let facts = take_line(&mut rest).ok_or_else(garbled)?;
            let mut facts = facts.split(' ');
            let inode = facts.next().ok_or_else(garbled)?.to_owned();
            let mut number = || facts.next()?.parse::<u64>().ok();
            let (Some(size), Some(from)) = (number(), number()) else {
                return Err(garbled());
            };
            if from == 0 || inode != self.inode || from != self.offset {
                if from != 0 {
                    return Err(garbled());
                }
                self.restart(path, inode, &request.workspace_path);
            } else if path != self.path {
                // Moved, as Codex does with one it archives.
                if is_compressed_rollout(&path) != is_compressed_rollout(&self.path) {
                    self.no_transcript(&request.workspace_path);
                    continue;
                }
                self.path = path;
            }
            // It can only be read whole. Nothing more of it is asked for.
            if is_compressed_rollout(&self.path) && size > MAX_WHOLE as u64 {
                self.pending = Vec::new();
                self.offset = size;
                return Err(too_large());
            }
            if let Some(why) = &self.broken {
                return Err(why.clone());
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

    /// Take note of the machine that answered, and whether what was read before
    /// is of another: its name can be given away between two looks.
    fn is_another(&mut self, machine: Machine) -> bool {
        let known = self.machine.replace(machine);
        known.is_some() && known != self.machine
    }

    fn forget(&mut self, folder: &str) {
        self.restart(String::new(), String::new(), folder);
    }

    /// Start over: the transcript is another one.
    fn restart(&mut self, path: String, inode: String, folder: &str) {
        let machine = self.machine.take();
        let home = machine.as_ref().map(|machine| PathBuf::from(&machine.home));
        // Relative names are below the folder until the session says where it runs.
        let mut acc = Accumulator::default();
        (acc.home, acc.cwd) = (home, Some(folder.to_owned()));
        *self = Session { machine, path, inode, acc, ..Session::default() };
    }

    fn no_transcript(&mut self, folder: &str) {
        if self.path.is_empty() && self.caught_up {
            return;
        }
        self.restart(String::new(), String::new(), folder);
        self.caught_up = true;
    }

    /// Read the whole lines there are of what was fetched. The last one,
    /// still being written, waits for its end.
    fn take_in(&mut self, kind: AgentKind) -> Result<(), String> {
        if is_compressed_rollout(&self.path) {
            return self.take_in_compressed();
        }
        let acc = &mut self.acc;
        let antigravity_encoded = insights_antigravity::is_truncated_transcript(&self.path);
        let read = stream::for_each_line_from_with_skips(
            self.pending.as_slice(),
            Budget::APPENDED,
            false,
            self.skipping,
            |event| match event {
                Some(line) => take_record(acc, kind, line, antigravity_encoded),
                None if kind == AgentKind::Antigravity => acc.clear_antigravity_pending(),
                None => {}
            },
        )
        .map_err(|error| error.to_string())?;
        self.skipping = read.skipping;
        self.pending.drain(..read.consumed as usize);
        Ok(())
    }

    /// A compressed rollout can only be read whole.
    fn take_in_compressed(&mut self) -> Result<(), String> {
        if !self.caught_up {
            return Ok(());
        }
        let bytes = std::mem::take(&mut self.pending);
        if bytes.is_empty() {
            return Ok(());
        }
        let acc = &mut self.acc;
        let read = open_compressed(bytes)
            .and_then(|text| {
                stream::for_each_line(text, Budget::WHOLE, true, |line| {
                    take_record(acc, AgentKind::Codex, line, false)
                })
            })
            .map(drop)
            .map_err(|error| error.to_string());
        self.broken = read.clone().err();
        read
    }

    /// Vibe rewrites its files, so a changed session is read again whole: as it
    /// was when its files were listed, whatever is added to them meanwhile.
    fn read_vibe(&mut self, run: &RunScript, id: &str, folder: &str) -> Result<(), String> {
        for _ in 0..VIBE_TRIES {
            if self.read_vibe_once(run, id, folder)? {
                return Ok(());
            }
        }
        Err("The session is changing too quickly to be read.".to_owned())
    }

    /// Whether that worked: not if a file was replaced on the way.
    fn read_vibe_once(&mut self, run: &RunScript, id: &str, folder: &str) -> Result<bool, String> {
        let script = format!("{WHO}{VIBE}");
        let cap = CHUNK.to_string();
        // One found by its name alone gives way to one that says it is it.
        let mut path = if self.by_name { String::new() } else { self.path.clone() };
        let (stamp, listed) = loop {
            let answer = run(&script, &[id, &path, &self.inode, &cap])?;
            let mut rest = answer.as_slice();
            if self.is_another(take_machine(&mut rest).ok_or_else(garbled)?) {
                self.forget(folder);
                return Ok(false);
            }
            let found = take_line(&mut rest).ok_or_else(garbled)?;
            if found.is_empty() {
                match pick_vibe(rest, id) {
                    // Not twice: it was there a moment ago.
                    Some(dir) if dir != path => path = dir,
                    Some(_) => return Ok(false),
                    None => {
                        self.no_transcript(folder);
                        return Ok(true);
                    }
                }
                continue;
            }
            let seen = take_line(&mut rest).ok_or_else(garbled)?;
            if found == self.path && seen == self.inode {
                self.caught_up = true;
                return Ok(true);
            }
            path = found;
            let mut listed = Vec::new();
            while let Some(line) = take_line(&mut rest) {
                listed.push(VibeFile::parse(&line).ok_or_else(garbled)?);
            }
            break (seen, listed);
        };
        let (mut checkpoints, others): (Vec<_>, Vec<_>) =
            listed.into_iter().partition(|file| file.name.starts_with("generations/"));
        // For this user alone, whatever the temporary folder and umask are.
        let mut private = tempfile::Builder::new();
        #[cfg(unix)]
        private.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let dir = private.tempdir().map_err(|error| error.to_string())?;
        let mut left = MAX_WHOLE;
        let mut wanted = others;
        loop {
            let newest = checkpoints.len().saturating_sub(CHECKPOINTS);
            let mut more = checkpoints.split_off(newest);
            wanted.append(&mut more);
            let size = wanted.iter().fold(0, |sum: usize, file| sum.saturating_add(file.size));
            if size > left && left == MAX_WHOLE {
                return Err(too_large());
            }
            // Older checkpoints too large to look at are as good as none.
            let fits = size <= left;
            if fits {
                left -= size;
                if !self.fetch_vibe(run, &path, folder, &wanted, dir.path())? {
                    return Ok(false);
                }
            }
            wanted.clear();
            let all = checkpoints.is_empty() || !fits;
            let meta = vibe::read_session_meta(dir.path());
            let mut candidate = Accumulator::default();
            candidate.home = self.machine.as_ref().map(|machine| PathBuf::from(&machine.home));
            candidate.cwd =
                meta.cwd.clone().filter(|c| c.starts_with('/')).or_else(|| Some(folder.to_owned()));
            if insights_vibe::ingest_session_files(&mut candidate, dir.path(), all).is_some() {
                // Found by its name before it said whose it is: look for the right one.
                let is_unified = path.ends_with(&format!("/unified/{id}"));
                let by_name = !is_unified && meta.session_id.is_none();
                if !is_unified && meta.session_id.is_some_and(|found| found != id) {
                    self.no_transcript(folder);
                    return Ok(false);
                }
                self.restart(path, stamp, folder);
                self.by_name = by_name;
                self.acc = candidate;
                self.caught_up = true;
                // Counts as read on, for the plans.
                self.offset = (MAX_WHOLE - left) as u64;
                break;
            }
        }
        Ok(true)
    }

    /// Copy a session's files below `dir`, each as long as it was when listed.
    /// Not if one of them no longer begins with that, or the machine is another.
    fn fetch_vibe(
        &mut self,
        run: &RunScript,
        path: &str,
        folder: &str,
        files: &[VibeFile],
        dir: &Path,
    ) -> Result<bool, String> {
        // `(file, from, length)`, as many at once as one answer holds.
        let mut asks: Vec<Vec<(usize, usize, usize)>> = vec![Vec::new()];
        let mut room = CHUNK;
        for (index, file) in files.iter().enumerate() {
            let mut from = 0;
            while from < file.size {
                if room == 0 || asks.last().is_some_and(|parts| parts.len() == MAX_PARTS) {
                    asks.push(Vec::new());
                    room = CHUNK;
                }
                let length = room.min(file.size - from);
                if let Some(parts) = asks.last_mut() {
                    parts.push((index, from, length));
                }
                from += length;
                room -= length;
            }
        }
        let script = format!("{WHO}{VIBE_PARTS}");
        let mut contents = vec![Vec::new(); files.len()];
        for parts in asks.iter().filter(|parts| !parts.is_empty()) {
            let mut args = vec![path.to_owned()];
            for (index, from, length) in parts {
                let file = &files[*index];
                args.extend([file.inode.clone(), file.size.to_string()]);
                args.extend([from.to_string(), length.to_string()]);
                args.push(file.name.clone());
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let answer = run(&script, &args)?;
            let mut rest = answer.as_slice();
            if self.is_another(take_machine(&mut rest).ok_or_else(garbled)?) {
                self.forget(folder);
                return Ok(false);
            }
            for (index, _, length) in parts {
                let Some((part, after)) = rest.split_at_checked(*length) else {
                    return Ok(false);
                };
                let content = &mut contents[*index];
                content.extend_from_slice(part);
                rest = after;
                if content.len() == files[*index].size {
                    let sum = take_line(&mut rest).ok_or_else(garbled)?;
                    if sum.split(' ').next() != Some(cksum(content).to_string().as_str()) {
                        return Ok(false);
                    }
                }
            }
        }
        for (file, content) in files.iter().zip(contents) {
            let copy = vibe_file(dir, &file.name).ok_or_else(garbled)?;
            copy.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&copy, content))
                .map_err(|error| error.to_string())?;
        }
        Ok(true)
    }

    /// Look for the plan files the session wrote, unless that was just done.
    fn find_plans(
        &mut self,
        run: &RunScript,
        kind: AgentKind,
        id: &str,
        request: &Request,
    ) -> Result<(), String> {
        // Antigravity's are in a folder known by the id alone.
        if self.path.is_empty() && kind != AgentKind::Antigravity {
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
        if kind == AgentKind::Antigravity && antigravity::is_conversation_id(id) {
            for path in String::from_utf8_lossy(&run(BRAIN, &[id])?).lines() {
                let file = Path::new(path);
                if is_markdown_path(file)
                    && file.file_stem().and_then(|stem| stem.to_str()).is_some_and(is_plan_stem)
                {
                    wanted.entry(path.to_owned()).or_insert(None);
                }
            }
        }
        // The ones written last; when one without a time was is not known.
        wanted.sort_by(|_, a, _, b| (b.is_none(), b).cmp(&(a.is_none(), a)));
        wanted.truncate(MAX_PLANS);
        let mut plans = Vec::new();
        if !wanted.is_empty() {
            let cap = (MAX_PLAN_TITLE_BYTES + 1).to_string();
            let mut args = vec![cap.as_str()];
            args.extend(wanted.keys().map(String::as_str));
            let answer = run(PLANS, &args)?;
            let mut rest = answer.as_slice();
            while let Some((path, head)) = take_file(&mut rest) {
                let Some(last_at) = wanted.get(&path).cloned() else {
                    continue;
                };
                let fallback = path.rsplit('/').next().unwrap_or("Plan").to_owned();
                plans.push(PlanFile { title: plan_title(head.to_vec(), fallback), last_at, path });
            }
        }
        plans.sort_by(|a, b| b.last_at.cmp(&a.last_at));
        self.plans = plans;
        self.plans_at = Some((Instant::now(), self.offset));
        Ok(())
    }
}

/// What `cksum` says of some bytes: the CRC of POSIX, which takes in their
/// number too.
fn cksum(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut index = 0;
        while index < 256 {
            let mut crc = (index as u32) << 24;
            let mut bit = 0;
            while bit < 8 {
                crc = (crc << 1) ^ (if crc >> 31 == 1 { 0x04c1_1db7 } else { 0 });
                bit += 1;
            }
            table[index] = crc;
            index += 1;
        }
        table
    };
    let add = |crc: u32, byte: u8| (crc << 8) ^ TABLE[usize::from((crc >> 24) as u8 ^ byte)];
    let mut crc = bytes.iter().fold(0, |crc, byte| add(crc, *byte));
    let mut length = bytes.len();
    while length > 0 {
        crc = add(crc, length as u8);
        length >>= 8;
    }
    !crc
}

/// A file of a Vibe session, as it was when listed.
struct VibeFile {
    inode: String,
    size: usize,
    name: String,
}

impl VibeFile {
    fn parse(line: &str) -> Option<Self> {
        let mut words = line.splitn(3, ' ');
        let inode = words.next()?.to_owned();
        let size = words.next()?.parse().ok()?;
        let name = words.next()?.to_owned();
        // Only the names a session has: see `vibe_file`.
        vibe_file(Path::new(""), &name)?;
        Some(Self { inode, size, name })
    }
}

/// Which of the folders a host names is the session's: the one whose `meta.json`
/// or else `listing-summary.json` has its id, or without one that is named after
/// it and has none.
fn pick_vibe(mut answer: &[u8], id: &str) -> Option<String> {
    let short = id.get(..8).unwrap_or(id);
    let (mut named, mut named_short) = (None, None);
    while let Some((dir, meta)) = take_file(&mut answer) {
        let (_, listing) = take_file(&mut answer)?;
        let meta = serde_json::from_slice::<Value>(meta).unwrap_or_default();
        let listing = serde_json::from_slice::<Value>(listing).unwrap_or_default();
        match meta["session_id"].as_str().or(listing["entry"]["session_id"].as_str()) {
            Some(found) if found == id => return Some(dir),
            Some(_) => {}
            None if dir.ends_with(&format!("_{id}")) => named = named.or(Some(dir)),
            None if dir.ends_with(&format!("_{short}")) => named_short = named_short.or(Some(dir)),
            None => {}
        }
    }
    named.or(named_short)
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

fn take_record(acc: &mut Accumulator, kind: AgentKind, line: &str, antigravity_encoded: bool) {
    if line.is_empty() {
        return;
    }
    let Ok(record) = serde_json::from_str::<Value>(line) else {
        return;
    };
    match kind {
        AgentKind::Claude => claude::ingest(acc, &record),
        AgentKind::Codex => codex::ingest(acc, &record),
        AgentKind::Pi => {
            let prev_cwd = acc.cwd.clone();
            insights_pi::ingest(acc, &record);
            if acc.cwd.as_deref().is_some_and(|cwd| !cwd.starts_with('/')) {
                acc.cwd = prev_cwd;
            }
        }
        AgentKind::Antigravity => {
            insights_antigravity::ingest_with_encoded_args(acc, &record, antigravity_encoded)
        }
        AgentKind::Vibe => {}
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
            let known = wanted.entry(path.to_string_lossy().into_owned()).or_insert(None);
            if *last_at > *known {
                known.clone_from(last_at);
            }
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
    insights
        .sources
        .retain(|source| source.kind == SourceKind::Search || is_web_address(&source.target));
    insights
}

fn is_web_address(address: &str) -> bool {
    let rest = address.split_once("://").filter(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
    });
    rest.is_some_and(|(_, rest)| !rest.is_empty() && !rest.starts_with(['/', '?', '#']))
        && !address.contains(|c: char| c.is_control())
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
                identity: "box-1".into(),
                folder: "/srv/app".into(),
                service: Arc::default(),
                check_id: |_, id| (!id.contains("..")).then(|| id.to_owned()),
                run,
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
        format!(".claude/projects/{}/{ID}.jsonl", claude_project("/srv/app"))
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
        assert_eq!(ask("/srv/app/a.rs").as_deref(), Some("say one\n"));
        assert_eq!(ask("/srv/app/b.rs").as_deref(), Some("ok\nas it was\n"));
        assert_eq!(ask("/srv/app/c.rs"), None);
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
    fn host_pull_requests_checked_extracts_only_opened_prs_for_pi_antigravity_and_vibe() {
        let host = Host::new();

        // Pi on host: mention ignored, `gh pr create` result recorded.
        let pi_lines = [
            json!({"type": "session", "cwd": "/srv/app"}),
            json!({"type": "message", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "See https://github.com/o/r/pull/1"},
                {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "gh pr create --fill"}}
            ]}}),
            json!({"type": "message", "message": {
                "role": "toolResult", "toolCallId": "c1", "toolName": "bash",
                "content": [{"type": "text", "text": "https://github.com/o/r/pull/2\n"}],
                "isError": false
            }}),
        ];
        let pi = host
            .write("pi/pr.jsonl", &pi_lines.iter().map(|l| format!("{l}\n")).collect::<String>());
        let (prs, caught_up) = host
            .session
            .pull_requests_checked(&request(AgentKind::Pi, pi.to_str().unwrap()))
            .unwrap();
        assert!(caught_up);
        assert_eq!(
            prs.iter().map(|pr| pr.url.as_str()).collect::<Vec<_>>(),
            ["https://github.com/o/r/pull/2"]
        );

        // Antigravity on host: mention & non-zero exit ignored, exit_code 0 recorded.
        let agy_lines = [
            json!({"type": "PLANNER_RESPONSE", "content": "See https://github.com/o/r/pull/3", "tool_calls": [
                {"name": "run_command", "args": {"CommandLine": "gh pr create --fill"}},
                {"name": "run_command", "args": {"CommandLine": "gh pr create --fill"}}
            ]}),
            json!({"type": "GENERIC", "status": "DONE", "exit_code": 0, "content": "https://github.com/o/r/pull/4\n"}),
            json!({"type": "GENERIC", "status": "DONE", "exit_code": 1, "content": "https://github.com/o/r/pull/5\n"}),
        ];
        host.write(
            &format!(
                ".gemini/antigravity-cli/brain/{ID}/.system_generated/logs/transcript_full.jsonl"
            ),
            &agy_lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        );
        let (prs, caught_up) =
            host.session.pull_requests_checked(&request(AgentKind::Antigravity, ID)).unwrap();
        assert!(caught_up);
        assert_eq!(
            prs.iter().map(|pr| pr.url.as_str()).collect::<Vec<_>>(),
            ["https://github.com/o/r/pull/4"]
        );

        // Mistral Vibe on host: mention & failed returncode ignored, `role: "tool"` recorded.
        let vibe = ".vibe/logs/session/session_20261201_bbbbbbbb";
        host.write(&format!("{vibe}/meta.json"), &json!({"session_id": ID}).to_string());
        let vibe_lines = [
            json!({
                "role": "assistant",
                "content": "See https://github.com/o/r/pull/6",
                "tool_calls": [
                    {"id": "v1", "function": {"name": "bash", "arguments": "{\"command\":\"gh pr create --fill\"}"}},
                    {"id": "v2", "function": {"name": "bash", "arguments": "{\"command\":\"gh pr create --fill\"}"}}
                ]
            }),
            json!({"role": "tool", "tool_call_id": "v1", "content": "https://github.com/o/r/pull/7\n"}),
            json!({"role": "tool", "tool_call_id": "v2", "content": "{\"stdout\":\"\",\"stderr\":\"https://github.com/o/r/pull/8\",\"returncode\":1}"}),
        ];
        host.write(
            &format!("{vibe}/messages.jsonl"),
            &vibe_lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        );
        let (prs, caught_up) =
            host.session.pull_requests_checked(&request(AgentKind::Vibe, ID)).unwrap();
        assert!(caught_up);
        assert_eq!(
            prs.iter().map(|pr| pr.url.as_str()).collect::<Vec<_>>(),
            ["https://github.com/o/r/pull/7"]
        );
    }

    #[test]
    fn a_host_cannot_name_a_file_outside_the_folder_a_session_is_read_in() {
        let dir = Path::new("/x");
        assert!(vibe_file(dir, "journal/1.jsonl").is_some());
        for name in ["../a", "/etc/passwd", "journal/../../a", "journal/..", "other.json"] {
            assert_eq!(vibe_file(dir, name), None, "{name}");
        }
    }

    #[test]
    fn a_codex_rollout_is_found_by_its_whole_id_and_followed_into_the_archive() {
        let host = Host::new();
        let meta = json!({"type": "session_meta", "payload": {"cwd": "/srv/codex"}});
        let name = format!("rollout-2026-12-01T10-00-00-{ID}.jsonl");
        let path = host.write(&format!(".codex/sessions/2026/12/01/{name}"), &format!("{meta}\n"));
        for part in ["2026", "bbbbbbbbbbbb"] {
            assert_eq!(host.insights(AgentKind::Codex, part).transcript_path, None, "{part}");
        }
        assert_eq!(host.insights(AgentKind::Codex, ID).cwd, "/srv/codex");
        let archive = host.home.path().join(".codex/archived_sessions");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::rename(path, archive.join(&name)).unwrap();
        let seen = host.insights(AgentKind::Codex, ID);
        assert_eq!(seen.cwd, "/srv/codex");
        assert!(seen.transcript_path.unwrap().contains("archived_sessions"));
    }

    #[test]
    fn a_compressed_rollout_that_is_too_large_says_so_every_time() {
        let host = Host::new();
        let dir = ".codex/sessions/2026/12/01";
        let path = host.write(&format!("{dir}/rollout-2026-12-01T10-00-00-{ID}.jsonl.zst"), "");
        std::fs::File::create(path).unwrap().set_len(MAX_WHOLE as u64 + 1).unwrap();
        let request = request(AgentKind::Codex, ID);
        for _ in 0..3 {
            assert_eq!(host.session.insights(&request), Err(too_large()));
        }
        assert!(host.sent.load(Ordering::Relaxed) < 2_000, "not sent again");
    }

    #[test]
    fn relative_names_are_below_the_folder_the_session_ran_in() {
        let host = Host::new();
        let edit = json!({"type": "message", "message": {"role": "assistant", "content": [
            {"type": "toolCall", "id": "1", "name": "edit",
             "arguments": {"path": "src/main.rs", "oldText": "a", "newText": "b"}}]}});
        let pi = host.write("pi/a.jsonl", &format!("{edit}\n"));
        let files = host.insights(AgentKind::Pi, pi.to_str().unwrap()).files;
        assert_eq!(files[0].path, "/srv/app/src/main.rs");
        let header = json!({"type": "session", "cwd": "/srv/pi"});
        let pi = host.write("pi/b.jsonl", &format!("{header}\n{edit}\n"));
        let files = host.insights(AgentKind::Pi, pi.to_str().unwrap()).files;
        assert_eq!(files[0].path, "/srv/pi/src/main.rs");
    }

    #[test]
    fn a_vibe_session_is_the_one_whose_own_id_it_is() {
        let host = Host::new();
        let line = json!({"role": "user", "content": "hi"});
        let root = ".vibe/logs/session";
        let other = json!({"session_id": "other", "related": {"session_id": ID}});
        host.write(&format!("{root}/session_1_x/meta.json"), &other.to_string());
        host.write(&format!("{root}/session_1_x/messages.jsonl"), &format!("{line}\n{line}\n"));
        assert_eq!(host.insights(AgentKind::Vibe, ID).transcript_path, None);
        let escaped = format!(r#"{{"session_id": "\u0061{}"}}"#, &ID[1..]);
        host.write(&format!("{root}/session_2_y/meta.json"), &escaped);
        host.write(&format!("{root}/session_2_y/messages.jsonl"), &format!("{line}\n"));
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
    }

    #[test]
    fn a_vibe_checkpoint_that_is_no_use_leaves_the_one_before_it() {
        let host = Host::new();
        let root = format!(".vibe/logs/session/unified/{ID}");
        let good = json!({"context": {"messages": [{"role": "user", "content": "hello"}]}});
        host.write(&format!("{root}/generations/0001/checkpoint.json"), &good.to_string());
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
        host.write(&format!("{root}/generations/0002/checkpoint.json"), "{}");
        host.write(&format!("{root}/generations/0003/checkpoint.json"), r#"{"context": {"me"#);
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
    }

    #[test]
    fn a_vibe_session_larger_than_one_answer_is_read_whole_and_a_quick_rewrite_is_seen() {
        let host = Host::new();
        let root = format!(".vibe/logs/session/unified/{ID}");
        let long = json!({"role": "user", "content": "x".repeat(CHUNK / 2)}).to_string();
        let path = host.write(&format!("{root}/messages.jsonl"), &format!("{long}\n").repeat(5));
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 5);
        let (user, none) = (r#"{"role":"user","content":"a"}"#, r#"{"role":"none","content":"a"}"#);
        for (text, turns) in [(user, 1), (none, 0), (user, 1)] {
            std::fs::write(&path, format!("{text}\n")).unwrap();
            assert_eq!(host.insights(AgentKind::Vibe, ID).turns, turns);
        }
    }

    #[test]
    fn the_plans_worked_on_last_are_kept_and_only_plans_are_sent() {
        let host = Host::new();
        let write = |path: &Path, minute: usize| {
            let at = format!("2026-12-01T10:{minute:02}:00Z");
            let input = json!({"file_path": path, "content": "x"});
            let record = json!({"type": "assistant", "timestamp": at, "message": {"content": [
                {"type": "tool_use", "id": at, "name": "Write", "input": input}]}});
            format!("{record}\n")
        };
        let plans: Vec<PathBuf> = (1..=MAX_PLANS + 1)
            .map(|n| host.write(&format!("work/docs/plans/plan-{n:02}.md"), "# P\n"))
            .collect();
        let mut text: String = plans.iter().enumerate().map(|(n, p)| write(p, n)).collect();
        text += &write(&plans[0], 59);
        host.write(&claude_file(), &text);
        let seen = host.insights(AgentKind::Claude, ID).plans;
        assert_eq!(seen.len(), MAX_PLANS);
        assert_eq!(Path::new(&seen[0].path), plans[0]);
        assert!(!seen.iter().any(|plan| Path::new(&plan.path) == plans[1]));

        let brain = format!(".gemini/antigravity-cli/brain/{ID}");
        host.write(
            &format!("{brain}/.system_generated/logs/transcript.jsonl"),
            &format!("{}\n", json!({"type": "USER_INPUT", "content": "hi"})),
        );
        host.write(&format!("{brain}/implementation_plan.md"), "# Do it\n");
        host.write(&format!("{brain}/plan.m4a"), &"secret".repeat(500));
        assert_eq!(host.insights(AgentKind::Antigravity, ID).plans.len(), 1);
        assert!(host.sent.load(Ordering::Relaxed) < 1_000);
    }

    #[test]
    fn a_name_given_to_another_machine_does_not_keep_the_first_ones_session() {
        let mut host = Host::new();
        let line = json!({"type": "user", "cwd": "/srv/app", "message": {"content": "go"}});
        host.write(&claude_file(), &format!("{line}\n"));
        assert_eq!(host.insights(AgentKind::Claude, ID).turns, 1);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (run, seen) = (host.session.run.clone(), asked.clone());
        host.session.run = Arc::new(move |script, args| {
            seen.lock().push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
            run(script, args)
        });
        host.session.identity = "box-2".into();
        assert_eq!(host.insights(AgentKind::Claude, ID).turns, 1);
        assert_eq!(asked.lock()[0][3..6], ["", "", "0"], "nothing of the first is said to it");
    }

    #[test]
    fn antigravitys_plans_need_no_transcript_and_its_full_one_is_taken_up_when_it_comes() {
        let host = Host::new();
        let brain = format!(".gemini/antigravity-cli/brain/{ID}");
        host.write(&format!("{brain}/implementation_plan.md"), "# Do it\n");
        let seen = host.insights(AgentKind::Antigravity, ID);
        assert_eq!((seen.transcript_path, seen.plans.len()), (None, 1));
        let line = format!("{}\n", json!({"type": "USER_INPUT", "content": "hi"}));
        let logs = format!("{brain}/.system_generated/logs");
        host.write(&format!("{logs}/transcript.jsonl"), &line);
        assert_eq!(host.insights(AgentKind::Antigravity, ID).turns, 1);
        host.write(&format!("{logs}/transcript_full.jsonl"), &line.repeat(2));
        assert_eq!(host.insights(AgentKind::Antigravity, ID).turns, 2);
    }

    #[test]
    fn any_number_of_useless_vibe_checkpoints_leave_the_last_good_one() {
        let host = Host::new();
        let root = format!(".vibe/logs/session/unified/{ID}");
        let good = json!({"context": {"messages": [{"role": "user", "content": "hello"}]}});
        host.write(&format!("{root}/meta.json"), "{}");
        host.write(&format!("{root}/generations/0001/checkpoint.json"), &good.to_string());
        for n in 2..8 {
            host.write(&format!("{root}/generations/000{n}/checkpoint.json"), "{}");
        }
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
        assert!(host.sent.load(Ordering::Relaxed) < 1_000, "unchanged: not sent again");
    }

    #[test]
    fn an_unreadable_compressed_rollout_stays_an_error_until_it_changes() {
        let host = Host::new();
        let dir = ".codex/sessions/2026/12/01";
        let file = format!("{dir}/rollout-2026-12-01T10-00-00-{ID}.jsonl.zst");
        host.write(&file, "abc");
        let request = request(AgentKind::Codex, ID);
        for _ in 0..3 {
            assert!(host.session.insights(&request).is_err());
        }
        let meta = json!({"type": "session_meta", "payload": {"cwd": "/srv/codex"}});
        let whole = zstd(&format!("{meta}\n"));
        // Of the same length, so that only the time of writing tells.
        let path = host.home.path().join(&file);
        std::fs::write(&path, vec![b'x'; whole.len()]).unwrap();
        assert!(host.session.insights(&request).is_err());
        std::fs::write(&path, whole).unwrap();
        assert_eq!(host.insights(AgentKind::Codex, ID).cwd, "/srv/codex");
    }

    /// One zstd frame with the text as it is.
    fn zstd(text: &str) -> Vec<u8> {
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
        frame.extend((text.len() as u32).to_le_bytes());
        frame.extend(&(((text.len() as u32) << 3) | 1).to_le_bytes()[..3]);
        frame.extend(text.as_bytes());
        frame
    }

    #[test]
    fn an_answer_from_another_machine_starts_the_session_over() {
        let mut host = Host::new();
        let line = json!({"type": "user", "cwd": "/srv/app", "message": {"content": "go"}});
        let path = host.write(&claude_file(), &format!("{line}\n"));
        assert_eq!(host.insights(AgentKind::Claude, ID).turns, 1);
        // The same file by inode and size, but not the same machine or content.
        std::fs::write(&path, format!("{line}\n").replace("user", "none")).unwrap();
        let run = host.session.run.clone();
        host.session.run = Arc::new(move |script, args| {
            let script = script.replace(r#"one "$(uname -n)""#, "one elsewhere");
            run(&script, args)
        });
        let seen = host.insights(AgentKind::Claude, ID);
        assert_eq!((seen.machine.hostname.as_str(), seen.turns), ("elsewhere", 0));
    }

    #[test]
    fn a_full_antigravity_transcript_that_cannot_be_read_leaves_the_other() {
        use std::os::unix::fs::PermissionsExt;

        let host = Host::new();
        let logs = format!(".gemini/antigravity-cli/brain/{ID}/.system_generated/logs");
        let line = format!("{}\n", json!({"type": "USER_INPUT", "content": "hi"}));
        host.write(&format!("{logs}/transcript.jsonl"), &line);
        assert_eq!(host.insights(AgentKind::Antigravity, ID).turns, 1);
        let full = host.write(&format!("{logs}/transcript_full.jsonl"), &line);
        std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o0)).unwrap();
        assert_eq!(host.insights(AgentKind::Antigravity, ID).turns, 1);
    }

    #[test]
    fn a_vibe_session_is_fetched_once_when_no_checkpoint_was_left_out() {
        let mut host = Host::new();
        let root = format!(".vibe/logs/session/unified/{ID}");
        host.write(&format!("{root}/generations/0001/checkpoint.json"), "{}");
        let asked = Arc::new(AtomicUsize::new(0));
        let (run, count) = (host.session.run.clone(), asked.clone());
        host.session.run = Arc::new(move |script, args| {
            count.fetch_add(1, Ordering::Relaxed);
            run(script, args)
        });
        host.insights(AgentKind::Vibe, ID);
        assert_eq!(asked.load(Ordering::Relaxed), 2, "what there is, and its files");
    }

    #[test]
    fn machines_that_take_turns_to_answer_are_an_error_and_not_a_wait() {
        let mut host = Host::new();
        let root = format!(".vibe/logs/session/unified/{ID}");
        let long = json!({"role": "user", "content": "x".repeat(CHUNK)}).to_string();
        host.write(&format!("{root}/messages.jsonl"), &format!("{long}\n").repeat(2));
        let asked = AtomicUsize::new(0);
        let run = host.session.run.clone();
        host.session.run = Arc::new(move |script, args| {
            let name = format!("one worker-{}", asked.fetch_add(1, Ordering::Relaxed) % 2);
            run(&script.replace(r#"one "$(uname -n)""#, &name), args)
        });
        assert!(host.session.insights(&request(AgentKind::Vibe, ID)).is_err());
    }

    #[test]
    fn a_vibe_session_written_to_all_the_time_is_read_as_it_was_when_listed() {
        let mut host = Host::new();
        let root = format!(".vibe/logs/session/unified/{ID}");
        let long = json!({"role": "user", "content": "x".repeat(CHUNK / 2)}).to_string();
        let path = host.write(&format!("{root}/messages.jsonl"), &format!("{long}\n").repeat(5));
        let run = host.session.run.clone();
        let add = move || {
            let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(file, "{}", json!({"role": "user", "content": "more"})).unwrap();
        };
        host.session.run = Arc::new(move |script, args| {
            let answer = run(script, args);
            add();
            answer
        });
        let turns = host.insights(AgentKind::Vibe, ID).turns;
        assert!(turns >= 5, "{turns}");
        assert!(host.insights(AgentKind::Vibe, ID).turns > turns, "and goes on from there");
    }

    #[test]
    fn a_vibe_session_whose_files_are_replaced_every_time_says_so() {
        let mut host = Host::new();
        let root = format!(".vibe/logs/session/unified/{ID}");
        let line = format!("{}\n", json!({"role": "user", "content": "hi"}));
        let path = host.write(&format!("{root}/messages.jsonl"), &line);
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
        let run = host.session.run.clone();
        let times = Arc::new(AtomicUsize::new(1));
        let left = times.clone();
        host.session.run = Arc::new(move |script, args| {
            let answer = run(script, args);
            if left.load(Ordering::Relaxed) > 0 {
                left.fetch_sub(1, Ordering::Relaxed);
                let new = path.with_extension("new");
                std::fs::write(&new, line.repeat(2)).unwrap();
                std::fs::rename(&new, &path).unwrap();
            }
            answer
        });
        // Once is made up for in the same look.
        host.write(&format!("{root}/CURRENT"), "2");
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 2);
        times.store(100, Ordering::Relaxed);
        host.write(&format!("{root}/CURRENT"), "3");
        assert!(host.session.insights(&request(AgentKind::Vibe, ID)).is_err());
    }

    #[test]
    fn a_vibe_session_is_told_from_one_whose_id_begins_the_same() {
        let host = Host::new();
        let line = format!("{}\n", json!({"role": "user", "content": "hi"}));
        let root = ".vibe/logs/session";
        let other = format!("{root}/session_20261201_{}", &ID[..8]);
        let listing = |id: &str| json!({"entry": {"session_id": id}}).to_string();
        host.write(&format!("{other}/meta.json"), "{}");
        host.write(
            &format!("{other}/listing-summary.json"),
            &listing(&format!("{}-0000-4000-8000-000000000002", &ID[..8])),
        );
        host.write(&format!("{other}/messages.jsonl"), &line);
        assert_eq!(host.insights(AgentKind::Vibe, ID).transcript_path, None);
        host.write(&format!("{root}/session_20261202_x/listing-summary.json"), &listing(ID));
        host.write(&format!("{root}/session_20261202_x/messages.jsonl"), &line.repeat(2));
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 2);
    }

    #[test]
    fn a_vibe_session_written_over_between_two_parts_is_not_put_together_of_both() {
        let mut host = Host::new();
        let root = format!(".vibe/logs/session/unified/{ID}");
        // A search whose words are longer than one answer holds.
        let of = |letter: &str| {
            let long = letter.repeat(CHUNK + CHUNK / 4);
            format!("{}\n", json!({"role": "user", "content": long}))
        };
        let path = host.write(&format!("{root}/messages.jsonl"), &of("a"));
        let run = host.session.run.clone();
        let parts = Arc::new(AtomicUsize::new(0));
        let (asked, new) = (parts.clone(), of("b"));
        host.session.run = Arc::new(move |script, args| {
            let answer = run(script, args);
            if script.contains("cksum\n  shift 5") && asked.fetch_add(1, Ordering::Relaxed) == 0 {
                // In place: the same inode and length.
                std::fs::write(&path, &new).unwrap();
            }
            answer
        });
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
        assert_eq!(parts.load(Ordering::Relaxed), 4, "both parts, and both again");
        assert_eq!(cksum(b"123456789"), 930_766_865);
        assert_eq!(cksum(b""), 4_294_967_295);
    }

    #[test]
    fn a_vibe_folder_that_turns_out_to_be_another_sessions_is_let_go() {
        let host = Host::new();
        let line = format!("{}\n", json!({"role": "user", "content": "hi"}));
        let root = ".vibe/logs/session";
        let other = format!("{root}/session_20261201_{}", &ID[..8]);
        host.write(&format!("{other}/messages.jsonl"), &line);
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1, "by its name");
        let id = format!("{}-0000-4000-8000-000000000002", &ID[..8]);
        host.write(&format!("{other}/meta.json"), &json!({"session_id": id}).to_string());
        host.write(&format!("{other}/messages.jsonl"), &line.repeat(2));
        let insights = host.insights(AgentKind::Vibe, ID);
        assert_eq!((insights.turns, insights.transcript_path), (0, None));
    }

    #[test]
    fn a_vibe_folder_that_says_it_is_the_session_goes_before_one_named_like_it() {
        let host = Host::new();
        let line = format!("{}\n", json!({"role": "user", "content": "hi"}));
        let root = ".vibe/logs/session";
        let named = format!("{root}/session_20261201_{}", &ID[..8]);
        host.write(&format!("{named}/messages.jsonl"), &line);
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1);
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 1, "still");
        let exact = format!("{root}/session_20261202_{}", &ID[..8]);
        host.write(&format!("{exact}/meta.json"), &json!({"session_id": ID}).to_string());
        // Too large to be sent, which the other makes up for.
        let large = json!({"entry": {"preview": "x".repeat(CHUNK)}}).to_string();
        host.write(&format!("{exact}/listing-summary.json"), &large);
        host.write(&format!("{exact}/messages.jsonl"), &line.repeat(2));
        assert_eq!(host.insights(AgentKind::Vibe, ID).turns, 2);
    }
}
