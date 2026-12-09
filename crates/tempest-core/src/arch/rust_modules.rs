//! Resolve Rust paths from Cargo target roots, following external mod declarations.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::graph::SourceFile;
use super::syntax::{Site, SiteKind};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct Module {
    pub root: String,
    pub path: Vec<String>,
}

#[derive(Default)]
pub(crate) struct RustModules {
    pub files: BTreeMap<String, Vec<Module>>,
    pub package_dirs: BTreeSet<PathBuf>,
    paths: BTreeMap<Module, BTreeSet<String>>,
    pub dirs: BTreeMap<(String, Module), PathBuf>,
    aliases: BTreeMap<String, BTreeMap<String, String>>,
    pub declarations: BTreeMap<(String, usize), String>,
}

pub(crate) fn clean(path: &Path) -> Option<String> {
    let mut buf = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(s) => buf.push(s),
            Component::CurDir => (),
            Component::ParentDir if buf.pop() => (),
            _ => return None,
        }
    }
    buf.to_str().map(str::to_owned)
}

pub(crate) fn module_dir(file: &str, is_root: bool) -> PathBuf {
    let file = Path::new(file);
    if is_root || file.file_name().is_some_and(|s| s == "mod.rs") {
        file.parent().unwrap_or(Path::new("")).to_owned()
    } else {
        file.with_extension("")
    }
}

fn child_file(
    file: &str,
    module_dir: &Path,
    site: &Site,
    files: &BTreeMap<String, SourceFile>,
) -> Option<String> {
    let mut dir = module_dir.to_owned();
    dir.extend(&site.scope);
    if let Some(attr) = &site.path_attr {
        if site.scope.is_empty() {
            dir = Path::new(file).parent()?.to_owned();
        }
        return clean(&dir.join(attr)).filter(|p| files.contains_key(p));
    }
    let name = site.leaves[0].names[0].trim_start_matches("r#");
    let base = dir.join(name);
    [base.with_extension("rs"), base.join("mod.rs")]
        .iter()
        .filter_map(|p| clean(p))
        .find(|p| files.contains_key(p))
}

impl RustModules {
    pub fn build(
        root: &Path,
        manifests: &[String],
        files: &BTreeMap<String, SourceFile>,
    ) -> Result<Self, String> {
        let mut index = Self::default();
        let mut roots = BTreeSet::new();
        let mut packages = Vec::new();
        let mut workspace_deps = BTreeMap::new();
        for manifest in manifests {
            let text =
                fs::read_to_string(root.join(manifest)).map_err(|e| format!("{manifest}: {e}"))?;
            let value: toml::Value =
                toml::from_str(&text).map_err(|e| format!("{manifest}: {e}"))?;
            if let Some(deps) = value
                .get("workspace")
                .and_then(|w| w.get("dependencies"))
                .and_then(|v| v.as_table())
            {
                for (key, dep) in deps {
                    workspace_deps.insert(key.clone(), dep.clone());
                }
            }
            let Some(pkg) =
                value.get("package").and_then(|p| p.get("name")).and_then(|v| v.as_str())
            else {
                continue;
            };
            let pkg = pkg.to_owned();
            packages.push((manifest, pkg, value));
        }
        let mut lib_by_package = BTreeMap::new();
        for (manifest, pkg, value) in &packages {
            let dir = Path::new(manifest).parent().unwrap_or(Path::new(""));
            let lib = value.get("lib");
            let name = lib
                .and_then(|l| l.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or(pkg)
                .replace('-', "_");
            let file = dir.join(
                lib.and_then(|l| l.get("path")).and_then(|v| v.as_str()).unwrap_or("src/lib.rs"),
            );
            if let Some(file) = clean(&file).filter(|p| files.contains_key(p)) {
                lib_by_package.insert(pkg.clone(), (name, file));
            }
        }
        for (manifest, pkg, value) in packages {
            let dir = Path::new(manifest).parent().unwrap_or(Path::new(""));
            index.package_dirs.insert(dir.to_owned());
            let mut targets = BTreeSet::new();
            if let Some((_, lib)) = lib_by_package.get(&pkg) {
                targets.insert(lib.clone());
            }
            let automatic =
                |key: &str| value["package"].get(key).and_then(|v| v.as_bool()) != Some(false);
            let named_target = |kind: &str, name: &str| {
                value.get(kind).and_then(|v| v.as_array()).into_iter().flatten().any(|target| {
                    target.get("path").is_none()
                        && target.get("name").and_then(|v| v.as_str()) == Some(name)
                })
            };
            if automatic("autobins") || named_target("bin", &pkg) {
                targets.insert(dir.join("src/main.rs").to_string_lossy().into_owned());
            }
            let build = value.get("package").and_then(|p| p.get("build"));
            if build.and_then(|v| v.as_bool()) != Some(false) {
                let path = build.and_then(|v| v.as_str()).unwrap_or("build.rs");
                if let Some(p) = clean(&dir.join(path)) {
                    targets.insert(p);
                }
            }
            for kind in ["bin", "test", "example", "bench"] {
                for target in value.get(kind).and_then(|v| v.as_array()).into_iter().flatten() {
                    if let Some(p) = target.get("path").and_then(|v| v.as_str())
                        && let Some(file) = clean(&dir.join(p))
                    {
                        targets.insert(file);
                    }
                }
            }
            for p in files.keys().filter_map(|file| Path::new(file).strip_prefix(dir).ok()) {
                for (sub, key, kind) in [
                    ("src/bin", "autobins", "bin"),
                    ("tests", "autotests", "test"),
                    ("examples", "autoexamples", "example"),
                    ("benches", "autobenches", "bench"),
                ] {
                    if let Ok(relative) = p.strip_prefix(sub)
                        && (relative.components().count() == 1
                            || (relative.components().count() == 2
                                && relative.ends_with("main.rs")))
                        && p.extension().is_some_and(|ext| ext == "rs")
                        && (automatic(key)
                            || relative
                                .iter()
                                .next()
                                .and_then(|c| Path::new(c).file_stem())
                                .and_then(|c| c.to_str())
                                .is_some_and(|n| named_target(kind, n)))
                    {
                        targets.insert(dir.join(p).to_string_lossy().into_owned());
                    }
                }
            }
            let mut deps = BTreeMap::new();
            let tables = std::iter::once(&value).chain(
                value.get("target").and_then(|v| v.as_table()).into_iter().flat_map(|t| t.values()),
            );
            for table in tables {
                for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    for (name, dep) in
                        table.get(key).and_then(|v| v.as_table()).into_iter().flatten()
                    {
                        let dep = if dep.get("workspace").and_then(|v| v.as_bool()) == Some(true) {
                            workspace_deps.get(name).unwrap_or(dep)
                        } else {
                            dep
                        };
                        let package = dep.get("package").and_then(|p| p.as_str()).unwrap_or(name);
                        if let Some((target_name, lib)) = lib_by_package.get(package) {
                            let alias = if dep.get("package").is_some() {
                                name.replace('-', "_")
                            } else {
                                target_name.clone()
                            };
                            deps.insert(alias, lib.clone());
                        }
                    }
                }
            }
            if let Some((name, lib)) = lib_by_package.get(&pkg) {
                deps.insert(name.clone(), lib.clone());
            }
            for target in targets.into_iter().filter(|p| files.contains_key(p)) {
                index.aliases.insert(target.clone(), deps.clone());
                roots.insert(target);
            }
        }
        if manifests.is_empty() {
            roots.extend(
                files
                    .keys()
                    .filter(|p| p.ends_with("/lib.rs") || *p == "lib.rs" || *p == "main.rs")
                    .cloned(),
            );
        }
        for target in roots {
            let mut pending = vec![(
                target.clone(),
                Module { root: target, path: Vec::new() },
                true,
                BTreeSet::new(),
            )];
            while let Some((file, module, path_override, mut ancestors)) = pending.pop() {
                if !ancestors.insert(file.clone())
                    || index.paths.get(&module).is_some_and(|files| files.contains(&file))
                {
                    continue;
                }
                let dir = module_dir(&file, path_override);
                index.dirs.insert((file.clone(), module.clone()), dir.clone());
                index.paths.entry(module.clone()).or_default().insert(file.clone());
                index.files.entry(file.clone()).or_default().push(module.clone());
                for (i, s) in files[&file]
                    .facts
                    .sites
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.kind == SiteKind::Module)
                {
                    if let Some(child) = child_file(&file, &dir, s, files) {
                        let mut path = module.path.clone();
                        path.extend(s.scope.iter().cloned());
                        path.push(s.leaves[0].names[0].clone());
                        index.declarations.insert((file.clone(), i), child.clone());
                        pending.push((
                            child,
                            Module { root: module.root.clone(), path },
                            s.path_attr.is_some(),
                            ancestors.clone(),
                        ));
                    }
                }
            }
        }
        Ok(index)
    }

    /// The longest module prefix and its remaining inline-module or item path.
    pub fn resolve(
        &self,
        module: &Module,
        scope: &[String],
        names: &[String],
        _kind: SiteKind,
    ) -> Option<(&BTreeSet<String>, Vec<String>)> {
        let mut absolute = module.clone();
        absolute.path.extend(scope.iter().cloned());
        let mut rest = names;
        match rest.first()?.as_str() {
            "crate" => {
                absolute.path.clear();
                rest = &rest[1..];
            }
            "self" => {
                rest = &rest[1..];
            }
            "super" => {
                while rest.first().is_some_and(|s| s == "super") {
                    absolute.path.pop()?;
                    rest = &rest[1..];
                }
            }
            name => {
                let mut child = absolute.clone();
                child.path.push(name.into());
                if !self.paths.contains_key(&child) {
                    let root = self.aliases.get(&module.root)?.get(name)?;
                    absolute = Module { root: root.clone(), path: Vec::new() };
                    rest = &rest[1..];
                }
            }
        }
        let mut suffix = Vec::new();
        absolute.path.extend_from_slice(rest);
        loop {
            if let Some(file) = self.paths.get(&absolute) {
                suffix.reverse();
                return Some((file, suffix));
            }
            suffix.push(absolute.path.pop()?);
        }
    }

    pub fn prefix(&self, from: &Module, target: &Module) -> Option<Vec<String>> {
        let name = if from.root == target.root {
            "crate".to_owned()
        } else {
            self.aliases
                .get(&from.root)
                .and_then(|deps| deps.iter().find(|(_, v)| *v == &target.root))
                .map(|(n, _)| n.clone())?
        };
        Some(std::iter::once(name).chain(target.path.clone()).collect())
    }

    pub fn module_files(&self, module: &Module) -> Option<&BTreeSet<String>> {
        self.paths.get(module)
    }
}
