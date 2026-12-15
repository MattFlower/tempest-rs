//! Rank structural debt without asking an agent to search for work.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{fs, process::Command};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::config::{ArchitectureConfig, CooldownFile, LegacyEdge, RatchetFile};
use super::graph::{Graph, SymbolRefSite};
use super::history::History;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Signal {
    DeleteDead,
    BreakRatchetEdge,
    ExtractSharedContract,
}
impl Signal {
    // Initial calibration: prefer deletion, then breaking recorded debt.
    fn weight(self) -> usize {
        match self {
            Self::DeleteDead => 3,
            Self::BreakRatchetEdge => 2,
            Self::ExtractSharedContract => 1,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchCandidate {
    pub candidate_id: String,
    pub signal_kind: Signal,
    pub files: Vec<String>,
    pub files_hash: String,
    pub subject: String,
    pub symbol: Option<String>,
    pub line: Option<usize>,
    pub evidence: String,
    pub recent_commits: usize,
    pub caller_fanout: usize,
    pub score: f64,
    pub reference_checklist: Vec<SymbolRefSite>,
}

struct CandidateSpec {
    signal: Signal,
    files: BTreeSet<String>,
    subject: String,
    symbol: Option<String>,
    line: Option<usize>,
    evidence: String,
}

pub(super) fn test_file(file: &str) -> bool {
    Path::new(file)
        .iter()
        .filter_map(|p| p.to_str())
        .any(|p| matches!(p, "tests" | "test" | "__tests__" | "benches" | "examples"))
        || file.ends_with("/tests.rs")
        || file == "tests.rs"
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.ends_with("_test.rs")
}

fn targets(value: &Value, paths: &mut Vec<String>) {
    match value {
        Value::String(s) => paths.push(s.clone()),
        Value::Object(map) => {
            for v in map.values() {
                targets(v, paths)
            }
        }
        Value::Array(list) => {
            for v in list {
                targets(v, paths)
            }
        }
        _ => (),
    }
}

pub(super) struct Roots {
    pub(super) entries: BTreeSet<String>,
    // A package whose public targets could not be resolved may load source
    // through build tools. Its graph alone cannot establish dead files.
    unknown_packages: BTreeSet<PathBuf>,
    packages: BTreeSet<PathBuf>,
}

fn script_words(script: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = script.chars();
    while let Some(c) = chars.next() {
        if c == '\\' && quote != Some('\'') {
            if let Some(c) = chars.next() {
                word.push(c);
            }
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_some() {
            word.push(c);
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c.is_whitespace() || ";&|()=<>".contains(c) {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn manifest_entries(
    root: &Path,
    graph: &Graph,
    dir: &Path,
    value: &Value,
    infer_index: bool,
    has_policy: bool,
) -> Result<(BTreeSet<String>, bool), String> {
    let package = root.join(dir).join("package.json");
    let mut entries = BTreeSet::new();
    let mut unknown = false;
    let mut specs = Vec::new();
    for key in ["main", "module", "exports", "bin", "types"] {
        if let Some(v) = value.get(key) {
            targets(v, &mut specs);
        }
    }
    let implicit_index = specs.is_empty() && infer_index;
    if implicit_index {
        specs.push("./index".into());
    }
    for spec in specs {
        let rel = spec.trim_start_matches("./");
        if !super::relative(Path::new(rel)) {
            unknown = true;
            continue;
        }
        if rel.contains('*') {
            let pattern = dir.join(rel);
            let matcher = super::config::globs(&[pattern.to_string_lossy().into_owned()])?;
            let extension = pattern.extension().and_then(|e| e.to_str());
            let matching: Vec<_> = graph
                .files
                .keys()
                .filter(|f| {
                    if matcher.is_match(f) {
                        return true;
                    }
                    let Some(ext @ ("js" | "jsx" | "mjs" | "cjs")) = extension else {
                        return false;
                    };
                    let path = Path::new(f);
                    let runtime = path.with_extension(ext);
                    matcher.is_match(&runtime)
                        && runtime.strip_prefix(dir).ok().and_then(|p| {
                            crate::import_links::resolve_module_path(
                                &format!("./{}", p.display()),
                                &package,
                            )
                        }) == Some(root.join(path))
                })
                .cloned()
                .collect();
            if matching.is_empty() {
                unknown = true;
            }
            entries.extend(matching);
        } else if let Some(file) =
            crate::import_links::resolve_module_path(&format!("./{rel}"), &package)
                .and_then(|p| p.strip_prefix(root).ok()?.to_str().map(str::to_owned))
                .filter(|p| graph.files.contains_key(p))
        {
            entries.insert(file);
        } else if !implicit_index || !has_policy {
            unknown = true;
        }
    }
    Ok((entries, unknown))
}

pub(super) fn package_entry(root: &Path, graph: &Graph, file: &str) -> Result<bool, String> {
    for dir in Path::new(file).ancestors().skip(1) {
        let path = root.join(dir).join("package.json");
        if path.is_file() {
            let v = serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?)
                .map_err(|e| format!("package.json: {e}"))?;
            if manifest_entries(root, graph, dir, &v, false, false)?.0.contains(file) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn roots(
    root: &Path,
    graph: &Graph,
    config: &ArchitectureConfig,
) -> Result<Roots, String> {
    let mut entries = BTreeSet::new();
    for (file, mods) in &graph.rust.files {
        if mods.iter().any(|m| m.path.is_empty()) {
            entries.insert(file.clone());
        }
    }
    let mut dirs = BTreeSet::new();
    let rules = config
        .modules
        .iter()
        .map(|m| super::config::globs(&m.entrypoints))
        .collect::<Result<Vec<_>, _>>()?;
    for file in graph.files.keys() {
        if rules.iter().any(|set| set.is_match(file)) || test_file(file) {
            entries.insert(file.clone());
        }
        if !file.ends_with(".rs") {
            dirs.extend(Path::new(file).ancestors().skip(1));
        }
    }
    let policy_roots: BTreeSet<_> = graph
        .files
        .keys()
        .filter(|file| !file.ends_with(".rs") && rules.iter().any(|set| set.is_match(file)))
        .collect();
    let mut unknown_packages = BTreeSet::new();
    let mut packages = BTreeSet::new();
    for dir in dirs {
        let package = root.join(dir).join("package.json");
        if !package.is_file() {
            continue;
        }
        packages.insert(dir.to_owned());
        let value: Value = serde_json::from_slice(&fs::read(&package).map_err(|e| e.to_string())?)
            .map_err(|e| format!("{}: {e}", package.display()))?;
        let (declared, unknown) = manifest_entries(
            root,
            graph,
            dir,
            &value,
            true,
            policy_roots.iter().any(|p| Path::new(p).starts_with(dir)),
        )?;
        entries.extend(declared);
        if unknown {
            unknown_packages.insert(dir.into());
        }
        if let Some(scripts) = value["scripts"].as_object() {
            for script in scripts.values().filter_map(Value::as_str) {
                for word in script_words(script) {
                    if let Some(file) = super::rust_modules::clean(&dir.join(word))
                        && graph.files.contains_key(&file)
                    {
                        entries.insert(file);
                    }
                }
            }
        }
    }
    Ok(Roots { entries, unknown_packages, packages })
}

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq)]
struct Witness {
    file: String,
    line: usize,
    symbol: String,
    reason: String,
}

fn diagnostics(root: &Path, graph: &Graph, bytes: &[u8]) -> BTreeSet<Witness> {
    let mut found = BTreeSet::new();
    for record in bytes.split(|&b| b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(record) else { continue };
        if v["reason"] != "compiler-message" {
            continue;
        }
        let m = &v["message"];
        let Some(code) = m["code"]["code"].as_str() else {
            continue;
        };
        if !matches!(code, "dead_code" | "unused_imports" | "unused_variables") {
            continue;
        }
        for span in m["spans"].as_array().into_iter().flatten().filter(|s| s["is_primary"] == true)
        {
            let (Some(file), Some(line), Some(text)) = (
                span["file_name"].as_str(),
                span["line_start"].as_u64(),
                span["text"].as_array().and_then(|v| v.first()),
            ) else {
                continue;
            };
            let package = v["manifest_path"].as_str().and_then(|p| Path::new(p).parent());
            let possible = [root.join(file), package.unwrap_or(root).join(file)];
            let Some(path) = possible.iter().find_map(|p| {
                p.strip_prefix(root).ok()?.to_str().filter(|f| graph.files.contains_key(*f))
            }) else {
                continue;
            };
            let (Some(src), Some(start), Some(end)) = (
                text["text"].as_str(),
                text["highlight_start"].as_u64(),
                text["highlight_end"].as_u64(),
            ) else {
                continue;
            };
            let symbol = src
                .chars()
                .skip(start.saturating_sub(1) as usize)
                .take(end.saturating_sub(start) as usize)
                .collect::<String>();
            if !symbol.is_empty() && symbol.chars().all(|c| c == '_' || c.is_alphanumeric()) {
                found.insert(Witness {
                    file: path.into(),
                    line: line as usize,
                    symbol,
                    reason: code.into(),
                });
            }
        }
    }
    found
}

fn cargo_witness(root: &Path, graph: &Graph) -> Result<BTreeSet<Witness>, String> {
    if !root.join("Cargo.toml").is_file() {
        return Ok(BTreeSet::new());
    }
    let env = super::config::resolved_shell_env();
    let out = Command::new("cargo")
        .current_dir(root)
        .envs(&env)
        .args(["check", "--offline", "--workspace", "--all-targets", "--message-format=json"])
        .output()
        .map_err(|e| format!("cargo check: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "Compiler witness did not finish: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(diagnostics(root, graph, &out.stdout))
}

fn dead(
    graph: &Graph,
    config: &ArchitectureConfig,
    roots: &Roots,
    witnesses: BTreeSet<Witness>,
) -> Result<Vec<CandidateSpec>, String> {
    let mut adjacency: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for e in &graph.edges {
        adjacency.entry(&e.from_file).or_default().push(&e.to_file);
    }
    // Source included by Rust macros can be a program or embedded JavaScript.
    for (file, facts) in &graph.files {
        let parent = Path::new(file).parent().unwrap_or(Path::new(""));
        for name in &facts.facts.included_files {
            if let Some(path) = super::rust_modules::clean(&parent.join(name))
                && let Some((target, _)) = graph.files.get_key_value(&path)
            {
                adjacency.entry(file).or_default().push(target);
            }
        }
    }
    let mut live = BTreeSet::new();
    let mut pending: Vec<_> = roots.entries.iter().map(String::as_str).collect();
    pending.extend(
        graph
            .files
            .iter()
            .filter(|(_, f)| f.facts.tests.test_fn_count > 0)
            .map(|(p, _)| p.as_str()),
    );
    while let Some(f) = pending.pop() {
        if live.insert(f)
            && let Some(deps) = adjacency.get(f)
        {
            pending.extend(deps);
        }
    }
    let owners = config.ownership(graph.files.keys())?;
    let mut symbols = BTreeMap::new();
    let mut references = BTreeSet::new();
    for f in graph.files.values() {
        for s in &f.facts.exports {
            *symbols.entry(s.symbol.as_str()).or_insert(0usize) += 1;
        }
        references.extend(f.facts.references.iter().map(|r| r.symbol.as_str()));
    }
    // A namespace import, star re-export or dynamic load can expose items
    // without ever spelling their names. Require explicit bindings on every
    // import before using lexical absence as evidence for a private JS export.
    let mut opaque_imports = BTreeSet::new();
    for ((caller, index, _), targets) in &graph.targets {
        let site = &graph.files[caller].facts.sites[*index];
        if site.kind == super::syntax::SiteKind::Js
            && (site.js_bindings.is_empty() || site.js_bindings.iter().any(|b| b.symbol == "*"))
        {
            opaque_imports.extend(targets.iter().map(|(target, _)| target.as_str()));
        }
    }
    let mut result = Vec::new();
    let mut reported = BTreeSet::new();
    let mut dead_files = BTreeSet::new();
    for (file, f) in &graph.files {
        if roots.entries.contains(file) || f.facts.has_parse_errors || !config.includes(file) {
            continue;
        }
        let package = Path::new(file).ancestors().skip(1).find(|p| roots.packages.contains(*p));
        let known = if file.ends_with(".rs") {
            Path::new(file).ancestors().skip(1).any(|p| graph.rust.package_dirs.contains(p))
                || graph.rust.files.contains_key(file)
        } else {
            match package {
                Some(p) => !roots.unknown_packages.contains(p),
                None => owners.get(file.as_str()).is_some_and(|(m, _)| !m.entrypoints.is_empty()),
            }
        };
        if !live.contains(file.as_str()) && known && f.facts.tests.test_fn_count == 0 {
            dead_files.insert(file.clone());
            result.push(CandidateSpec {
                signal: Signal::DeleteDead,
                subject: "file".into(),
                files: BTreeSet::from([file.clone()]),
                symbol: None,
                line: None,
                evidence: "No static path from a declared program, package, test or architecture entrypoint.".into(),
            });
            continue;
        }
        let private_js = !file.ends_with(".rs")
            && known
            && !opaque_imports.contains(file.as_str())
            && owners.get(file.as_str()).is_some_and(|(_, entry)| !entry);
        let exports = if private_js { &f.facts.exports } else { &f.facts.restricted_exports };
        for s in exports {
            if s.symbol == "default"
                || symbols.get(s.symbol.as_str()) != Some(&1)
                || references.contains(s.symbol.as_str())
            {
                continue;
            }
            reported.insert((file.clone(), s.symbol.clone(), s.line));
            result.push(CandidateSpec {
                signal: Signal::DeleteDead,
                subject: format!("symbol:{}", s.symbol),
                files: BTreeSet::from([file.clone()]),
                symbol: Some(s.symbol.clone()),
                line: Some(s.line),
                evidence: "Unique internal export with no lexical references in the workspace."
                    .into(),
            });
        }
    }
    for w in witnesses {
        if roots.entries.contains(&w.file)
            || test_file(&w.file)
            || graph.files[&w.file].facts.test_ranges.iter().any(|range| range.contains(&w.line))
            || dead_files.contains(&w.file)
            || !config.includes(&w.file)
            || !reported.insert((w.file.clone(), w.symbol.clone(), w.line))
        {
            continue;
        }
        result.push(CandidateSpec {
            signal: Signal::DeleteDead,
            subject: format!("symbol:{}:{}", w.symbol, w.line),
            files: BTreeSet::from([w.file]),
            symbol: Some(w.symbol),
            line: Some(w.line),
            evidence: format!("cargo check reported {} on this declaration.", w.reason),
        });
    }
    Ok(result)
}

pub fn scan(
    root: &Path,
    cache: Option<&Path>,
    limit: Option<usize>,
    witness: bool,
) -> Result<Vec<ArchCandidate>, String> {
    scan_with_cooldowns(root, cache, limit, witness, &CooldownFile::load(root)?)
}

pub(super) fn scan_with_cooldowns(
    root: &Path,
    cache: Option<&Path>,
    limit: Option<usize>,
    witness: bool,
    cooldown: &CooldownFile,
) -> Result<Vec<ArchCandidate>, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let config = ArchitectureConfig::load(&root)?;
    let graph = Graph::build(&root, cache)?;
    let history = History::collect(&root, &graph, config.gardener.hotspot_window_days)?;
    let head = super::git(&root, &["rev-parse", "--verify", "HEAD"]).ok();
    let ratchet = RatchetFile::load(&root)?;
    let current = super::check::debt(&graph, &config)?;
    let owners = config.ownership(graph.files.keys())?;
    let roots = roots(&root, &graph, &config)?;
    let witnesses = if witness { cargo_witness(&root, &graph)? } else { BTreeSet::new() };
    let mut proposed = dead(&graph, &config, &roots, witnesses)?;
    let mut active: Vec<_> = history
        .touches
        .iter()
        .filter(|(p, _)| config.includes(p))
        .map(|(p, commits)| (Reverse(commits.len()), p))
        .collect();
    active.sort();
    let count = (active.len() * config.gardener.hotspot_top_churn_pct.min(100)).div_ceil(100);
    let hotspots: BTreeSet<_> = active.iter().take(count).map(|(_, p)| p.as_str()).collect();
    let legacy: BTreeSet<_> =
        ratchet.allowed_legacy_edges.intersection(&current.allowed_legacy_edges).collect();
    let legacy_links: BTreeSet<_> =
        legacy.iter().map(|e| (e.from_file.as_str(), e.to_file.as_str())).collect();
    for e in &legacy {
        if !hotspots.contains(e.from_file.as_str()) && !hotspots.contains(e.to_file.as_str()) {
            continue;
        }
        if is_locked_root_module_declaration(&graph, &roots, e) {
            continue;
        }
        proposed.push(edge_candidate(e));
    }
    for c in &current.allowed_legacy_sccs {
        if !(2..=3).contains(&c.members.len())
            || !ratchet.allowed_legacy_sccs.iter().any(|old| super::check::covered(c, old))
        {
            continue;
        }
        let files = if c.id.starts_with("module-") {
            graph
                .edges
                .iter()
                .filter(|e| {
                    owners
                        .get(e.from_file.as_str())
                        .zip(owners.get(e.to_file.as_str()))
                        .is_some_and(|((a, _), (b, _))| {
                            a.name != b.name
                                && c.members.contains(&a.name)
                                && c.members.contains(&b.name)
                        })
                })
                .flat_map(|e| [e.from_file.clone(), e.to_file.clone()])
                .collect()
        } else {
            c.members.clone()
        };
        if files.iter().any(|f| hotspots.contains(f.as_str())) {
            proposed.push(CandidateSpec {
                signal: Signal::BreakRatchetEdge,
                files,
                subject: c.id.clone(),
                symbol: None,
                line: None,
                evidence: format!(
                    "Recorded cycle with {} internal edges among {}.",
                    c.max_edges,
                    c.members.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
            });
        }
    }
    let contracts: BTreeSet<_> = graph
        .edges
        .iter()
        .filter(|e| {
            owners
                .get(e.from_file.as_str())
                .zip(owners.get(e.to_file.as_str()))
                .is_some_and(|((a, _), (b, entry))| *entry && a.allow_deps.contains(&b.name))
                && !legacy_links.contains(&(e.from_file.as_str(), e.to_file.as_str()))
        })
        .map(|e| (e.from_file.as_str(), e.to_file.as_str()))
        .collect();
    for ((a, b), &common) in &history.together {
        if common < 4
            || test_file(a)
            || test_file(b)
            || contracts.contains(&(a, b))
            || contracts.contains(&(b, a))
        {
            continue;
        }
        let Some(((ma, _), (mb, _))) = owners.get(a.as_str()).zip(owners.get(b.as_str())) else {
            continue;
        };
        let union = history.non_bulk[a] + history.non_bulk[b] - common;
        if ma.name == mb.name || common * 100 < 35 * union {
            continue;
        }
        proposed.push(CandidateSpec {
            signal: Signal::ExtractSharedContract,
            files: BTreeSet::from([a.clone(), b.clone()]),
            subject: "cochange".into(),
            symbol: None,
            line: None,
            evidence: format!(
                "{} and {} changed together in {common} of {union} non-bulk commits (Jaccard {:.3}).",
                ma.name, mb.name, common as f64 / union as f64
            ),
        });
    }

    let sites = graph.reference_sites();
    let mut ranked = Vec::new();
    for p in proposed {
        let id = super::digest(
            &serde_json::to_vec(&(p.signal, &p.subject, &p.files)).map_err(|e| e.to_string())?,
        );
        let hashes: Vec<_> = p.files.iter().map(|f| (f, &graph.files[f].hash)).collect();
        let files_hash = super::digest(&serde_json::to_vec(&hashes).map_err(|e| e.to_string())?);
        if cooldown.get(&id, &files_hash).is_some()
            || head.as_ref().is_some_and(|rev| cooldown.get(&id, rev.trim()).is_some())
        {
            continue;
        }
        let recent = p
            .files
            .iter()
            .filter_map(|f| history.touches.get(f))
            .flatten()
            .collect::<BTreeSet<_>>()
            .len();
        let refs: BTreeSet<_> = p
            .files
            .iter()
            .filter_map(|f| sites.get(f))
            .flatten()
            .filter(|s| p.symbol.as_ref().is_none_or(|name| s.symbol == *name || s.symbol == "*"))
            .cloned()
            .collect();
        let fanout = refs
            .iter()
            .filter(|s| !p.files.contains(&s.file))
            .map(|s| &s.file)
            .collect::<BTreeSet<_>>()
            .len();
        ranked.push(ArchCandidate {
            candidate_id: id,
            signal_kind: p.signal,
            files: p.files.into_iter().collect(),
            files_hash,
            subject: p.subject,
            symbol: p.symbol,
            line: p.line,
            evidence: p.evidence,
            recent_commits: recent,
            caller_fanout: fanout,
            score: (recent * p.signal.weight()) as f64 / fanout.max(1) as f64,
            reference_checklist: refs.into_iter().collect(),
        });
    }
    ranked.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then_with(|| a.candidate_id.cmp(&b.candidate_id))
    });
    if let Some(limit) = limit {
        ranked.truncate(limit);
    }
    Ok(ranked)
}

/// A `pub mod <child>;` declaration in a root file (such as `src/lib.rs`) is
/// locked by Gate 1's published-export check, while Gate 2 requires the edge
/// to disappear. No Gardener edit can satisfy both gates, so exclude it from
/// `BreakRatchetEdge` candidates.
fn is_locked_root_module_declaration(graph: &Graph, roots: &Roots, edge: &LegacyEdge) -> bool {
    if !roots.entries.contains(&edge.from_file) {
        return false;
    }
    let Some(file) = graph.files.get(&edge.from_file) else {
        return false;
    };
    let start = (edge.from_file.clone(), 0);
    let end = (edge.from_file.clone(), usize::MAX);
    graph.rust.declarations.range(start..=end).any(|((_, i), target)| {
        target == &edge.to_file && file.facts.sites.get(*i).is_some_and(|s| s.published_mod)
    })
}

fn edge_candidate(e: &LegacyEdge) -> CandidateSpec {
    CandidateSpec {
        signal: Signal::BreakRatchetEdge,
        files: BTreeSet::from([e.from_file.clone(), e.to_file.clone()]),
        subject: format!("{:?}:{}→{}", e.kind, e.from_file, e.to_file),
        symbol: None,
        line: None,
        evidence: format!(
            "Recorded {:?} dependency from {} to {} touches a churn hotspot.",
            e.kind, e.from_file, e.to_file
        ),
    }
}
