//! Build a dependency graph after parsing changed contents. Resolution always
//! runs against the current file set, including when an unchanged import gains a target.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Instant;

use rayon::prelude::*;
use serde::Serialize;

use super::rust_modules::RustModules;
use super::syntax::{self, SiteKind};
pub use super::syntax::{FileFacts, Item, SymbolLocation, TestMetrics};
use crate::vcs::diff_filter::is_excluded_diff_dir;

const CACHE_VERSION: &str = "arch-parse-v15";

pub struct SourceFile {
    pub hash: String,
    pub facts: FileFacts,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Edge {
    pub from_file: String,
    pub to_file: String,
    pub line: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct BuildStats {
    pub files: usize,
    pub parsed: usize,
    pub cached: usize,
    pub elapsed_ms: u128,
}

type ImportTargets = BTreeMap<(String, usize, usize), BTreeSet<(String, Vec<String>)>>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
pub struct SymbolRefSite {
    pub file: String,
    pub line: usize,
    pub symbol: String,
    pub target_file: String,
}

pub struct Graph {
    pub files: BTreeMap<String, SourceFile>,
    pub edges: BTreeSet<Edge>,
    pub stats: BuildStats,
    pub(crate) rust: RustModules,
    /// Resolution per syntax site and grouped import leaf. The suffix names
    /// inline modules and items inside the resolved Rust file.
    pub(crate) targets: ImportTargets,
}

fn extension(path: &Path) -> &str {
    path.extension().and_then(|s| s.to_str()).unwrap_or("")
}

pub(crate) fn is_source(path: &Path) -> bool {
    matches!(extension(path), "rs" | "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "cjs" | "mjs")
}

fn read_file(
    root: &Path,
    path: &str,
    cache: Option<&Path>,
) -> Result<(String, SourceFile, bool), String> {
    let src = fs::read_to_string(root.join(path)).map_err(|e| format!("{path}: {e}"))?;
    let hash = super::digest(src.as_bytes());
    let ext = extension(Path::new(path));
    let key = format!("{hash}.{ext}");
    if let Some(facts) = cache
        .and_then(|c| fs::read(c.join(CACHE_VERSION).join(&key)).ok())
        .and_then(|b| bincode::deserialize(&b).ok())
    {
        return Ok((path.into(), SourceFile { hash, facts }, true));
    }
    let facts = syntax::parse(ext, &src).map_err(|e| format!("{path}: {e}"))?;
    if let Some(dir) = cache
        && let Ok(bytes) = bincode::serialize(&facts)
    {
        let _ = crate::config::write_atomic_private_under(dir, &[CACHE_VERSION], &key, &bytes);
    }
    Ok((path.into(), SourceFile { hash, facts }, false))
}

fn source_paths(
    root: &Path,
    snapshot: bool,
    tracked_only: bool,
) -> Result<BTreeSet<String>, String> {
    let mut files = BTreeSet::new();
    let mut add = |p: &Path| -> Result<(), String> {
        if is_source(p) || p.ends_with("Cargo.toml") {
            files.insert(
                p.to_str()
                    .ok_or_else(|| format!("Non-UTF-8 source path: {}", p.display()))?
                    .to_owned(),
            );
        }
        Ok(())
    };
    if !snapshot && root.ancestors().any(|dir| dir.join(".git").exists()) {
        // Tracked source stays in the graph even if the ticket adds a new
        // ignore rule. Include ordinary untracked files while developing.
        let mut git = std::process::Command::new("git");
        git.arg("-C").arg(root).args(["ls-files", "-z", "--cached"]);
        if !tracked_only {
            git.args(["--others", "--exclude-standard"]);
        }
        let out = git.args(["--", "."]).output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(crate::redact::without_secrets_in_output(&String::from_utf8_lossy(
                &out.stderr,
            ))
            .trim()
            .to_owned());
        }
        for bytes in out.stdout.split(|c| *c == 0).filter(|p| !p.is_empty()) {
            #[cfg(unix)]
            let p = {
                use std::os::unix::ffi::OsStrExt;
                Path::new(std::ffi::OsStr::from_bytes(bytes))
            };
            #[cfg(not(unix))]
            let p = Path::new(std::str::from_utf8(bytes).map_err(|e| e.to_string())?);
            if (!is_source(p) && !p.ends_with("Cargo.toml")) || !super::relative(p) {
                continue;
            }
            let absolute = root.join(p);
            match fs::symlink_metadata(&absolute) {
                Ok(m)
                    if m.is_file()
                        && absolute.canonicalize().map_err(|e| e.to_string())? == absolute =>
                {
                    add(p)?
                }
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(format!("{}: {e}", p.display())),
            }
        }
    } else {
        let mut walker = ignore::WalkBuilder::new(root);
        walker
            .standard_filters(!snapshot)
            .require_git(false)
            .hidden(false)
            .git_global(false)
            .parents(false);
        if !snapshot {
            walker.filter_entry(|e| {
                e.depth() == 0
                    || !e.file_type().is_some_and(|t| t.is_dir())
                    || !is_excluded_diff_dir(&e.file_name().to_string_lossy())
            });
        }
        for entry in walker.build() {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_type().is_some_and(|t| t.is_file()) {
                add(entry.path().strip_prefix(root).expect("walker is rooted"))?;
            }
        }
    }
    Ok(files)
}

impl Graph {
    /// A cache outside the repository can be shared by worktrees. Passing None
    /// builds entirely in memory, including for unconfigured repositories.
    pub fn build(root: &Path, cache: Option<&Path>) -> Result<Self, String> {
        Self::build_tree(root, cache, false, false)
    }

    pub(super) fn build_tree(
        root: &Path,
        cache: Option<&Path>,
        snapshot: bool,
        tracked_only: bool,
    ) -> Result<Self, String> {
        let start = Instant::now();
        let root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
        let paths = source_paths(&root, snapshot, tracked_only)?;
        let (manifests, paths): (Vec<_>, Vec<_>) =
            paths.into_iter().partition(|p| Path::new(p).ends_with("Cargo.toml"));
        let mut files = BTreeMap::new();
        let mut stats = BuildStats::default();
        for result in paths.par_iter().map(|p| read_file(&root, p, cache)).collect::<Vec<_>>() {
            let (path, file, hit) = result?;
            files.insert(path, file);
            stats.cached += usize::from(hit);
        }
        stats.files = files.len();
        stats.parsed = stats.files - stats.cached;
        let rust = RustModules::build(&root, &manifests, &files)?;
        let mut edges = BTreeSet::new();
        let mut targets = BTreeMap::new();
        for (path, file) in &files {
            for (i, site) in file.facts.sites.iter().enumerate() {
                for (j, leaf) in site.leaves.iter().enumerate() {
                    let mut resolved = BTreeSet::new();
                    match site.kind {
                        SiteKind::Js => {
                            if let Some(target) = crate::import_links::resolve_module_path(
                                &leaf.names[0],
                                &root.join(path),
                            )
                            .and_then(|p| {
                                p.strip_prefix(&root).ok().and_then(Path::to_str).map(str::to_owned)
                            })
                            .filter(|p| files.contains_key(p))
                            {
                                resolved.insert((target, Vec::new()));
                            }
                        }
                        SiteKind::Module => {
                            if let Some(target) = rust.declarations.get(&(path.clone(), i)) {
                                resolved.insert((target.clone(), Vec::new()));
                            }
                        }
                        kind => {
                            for module in rust.files.get(path).into_iter().flatten() {
                                if let Some((files, tail)) =
                                    rust.resolve(module, &site.scope, &leaf.names, kind)
                                {
                                    resolved
                                        .extend(files.iter().map(|f| (f.clone(), tail.clone())));
                                }
                            }
                        }
                    }
                    for (target, _) in &resolved {
                        if target != path {
                            edges.insert(Edge {
                                from_file: path.clone(),
                                to_file: target.clone(),
                                line: site.line,
                            });
                        }
                    }
                    if !resolved.is_empty() {
                        targets.insert((path.clone(), i, j), resolved);
                    }
                }
            }
        }
        stats.elapsed_ms = start.elapsed().as_millis();
        Ok(Self { files, edges, stats, targets, rust })
    }

    /// File and line of lexical uses. A name alone does not prove symbol identity.
    pub fn references<'a>(
        &'a self,
        symbol: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a SymbolLocation)> {
        self.files.iter().flat_map(move |(path, file)| {
            file.facts
                .references
                .iter()
                .filter(move |r| r.symbol == symbol)
                .map(move |r| (path.as_str(), r))
        })
    }

    /// Statically resolved source sites, indexed by the referenced file.
    /// A lexical name hit in an unrelated module is never a caller.
    pub fn reference_sites(&self) -> BTreeMap<String, BTreeSet<SymbolRefSite>> {
        let mut by_file: BTreeMap<String, BTreeSet<SymbolRefSite>> = BTreeMap::new();
        // Index public re-exports separately so a caller of a barrel appears
        // in the defining file's checklist as well as in the barrel's.
        let mut forwarded: BTreeMap<(&str, &str), BTreeSet<(&str, &str)>> = BTreeMap::new();
        let mut stars = Vec::new();
        for ((caller, site_id, leaf_id), targets) in &self.targets {
            let site = &self.files[caller].facts.sites[*site_id];
            let leaf = &site.leaves[*leaf_id];
            for (target, suffix) in targets {
                let rust_name = leaf.names.last().map(String::as_str).unwrap_or("");
                let exports = site.forwarded.iter().map(|(o, e)| (o.as_str(), e.as_str())).chain(
                    site.public_use
                        .then_some((rust_name, leaf.alias.as_deref().unwrap_or(rust_name))),
                );
                for (original, exposed) in exports {
                    if original == "*" && exposed == "*" {
                        stars.push((caller.as_str(), target.as_str()));
                    } else {
                        forwarded.entry((caller, exposed)).or_default().insert((target, original));
                    }
                }
                let refs = by_file.entry(target.clone()).or_default();
                for (_, b) in site.bound_uses.iter().filter(|(i, _)| i == leaf_id) {
                    refs.insert(SymbolRefSite {
                        file: caller.clone(),
                        line: b.line,
                        symbol: b.symbol.clone(),
                        target_file: target.clone(),
                    });
                }
                if site.js_bindings.is_empty() {
                    let symbol = if site.kind == SiteKind::Js {
                        "*".to_owned()
                    } else {
                        suffix.last().or(leaf.names.last()).cloned().unwrap_or_default()
                    };
                    refs.insert(SymbolRefSite {
                        file: caller.clone(),
                        line: leaf.line,
                        symbol,
                        target_file: target.clone(),
                    });
                } else {
                    for b in &site.js_bindings {
                        refs.insert(SymbolRefSite {
                            file: caller.clone(),
                            line: b.line,
                            symbol: b.symbol.clone(),
                            target_file: target.clone(),
                        });
                    }
                }
            }
        }
        // Expand star exports to known names. Local declarations and explicit
        // re-exports take precedence. A cycle reaches a fixed point.
        let mut names: BTreeMap<&str, BTreeSet<&str>> = self
            .files
            .iter()
            .map(|(p, f)| {
                (
                    p.as_str(),
                    f.facts
                        .exports
                        .iter()
                        .map(|s| s.symbol.as_str())
                        .filter(|s| *s != "*")
                        .collect(),
                )
            })
            .collect();
        let explicit = names.clone();
        loop {
            let mut changed = false;
            for &(barrel, source) in &stars {
                for name in names[source].clone() {
                    if explicit[barrel].contains(name)
                        || (name == "default" && !barrel.ends_with(".rs"))
                    {
                        continue;
                    }
                    changed |= names.get_mut(barrel).unwrap().insert(name);
                    forwarded.entry((barrel, name)).or_default().insert((source, name));
                }
            }
            if !changed {
                break;
            }
        }
        let mut queue: Vec<_> = by_file.values().flatten().cloned().collect();
        while let Some(site) = queue.pop() {
            let key = (site.target_file.as_str(), site.symbol.as_str());
            if let Some(origins) = forwarded.get(&key)
                && origins.len() == 1
            {
                let &(target, name) = origins.first().unwrap();
                let origin =
                    SymbolRefSite { target_file: target.into(), symbol: name.into(), ..site };
                if by_file.entry(target.into()).or_default().insert(origin.clone()) {
                    queue.push(origin);
                }
            }
        }
        by_file
    }

    pub fn file_sccs(&self) -> Vec<Component> {
        components(self.edges.iter().map(|e| (e.from_file.as_str(), e.to_file.as_str())))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Component {
    pub members: BTreeSet<String>,
    pub edges: usize,
}

/// Tarjan's algorithm with an explicit DFS stack. Parallel imports count as
/// one directed edge. A file importing itself has no inter-file dependency.
pub(crate) fn components<'a>(edges: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<Component> {
    let pairs: BTreeSet<_> = edges.filter(|(a, b)| a != b).collect();
    let names: Vec<_> =
        pairs.iter().flat_map(|(a, b)| [*a, *b]).collect::<BTreeSet<_>>().into_iter().collect();
    let ids: BTreeMap<_, _> = names.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let mut adj = vec![Vec::new(); names.len()];
    for (a, b) in pairs {
        adj[ids[a]].push(ids[b]);
    }
    let mut indices = vec![None; names.len()];
    let mut low = vec![0; names.len()];
    let mut active = vec![false; names.len()];
    let mut stack = Vec::new();
    let mut dfs = Vec::new();
    let mut next = 0;
    let mut result = Vec::new();
    for root in 0..names.len() {
        if indices[root].is_some() {
            continue;
        }
        dfs.push((root, 0));
        while let Some((v, child)) = dfs.pop() {
            if indices[v].is_none() {
                indices[v] = Some(next);
                low[v] = next;
                next += 1;
                active[v] = true;
                stack.push(v);
            }
            if let Some(&w) = adj[v].get(child) {
                dfs.push((v, child + 1));
                if indices[w].is_none() {
                    dfs.push((w, 0));
                } else if active[w] {
                    low[v] = low[v].min(indices[w].unwrap());
                }
            } else {
                if low[v] == indices[v].unwrap() {
                    let mut members = BTreeSet::new();
                    loop {
                        let w = stack.pop().unwrap();
                        active[w] = false;
                        members.insert(w);
                        if w == v {
                            break;
                        }
                    }
                    if members.len() > 1 {
                        let edge_count = members
                            .iter()
                            .map(|i| adj[*i].iter().filter(|j| members.contains(j)).count())
                            .sum();
                        result.push(Component {
                            members: members.into_iter().map(|i| names[i].into()).collect(),
                            edges: edge_count,
                        });
                    }
                }
                if let Some((p, _)) = dfs.last() {
                    low[*p] = low[*p].min(low[v]);
                }
            }
        }
    }
    result.sort_by(|a, b| a.members.cmp(&b.members));
    result
}
