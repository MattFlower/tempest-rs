//! Import links for TypeScript and JavaScript files: finding import
//! specifiers in source text and resolving them to files on disk.
//!
//! Ported from tempest2's `components/editor/import-link-provider.ts` and
//! `src/bun/editor/file-service.ts` (`resolveModulePath`), without a Bun
//! runtime.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::files::infer_language;

/// Extensions tried when an import omits its extension, in Node/Bun order.
const EXTENSIONS: &[&str] =
    &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".d.ts"];

/// Guard against cyclic `package.json` entries, symlinks or `#` imports.
const MAX_RESOLVE_DEPTH: usize = 16;

/// An import specifier found on a single line of source text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineImport {
    pub specifier: String,
    /// Byte range of the specifier inside its quotes, relative to the line.
    pub start_byte: usize,
    pub end_byte: usize,
    /// 0-based Unicode character columns of the specifier inside its quotes.
    pub start_char: u32,
    pub end_char: u32,
}

/// An import specifier found at a document offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentImport {
    pub specifier: String,
    /// 0-based line number.
    pub line: u32,
    /// 0-based Unicode character columns of the specifier inside its quotes.
    pub start_char: u32,
    pub end_char: u32,
    /// Byte range of the specifier inside its quotes, in the full document.
    pub start_byte: usize,
    pub end_byte: usize,
}

/// Whether import links apply to the file at `path`.
pub fn supports_import_links(path: &str) -> bool {
    if matches!(infer_language(path), "typescript" | "javascript") {
        return true;
    }
    let ext = Path::new(path).extension().and_then(|ext| ext.to_str());
    ext.is_some_and(|ext| ext.eq_ignore_ascii_case("mts") || ext.eq_ignore_ascii_case("cts"))
}

fn import_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            // import ... from "specifier" / export ... from "specifier"
            r#"\bfrom\s+(?:"([^"]+)"|'([^']+)')"#,
            // require("specifier")
            r#"\brequire\(\s*(?:"([^"]+)"|'([^']+)')\s*\)"#,
            // import("specifier") — dynamic import
            r#"\bimport\(\s*(?:"([^"]+)"|'([^']+)')\s*\)"#,
            // import "specifier" — side-effect import
            r#"\bimport\s+(?:"([^"]+)"|'([^']+)')"#,
        ]
        .into_iter()
        .map(|pattern| Regex::new(pattern).expect("import pattern is valid regex"))
        .collect()
    })
}

/// Find every import specifier on a single line of TypeScript or JavaScript,
/// ordered by column.
pub fn find_imports_in_line(line: &str) -> Vec<LineImport> {
    let mut found = Vec::new();
    for regex in import_patterns() {
        for captures in regex.captures_iter(line) {
            let Some(group) = captures.get(1).or_else(|| captures.get(2)) else {
                continue;
            };
            let specifier = group.as_str();
            if specifier.is_empty() {
                continue;
            }
            let start_byte = group.start();
            let end_byte = group.end();
            let start_char = line[..start_byte].chars().count() as u32;
            let end_char = start_char + specifier.chars().count() as u32;
            found.push(LineImport {
                specifier: specifier.to_owned(),
                start_byte,
                end_byte,
                start_char,
                end_char,
            });
        }
    }
    found.sort_by_key(|item| (item.start_byte, item.end_byte));
    found.dedup_by_key(|item| (item.start_byte, item.end_byte));
    found
}

/// Find the import specifier covering `rel_byte` on a single already-sliced line,
/// avoiding whole-buffer copies on the UI thread.
pub fn import_in_line_at_byte(
    line_text: &str,
    line_number: u32,
    line_start_byte: usize,
    rel_byte: usize,
) -> Option<DocumentImport> {
    let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
    let mut rel = rel_byte.min(line_text.len());
    while rel > 0 && !line_text.is_char_boundary(rel) {
        rel -= 1;
    }
    find_imports_in_line(line_text)
        .into_iter()
        .find(|item| rel >= item.start_byte && rel <= item.end_byte)
        .map(|item| DocumentImport {
            specifier: item.specifier,
            line: line_number,
            start_char: item.start_char,
            end_char: item.end_char,
            start_byte: line_start_byte + item.start_byte,
            end_byte: line_start_byte + item.end_byte,
        })
}

/// Find the import specifier covering `byte_offset` in `text`, if any.
pub fn import_at_offset(text: &str, byte_offset: usize) -> Option<DocumentImport> {
    let mut offset = byte_offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let line_end = text[line_start..].find('\n').map_or(text.len(), |rel| line_start + rel);
    let line_number = before.matches('\n').count() as u32;
    import_in_line_at_byte(
        &text[line_start..line_end],
        line_number,
        line_start,
        offset - line_start,
    )
}

/// Resolve a TypeScript/JavaScript import specifier written in `from_file`
/// to an existing file path on disk.
///
/// Handles relative paths, extensionless imports, TypeScript ESM `.js` -> `.ts`
/// remapping, directory `index.*` and `package.json` entry points,
/// `tsconfig.json`/`jsconfig.json` `paths`, `baseUrl` and `extends`,
/// `package.json` `#` subpath imports, and `node_modules` packages (including
/// encapsulated `exports` and `@types`).
pub fn resolve_module_path(specifier: &str, from_file: &Path) -> Option<PathBuf> {
    let from_dir = from_file.parent()?;
    let mut visited = HashSet::new();
    resolve_from_dir(specifier, from_dir, 0, &mut visited)
}

fn resolve_from_dir(
    specifier: &str,
    from_dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    if depth >= MAX_RESOLVE_DEPTH {
        return None;
    }
    let specifier = specifier.trim();
    if specifier.is_empty() || is_builtin_or_url(specifier) {
        return None;
    }

    // Relative specifier: ./foo, ../foo, ., ..
    if is_relative(specifier) {
        let target = normalize_path(&from_dir.join(specifier));
        return resolve_file_or_dir_with_query(&target, depth + 1, visited);
    }

    // Absolute file path: /foo/bar
    if specifier.starts_with('/') {
        let target = normalize_path(Path::new(specifier));
        return resolve_file_or_dir_with_query(&target, depth + 1, visited);
    }

    // Package private imports: #foo
    if specifier.starts_with('#')
        && let Some(resolved) = resolve_package_imports(specifier, from_dir, depth + 1, visited)
    {
        return Some(resolved);
    }

    // tsconfig.json / jsconfig.json paths & baseUrl
    if let Some(resolved) = resolve_via_tsconfig(specifier, from_dir, depth + 1, visited) {
        return Some(resolved);
    }

    // node_modules bare specifier (including scoped packages and subpaths)
    resolve_in_node_modules(specifier, from_dir, depth + 1, visited)
}

fn is_relative(specifier: &str) -> bool {
    specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../")
}

fn is_builtin_or_url(specifier: &str) -> bool {
    specifier == "bun"
        || specifier.starts_with("node:")
        || specifier.starts_with("bun:")
        || specifier.starts_with("http://")
        || specifier.starts_with("https://")
        || specifier.starts_with("data:")
        || specifier.starts_with("file://")
}

/// Normalize `.` and `..` lexically without resolving symlinks, keeping the
/// worktree's path prefix consistent with open editor tabs.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Stable directory identity for cycle detection (follows symlinks when possible).
fn dir_identity(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| normalize_path(dir))
}

fn resolve_file_or_dir_with_query(
    candidate: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    if let Some(found) = resolve_file_or_dir(candidate, depth, visited) {
        return Some(found);
    }
    // Strip Vite/bundler query or hash suffix (e.g. `./foo.css?raw`) if exact match failed.
    let text = candidate.to_str()?;
    let stripped = text.split(['?', '#']).next()?;
    if stripped.len() < text.len() {
        return resolve_file_or_dir(Path::new(stripped), depth, visited);
    }
    None
}

fn resolve_file_or_dir(
    candidate: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    if depth >= MAX_RESOLVE_DEPTH {
        return None;
    }
    if let Some(file) = resolve_file(candidate, Path::is_file) {
        return Some(file);
    }
    if candidate.is_dir() {
        return resolve_directory(candidate, depth + 1, visited);
    }
    None
}

/// Resolve a generated relative specifier against the file layout a planned
/// move would produce, using the same extension precedence as the editor.
pub(crate) fn relative_file_after_move(
    spec: &str,
    importer: &Path,
    old: &Path,
    new: &Path,
) -> Option<PathBuf> {
    let dir = importer.parent()?;
    let resolve = |spec: &str| {
        let path = normalize_path(&dir.join(spec));
        resolve_file(&path, |p| p == new || (p != old && p.is_file())).or_else(|| {
            path.is_dir().then(|| resolve_directory(&path, 1, &mut HashSet::new())).flatten()
        })
    };
    resolve(spec).or_else(|| spec.find(['?', '#']).and_then(|end| resolve(&spec[..end])))
}

fn resolve_file(candidate: &Path, is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    if is_file(candidate) {
        return Some(normalize_path(candidate));
    }
    // TypeScript ESM imports often write `.js`/`.jsx`/`.mjs`/`.cjs` for `.ts` sources.
    if let Some(remapped) = remap_ts_esm_extension(candidate, &is_file) {
        return Some(remapped);
    }
    // Try appending each known extension (push onto OsString so `./foo.bar` -> `./foo.bar.ts`).
    for ext in EXTENSIONS {
        let mut with_ext = OsString::from(candidate.as_os_str());
        with_ext.push(ext);
        let path = PathBuf::from(with_ext);
        if is_file(&path) {
            return Some(normalize_path(&path));
        }
    }
    None
}

fn remap_ts_esm_extension(candidate: &Path, is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let text = candidate.to_str()?;
    let replacements: &[(&str, &[&str])] = &[
        (".js", &[".ts", ".tsx", ".d.ts"]),
        (".jsx", &[".tsx", ".ts", ".d.ts"]),
        (".mjs", &[".mts", ".d.mts"]),
        (".cjs", &[".cts", ".d.cts"]),
    ];
    for (suffix, targets) in replacements {
        if let Some(stem) = text.strip_suffix(suffix) {
            for target in *targets {
                let path = PathBuf::from(format!("{stem}{target}"));
                if is_file(&path) {
                    return Some(normalize_path(&path));
                }
            }
        }
    }
    None
}

fn resolve_directory(dir: &Path, depth: usize, visited: &mut HashSet<PathBuf>) -> Option<PathBuf> {
    if depth >= MAX_RESOLVE_DEPTH {
        return None;
    }
    let identity = dir_identity(dir);
    let pkg_json = dir.join("package.json");
    if pkg_json.is_file() && visited.insert(identity.clone()) {
        let entry = resolve_package_entry(dir, &pkg_json, None, depth + 1, visited);
        visited.remove(&identity);
        match entry {
            PackageEntryResult::Found(found) => return Some(found),
            PackageEntryResult::ExportsDenied => return None,
            PackageEntryResult::NotFound => {}
        }
    }
    for ext in EXTENSIONS {
        let index = dir.join(format!("index{ext}"));
        if index.is_file() {
            return Some(normalize_path(&index));
        }
    }
    None
}

// --- tsconfig.json / jsconfig.json ---

type PathMappings = Vec<(String, Vec<String>)>;

struct TsConfig {
    paths_base_dir: PathBuf,
    base_url: Option<PathBuf>,
    paths: PathMappings,
}

fn resolve_via_tsconfig(
    specifier: &str,
    from_dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    let config_path = find_nearest_file(from_dir, &["tsconfig.json", "jsconfig.json"])?;
    let config = load_tsconfig(&config_path, 0)?;

    let paths_root = config.base_url.as_deref().unwrap_or(&config.paths_base_dir);
    for (pattern, targets) in &config.paths {
        if let Some(matched) = match_wildcard(pattern, specifier) {
            for target in targets {
                let substituted = substitute_wildcard(target, matched);
                let candidate = normalize_path(&paths_root.join(substituted));
                if let Some(resolved) =
                    resolve_file_or_dir_with_query(&candidate, depth + 1, visited)
                {
                    return Some(resolved);
                }
            }
        }
    }

    if let Some(base_url) = &config.base_url {
        let candidate = normalize_path(&base_url.join(specifier));
        if let Some(resolved) = resolve_file_or_dir_with_query(&candidate, depth + 1, visited) {
            return Some(resolved);
        }
    }

    None
}

fn load_tsconfig(path: &Path, depth: usize) -> Option<TsConfig> {
    if depth > 8 {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let stripped = strip_jsonc(&raw);
    let json: Value = serde_json::from_str(&stripped).ok()?;
    let dir = path.parent()?.to_path_buf();

    // TypeScript supports both `"extends": "..."` and `"extends": ["...", "..."]`
    // where later entries override earlier ones.
    let mut inherited_base_url: Option<PathBuf> = None;
    let mut inherited_paths: Option<(PathBuf, PathMappings)> = None;
    let extends_list: Vec<&str> = match json.get("extends") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    for parent in extends_list {
        if let Some(parent_path) = resolve_extends_path(&dir, parent)
            && let Some(parent_cfg) = load_tsconfig(&parent_path, depth + 1)
        {
            if parent_cfg.base_url.is_some() {
                inherited_base_url = parent_cfg.base_url;
            }
            if !parent_cfg.paths.is_empty() {
                inherited_paths = Some((parent_cfg.paths_base_dir, parent_cfg.paths));
            }
        }
    }

    let compiler_options = json.get("compilerOptions").and_then(Value::as_object);

    let base_url = compiler_options
        .and_then(|opts| opts.get("baseUrl"))
        .and_then(Value::as_str)
        .map(|rel| normalize_path(&dir.join(rel)))
        .or(inherited_base_url);

    let (paths_base_dir, paths) = if let Some(map) =
        compiler_options.and_then(|opts| opts.get("paths")).and_then(Value::as_object)
    {
        let mut entries = Vec::new();
        for (pattern, value) in map {
            let Some(targets) = value.as_array() else {
                continue;
            };
            let target_strings: Vec<String> =
                targets.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            if !target_strings.is_empty() {
                entries.push((pattern.clone(), target_strings));
            }
        }
        // TypeScript precedence: exact matches first, then longest prefix before `*`.
        entries.sort_by(|(a, _), (b, _)| {
            let a_prefix = a.find('*');
            let b_prefix = b.find('*');
            b_prefix
                .is_none()
                .cmp(&a_prefix.is_none())
                .then_with(|| b_prefix.unwrap_or(b.len()).cmp(&a_prefix.unwrap_or(a.len())))
                .then_with(|| b.len().cmp(&a.len()))
                .then_with(|| a.cmp(b))
        });
        (dir, entries)
    } else if let Some((parent_dir, parent_paths)) = inherited_paths {
        (parent_dir, parent_paths)
    } else {
        (dir, Vec::new())
    };

    Some(TsConfig { paths_base_dir, base_url, paths })
}

fn resolve_extends_path(dir: &Path, extends: &str) -> Option<PathBuf> {
    if is_relative(extends) || extends.starts_with('/') {
        let joined =
            if extends.starts_with('/') { PathBuf::from(extends) } else { dir.join(extends) };
        return resolve_tsconfig_file(&joined);
    }
    // Package-based `extends` (e.g. `@tsconfig/node20/tsconfig.json` or `pkg/base`).
    let (pkg_name, subpath) = split_package_specifier(extends)?;
    for ancestor in dir.ancestors() {
        let pkg_dir = ancestor.join("node_modules").join(pkg_name);
        if !pkg_dir.is_dir() {
            continue;
        }
        if let Some(sub) = subpath {
            if let Some(found) = resolve_tsconfig_file(&pkg_dir.join(sub)) {
                return Some(found);
            }
        } else {
            let pkg_json = pkg_dir.join("package.json");
            if pkg_json.is_file()
                && let Ok(raw) = std::fs::read_to_string(&pkg_json)
                && let Ok(json) = serde_json::from_str::<Value>(&raw)
                && let Some(main) = json.get("main").and_then(Value::as_str)
                && let Some(found) = resolve_tsconfig_file(&pkg_dir.join(main))
            {
                return Some(found);
            }
            if let Some(found) = resolve_tsconfig_file(&pkg_dir.join("tsconfig.json")) {
                return Some(found);
            }
        }
    }
    None
}

fn resolve_tsconfig_file(candidate: &Path) -> Option<PathBuf> {
    if candidate.is_file() {
        return Some(normalize_path(candidate));
    }
    let mut with_json = OsString::from(candidate.as_os_str());
    with_json.push(".json");
    let with_json = PathBuf::from(with_json);
    if with_json.is_file() {
        return Some(normalize_path(&with_json));
    }
    let nested = candidate.join("tsconfig.json");
    if nested.is_file() {
        return Some(normalize_path(&nested));
    }
    None
}

/// Strip `//` line comments, `/* ... */` block comments, and trailing commas
/// from JSONC (such as `tsconfig.json`), while preserving string literals.
fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        if in_string {
            let b = bytes[i];
            no_comments.push(b);
            i += 1;
            if b == b'\\' && i < bytes.len() {
                no_comments.push(bytes[i]);
                i += 1;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            no_comments.push(b'"');
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            no_comments.push(bytes[i]);
            i += 1;
        }
    }

    // Remove trailing commas before `}` or `]`.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            j += 1;
            if b == b'\\' && j < no_comments.len() {
                out.push(no_comments[j]);
                j += 1;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
        } else if b == b',' {
            let mut look = j + 1;
            while look < no_comments.len() && no_comments[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < no_comments.len() && matches!(no_comments[look], b'}' | b']') {
                j += 1;
            } else {
                out.push(b);
                j += 1;
            }
        } else {
            out.push(b);
            j += 1;
        }
    }

    String::from_utf8(out).unwrap_or_default()
}

// --- package.json `#` imports & `node_modules` ---

enum PackageEntryResult {
    Found(PathBuf),
    /// `package.json` defines an `"exports"` map that does not export the
    /// requested subpath; Node/Bun encapsulation forbids physical fallback.
    ExportsDenied,
    NotFound,
}

fn resolve_package_imports(
    specifier: &str,
    from_dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    if depth >= MAX_RESOLVE_DEPTH {
        return None;
    }
    let pkg_json = find_nearest_file(from_dir, &["package.json"])?;
    let pkg_dir = pkg_json.parent()?;
    let json: Value = serde_json::from_str(&std::fs::read_to_string(&pkg_json).ok()?).ok()?;
    let imports = json.get("imports")?.as_object()?;
    resolve_map_entry(pkg_dir, imports, specifier, true, depth + 1, visited)
}

fn resolve_in_node_modules(
    specifier: &str,
    from_dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    if depth >= MAX_RESOLVE_DEPTH {
        return None;
    }
    let (pkg_name, subpath) = split_package_specifier(specifier)?;

    for ancestor in from_dir.ancestors() {
        let nm = ancestor.join("node_modules");
        if !nm.is_dir() {
            continue;
        }
        let pkg_dir = nm.join(pkg_name);
        if pkg_dir.is_dir() {
            let identity = dir_identity(&pkg_dir);
            let pkg_json = pkg_dir.join("package.json");
            if pkg_json.is_file() && visited.insert(identity.clone()) {
                let outcome =
                    resolve_package_entry(&pkg_dir, &pkg_json, subpath, depth + 1, visited);
                visited.remove(&identity);
                match outcome {
                    PackageEntryResult::Found(found) => return Some(found),
                    PackageEntryResult::ExportsDenied => return None,
                    PackageEntryResult::NotFound => {}
                }
            }
            if let Some(sub) = subpath {
                let candidate = normalize_path(&pkg_dir.join(sub));
                if let Some(found) = resolve_file_or_dir_with_query(&candidate, depth + 1, visited)
                {
                    return Some(found);
                }
            } else if let Some(found) = resolve_directory(&pkg_dir, depth + 1, visited) {
                return Some(found);
            }
        }
    }

    // Fallback: `@types/<pkg>` when the runtime package isn't installed or has no entry.
    if subpath.is_none() {
        let types_pkg = if let Some(scoped) = pkg_name.strip_prefix('@') {
            scoped.replace('/', "__")
        } else {
            pkg_name.to_owned()
        };
        for ancestor in from_dir.ancestors() {
            let types_dir = ancestor.join("node_modules").join("@types").join(&types_pkg);
            if types_dir.is_dir()
                && let Some(found) = resolve_directory(&types_dir, depth + 1, visited)
            {
                return Some(found);
            }
        }
    }

    None
}

fn split_package_specifier(specifier: &str) -> Option<(&str, Option<&str>)> {
    if specifier.starts_with('@') {
        let first_slash = specifier.find('/')?;
        let rest = &specifier[first_slash + 1..];
        if rest.is_empty() {
            return None;
        }
        match rest.find('/') {
            Some(second) => {
                let split = first_slash + 1 + second;
                let sub = &specifier[split + 1..];
                Some((&specifier[..split], (!sub.is_empty()).then_some(sub)))
            }
            None => Some((specifier, None)),
        }
    } else {
        match specifier.find('/') {
            Some(slash) => {
                let sub = &specifier[slash + 1..];
                Some((&specifier[..slash], (!sub.is_empty()).then_some(sub)))
            }
            None => Some((specifier, None)),
        }
    }
}

fn resolve_package_entry(
    pkg_dir: &Path,
    pkg_json: &Path,
    subpath: Option<&str>,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> PackageEntryResult {
    if depth >= MAX_RESOLVE_DEPTH {
        return PackageEntryResult::NotFound;
    }
    let Ok(raw) = std::fs::read_to_string(pkg_json) else {
        return PackageEntryResult::NotFound;
    };
    let Ok(json) = serde_json::from_str::<Value>(&raw) else {
        return PackageEntryResult::NotFound;
    };

    // 1. Check `exports` map if present. Once `exports` exists, it is
    //    authoritative (encapsulation): an unmatched subpath must not fall
    //    back to physical files or `main`.
    if let Some(exports) = json.get("exports") {
        let key = match subpath {
            None => ".".to_owned(),
            Some(sub) => format!("./{sub}"),
        };
        return match resolve_exports_value(pkg_dir, exports, &key, depth + 1, visited) {
            Some(found) => PackageEntryResult::Found(found),
            None => PackageEntryResult::ExportsDenied,
        };
    }

    // 2. For the package root, check `source` / `module` / `main` / `types` / `typings`.
    if subpath.is_none() {
        for field in ["source", "module", "main", "types", "typings"] {
            if let Some(rel) = json.get(field).and_then(Value::as_str) {
                let candidate = normalize_path(&pkg_dir.join(rel));
                if let Some(found) = resolve_file_or_dir(&candidate, depth + 1, visited) {
                    return PackageEntryResult::Found(found);
                }
            }
        }
    }

    PackageEntryResult::NotFound
}

fn resolve_exports_value(
    pkg_dir: &Path,
    exports: &Value,
    key: &str,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    match exports {
        Value::String(target) if key == "." => {
            resolve_file_or_dir(&normalize_path(&pkg_dir.join(target)), depth + 1, visited)
        }
        Value::Array(items) if key == "." => items
            .iter()
            .find_map(|item| resolve_exports_value(pkg_dir, item, key, depth + 1, visited)),
        Value::Object(map) => {
            let has_subpath_keys = map.keys().any(|k| k.starts_with('.'));
            if has_subpath_keys {
                resolve_map_entry(pkg_dir, map, key, false, depth + 1, visited)
            } else if key == "." {
                resolve_condition_target(pkg_dir, exports, false, depth + 1, visited)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn resolve_map_entry(
    pkg_dir: &Path,
    map: &serde_json::Map<String, Value>,
    key: &str,
    allow_bare_targets: bool,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    // Exact key match first; an explicit `null` blocks the subpath.
    if let Some(target) = map.get(key) {
        if target.is_null() {
            return None;
        }
        return resolve_condition_target(pkg_dir, target, allow_bare_targets, depth + 1, visited);
    }
    // Wildcard pattern matches (`./*` or `#*`), longest prefix before `*` first.
    let mut wildcards: Vec<(&String, &Value)> =
        map.iter().filter(|(pattern, _)| pattern.contains('*')).collect();
    wildcards.sort_by(|(a, _), (b, _)| {
        b.find('*')
            .unwrap_or(b.len())
            .cmp(&a.find('*').unwrap_or(a.len()))
            .then_with(|| b.len().cmp(&a.len()))
            .then_with(|| a.cmp(b))
    });
    for (pattern, target) in wildcards {
        if let Some(matched) = match_wildcard(pattern, key) {
            if target.is_null() {
                return None;
            }
            if let Some(found) = resolve_condition_target_wildcard(
                pkg_dir,
                target,
                matched,
                allow_bare_targets,
                depth + 1,
                visited,
            ) {
                return Some(found);
            }
        }
    }
    None
}

fn is_runtime_condition(condition: &str) -> bool {
    matches!(condition, "bun" | "node" | "import" | "module" | "require" | "default")
}

fn resolve_condition_target(
    pkg_dir: &Path,
    value: &Value,
    allow_bare_targets: bool,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    resolve_condition_target_wildcard(pkg_dir, value, "", allow_bare_targets, depth, visited)
}

fn resolve_condition_target_wildcard(
    pkg_dir: &Path,
    value: &Value,
    wildcard: &str,
    allow_bare_targets: bool,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    if depth >= MAX_RESOLVE_DEPTH {
        return None;
    }
    match value {
        Value::String(target) => {
            let expanded = substitute_wildcard(target, wildcard);
            if allow_bare_targets && !is_relative(&expanded) && !expanded.starts_with('/') {
                return resolve_in_node_modules(&expanded, pkg_dir, depth + 1, visited);
            }
            resolve_file_or_dir(&normalize_path(&pkg_dir.join(expanded)), depth + 1, visited)
        }
        Value::Array(items) => items.iter().find_map(|item| {
            resolve_condition_target_wildcard(
                pkg_dir,
                item,
                wildcard,
                allow_bare_targets,
                depth + 1,
                visited,
            )
        }),
        Value::Object(map) => {
            // Respect manifest key order (Node/Bun spec): try active runtime
            // conditions first, then fall back to `types` if no runtime entry exists.
            for (condition, nested) in map {
                if is_runtime_condition(condition)
                    && let Some(found) = resolve_condition_target_wildcard(
                        pkg_dir,
                        nested,
                        wildcard,
                        allow_bare_targets,
                        depth + 1,
                        visited,
                    )
                {
                    return Some(found);
                }
            }
            if let Some(nested) = map.get("types") {
                return resolve_condition_target_wildcard(
                    pkg_dir,
                    nested,
                    wildcard,
                    allow_bare_targets,
                    depth + 1,
                    visited,
                );
            }
            None
        }
        _ => None,
    }
}

fn match_wildcard<'a>(pattern: &str, candidate: &'a str) -> Option<&'a str> {
    match pattern.split_once('*') {
        None => (pattern == candidate).then_some(""),
        Some((prefix, suffix)) => {
            if candidate.len() >= prefix.len() + suffix.len()
                && candidate.starts_with(prefix)
                && candidate.ends_with(suffix)
            {
                Some(&candidate[prefix.len()..candidate.len() - suffix.len()])
            } else {
                None
            }
        }
    }
}

fn substitute_wildcard(target: &str, matched: &str) -> String {
    match target.split_once('*') {
        None => target.to_owned(),
        Some((prefix, suffix)) => format!("{prefix}{matched}{suffix}"),
    }
}

fn find_nearest_file(from_dir: &Path, names: &[&str]) -> Option<PathBuf> {
    for ancestor in from_dir.ancestors() {
        for name in names {
            let candidate = ancestor.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_only_typescript_and_javascript_files() {
        for path in ["a.ts", "a.tsx", "a.mts", "a.cts", "a.js", "a.jsx", "a.mjs", "a.cjs"] {
            assert!(supports_import_links(path), "{path} should support import links");
        }
        for path in ["a.rs", "a.py", "a.json", "a.md", "Makefile"] {
            assert!(!supports_import_links(path), "{path} should not support import links");
        }
    }

    #[test]
    fn finds_es_require_dynamic_and_side_effect_imports() {
        let line = r#"import { a } from "./alpha"; const b = require('../beta'); const c = import("./gamma");"#;
        let matches = find_imports_in_line(line);
        let specs: Vec<&str> = matches.iter().map(|m| m.specifier.as_str()).collect();
        assert_eq!(specs, vec!["./alpha", "../beta", "./gamma"]);
        for m in &matches {
            assert_eq!(&line[m.start_byte..m.end_byte], m.specifier);
        }

        let side_effect = r#"import "./styles.css";"#;
        let matches = find_imports_in_line(side_effect);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].specifier, "./styles.css");
        assert_eq!(&side_effect[matches[0].start_byte..matches[0].end_byte], "./styles.css");

        // Export re-exports and no-space brace before `from`
        let reexport = r#"export {x}from './reexported';"#;
        let matches = find_imports_in_line(reexport);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].specifier, "./reexported");

        // Word boundaries prevent false matches on identifiers containing `from`/`require`.
        assert!(find_imports_in_line(r#"transform "./nope"; my_require("./nope");"#).is_empty());
    }

    #[test]
    fn locates_import_at_document_offset_with_unicode_columns() {
        let doc = "// 日本語\nimport { 値 } from \"./mod\";\n";
        let mod_start = doc.find("./mod").unwrap();
        let hit = import_at_offset(doc, mod_start + 2).unwrap();
        assert_eq!(hit.specifier, "./mod");
        assert_eq!(hit.line, 1);
        assert_eq!(&doc[hit.start_byte..hit.end_byte], "./mod");
        // Line 1 is `import { 値 } from "./mod";`: 19 chars before `./mod`
        assert_eq!(hit.start_char, 19);
        assert_eq!(hit.end_char, 24);

        // Single-line lookup matches full-document lookup
        let line_start = doc.find('\n').unwrap() + 1;
        let single_line = &doc[line_start..doc.len() - 1];
        assert_eq!(
            import_in_line_at_byte(single_line, 1, line_start, mod_start + 2 - line_start),
            Some(hit)
        );

        // Outside the specifier returns None
        assert!(import_at_offset(doc, 0).is_none());
        assert!(import_at_offset(doc, mod_start - 2).is_none());
    }

    #[test]
    fn resolves_relative_extensionless_esm_and_directory_imports() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let utils = src.join("utils");
        std::fs::create_dir_all(&utils).unwrap();

        let main_ts = src.join("main.ts");
        let helper_ts = src.join("helper.ts");
        let dotted_ts = src.join("foo.bar.ts");
        let widget_tsx = src.join("Widget.tsx");
        let utils_index = utils.join("index.ts");
        std::fs::write(&main_ts, "").unwrap();
        std::fs::write(&helper_ts, "").unwrap();
        std::fs::write(&dotted_ts, "").unwrap();
        std::fs::write(&widget_tsx, "").unwrap();
        std::fs::write(&utils_index, "").unwrap();

        assert_eq!(resolve_module_path("./helper", &main_ts), Some(helper_ts.clone()));
        assert_eq!(resolve_module_path("./helper.ts", &main_ts), Some(helper_ts.clone()));
        // TypeScript ESM `.js` -> `.ts` remapping
        assert_eq!(resolve_module_path("./helper.js", &main_ts), Some(helper_ts.clone()));
        assert_eq!(resolve_module_path("./Widget.jsx", &main_ts), Some(widget_tsx.clone()));
        // Dotted stem does not lose `.bar`
        assert_eq!(resolve_module_path("./foo.bar", &main_ts), Some(dotted_ts));
        // Directory index
        assert_eq!(resolve_module_path("./utils", &main_ts), Some(utils_index.clone()));
        // Parent relative import
        assert_eq!(resolve_module_path("../helper", &utils_index), Some(helper_ts));
        // Query suffix stripped
        assert_eq!(resolve_module_path("./Widget.tsx?raw", &main_ts), Some(widget_tsx));
        // Builtins and URLs are skipped
        assert_eq!(resolve_module_path("node:fs", &main_ts), None);
        assert_eq!(resolve_module_path("bun:test", &main_ts), None);
        assert_eq!(resolve_module_path("https://example.com/a.js", &main_ts), None);
    }

    #[test]
    fn cyclic_package_entries_terminate_and_fall_back_to_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let self_pkg = root.join("node_modules/self-loop");
        let pkg_a = root.join("node_modules/loop-a");
        let pkg_b = root.join("node_modules/loop-b");
        std::fs::create_dir_all(&self_pkg).unwrap();
        std::fs::create_dir_all(&pkg_a).unwrap();
        std::fs::create_dir_all(&pkg_b).unwrap();

        // `"main": "."` cycles back to itself; must fall back to index.js without crashing.
        let self_index = self_pkg.join("index.js");
        std::fs::write(&self_index, "").unwrap();
        std::fs::write(self_pkg.join("package.json"), r#"{"main": "."}"#).unwrap();

        // Mutual directory cycle with no index files returns None cleanly.
        std::fs::write(pkg_a.join("package.json"), r#"{"main": "../loop-b"}"#).unwrap();
        std::fs::write(pkg_b.join("package.json"), r#"{"main": "../loop-a"}"#).unwrap();

        let entry = root.join("app.ts");
        std::fs::write(&entry, "").unwrap();
        assert_eq!(resolve_module_path("self-loop", &entry), Some(self_index));
        assert_eq!(resolve_module_path("loop-a", &entry), None);
    }

    #[test]
    fn resolves_tsconfig_paths_jsonc_array_and_package_extends() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/components")).unwrap();
        std::fs::create_dir_all(root.join("src/special")).unwrap();
        std::fs::create_dir_all(root.join("apps/web/src")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/@acme/tsconfig")).unwrap();

        let button = root.join("src/components/Button.tsx");
        let special = root.join("src/special/Card.tsx");
        std::fs::write(&button, "").unwrap();
        std::fs::write(&special, "").unwrap();

        // Package-based base tsconfig + array extends + paths prefix precedence.
        std::fs::write(
            root.join("node_modules/@acme/tsconfig/base.json"),
            r#"{"compilerOptions": {"paths": {"@/*": ["../../../src/*"]}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("tsconfig.base.json"),
            r#"{
              // Base TypeScript config with comments and trailing commas
              "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                  "@/*-card": ["src/components/*"],
                  "@/special/*": ["src/special/*",],
                  "@/*": ["src/*",],
                },
              },
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("apps/web/tsconfig.json"),
            r#"{
              /* Inherit from package then local override */
              "extends": ["@acme/tsconfig/base", "../../tsconfig.base.json"],
            }"#,
        )
        .unwrap();

        let page = root.join("apps/web/src/page.ts");
        std::fs::write(&page, "").unwrap();

        assert_eq!(resolve_module_path("@/components/Button", &page), Some(button.clone()));
        assert_eq!(resolve_module_path("src/components/Button", &page), Some(button));
        // Longest prefix before `*` (`@/special/*`) wins over shorter prefix with longer suffix (`@/*-card`).
        assert_eq!(resolve_module_path("@/special/Card", &page), Some(special));
    }

    #[test]
    fn respects_exports_encapsulation_manifest_condition_order_and_bare_hash_imports() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg/dist")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/encap")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/dep-target")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/@scope/lib/sub")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/@types/legacy")).unwrap();

        // Manifest key order with `node` before `default`, and `browser` skipped.
        let pkg_node = root.join("node_modules/pkg/dist/node.mjs");
        let pkg_default = root.join("node_modules/pkg/dist/default.mjs");
        let pkg_sub = root.join("node_modules/pkg/dist/extra.mjs");
        std::fs::write(&pkg_node, "").unwrap();
        std::fs::write(&pkg_default, "").unwrap();
        std::fs::write(&pkg_sub, "").unwrap();
        std::fs::write(
            root.join("node_modules/pkg/package.json"),
            r#"{
              "name": "pkg",
              "exports": {
                ".": {
                  "browser": "./dist/default.mjs",
                  "node": { "import": "./dist/node.mjs" },
                  "default": "./dist/default.mjs"
                },
                "./*": "./dist/*.mjs"
              }
            }"#,
        )
        .unwrap();

        // Encapsulated `exports`: unexported physical file `encap/secret.js` must NOT resolve.
        let encap_pub = root.join("node_modules/encap/public.js");
        let encap_secret = root.join("node_modules/encap/secret.js");
        std::fs::write(&encap_pub, "").unwrap();
        std::fs::write(&encap_secret, "").unwrap();
        std::fs::write(
            root.join("node_modules/encap/package.json"),
            r#"{"name": "encap", "exports": {".": "./public.js"}}"#,
        )
        .unwrap();

        // Bare package target in `#` imports
        let dep_entry = root.join("node_modules/dep-target/index.js");
        std::fs::write(&dep_entry, "").unwrap();

        let scoped_main = root.join("node_modules/@scope/lib/index.js");
        let scoped_sub = root.join("node_modules/@scope/lib/sub/tool.ts");
        std::fs::write(&scoped_main, "").unwrap();
        std::fs::write(&scoped_sub, "").unwrap();
        std::fs::write(
            root.join("node_modules/@scope/lib/package.json"),
            r#"{"name": "@scope/lib", "main": "./index.js"}"#,
        )
        .unwrap();

        let legacy_dts = root.join("node_modules/@types/legacy/index.d.ts");
        std::fs::write(&legacy_dts, "").unwrap();

        let private_mod = root.join("src/internal.ts");
        std::fs::write(&private_mod, "").unwrap();
        std::fs::write(
            root.join("package.json"),
            r##"{"imports": {"#internal/*": "./src/*.ts", "#dep": "dep-target"}}"##,
        )
        .unwrap();

        let entry = root.join("src/app.ts");
        std::fs::write(&entry, "").unwrap();

        assert_eq!(resolve_module_path("pkg", &entry), Some(pkg_node));
        assert_eq!(resolve_module_path("pkg/extra", &entry), Some(pkg_sub));
        assert_eq!(resolve_module_path("encap", &entry), Some(encap_pub));
        assert_eq!(resolve_module_path("encap/secret.js", &entry), None);
        assert_eq!(resolve_module_path("@scope/lib", &entry), Some(scoped_main));
        assert_eq!(resolve_module_path("@scope/lib/sub/tool", &entry), Some(scoped_sub));
        assert_eq!(resolve_module_path("legacy", &entry), Some(legacy_dts));
        assert_eq!(resolve_module_path("#internal/internal", &entry), Some(private_mod));
        assert_eq!(resolve_module_path("#dep", &entry), Some(dep_entry));
    }
}
