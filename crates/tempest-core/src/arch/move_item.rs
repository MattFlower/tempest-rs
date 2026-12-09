//! Plan edits from resolved syntax ranges, then publish the complete plan.
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::graph::Graph;
use super::rust_modules::{Module, module_dir};
use super::syntax::SiteKind;

#[derive(Debug, Serialize)]
pub struct MoveReport {
    pub from: String,
    pub to: String,
    pub files_changed: Vec<String>,
    pub dry_run: bool,
}

type Edits = BTreeMap<String, Vec<(Range<usize>, String)>>;

fn relative_path(parent: &Path, to: &Path) -> PathBuf {
    let a: Vec<_> = parent.components().collect();
    let b: Vec<_> = to.components().collect();
    let shared = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut p = PathBuf::new();
    for _ in shared..a.len() {
        p.push("..");
    }
    for c in &b[shared..] {
        p.push(c.as_os_str());
    }
    p
}

fn relative_spec(from: &Path, to: &Path, original: &str) -> String {
    let mut p = relative_path(from.parent().unwrap_or(Path::new("")), to);
    // A leading # names a package import; subsequent ? or # introduces its suffix.
    let split = original
        .char_indices()
        .find(|(i, c)| *i > 0 && matches!(c, '?' | '#'))
        .map_or(original.len(), |(i, _)| i);
    let (specifier, suffix) = original.split_at(split);
    let ext = Path::new(specifier).extension().and_then(|s| s.to_str());
    if super::graph::is_source(to) {
        match ext {
            Some(runtime @ ("js" | "jsx" | "mjs" | "cjs")) => {
                p.set_extension(runtime);
            }
            Some("ts" | "tsx" | "mts" | "cts") => (),
            _ => {
                p.set_extension("");
            }
        }
    }
    let text = p.to_string_lossy();
    let prefix = if text.starts_with("../") { "" } else { "./" };
    format!("{prefix}{text}{suffix}")
}

struct RustMove {
    relocated: BTreeMap<String, Module>,
    cfg_backing: bool,
    owner: String,
    new_owner: String,
    name: String,
}

fn rust_move(graph: &Graph, from: &str, to: &str) -> Result<RustMove, String> {
    let one = |file: &str| match graph.rust.files.get(file).map(Vec::as_slice) {
        Some([one]) => Ok(one.clone()),
        _ => Err(format!("{file} must have one unambiguous Rust module declaration")),
    };
    let old = one(from)?;
    if old.path.is_empty() {
        return Err("Moving a Cargo target root requires changing its manifest".into());
    }
    let owner = graph
        .rust
        .declarations
        .iter()
        .find(|(_, p)| p.as_str() == from)
        .map(|((file, _), _)| file.clone())
        .ok_or("Cannot locate module declaration")?;
    if graph.rust.module_files(&old).is_some_and(|files| files.len() > 1) {
        // Relocate the physical backing only. Its logical name and all the
        // sibling platform implementations still belong to the original mod.
        return Ok(RustMove {
            cfg_backing: true,
            relocated: BTreeMap::new(),
            new_owner: owner.clone(),
            owner,
            name: to.into(),
        });
    }
    let target = Path::new(to);
    let stem = if target.ends_with("mod.rs") {
        target.parent().ok_or("Missing module directory")?
    } else {
        target
    };
    let name = if target.ends_with("mod.rs") { stem.file_name() } else { stem.file_stem() }
        .and_then(|s| s.to_str())
        .ok_or("Missing Rust module name")?;
    if name.is_empty()
        || name.chars().next().is_some_and(|c| c.is_numeric())
        || !name.chars().all(|c| c == '_' || c.is_alphanumeric())
    {
        return Err(format!("{name} is not a Rust module identifier"));
    }
    let parent = stem.parent().unwrap_or(Path::new(""));
    let candidates: Vec<_> = graph
        .rust
        .files
        .iter()
        .flat_map(|(file, modules)| modules.iter().map(move |m| (file, m)))
        .filter(|(f, m)| graph.rust.dirs[&((*f).clone(), (*m).clone())] == parent)
        .collect();
    let local = candidates.iter().any(|(_, m)| m.root == old.root);
    let mut candidates = candidates.into_iter().filter(|(_, m)| !local || m.root == old.root);
    let (new_owner, base) =
        candidates.next().ok_or_else(|| format!("No declared Rust parent module for {to}"))?;
    if candidates.next().is_some() {
        return Err("Ambiguous destination module".into());
    }
    let mut new = base.clone();
    new.path.push(name.into());
    if graph.rust.module_files(&new).is_some_and(|files| files.iter().any(|p| p != from)) {
        return Err("Destination module already exists".into());
    }
    if base.root == old.root && base.path.starts_with(&old.path) {
        return Err("Cannot move a module into its own subtree".into());
    }
    let mut relocated = BTreeMap::new();
    for (file, modules) in &graph.rust.files {
        for m in modules {
            if m.root == old.root
                && let Some(suffix) = m.path.strip_prefix(old.path.as_slice())
            {
                if modules.len() != 1 {
                    return Err(format!("{file} has multiple module paths"));
                }
                let mut target = new.clone();
                target.path.extend_from_slice(suffix);
                relocated.insert(file.clone(), target);
            }
        }
    }
    Ok(RustMove {
        cfg_backing: false,
        relocated,
        owner,
        new_owner: new_owner.clone(),
        name: name.into(),
    })
}

/// Keep children at their original physical locations. A Rust #[path] override
/// also changes where rustc looks for that child's children.
fn keep_children(
    graph: &Graph,
    from: &str,
    to: &str,
    edits: &mut Edits,
    path_override: bool,
) -> Result<(), String> {
    let mut pending = vec![(from, Path::new(to), module_dir(to, path_override))];
    let mut seen = std::collections::BTreeSet::new();
    while let Some((file, physical, dir)) = pending.pop() {
        if !seen.insert(file) {
            return Err(format!("Cyclic or shared Rust module declaration in {file}"));
        }
        for (idx, site) in graph.files[file]
            .facts
            .sites
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == SiteKind::Module)
        {
            let Some(child) = graph.rust.declarations.get(&(file.into(), idx)) else {
                return Err(format!("Unresolved child module in {file}:{}", site.line));
            };
            let mut scope_dir = dir.clone();
            scope_dir.extend(&site.scope);
            let attr_dir = if site.scope.is_empty() {
                physical.parent().unwrap_or(Path::new(""))
            } else {
                &scope_dir
            };
            let base = scope_dir.join(site.leaves[0].names[0].trim_start_matches("r#"));
            let target = Path::new(child);
            let reachable = match &site.path_attr {
                Some(attr) => {
                    super::rust_modules::clean(&attr_dir.join(attr)).as_ref() == Some(child)
                }
                None => base.with_extension("rs") == target || base.join("mod.rs") == target,
            };
            if !reachable {
                let attr = format!(
                    "#[path = {:?}]",
                    relative_path(attr_dir, target).to_str().ok_or("Invalid Rust module path")?
                );
                let start = site.declaration.as_ref().ok_or("Missing module declaration")?.start;
                let (span, text) = match &site.path_attribute_span {
                    Some(span) => (span.clone(), attr),
                    None => (start..start, format!("{attr} ")),
                };
                edits.entry(file.into()).or_default().push((span, text));
            }
            pending.push((
                child.as_str(),
                target,
                module_dir(child, !reachable || site.path_attr.is_some()),
            ));
        }
    }
    Ok(())
}

fn render_leaf(names: &[String], alias: Option<&str>) -> String {
    let path = names.join("::");
    match alias {
        Some(a) => format!("{path} as {a}"),
        None => path,
    }
}

fn rust_edit(
    graph: &Graph,
    from: &str,
    path: &str,
    idx: usize,
    mv: &RustMove,
    src: &str,
    edits: &mut Edits,
) -> Result<(), String> {
    let site = &graph.files[path].facts.sites[idx];
    if site.kind == SiteKind::Module {
        if !graph.rust.declarations.get(&(path.into(), idx)).is_some_and(|p| p == from) {
            return Ok(());
        }
        if !site.scope.is_empty() {
            return Err(
                "Cannot relocate a declaration inside an inline module automatically".into()
            );
        }
        if mv.cfg_backing {
            let parent = Path::new(path).parent().unwrap_or(Path::new(""));
            let attr = format!("#[path = {:?}]", relative_path(parent, Path::new(&mv.name)));
            let offset = site.declaration.as_ref().ok_or("Missing module declaration")?.start;
            let (span, value) = match &site.path_attribute_span {
                Some(span) => (span.clone(), attr),
                None => (offset..offset, format!("{attr} ")),
            };
            edits.entry(path.into()).or_default().push((span, value));
            return Ok(());
        }
        if mv.owner == mv.new_owner {
            edits.entry(path.into()).or_default().push((site.range.clone(), mv.name.clone()));
            if let Some(attr) = &site.path_attribute_span {
                edits.entry(path.into()).or_default().push((attr.clone(), String::new()));
            }
        } else {
            let span = site.declaration.clone().ok_or("Missing module declaration")?;
            let mut decl = src[span.clone()].to_owned();
            decl.replace_range(
                (site.range.start - span.start)..(site.range.end - span.start),
                &mv.name,
            );
            if let Some(offset) = site.private_mod_at
                && graph.targets.iter().any(|((caller, i, _), targets)| {
                    graph.files[caller].facts.sites[*i].kind != SiteKind::Module
                        && !mv.relocated.contains_key(caller)
                        && caller != &mv.new_owner
                        && targets.iter().any(|(target, _)| mv.relocated.contains_key(target))
                })
            {
                if graph.rust.files[&mv.owner][0].root != graph.rust.files[&mv.new_owner][0].root {
                    return Err("Moving this private module across crates would hide it from existing callers".into());
                }
                decl.insert_str(offset - span.start, "pub(crate) ");
            }
            if let Some(attr) = &site.path_attribute_span {
                decl.replace_range(attr.start - span.start..attr.end - span.start, "");
            }
            edits.entry(path.into()).or_default().push((span, String::new()));
            edits
                .entry(mv.new_owner.clone())
                .or_default()
                .push((usize::MAX..usize::MAX, format!("\n{decl}\n")));
        }
        return Ok(());
    }
    let mut leaves = Vec::new();
    let mut changed = false;
    for (j, leaf) in site.leaves.iter().enumerate() {
        let original = render_leaf(&leaf.names, leaf.alias.as_deref());
        let Some(targets) = graph.targets.get(&(path.into(), idx, j)) else {
            leaves.push(original);
            continue;
        };
        if path != from
            && !(mv.relocated.contains_key(path)
                && leaf.names.first().is_some_and(|s| s == "super"))
            && !targets.iter().any(|(f, _)| mv.relocated.contains_key(f))
        {
            leaves.push(original);
            continue;
        }
        // Conditional implementations may resolve to multiple physical files.
        // They share one logical path, so they must render the same replacement.
        if targets.len() != 1
            && !targets.iter().all(|(f, tail)| {
                let (first, first_tail) = targets.first().unwrap();
                tail == first_tail
                    && graph.rust.files.get(f) == graph.rust.files.get(first)
                    && mv.relocated.get(f) == mv.relocated.get(first)
            })
        {
            return Err(format!("Ambiguous Rust import in {path}:{}", site.line));
        }
        let (target, tail) = targets.first().unwrap();
        if path == target && !leaf.names.first().is_some_and(|s| s == "crate") {
            leaves.push(original);
            continue;
        }
        let [caller] = graph.rust.files.get(path).map(Vec::as_slice).unwrap_or_default() else {
            return Err(format!("Ambiguous module for {path}"));
        };
        let caller = mv.relocated.get(path).unwrap_or(caller);
        let target_mod = if let Some(m) = mv.relocated.get(target) {
            m
        } else {
            let [m] = graph.rust.files.get(target).map(Vec::as_slice).unwrap_or_default() else {
                return Err(format!("Ambiguous module for {target}"));
            };
            m
        };
        let mut names =
            graph.rust.prefix(caller, target_mod).ok_or("Cannot express target module path")?;
        names.extend_from_slice(tail);
        let mut alias = leaf.alias.as_deref();
        // A module imported directly keeps its old local binding on rename.
        if site.kind == SiteKind::Use && alias.is_none() && names.last() != leaf.names.last() {
            alias = leaf.names.last().map(String::as_str);
        }
        let rendered = render_leaf(&names, alias);
        changed |= rendered != original;
        leaves.push(rendered);
    }
    if changed {
        if src[site.range.clone()].contains('/') {
            return Err(format!(
                "Rewriting the use would discard a comment in {path}:{}",
                site.line
            ));
        }
        let replacement = if leaves.len() == 1 {
            leaves.pop().unwrap()
        } else {
            format!("{{{}}}", leaves.join(", "))
        };
        edits.entry(path.into()).or_default().push((site.range.clone(), replacement));
    }
    Ok(())
}

fn guarded_path(root: &Path, path: &str) -> Result<PathBuf, String> {
    let rel = Path::new(path);
    if !super::relative(rel) {
        return Err(format!("Expected a workspace-relative path: {path}"));
    }
    let mut absolute = root.to_owned();
    for component in rel.components() {
        absolute.push(component);
        if absolute.is_symlink() {
            return Err(format!("Refusing to move through symlink {}", absolute.display()));
        }
    }
    Ok(absolute)
}

fn staged(
    path: &Path,
    text: &str,
    permissions: fs::Permissions,
) -> std::io::Result<tempfile::NamedTempFile> {
    let mut f = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    f.write_all(text.as_bytes())?;
    f.as_file().set_permissions(permissions)?;
    Ok(f)
}

struct Change {
    path: PathBuf,
    original: String,
    updated: String,
    permissions: fs::Permissions,
}

pub fn move_file_and_rewrite_imports(
    root: &Path,
    from: &str,
    to: &str,
    dry_run: bool,
    cache: Option<&Path>,
) -> Result<MoveReport, String> {
    let normalize = |text: &str| -> Result<String, String> {
        let p = Path::new(text);
        if p.components()
            .any(|c| !matches!(c, std::path::Component::CurDir | std::path::Component::Normal(_)))
        {
            return Err(format!("Expected a workspace-relative path: {text}"));
        }
        let normalized: PathBuf =
            p.components().filter(|c| matches!(c, std::path::Component::Normal(_))).collect();
        if normalized.as_os_str().is_empty() {
            return Err("Empty source or destination path".into());
        }
        Ok(normalized.to_string_lossy().into_owned())
    };
    let (from, to) = (normalize(from)?, normalize(to)?);
    let (from, to) = (from.as_str(), to.as_str());
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let _lock = if dry_run { None } else { Some(super::lock_workspace(&root)?) };
    let old = guarded_path(&root, from)?;
    let dest = guarded_path(&root, to)?;
    if from == to {
        return Err("Source and destination must differ".into());
    }
    if dest.try_exists().map_err(|e| e.to_string())? {
        return Err(format!("Destination exists: {to}"));
    }
    if old.extension() != dest.extension() || !super::graph::is_source(&dest) {
        return Err("A move must preserve the source language and extension".into());
    }
    let graph = Graph::build(&root, cache)?;
    if !graph.files.contains_key(from) {
        return Err(format!("{from} is not a workspace source file"));
    }
    let rust = if old.extension().is_some_and(|s| s == "rs") {
        Some(rust_move(&graph, from, to)?)
    } else if super::scan::package_entry(&root, &graph, from)? {
        return Err(format!("{from} is a package.json entrypoint"));
    } else {
        None
    };
    let mut edits = Edits::new();
    edits.insert(from.into(), Vec::new());
    if let Some(mv) = &rust {
        keep_children(&graph, from, to, &mut edits, mv.cfg_backing)?;
        if old.parent() != dest.parent() && graph.files[from].facts.computed_include {
            return Err(format!("Cannot relocate a computed Rust include in {from}"));
        }
    }
    for (file, source) in &graph.files {
        let original_dir = root.join(file).parent().unwrap().to_owned();
        let is_moving = file == from;
        let new_dir = if is_moving { dest.parent().unwrap() } else { &original_dir };
        for (span, literal) in &source.facts.include_literals {
            let old_target = original_dir.join(literal);
            let incoming = old_target.canonicalize().is_ok_and(|p| p == old);
            if !incoming
                && (!is_moving || old.parent() == dest.parent() || Path::new(literal).is_absolute())
            {
                continue;
            }
            if source.facts.has_parse_errors {
                return Err(format!("Cannot rewrite include in unparsed file {file}"));
            }
            let path = if incoming {
                relative_path(new_dir, &dest)
            } else {
                relative_path(new_dir, &original_dir).join(literal)
            };
            edits.entry(file.clone()).or_default().push((
                span.clone(),
                format!("{:?}", path.to_str().ok_or("Invalid include path")?),
            ));
        }
    }
    let paths: std::collections::BTreeSet<_> = graph
        .edges
        .iter()
        .filter(|e| {
            e.to_file == from
                || rust.as_ref().is_some_and(|mv| mv.relocated.contains_key(&e.to_file))
        })
        .map(|e| &e.from_file)
        .chain(graph.files.get_key_value(from).map(|(p, _)| p))
        .chain(rust.iter().flat_map(|mv| mv.relocated.keys()))
        .collect();
    for path in paths {
        let file = &graph.files[path];
        let src = fs::read_to_string(root.join(path)).map_err(|e| e.to_string())?;
        if crate::arch::digest(src.as_bytes()) != file.hash || file.facts.has_parse_errors {
            return Err(format!("Cannot safely rewrite changed or unparsed file {path}"));
        }
        for (idx, s) in file.facts.sites.iter().enumerate() {
            if let Some(mv) = &rust {
                rust_edit(&graph, from, path, idx, mv, &src, &mut edits)?;
            } else if s.kind == SiteKind::Js {
                let spec = &s.leaves[0].names[0];
                let target = graph
                    .targets
                    .get(&(path.clone(), idx, 0))
                    .and_then(|s| s.first())
                    .map(|p| p.0.as_str());
                if path != from && target != Some(from) {
                    continue;
                }
                let target_path = if target == Some(from) {
                    PathBuf::from(to)
                } else if let Some(p) = target {
                    PathBuf::from(p)
                } else {
                    if !spec.starts_with('.') || old.parent() == dest.parent() {
                        continue;
                    }
                    crate::import_links::resolve_module_path(spec, &old)
                        .and_then(|p| p.strip_prefix(&root).ok().map(Path::to_owned))
                        .ok_or_else(|| {
                            format!("Unresolved relative import {spec} at {path}:{}", s.line)
                        })?
                };
                let importer = if path == from { Path::new(to) } else { Path::new(path) };
                if path == from
                    && target != Some(from)
                    && crate::import_links::resolve_module_path(spec, &dest)
                        == Some(root.join(&target_path))
                {
                    continue;
                }
                let mut new_spec = relative_spec(importer, &target_path, spec);
                let resolves = |spec: &str| {
                    crate::import_links::relative_file_after_move(
                        spec,
                        &root.join(importer),
                        &old,
                        &dest,
                    ) == Some(root.join(&target_path))
                };
                if !resolves(&new_spec) {
                    let (stem, suffix) =
                        new_spec.split_at(new_spec.find(['?', '#']).unwrap_or(new_spec.len()));
                    let ext = target_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .ok_or("Conflicting extensionless import target")?;
                    let explicit = format!("{stem}.{ext}{suffix}");
                    if Path::new(stem)
                        .extension()
                        .is_some_and(|s| matches!(s.to_str(), Some("js" | "jsx" | "mjs" | "cjs")))
                        || !resolves(&explicit)
                    {
                        return Err(format!(
                            "Import {new_spec} does not resolve to {} from {path}",
                            target_path.display()
                        ));
                    }
                    new_spec = explicit;
                }
                let quoted = serde_json::to_string(&new_spec).map_err(|e| e.to_string())?;
                let mut new_spec = quoted[1..quoted.len() - 1].to_owned();
                if src.as_bytes()[s.range.start - 1] == b'\'' {
                    new_spec = new_spec.replace('\'', "\\'");
                }
                edits.entry(path.clone()).or_default().push((s.range.clone(), new_spec));
            }
        }
    }
    let mut changes = Vec::new();
    for (path, mut ranges) in edits {
        let real = guarded_path(&root, &path)?;
        let original = fs::read_to_string(&real).map_err(|e| e.to_string())?;
        if super::digest(original.as_bytes()) != graph.files[&path].hash {
            return Err(format!("{path} changed during planning"));
        }
        let mut updated = original.clone();
        ranges.sort_by_key(|(r, _)| r.start);
        let mut previous = original.len();
        for (mut span, replacement) in ranges.into_iter().rev() {
            if span.start == usize::MAX {
                span = original.len()..original.len();
            }
            if span.end > previous
                || !updated.is_char_boundary(span.start)
                || !updated.is_char_boundary(span.end)
            {
                return Err(format!("Overlapping edits in {path}"));
            }
            previous = span.start;
            updated.replace_range(span, &replacement);
        }
        if original != updated
            && super::syntax::parse(
                real.extension().and_then(|s| s.to_str()).unwrap_or(""),
                &updated,
            )?
            .has_parse_errors
        {
            return Err(format!("The planned edits would leave invalid syntax in {path}"));
        }
        if path != from && original == updated {
            continue;
        }
        let permissions = fs::metadata(&real).map_err(|e| e.to_string())?.permissions();
        changes.push(Change { path: real, original, updated, permissions });
    }
    let mut files_changed: Vec<_> = changes
        .iter()
        .map(|c| c.path.strip_prefix(&root).unwrap().to_string_lossy().into_owned())
        .collect();
    files_changed.push(to.into());
    files_changed.sort();
    if !dry_run {
        publish(&changes, &old, &dest)?;
    }
    Ok(MoveReport { from: from.into(), to: to.into(), files_changed, dry_run })
}

fn publish(changes: &[Change], old: &Path, dest: &Path) -> Result<(), String> {
    let source = changes.iter().find(|c| c.path == old).ok_or("Missing move source")?;
    let apply = || -> std::io::Result<()> {
        fs::create_dir_all(dest.parent().unwrap())?;
        let new = staged(dest, &source.updated, source.permissions.clone())?;
        let mut pending = Vec::new();
        for c in changes {
            if fs::read(&c.path)? != c.original.as_bytes() {
                return Err(std::io::Error::other(format!(
                    "{} changed during move",
                    c.path.display()
                )));
            }
            if c.path != old {
                pending.push((
                    c,
                    staged(&c.path, &c.updated, c.permissions.clone())?,
                    staged(&c.path, &c.original, c.permissions.clone())?,
                ));
            }
        }
        new.persist_noclobber(dest)?;
        let mut undo = Vec::new();
        let result = (|| -> std::io::Result<()> {
            for (c, temp, backup) in pending {
                if fs::read(&c.path)? != c.original.as_bytes() {
                    return Err(std::io::Error::other("Importer changed during move"));
                }
                temp.persist(&c.path)?;
                undo.push((c, backup));
            }
            if fs::read(old)? != source.original.as_bytes() {
                return Err(std::io::Error::other("Source changed during move"));
            }
            fs::remove_file(old)
        })();
        if result.is_err() {
            for (c, backup) in undo.into_iter().rev() {
                if fs::read(&c.path)? == c.updated.as_bytes() {
                    backup.persist(&c.path)?;
                }
            }
            if fs::read(dest)? == source.updated.as_bytes() {
                fs::remove_file(dest)?;
            }
        }
        result
    };
    apply().map_err(|e| format!("Moving {}: {e}", old.display()))
}
