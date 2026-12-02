//! Import links for TypeScript and JavaScript files: finding import
//! specifiers in source text and resolving them to files on disk.
//!
//! Ported from tempest2's `components/editor/import-link-provider.ts` and
//! `src/bun/editor/file-service.ts` (`resolveModulePath`), without a Bun
//! runtime.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::files::infer_language;

/// Extensions tried when an import omits its extension, in Node/Bun order.
const EXTENSIONS: &[&str] =
    &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".d.ts"];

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
    matches!(infer_language(path), "typescript" | "javascript")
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

/// Find the import specifier covering `byte_offset` in `text`, if any.
pub fn import_at_offset(text: &str, byte_offset: usize) -> Option<DocumentImport> {
    let mut offset = byte_offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let line_end = text[line_start..].find('\n').map_or(text.len(), |rel| line_start + rel);
    let line_text =
        text[line_start..line_end].strip_suffix('\r').unwrap_or(&text[line_start..line_end]);
    let rel_offset = offset - line_start;
    let line_number = before.matches('\n').count() as u32;

    find_imports_in_line(line_text)
        .into_iter()
        .find(|item| rel_offset >= item.start_byte && rel_offset <= item.end_byte)
        .map(|item| DocumentImport {
            specifier: item.specifier,
            line: line_number,
            start_char: item.start_char,
            end_char: item.end_char,
            start_byte: line_start + item.start_byte,
            end_byte: line_start + item.end_byte,
        })
}

/// Resolve a TypeScript/JavaScript import specifier written in `from_file`
/// to an existing file path on disk.
///
/// Handles relative paths, extensionless imports, TypeScript ESM `.js` -> `.ts`
/// remapping, directory `index.*` and `package.json` entry points,
/// `tsconfig.json`/`jsconfig.json` `paths` and `baseUrl`, `package.json` `#`
/// subpath imports, and `node_modules` packages (including `exports` and
/// `@types`).
pub fn resolve_module_path(specifier: &str, from_file: &Path) -> Option<PathBuf> {
    let specifier = specifier.trim();
    if specifier.is_empty() || is_builtin_or_url(specifier) {
        return None;
    }
    let from_dir = from_file.parent()?;

    // Relative specifier: ./foo, ../foo, ., ..
    if is_relative(specifier) {
        let target = normalize_path(&from_dir.join(specifier));
        return resolve_file_or_dir_with_query(&target);
    }

    // Absolute file path: /foo/bar
    if specifier.starts_with('/') {
        let target = normalize_path(Path::new(specifier));
        return resolve_file_or_dir_with_query(&target);
    }

    // Package private imports: #foo
    if specifier.starts_with('#')
        && let Some(resolved) = resolve_package_imports(specifier, from_dir)
    {
        return Some(resolved);
    }

    // tsconfig.json / jsconfig.json paths & baseUrl
    if let Some(resolved) = resolve_via_tsconfig(specifier, from_dir) {
        return Some(resolved);
    }

    // node_modules bare specifier (including scoped packages and subpaths)
    resolve_in_node_modules(specifier, from_dir)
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

fn resolve_file_or_dir_with_query(candidate: &Path) -> Option<PathBuf> {
    if let Some(found) = resolve_file_or_dir(candidate) {
        return Some(found);
    }
    // Strip Vite/bundler query or hash suffix (e.g. `./foo.css?raw`) if exact match failed.
    let text = candidate.to_str()?;
    let stripped = text.split(['?', '#']).next()?;
    if stripped.len() < text.len() {
        return resolve_file_or_dir(Path::new(stripped));
    }
    None
}

fn resolve_file_or_dir(candidate: &Path) -> Option<PathBuf> {
    if let Some(file) = resolve_file(candidate) {
        return Some(file);
    }
    if candidate.is_dir() {
        return resolve_directory(candidate);
    }
    None
}

fn resolve_file(candidate: &Path) -> Option<PathBuf> {
    if candidate.is_file() {
        return Some(normalize_path(candidate));
    }
    // TypeScript ESM imports often write `.js`/`.jsx`/`.mjs`/`.cjs` for `.ts` sources.
    if let Some(remapped) = remap_ts_esm_extension(candidate) {
        return Some(remapped);
    }
    // Try appending each known extension (push onto OsString so `./foo.bar` -> `./foo.bar.ts`).
    for ext in EXTENSIONS {
        let mut with_ext = OsString::from(candidate.as_os_str());
        with_ext.push(ext);
        let path = PathBuf::from(with_ext);
        if path.is_file() {
            return Some(normalize_path(&path));
        }
    }
    None
}

fn remap_ts_esm_extension(candidate: &Path) -> Option<PathBuf> {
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
                if path.is_file() {
                    return Some(normalize_path(&path));
                }
            }
        }
    }
    None
}

fn resolve_directory(dir: &Path) -> Option<PathBuf> {
    let pkg_json = dir.join("package.json");
    if pkg_json.is_file()
        && let Some(entry) = resolve_package_entry(dir, &pkg_json, None)
    {
        return Some(entry);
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

struct TsConfig {
    paths_base_dir: PathBuf,
    base_url: Option<PathBuf>,
    paths: Vec<(String, Vec<String>)>,
}

fn resolve_via_tsconfig(specifier: &str, from_dir: &Path) -> Option<PathBuf> {
    let config_path = find_nearest_file(from_dir, &["tsconfig.json", "jsconfig.json"])?;
    let config = load_tsconfig(&config_path, 0)?;

    let paths_root = config.base_url.as_deref().unwrap_or(&config.paths_base_dir);
    for (pattern, targets) in &config.paths {
        if let Some(matched) = match_wildcard(pattern, specifier) {
            for target in targets {
                let substituted = substitute_wildcard(target, matched);
                let candidate = normalize_path(&paths_root.join(substituted));
                if let Some(resolved) = resolve_file_or_dir_with_query(&candidate) {
                    return Some(resolved);
                }
            }
        }
    }

    if let Some(base_url) = &config.base_url {
        let candidate = normalize_path(&base_url.join(specifier));
        if let Some(resolved) = resolve_file_or_dir_with_query(&candidate) {
            return Some(resolved);
        }
    }

    None
}

fn load_tsconfig(path: &Path, depth: usize) -> Option<TsConfig> {
    if depth > 5 {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let stripped = strip_jsonc(&raw);
    let json: Value = serde_json::from_str(&stripped).ok()?;
    let dir = path.parent()?.to_path_buf();

    let mut inherited = json
        .get("extends")
        .and_then(Value::as_str)
        .and_then(|parent| resolve_extends_path(&dir, parent))
        .and_then(|parent_path| load_tsconfig(&parent_path, depth + 1));

    let compiler_options = json.get("compilerOptions").and_then(Value::as_object);

    let base_url = compiler_options
        .and_then(|opts| opts.get("baseUrl"))
        .and_then(Value::as_str)
        .map(|rel| normalize_path(&dir.join(rel)))
        .or_else(|| inherited.as_mut().and_then(|parent| parent.base_url.take()));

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
        // Prefer more specific patterns (longer prefix before `*`, exact matches first).
        entries.sort_by(|(a, _), (b, _)| {
            let a_exact = !a.contains('*');
            let b_exact = !b.contains('*');
            b_exact.cmp(&a_exact).then_with(|| b.len().cmp(&a.len())).then_with(|| a.cmp(b))
        });
        (dir, entries)
    } else if let Some(parent) = inherited {
        (parent.paths_base_dir, parent.paths)
    } else {
        (dir, Vec::new())
    };

    Some(TsConfig { paths_base_dir, base_url, paths })
}

fn resolve_extends_path(dir: &Path, extends: &str) -> Option<PathBuf> {
    if !is_relative(extends) && !extends.starts_with('/') {
        return None;
    }
    let joined = if extends.starts_with('/') { PathBuf::from(extends) } else { dir.join(extends) };
    if joined.is_file() {
        return Some(normalize_path(&joined));
    }
    let mut with_json = OsString::from(joined.as_os_str());
    with_json.push(".json");
    let with_json = PathBuf::from(with_json);
    if with_json.is_file() {
        return Some(normalize_path(&with_json));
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

fn resolve_package_imports(specifier: &str, from_dir: &Path) -> Option<PathBuf> {
    let pkg_json = find_nearest_file(from_dir, &["package.json"])?;
    let pkg_dir = pkg_json.parent()?;
    let json: Value = serde_json::from_str(&std::fs::read_to_string(&pkg_json).ok()?).ok()?;
    let imports = json.get("imports")?.as_object()?;
    resolve_export_map_entry(pkg_dir, imports, specifier)
}

fn resolve_in_node_modules(specifier: &str, from_dir: &Path) -> Option<PathBuf> {
    let (pkg_name, subpath) = split_package_specifier(specifier)?;

    for ancestor in from_dir.ancestors() {
        let nm = ancestor.join("node_modules");
        if !nm.is_dir() {
            continue;
        }
        let pkg_dir = nm.join(pkg_name);
        if pkg_dir.is_dir() {
            let pkg_json = pkg_dir.join("package.json");
            if pkg_json.is_file()
                && let Some(found) = resolve_package_entry(&pkg_dir, &pkg_json, subpath)
            {
                return Some(found);
            }
            if let Some(sub) = subpath {
                let candidate = normalize_path(&pkg_dir.join(sub));
                if let Some(found) = resolve_file_or_dir_with_query(&candidate) {
                    return Some(found);
                }
            } else if let Some(found) = resolve_directory(&pkg_dir) {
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
                && let Some(found) = resolve_directory(&types_dir)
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
) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(pkg_json).ok()?;
    let json: Value = serde_json::from_str(&raw).ok()?;

    // 1. Check `exports` map if present.
    if let Some(exports) = json.get("exports") {
        let key = match subpath {
            None => ".".to_owned(),
            Some(sub) => format!("./{sub}"),
        };
        if let Some(found) = resolve_exports_value(pkg_dir, exports, &key) {
            return Some(found);
        }
    }

    // 2. For the package root, check `source` / `module` / `main` / `types` / `typings`.
    if subpath.is_none() {
        for field in ["source", "module", "main", "types", "typings"] {
            if let Some(rel) = json.get(field).and_then(Value::as_str) {
                let candidate = normalize_path(&pkg_dir.join(rel));
                if let Some(found) = resolve_file_or_dir(&candidate) {
                    return Some(found);
                }
            }
        }
    }

    None
}

fn resolve_exports_value(pkg_dir: &Path, exports: &Value, key: &str) -> Option<PathBuf> {
    match exports {
        Value::String(target) if key == "." => {
            resolve_file_or_dir(&normalize_path(&pkg_dir.join(target)))
        }
        Value::Array(items) if key == "." => {
            items.iter().find_map(|item| resolve_exports_value(pkg_dir, item, key))
        }
        Value::Object(map) => {
            let has_subpath_keys = map.keys().any(|k| k.starts_with('.'));
            if has_subpath_keys {
                resolve_export_map_entry(pkg_dir, map, key)
            } else if key == "." {
                resolve_condition_target(pkg_dir, exports)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn resolve_export_map_entry(
    pkg_dir: &Path,
    map: &serde_json::Map<String, Value>,
    key: &str,
) -> Option<PathBuf> {
    // Exact key match first.
    if let Some(target) = map.get(key)
        && let Some(found) = resolve_condition_target(pkg_dir, target)
    {
        return Some(found);
    }
    // Wildcard pattern matches (`./*` or `#*`), longest prefix first.
    let mut wildcards: Vec<(&String, &Value)> =
        map.iter().filter(|(pattern, _)| pattern.contains('*')).collect();
    wildcards.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    for (pattern, target) in wildcards {
        if let Some(matched) = match_wildcard(pattern, key)
            && let Some(found) = resolve_condition_target_wildcard(pkg_dir, target, matched)
        {
            return Some(found);
        }
    }
    None
}

const EXPORT_CONDITIONS: &[&str] = &["bun", "import", "module", "default", "require", "types"];

fn resolve_condition_target(pkg_dir: &Path, value: &Value) -> Option<PathBuf> {
    resolve_condition_target_wildcard(pkg_dir, value, "")
}

fn resolve_condition_target_wildcard(
    pkg_dir: &Path,
    value: &Value,
    wildcard: &str,
) -> Option<PathBuf> {
    match value {
        Value::String(target) => {
            let expanded = substitute_wildcard(target, wildcard);
            resolve_file_or_dir(&normalize_path(&pkg_dir.join(expanded)))
        }
        Value::Array(items) => {
            items.iter().find_map(|item| resolve_condition_target_wildcard(pkg_dir, item, wildcard))
        }
        Value::Object(map) => {
            for condition in EXPORT_CONDITIONS {
                if let Some(nested) = map.get(*condition)
                    && let Some(found) =
                        resolve_condition_target_wildcard(pkg_dir, nested, wildcard)
                {
                    return Some(found);
                }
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
        for path in ["a.ts", "a.tsx", "a.js", "a.jsx", "a.mjs", "a.cjs"] {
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
    fn resolves_tsconfig_paths_jsonc_and_extends() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/components")).unwrap();
        std::fs::create_dir_all(root.join("apps/web/src")).unwrap();

        let button = root.join("src/components/Button.tsx");
        std::fs::write(&button, "").unwrap();
        let base_tsconfig = root.join("tsconfig.base.json");
        std::fs::write(
            &base_tsconfig,
            r#"{
              // Base TypeScript config with comments and trailing commas
              "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                  "@/*": ["src/*",],
                },
              },
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("apps/web/tsconfig.json"),
            r#"{
              /* Inherit paths from root */
              "extends": "../../tsconfig.base.json",
            }"#,
        )
        .unwrap();

        let page = root.join("apps/web/src/page.ts");
        std::fs::write(&page, "").unwrap();

        assert_eq!(resolve_module_path("@/components/Button", &page), Some(button.clone()));
        assert_eq!(resolve_module_path("src/components/Button", &page), Some(button));
    }

    #[test]
    fn resolves_node_modules_exports_scoped_packages_and_subpath_imports() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg/dist")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/@scope/lib/sub")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/@types/legacy")).unwrap();

        let pkg_entry = root.join("node_modules/pkg/dist/index.mjs");
        let pkg_sub = root.join("node_modules/pkg/dist/extra.mjs");
        std::fs::write(&pkg_entry, "").unwrap();
        std::fs::write(&pkg_sub, "").unwrap();
        std::fs::write(
            root.join("node_modules/pkg/package.json"),
            r#"{
              "name": "pkg",
              "exports": {
                ".": { "import": "./dist/index.mjs" },
                "./*": "./dist/*.mjs"
              }
            }"#,
        )
        .unwrap();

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
            r##"{"imports": {"#internal/*": "./src/*.ts"}}"##,
        )
        .unwrap();

        let entry = root.join("src/app.ts");
        std::fs::write(&entry, "").unwrap();

        assert_eq!(resolve_module_path("pkg", &entry), Some(pkg_entry));
        assert_eq!(resolve_module_path("pkg/extra", &entry), Some(pkg_sub));
        assert_eq!(resolve_module_path("@scope/lib", &entry), Some(scoped_main));
        assert_eq!(resolve_module_path("@scope/lib/sub/tool", &entry), Some(scoped_sub));
        assert_eq!(resolve_module_path("legacy", &entry), Some(legacy_dts));
        assert_eq!(resolve_module_path("#internal/internal", &entry), Some(private_mod));
    }
}
