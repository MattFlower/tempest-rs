//! Compare observed dependency violations to the committed allowances.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use super::config::{self, ArchitectureConfig, EdgeKind, LegacyEdge, LegacyScc, RatchetFile};
use super::graph::{self, BuildStats, Component, Graph};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "invariant", rename_all = "snake_case")]
pub enum Violation {
    Edge { edge: LegacyEdge, line: usize, module: String, remediation: String },
    Cycle { component: LegacyScc, via: graph::Edge, remediation: String },
}

#[derive(Debug, Serialize)]
pub struct CheckReport {
    pub violations: Vec<Violation>,
    pub stale_ratchet: bool,
    pub graph: BuildStats,
}

impl CheckReport {
    pub fn passed(&self) -> bool {
        self.violations.is_empty() && !self.stale_ratchet
    }
}

fn component_id(level: &str, members: &BTreeSet<String>) -> String {
    let input = members.iter().cloned().collect::<Vec<_>>().join("\0");
    format!("{level}-{}", super::digest(input.as_bytes()))
}

fn cycles(level: &str, components: Vec<Component>) -> impl Iterator<Item = LegacyScc> + '_ {
    components.into_iter().map(move |c| LegacyScc {
        id: component_id(level, &c.members),
        members: c.members,
        max_edges: c.edges,
    })
}

pub(super) fn covered(component: &LegacyScc, old: &LegacyScc) -> bool {
    component.id.split_once('-').map(|p| p.0) == old.id.split_once('-').map(|p| p.0)
        && component.members.is_subset(&old.members)
        && component.max_edges <= old.max_edges
}

struct Observed<'a> {
    file_edges: BTreeSet<(&'a str, &'a str)>,
    module_edges: BTreeSet<(&'a str, &'a str)>,
    graph: &'a Graph,
    config: &'a ArchitectureConfig,
    debt: RatchetFile,
    details: BTreeMap<LegacyEdge, Violation>,
}

fn observed<'a>(graph: &'a Graph, config: &'a ArchitectureConfig) -> Result<Observed<'a>, String> {
    let modules = config.ownership(graph.files.keys())?;
    let mut debt = RatchetFile::default();
    let mut details = BTreeMap::new();
    let mut module_edges = BTreeSet::new();
    let mut file_edges = BTreeSet::new();
    for e in &graph.edges {
        if !config.includes(&e.from_file) || !config.includes(&e.to_file) {
            continue;
        }
        file_edges.insert((e.from_file.as_str(), e.to_file.as_str()));
        let (Some(&(from, _)), Some(&(to, entry))) =
            (modules.get(e.from_file.as_str()), modules.get(e.to_file.as_str()))
        else {
            continue;
        };
        if from.name == to.name {
            continue;
        }
        module_edges.insert((from.name.as_str(), to.name.as_str()));
        for (fails, kind, spec) in [
            (!from.allow_deps.contains(&to.name), EdgeKind::Layer, from),
            (!entry, EdgeKind::DeepImport, to),
        ] {
            if !fails {
                continue;
            }
            let edge =
                LegacyEdge { from_file: e.from_file.clone(), to_file: e.to_file.clone(), kind };
            if debt.allowed_legacy_edges.insert(edge.clone()) {
                details.insert(
                    edge.clone(),
                    Violation::Edge {
                        edge,
                        line: e.line,
                        module: spec.name.clone(),
                        remediation: spec.remediation.clone(),
                    },
                );
            }
        }
    }
    debt.allowed_legacy_sccs.extend(cycles("file", graph::components(file_edges.iter().copied())));
    debt.allowed_legacy_sccs
        .extend(cycles("module", graph::components(module_edges.iter().copied())));
    Ok(Observed { debt, details, file_edges, module_edges, graph, config })
}

/// Tightening can split a component or reduce its budget. Never grant any
/// part of an expanded component merely because it overlaps a recorded one.
fn tightened(old: &RatchetFile, now: &Observed<'_>) -> RatchetFile {
    let mut sccs = BTreeSet::new();
    for prior in &old.allowed_legacy_sccs {
        // Recompute cycles induced by just the grandfathered members. An
        // outside bridge can keep a larger SCC alive after the old cycle broke.
        let Some((level, _)) = prior.id.split_once('-') else { continue };
        let edges = match level {
            "file" => &now.file_edges,
            "module" => &now.module_edges,
            _ => continue,
        };
        let internal = edges
            .iter()
            .copied()
            .filter(|(a, b)| prior.members.contains(*a) && prior.members.contains(*b));
        for mut component in cycles(level, graph::components(internal)) {
            component.max_edges = component.max_edges.min(prior.max_edges);
            sccs.insert(component);
        }
    }
    RatchetFile {
        allowed_legacy_edges: old
            .allowed_legacy_edges
            .intersection(&now.debt.allowed_legacy_edges)
            .cloned()
            .collect(),
        allowed_legacy_sccs: sccs,
    }
}

fn evaluate(
    now: Observed<'_>,
    old: &RatchetFile,
    base: Option<&RatchetFile>,
    require_tight: Option<&RatchetFile>,
    graph: BuildStats,
    base_edges: &BTreeSet<(String, String)>,
) -> Result<CheckReport, String> {
    let owners = now.config.ownership(now.graph.files.keys())?;
    let stale_ratchet = require_tight.is_some_and(|file| tightened(file, &now) != *file);
    let mut violations: Vec<_> = now
        .details
        .into_iter()
        .filter_map(|(edge, v)| {
            (!old.allowed_legacy_edges.contains(&edge)
                && !base.is_some_and(|b| b.allowed_legacy_edges.contains(&edge)))
            .then_some(v)
        })
        .collect();
    for c in now.debt.allowed_legacy_sccs {
        if !old.allowed_legacy_sccs.iter().any(|s| covered(&c, s))
            && !base.is_some_and(|b| b.allowed_legacy_sccs.iter().any(|s| covered(&c, s)))
        {
            let witness = now
                .graph
                .edges
                .iter()
                .filter(|e| {
                    if c.id.starts_with("file-") {
                        return c.members.contains(&e.from_file) && c.members.contains(&e.to_file);
                    }
                    owners
                        .get(e.from_file.as_str())
                        .zip(owners.get(e.to_file.as_str()))
                        .is_some_and(|((a, _), (b, _))| {
                            a.name != b.name
                                && c.members.contains(&a.name)
                                && c.members.contains(&b.name)
                        })
                })
                .min_by_key(|e| base_edges.contains(&(e.from_file.clone(), e.to_file.clone())))
                .ok_or("Missing SCC edge")?;
            let remediation = owners
                .get(witness.from_file.as_str())
                .map(|(m, _)| m.remediation.clone())
                .unwrap_or_default();
            violations.push(Violation::Cycle { component: c, via: witness.clone(), remediation });
        }
    }
    Ok(CheckReport { violations, stale_ratchet, graph })
}

pub fn check_workspace(
    root: &Path,
    cache: Option<&Path>,
    require_tight: bool,
) -> Result<CheckReport, String> {
    let config = ArchitectureConfig::load(root)?;
    let old = RatchetFile::load(root)?;
    let graph = Graph::build(root, cache)?;
    evaluate(
        observed(&graph, &config)?,
        &old,
        None,
        require_tight.then_some(&old),
        graph.stats.clone(),
        &BTreeSet::new(),
    )
}

/// Materialize only regular files needed for dependency resolution. Read blobs
/// directly so checkout filters, hooks, symlinks and export-ignore rules cannot
/// run code or hide the base's files. Use the exact same analyzer on both trees.
pub(super) fn base_tree(root: &Path, rev: &str) -> Result<tempfile::TempDir, String> {
    let git = |args: &[&str]| -> Result<Vec<u8>, String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(crate::redact::without_secrets_in_output(&String::from_utf8_lossy(
                &out.stderr,
            ))
            .trim()
            .to_owned());
        }
        Ok(out.stdout)
    };
    let commit = git(&["rev-parse", "--verify", "--end-of-options", &format!("{rev}^{{commit}}")])?;
    let oid = std::str::from_utf8(&commit).map_err(|e| e.to_string())?.trim();
    let prefix = git(&["rev-parse", "--show-prefix"])?;
    let prefix = std::str::from_utf8(&prefix)
        .map_err(|e| e.to_string())?
        .trim_end_matches('\n')
        .trim_end_matches('/');
    let treeish = if prefix.is_empty() { oid.to_owned() } else { format!("{oid}:{prefix}") };
    let tree = git(&["ls-tree", "--full-tree", "-rz", &treeish])?;
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut blobs = Vec::new();
    for record in tree.split(|c| *c == 0).filter(|r| !r.is_empty()) {
        let at = record.iter().position(|&c| c == b'\t').ok_or("Malformed git ls-tree record")?;
        let header = std::str::from_utf8(&record[..at]).map_err(|e| e.to_string())?;
        if !header.starts_with("100") {
            continue;
        }
        let path = Path::new(std::str::from_utf8(&record[at + 1..]).map_err(|e| e.to_string())?);
        if !super::relative(path) {
            return Err("Invalid path in git tree".into());
        }
        if !graph::is_source(path)
            && !matches!(
                path.file_name().and_then(|n| n.to_str()),
                Some("Cargo.toml" | ".gitignore" | ".ignore")
            )
            && !matches!(path.extension().and_then(|n| n.to_str()), Some("json" | "jsonc" | "toml"))
        {
            continue;
        }
        let id = header.split_whitespace().last().ok_or("Missing blob ID")?;
        blobs.push((id, tmp.path().join(path)));
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let result = (|| -> std::io::Result<()> {
        let mut stdin = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        for (id, path) in blobs {
            writeln!(stdin, "{id}")?;
            stdin.flush()?;
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let len = header
                .split_whitespace()
                .nth(2)
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| std::io::Error::other("Invalid git cat-file response"))?;
            fs::create_dir_all(path.parent().unwrap())?;
            let mut file = fs::File::create(path)?;
            if std::io::copy(&mut reader.by_ref().take(len), &mut file)? != len {
                return Err(std::io::Error::other("Incomplete git blob"));
            }
            let mut lf = [0];
            reader.read_exact(&mut lf)?;
        }
        Ok(())
    })();
    let status = child.wait().map_err(|e| e.to_string())?;
    result.map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("git cat-file exited with {status}"));
    }
    Ok(tmp)
}

pub fn check_diff(
    root: &Path,
    base: &str,
    cache: Option<&Path>,
    require_tight: bool,
) -> Result<CheckReport, String> {
    check_diff_inner(root, base, cache, require_tight, false)
}

pub(crate) fn review_diff(
    root: &Path,
    base: &str,
    cache: &Path,
    git: &Path,
) -> Result<Vec<Violation>, String> {
    if !root.join(config::ARCHITECTURE).try_exists().map_err(|e| e.to_string())? {
        let listed = Command::new(git)
            .current_dir(root)
            .args(["ls-tree", "-z", base, "--", config::ARCHITECTURE])
            .output()
            .map_err(|e| e.to_string())?;
        if !listed.status.success() {
            return Err(crate::redact::without_secrets_in_output(&String::from_utf8_lossy(
                &listed.stderr,
            )));
        }
        if listed.stdout.is_empty() {
            return Ok(vec![]);
        }
    }
    Ok(check_diff_inner(root, base, Some(cache), false, true)?.violations)
}

fn check_diff_inner(
    root: &Path,
    base: &str,
    cache: Option<&Path>,
    require_tight: bool,
    tracked_only: bool,
) -> Result<CheckReport, String> {
    let previous = base_tree(root, base)?;
    let baseline = RatchetFile::load(previous.path())?;
    let base_policy = if previous.path().join(config::ARCHITECTURE).exists() {
        Some(ArchitectureConfig::load(previous.path())?)
    } else {
        None
    };
    let working_policy =
        if root.join(config::ARCHITECTURE).try_exists().map_err(|e| e.to_string())? {
            Some(ArchitectureConfig::load(root)?)
        } else {
            None
        };
    let config = working_policy
        .as_ref()
        .or(base_policy.as_ref())
        .ok_or("No architecture policy in the checkout or base revision")?;
    let graph = Graph::build_tree(root, cache, false, tracked_only)?;
    let past = Graph::build_tree(previous.path(), cache, true, false)?;
    let base_debt = observed(&past, base_policy.as_ref().unwrap_or(config))?.debt;
    let base_edges = past.edges.iter().map(|e| (e.from_file.clone(), e.to_file.clone())).collect();
    let working_ratchet = if require_tight { Some(RatchetFile::load(root)?) } else { None };
    evaluate(
        observed(&graph, config)?,
        &baseline,
        Some(&base_debt),
        working_ratchet.as_ref(),
        graph.stats.clone(),
        &base_edges,
    )
}

pub(super) fn debt(graph: &Graph, config: &ArchitectureConfig) -> Result<RatchetFile, String> {
    Ok(observed(graph, config)?.debt)
}

pub fn freeze_ratchet(root: &Path, cache: Option<&Path>) -> Result<RatchetFile, String> {
    let _lock = super::lock_workspace(root)?;
    let now = observed(&Graph::build(root, cache)?, &ArchitectureConfig::load(root)?)?.debt;
    now.save(root)?;
    Ok(now)
}

pub fn tighten_ratchet(root: &Path, cache: Option<&Path>) -> Result<RatchetFile, String> {
    let _lock = super::lock_workspace(root)?;
    let old = RatchetFile::load(root)?;
    let graph = Graph::build(root, cache)?;
    let config = ArchitectureConfig::load(root)?;
    let now = observed(&graph, &config)?;
    let result = tightened(&old, &now);
    result.save(root)?;
    Ok(result)
}
