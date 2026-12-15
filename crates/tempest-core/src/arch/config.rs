//! Committed policy, frozen exceptions, and the evidence for a cooldown.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

pub const ARCHITECTURE: &str = ".tempest/architecture.toml";
pub const RATCHET: &str = ".tempest/ratchet.json";
pub const COOLDOWN: &str = ".tempest/arch-cooldown.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchitectureConfig {
    pub version: u32,
    #[serde(default = "languages")]
    pub languages: Vec<String>,
    pub verify_cmd: Option<String>,
    #[serde(default)]
    pub gardener: GardenerConfig,
    pub modules: Vec<ModuleSpec>,
}

fn languages() -> Vec<String> {
    vec!["rust".into(), "typescript".into(), "javascript".into()]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GardenerConfig {
    pub max_open_worktrees: usize,
    pub max_non_mechanical_files: usize,
    pub hotspot_window_days: usize,
    pub hotspot_top_churn_pct: usize,
}

impl Default for GardenerConfig {
    fn default() -> Self {
        Self {
            max_open_worktrees: 2,
            max_non_mechanical_files: 8,
            hotspot_window_days: 90,
            hotspot_top_churn_pct: 25,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModuleSpec {
    pub name: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub entrypoints: Vec<String>,
    #[serde(default)]
    pub allow_deps: Vec<String>,
    #[serde(default)]
    pub remediation: String,
}

pub(crate) fn globs(patterns: &[String]) -> Result<GlobSet, String> {
    let mut set = GlobSetBuilder::new();
    for p in patterns {
        let glob =
            GlobBuilder::new(p).literal_separator(true).build().map_err(|e| e.to_string())?;
        set.add(glob);
    }
    set.build().map_err(|e| e.to_string())
}

impl ArchitectureConfig {
    pub fn parse(text: &str) -> Result<Self, String> {
        let config: Self = toml::from_str(text).map_err(|e| format!("{ARCHITECTURE}: {e}"))?;
        if config.version != 1 {
            return Err(format!("Unsupported architecture version {}", config.version));
        }
        for lang in &config.languages {
            if !matches!(lang.as_str(), "rust" | "typescript" | "javascript") {
                return Err(format!("Unknown architecture language {lang}"));
            }
        }
        let mut names = BTreeSet::new();
        for m in &config.modules {
            if m.name.is_empty() || m.paths.is_empty() || !names.insert(&m.name) {
                return Err(format!("Invalid or duplicate module {:?}", m.name));
            }
            globs(&m.paths)?;
            globs(&m.entrypoints)?;
        }
        for m in &config.modules {
            for target in &m.allow_deps {
                if !names.contains(target) {
                    return Err(format!("{} allows unknown module {target}", m.name));
                }
            }
        }
        Ok(config)
    }

    pub(crate) fn ownership<'a>(
        &'a self,
        files: impl Iterator<Item = &'a String>,
    ) -> Result<BTreeMap<&'a str, (&'a ModuleSpec, bool)>, String> {
        let compiled = self
            .modules
            .iter()
            .map(|m| Ok((m, globs(&m.paths)?, globs(&m.entrypoints)?)))
            .collect::<Result<Vec<_>, String>>()?;
        let mut result = BTreeMap::new();
        for file in files.filter(|p| self.includes(p)) {
            for (m, paths, entries) in &compiled {
                if paths.is_match(file)
                    && result
                        .insert(
                            file.as_str(),
                            (*m, m.entrypoints.is_empty() || entries.is_match(file)),
                        )
                        .is_some()
                {
                    return Err(format!("{file} belongs to multiple architecture modules"));
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn includes(&self, path: &str) -> bool {
        self.languages.iter().any(|lang| match path.rsplit('.').next() {
            Some("rs") => lang == "rust",
            Some("ts" | "tsx" | "mts" | "cts") => lang == "typescript",
            Some("js" | "jsx" | "mjs" | "cjs") => lang == "typescript" || lang == "javascript",
            _ => false,
        })
    }
    pub fn load(root: &Path) -> Result<Self, String> {
        Self::parse(
            &fs::read_to_string(root.join(ARCHITECTURE))
                .map_err(|e| format!("{ARCHITECTURE}: {e}"))?,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Layer,
    DeepImport,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct LegacyEdge {
    pub from_file: String,
    pub to_file: String,
    pub kind: EdgeKind,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct LegacyScc {
    pub id: String,
    pub members: BTreeSet<String>,
    pub max_edges: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RatchetFile {
    pub allowed_legacy_edges: BTreeSet<LegacyEdge>,
    pub allowed_legacy_sccs: BTreeSet<LegacyScc>,
}

fn read_optional<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn save(root: &Path, file: &str, data: &impl Serialize) -> Result<(), String> {
    let parent = root.join(".tempest");
    if parent.is_symlink() {
        return Err("Refusing to write through a .tempest symlink".into());
    }
    let mut bytes = serde_json::to_vec_pretty(data).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    crate::config::write_atomic(&root.join(file), &bytes).map_err(|e| format!("{file}: {e}"))
}

/// Process environment with `search_path` (the login shell's `PATH` plus common
/// tool locations) merged ahead of any extra directories in the current `PATH`.
/// Strips empty and duplicate entries across both sources so GUI `.app` runs
/// can execute `cargo`, `npm`, and prepare scripts without enabling empty-entry
/// current-directory lookup.
pub(super) fn shell_env(search_path: &str) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    if !search_path.is_empty() {
        let mut seen = BTreeSet::new();
        let mut dirs = Vec::new();
        let inherited = env.get("PATH").cloned().unwrap_or_default();
        for dir in search_path.split(':').chain(inherited.split(':')) {
            if !dir.is_empty() && seen.insert(dir) {
                dirs.push(dir);
            }
        }
        if !dirs.is_empty() {
            env.insert("PATH".into(), dirs.join(":"));
        }
    }
    env
}

/// Process environment with the user's resolved login-shell `PATH` merged in.
/// Lives here because `arch::config` already bridges to `crate::config`.
pub(super) fn resolved_shell_env() -> BTreeMap<String, String> {
    shell_env(crate::config::resolved_path())
}

/// Strip ANSI/CSI/OSC/DCS terminal escape sequences and C0 control characters
/// (preserving `\n` and `\t`) so terminal formatting cannot split credential
/// tokens before redaction or inject escapes into terminal output.
fn strip_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' | b'P' | b'_' | b'^' | b'X' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    if let Some(ch) = input[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                }
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch == '\n' || ch == '\t' || (!ch.is_control() && ch != '\u{007f}') {
            out.push(ch);
        }
    }
    out
}

pub(super) fn redact_verification(text: &str) -> String {
    use std::sync::LazyLock;
    static SECRET: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?ix)
        \bauthorization\s*:\s*[^\r\n]+
        | \bbearer[\t\x20]+[^\s,;"']+
        | \b(?:sk-|ghp_|github_pat_|xoxb-)[a-z0-9_-]+
        | \bAKIA[A-Z0-9]{16}\b
        | \b[\w.-]*(?:secret|token|password|api[_-]?key|access[_-]?key)[\w.-]*[\t\x20]*=[\t\x20]*(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s;,]+)
    "#).unwrap()
    });
    let clean = strip_escapes(text);
    SECRET.replace_all(&clean, "[REDACTED]").into_owned()
}

impl RatchetFile {
    pub fn load(root: &Path) -> Result<Self, String> {
        read_optional(&root.join(RATCHET))
    }
    pub fn save(&self, root: &Path) -> Result<(), String> {
        save(root, RATCHET, self)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CooldownStatus {
    Intentional,
    Dismissed,
    Deferred,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CooldownEntry {
    pub candidate_id: String,
    pub signal_kind: String,
    pub files_hash: String,
    pub status: CooldownStatus,
    pub quote_file: String,
    pub quote_line: usize,
    pub quote_text: String,
    pub decided_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CooldownFile {
    pub entries: BTreeMap<String, CooldownEntry>,
}

impl CooldownFile {
    pub fn load(root: &Path) -> Result<Self, String> {
        read_optional(&root.join(COOLDOWN))
    }
    pub fn save(&self, root: &Path) -> Result<(), String> {
        save(root, COOLDOWN, self)
    }

    pub fn get(&self, candidate_id: &str, files_hash: &str) -> Option<&CooldownEntry> {
        self.entries.get(&Self::key(candidate_id, files_hash))
    }

    fn key(id: &str, hash: &str) -> String {
        super::digest(format!("{id}\0{hash}").as_bytes())
    }

    pub fn insert(&mut self, entry: CooldownEntry) {
        self.entries.insert(Self::key(&entry.candidate_id, &entry.files_hash), entry);
    }
}

pub fn verify_quote(root: &Path, file: &str, line: usize, quote: &str) -> bool {
    if !super::relative(Path::new(file)) {
        return false;
    }
    let Ok(root) = root.canonicalize() else { return false };
    let Ok(path) = root.join(file).canonicalize() else { return false };
    if !path.starts_with(&root) {
        return false;
    }
    let Ok(text) = fs::read_to_string(path) else { return false };
    quote_in_text(&text, line, quote)
}

pub(super) fn quote_in_text(text: &str, line: usize, quote: &str) -> bool {
    let normalize = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let quote = normalize(quote);
    let lines: Vec<_> = text.lines().collect();
    if line == 0 || quote.is_empty() || line > lines.len() {
        return false;
    }
    normalize(&lines[line.saturating_sub(16)..line.saturating_add(15).min(lines.len())].join(" "))
        .contains(&quote)
}
