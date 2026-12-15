//! Deterministic acceptance checks, always measured from the same immutable base.
use super::{
    check,
    config::{ARCHITECTURE, ArchitectureConfig, COOLDOWN, RATCHET, RatchetFile},
    graph::Graph,
    scan::{ArchCandidate, Signal},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Gate {
    pub number: u8,
    pub passed: bool,
    pub detail: String,
}
impl Gate {
    pub(super) fn result(number: u8, res: Result<String, String>) -> Self {
        match res {
            Ok(detail) => Self { number, passed: true, detail },
            Err(detail) => Self { number, passed: false, detail },
        }
    }
}

pub struct Baseline {
    pub graph: Graph,
    pub config: ArchitectureConfig,
    pub ratchet: RatchetFile,
    pub head: String,
    debt: RatchetFile,
    roots: BTreeSet<String>,
    entry_manifests: BTreeMap<String, String>,
    verification: Option<String>,
}
fn entry_manifests(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut result = BTreeMap::new();
    for p in super::git(root, &["ls-files", "-z"])?.split('\0') {
        let name = Path::new(p).file_name().and_then(|n| n.to_str());
        if !matches!(name, Some("Cargo.toml" | "package.json")) {
            continue;
        }
        if !root.join(p).is_file() {
            continue;
        }
        let text = std::fs::read_to_string(root.join(p)).map_err(|e| e.to_string())?;
        let api = if name == Some("Cargo.toml") {
            let v: toml::Value = toml::from_str(&text).map_err(|e| e.to_string())?;
            let package_targets = [
                "autotests",
                "autobenches",
                "autobins",
                "autoexamples",
                "autolib",
                "build",
                "default-run",
            ]
            .map(|k| v.get("package").and_then(|p| p.get(k)));
            serde_json::json!([
                v.get("package").and_then(|p| p.get("name")),
                v.get("lib"),
                v.get("bin"),
                v.get("test"),
                v.get("bench"),
                v.get("example"),
                package_targets,
                v.get("workspace").map(|w| [
                    w.get("members"),
                    w.get("exclude"),
                    w.get("default-members")
                ])
            ])
        } else {
            let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            serde_json::json!([
                v["name"],
                v["main"],
                v["module"],
                v["exports"],
                v["bin"],
                v["types"],
                v["scripts"]
            ])
        };
        result.insert(p.to_owned(), api.to_string());
    }
    Ok(result)
}

fn published(file: &str, facts: &super::graph::SourceFile) -> BTreeSet<String> {
    if file.ends_with(".rs") {
        facts.facts.published_names.iter().cloned().collect()
    } else {
        facts.facts.exports.iter().map(|s| s.symbol.clone()).collect()
    }
}
fn public_names(g: &Graph) -> BTreeMap<String, BTreeSet<String>> {
    let mut names: BTreeMap<_, BTreeSet<_>> =
        g.files.iter().map(|(p, f)| (p.clone(), published(p, f))).collect();
    let mut stars = Vec::new();
    for ((caller, i, j), targets) in &g.targets {
        let site = &g.files[caller].facts.sites[*i];
        if site.forwarded.iter().any(|(a, b)| a == "*" && b == "*")
            || site.published_use && site.leaves[*j].names.last().is_some_and(|s| s == "*")
        {
            for (p, _) in targets {
                stars.push((caller, p));
            }
        }
    }
    loop {
        let mut changed = false;
        for (caller, target) in &stars {
            let forwarded = names[*target].clone();
            let public = names.get_mut(*caller).unwrap();
            let n = public.len();
            public.extend(forwarded.into_iter().filter(|s| s != "default"));
            changed |= public.len() != n;
        }
        if !changed {
            return names;
        }
    }
}
impl Baseline {
    pub fn capture(root: &Path, cache: Option<&Path>) -> Result<Self, String> {
        let config = ArchitectureConfig::load(root)?;
        let graph = Graph::build(root, cache)?;
        let roots = super::scan::roots(root, &graph, &config)?.entries;
        let verification = config.verify_cmd.clone().or_else(|| {
            if root.join("Cargo.toml").exists() {
                Some("cargo test --workspace".into())
            } else if std::fs::read(root.join("package.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .is_some_and(|p| p["scripts"]["test"].is_string())
            {
                Some("npm test".into())
            } else {
                None
            }
        });
        let debt = check::debt(&graph, &config)?;
        Ok(Self {
            debt,
            head: super::git(root, &["rev-parse", "HEAD"])?.trim().into(),
            ratchet: RatchetFile::load(root)?,
            config,
            graph,
            roots,
            verification,
            entry_manifests: entry_manifests(root)?,
        })
    }
}
pub(super) fn changed(root: &Path, base: &str) -> Result<Vec<String>, String> {
    Ok(super::git(root, &["diff", "--no-renames", "--name-only", "-z", base, "--"])?
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}
fn counts<'a>(values: impl Iterator<Item = &'a String>) -> BTreeMap<&'a str, usize> {
    let mut result = BTreeMap::new();
    for s in values {
        *result.entry(s.as_str()).or_default() += 1;
    }
    result
}
fn integrity(
    root: &Path,
    base: &Baseline,
    now: &Graph,
    files: &[String],
    c: &ArchCandidate,
) -> Result<String, String> {
    if files.iter().any(|p| p.ends_with("Cargo.toml") || p.ends_with("package.json")) {
        let current = entry_manifests(root)?;
        if base.entry_manifests != current {
            return Err("Manifest entrypoints, targets, or verification scripts changed".into());
        }
    }
    // Permit only the proven-dead declaration itself to disappear. Removing
    // an unrelated export during a DeleteDead change is still a contract change.
    let unused_symbol = c.symbol.as_deref().filter(|name| {
        c.signal_kind == Signal::DeleteDead
            && c.reference_checklist.is_empty()
            && base.graph.references(name).next().is_none()
            && !c.files.iter().any(|file| {
                base.graph
                    .reference_sites()
                    .get(file)
                    .is_some_and(|refs| refs.iter().any(|s| s.symbol == *name || s.symbol == "*"))
            })
    });
    let exempt = |file: &str, name: &str| {
        c.files.iter().any(|p| p == file) && unused_symbol.is_some_and(|s| s == name)
    };
    let before = public_names(&base.graph);
    let after = public_names(now);
    for p in &base.roots {
        let names = before[p].iter().filter(|n| !exempt(p, n)).collect::<BTreeSet<_>>();
        let remaining = after.get(p).into_iter().flatten().collect::<BTreeSet<_>>();
        if names != remaining {
            return Err(format!("Published exports changed at {p}"));
        }
    }
    let mut count = 0;
    for p in files {
        if matches!(p.as_str(), ARCHITECTURE | COOLDOWN | RATCHET) {
            return Err(format!("Builder edited tool-owned policy or baseline: {p}"));
        }
        let old = base.graph.files.get(p);
        let new = now.files.get(p);
        if new.is_some_and(|f| f.facts.has_parse_errors) {
            return Err(format!("Cannot verify syntax of {p}"));
        }
        if !old.zip(new).is_some_and(|(a, b)| a.facts.differs_only_in_import_paths(&b.facts)) {
            count += 1;
        }
        if base.roots.contains(p)
            || (old.is_some() && (p.ends_with("/index.ts") || p == "index.ts"))
        {
            let exported = |f: Option<&super::graph::SourceFile>| {
                f.into_iter()
                    .flat_map(|f| {
                        published(p, f).into_iter().chain(f.facts.public_signatures.iter().cloned())
                    })
                    .collect::<BTreeSet<_>>()
            };
            let old_exports = exported(old)
                .into_iter()
                .filter(|name| {
                    !exempt(p, name)
                        && !unused_symbol.is_some_and(|symbol| {
                            c.files.contains(p)
                                && name
                                    .split_whitespace()
                                    .any(|word| word.split('(').next() == Some(symbol))
                        })
                })
                .collect::<BTreeSet<_>>();
            if old_exports != exported(new) {
                return Err(format!("Changed root exports in {p}"));
            }
        }
    }
    if count > base.config.gardener.max_non_mechanical_files {
        return Err(format!(
            "{count} non-mechanical files exceeds {}",
            base.config.gardener.max_non_mechanical_files
        ));
    }
    let tests = |g: &Graph| {
        let mut names = Vec::new();
        let mut assertions = Vec::new();
        let mut skips = Vec::new();
        for (p, f) in &g.files {
            let t = &f.facts;
            names.extend(t.test_names.iter().cloned());
            skips.extend(t.skips.iter().cloned());
            if super::scan::test_file(p) || !t.test_names.is_empty() {
                assertions.extend(t.assertions.iter().cloned());
            }
        }
        (names, assertions, skips)
    };
    let (old, asrt, skip) = tests(&base.graph);
    let (new, assertions, skips) = tests(now);
    for (before, after, label) in [
        (&old, &new, "removed test"),
        (&asrt, &assertions, "changed or deleted assertion"),
        (&skips, &skip, "new skipped test"),
    ] {
        let after = counts(after.iter());
        for (n, k) in counts(before.iter()) {
            if after.get(n).copied().unwrap_or(0) < k {
                return Err(format!("{label}: {n}"));
            }
        }
    }
    Ok(format!(
        "{count} non-mechanical files; existing tests and public roots preserved ({:?}).",
        c.signal_kind
    ))
}

fn target(
    root: &Path,
    base: &Baseline,
    now: &Graph,
    c: &ArchCandidate,
    debt: &RatchetFile,
) -> Result<String, String> {
    match c.signal_kind {
        Signal::BreakRatchetEdge => {
            let edge = base
                .ratchet
                .allowed_legacy_edges
                .iter()
                .find(|e| format!("{:?}:{}→{}", e.kind, e.from_file, e.to_file) == c.subject);
            let scc = base.debt.allowed_legacy_sccs.iter().find(|s| {
                s.id == c.subject
                    && base.ratchet.allowed_legacy_sccs.iter().any(|prior| check::covered(s, prior))
            });
            let removed = edge.is_some_and(|e| {
                base.debt.allowed_legacy_edges.contains(e) && !debt.allowed_legacy_edges.contains(e)
            }) || scc.is_some_and(|old| {
                !debt.allowed_legacy_sccs.iter().any(|s| {
                    s.id.split('-').next() == old.id.split('-').next()
                        && old.members.is_subset(&s.members)
                })
            });
            if !removed {
                return Err(format!("Target legacy edge or cycle still exists: {}", c.subject));
            }
        }
        Signal::DeleteDead => {
            let file = c.files.first().ok_or("Missing DeleteDead target")?;
            if let Some(symbol) = &c.symbol {
                if now.files.get(file).is_some_and(|f| {
                    f.facts.items.iter().any(|i| i.name == *symbol)
                        || f.facts
                            .exports
                            .iter()
                            .chain(&f.facts.references)
                            .any(|s| s.symbol == *symbol)
                }) || now
                    .reference_sites()
                    .get(file)
                    .is_some_and(|v| v.iter().any(|s| s.symbol == *symbol || s.symbol == "*"))
                {
                    return Err(format!("Symbol {symbol} or a reference to it remains"));
                }
            } else {
                if root.join(file).symlink_metadata().is_ok() {
                    return Err(format!("Target file still exists: {file}"));
                }
                for ((caller, i, j), targets) in &base.graph.targets {
                    if !targets.iter().any(|(p, _)| p == file) {
                        continue;
                    }
                    let site = &base.graph.files[caller].facts.sites[*i];
                    if now.files.get(caller).is_some_and(|f| {
                        f.facts.sites.iter().any(|s| {
                            s.kind == site.kind
                                && s.leaves.iter().any(|l| l.names == site.leaves[*j].names)
                        })
                    }) {
                        return Err(format!("Dangling reference from {caller} to deleted {file}"));
                    }
                }
            }
        }
        Signal::ExtractSharedContract => {
            let [a, b] = c.files.as_slice() else {
                return Err("Co-change must name two files".into());
            };
            let owners = base.config.ownership(now.files.keys())?;
            let targets = |g: &Graph, p: &str| {
                g.edges
                    .iter()
                    .filter(|e| e.from_file == p)
                    .map(|e| e.to_file.clone())
                    .collect::<BTreeSet<_>>()
            };
            let left = targets(now, a);
            let right = targets(now, b);
            let before_a = targets(&base.graph, a);
            let before_b = targets(&base.graph, b);
            if !left.intersection(&right).any(|p| {
                p != a
                    && p != b
                    && owners.get(p.as_str()).is_some_and(|(_, entry)| *entry)
                    && (!before_a.contains(p) || !before_b.contains(p))
                    && !debt
                        .allowed_legacy_edges
                        .iter()
                        .any(|e| &e.to_file == p && (&e.from_file == a || &e.from_file == b))
            }) {
                return Err("The co-changing files lack a new common legal entrypoint".into());
            }
        }
    }
    Ok(format!("Eliminated {}", c.subject))
}

fn collateral(
    base: &Baseline,
    now: &Graph,
    files: &[String],
    debt: &RatchetFile,
) -> Result<String, String> {
    let old = &base.debt;
    if let Some(edge) = debt.allowed_legacy_edges.difference(&old.allowed_legacy_edges).next() {
        return Err(format!("New architecture violation: {edge:?}"));
    }
    if let Some(scc) = debt
        .allowed_legacy_sccs
        .iter()
        .find(|s| !old.allowed_legacy_sccs.iter().any(|p| check::covered(s, p)))
    {
        return Err(format!("New or expanded cycle: {:?}", scc.members));
    }
    let fanout = |g: &Graph| -> Result<BTreeMap<String, BTreeSet<String>>, String> {
        let owners = base.config.ownership(g.files.keys())?;
        let mut out = BTreeMap::<String, BTreeSet<String>>::new();
        for e in &g.edges {
            if let Some((to, _)) = owners.get(e.to_file.as_str())
                && owners.get(e.from_file.as_str()).is_none_or(|(m, _)| m.name != to.name)
            {
                out.entry(e.from_file.clone()).or_default().insert(to.name.clone());
            }
        }
        Ok(out)
    };
    let old_fan = fanout(&base.graph)?;
    let new_fan = fanout(now)?;
    let mut old_scores = BTreeMap::new();
    let mut total = 0u64;
    for p in files {
        if let Some(f) = base.graph.files.get(p) {
            for i in &f.facts.items {
                if let Some(v) = i.complexity {
                    total += u64::from(v);
                    old_scores.entry((&i.name, &i.ast_hash)).or_insert(v);
                }
            }
        }
    }
    let mut new_total = 0u64;
    for p in files {
        if new_fan.get(p).map_or(0, BTreeSet::len) > old_fan.get(p).map_or(0, BTreeSet::len) {
            return Err(format!("Outgoing module fan-out increased in {p}"));
        }
        if let Some(f) = now.files.get(p) {
            for i in &f.facts.items {
                if let Some(v) = i.complexity {
                    new_total += u64::from(v);
                    if v > 15
                        && !old_scores.contains_key(&(&i.name, &i.ast_hash))
                        && !base.graph.files.get(p).is_some_and(|f| {
                            f.facts
                                .items
                                .iter()
                                .any(|b| b.name == i.name && b.complexity.is_some_and(|x| x >= v))
                        })
                    {
                        return Err(format!("High complexity in {p}:{} ({v})", i.name));
                    }
                }
            }
        }
    }
    if new_total > total {
        return Err(format!("Aggregate complexity rose from {total} to {new_total}"));
    }
    Ok("No collateral boundary, cycle, fan-out or complexity growth.".into())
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
    SECRET.replace_all(text, "[REDACTED]").into_owned()
}

/// Include new files in the reviewed diff and reject a verification command that
/// rewrites that diff. The original checkout is never staged.
pub fn evaluate_deterministic_gates(
    root: &Path,
    base: &Baseline,
    c: &ArchCandidate,
    cache: Option<&Path>,
) -> Result<Vec<Gate>, String> {
    if super::git(root, &["rev-parse", "HEAD"])?.trim() != base.head {
        return Err("Builder changed the pinned HEAD".into());
    }
    super::git(root, &["add", "-A", "--", "."])?;
    let files = changed(root, &base.head)?;
    let now = Graph::build(root, cache)?;
    let mut gates = vec![Gate::result(1, integrity(root, base, &now, &files, c))];
    if !gates[0].passed {
        return Ok(gates);
    }
    let debt = check::debt(&now, &base.config)?;
    gates.push(Gate::result(2, target(root, base, &now, c, &debt)));
    if !gates[1].passed {
        return Ok(gates);
    }
    gates.push(Gate::result(3, collateral(base, &now, &files, &debt)));
    if !gates[2].passed {
        return Ok(gates);
    }
    let verify = || {
        let cmd = base
            .verification
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .ok_or("No verify_cmd or package test command")?;
        let tree = super::git(root, &["write-tree"])?;
        let env = super::config::resolved_shell_env();
        let result = crate::process::run_with_timeout(
            &["sh".into(), "-c".into(), cmd.clone()],
            Some(&env),
            Some(root),
            None,
            std::time::Duration::from_secs(1800),
        )
        .ok_or("Could not start verify_cmd")?;
        if result.timed_out {
            return Err("verify_cmd exceeded 30 minutes".into());
        }
        if result.exit_code != Some(0) {
            let output = redact_verification(&format!("{}\n{}", result.stdout, result.stderr));
            let detail = output
                .chars()
                .rev()
                .take(1800)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>();
            return Err(format!("Verification exited {:?}: {detail}", result.exit_code));
        }
        super::git(root, &["add", "-A", "--", "."])?;
        if tree != super::git(root, &["write-tree"])? {
            return Err("Verification changed the reviewed source tree".into());
        }
        Ok(format!("Passed {}", redact_verification(cmd)))
    };
    gates.push(Gate::result(4, verify()));
    Ok(gates)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verify_diagnostics_mask_headers_provider_tokens_and_assignments() {
        let secrets = [
            "Bearer sample-value",
            "Authorization: Basic sample",
            "sk-abc",
            "ghp_abc",
            "github_pat_abc",
            "xoxb-abc",
            "AKIA0123456789ABCDEF",
            "token=sample",
            "CLIENT_SECRET='sample word'",
            "API_KEY=sample",
        ];
        for secret in secrets {
            let text = redact_verification(&format!("before\n{secret}\nafter"));
            assert_eq!(text, "before\n[REDACTED]\nafter", "{secret}");
        }
    }
}
