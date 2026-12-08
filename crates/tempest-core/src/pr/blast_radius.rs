//! Deterministic 1-hop structural blast radius and test reach for PR changes.
//!
//! The names a diff defines or changes inside are read from the diff alone;
//! one `git grep` then finds where else those names appear. A hit in a file
//! the PR leaves alone is an unchanged file this PR can affect; a hit in a
//! test is a test that reaches the change. Text matches are a guess, and
//! labelled so: a language server's exact answers can be merged over them
//! with [`merge_lsp_hits`].
//!
//! Nothing here calls an LLM or depends on GPUI.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::Tools;
use super::review::is_commit_oid;
use super::signals::DiffSignals;
use super::unified_diff::DiffFile;
use crate::diff::{Row, RowKind};

/// Most symbols read from one file.
const MAX_SYMBOLS_PER_FILE: usize = 8;
/// Most symbols searched for in one PR, which bounds the one `git grep`.
const MAX_SYMBOLS_PER_PR: usize = 40;
/// Most callers kept for one changed file.
const MAX_EXTERNAL_CALLERS: usize = 12;
/// Most tests kept for one changed file.
const MAX_REACHING_TESTS: usize = 8;
/// Most lines of `git grep` output read, so a common name in a huge
/// repository cannot make this slow.
const MAX_GREP_LINES: usize = 20_000;
/// Longest snippet kept for a hit, in characters.
const MAX_SNIPPET_CHARS: usize = 160;

/// Names that occur everywhere, so a search for them finds only noise.
const GENERIC_NAMES: &[&str] = &[
    "new", "default", "from", "into", "fmt", "main", "test", "get", "set", "run", "drop", "clone",
    "init", "self", "this", "len",
];

/// Files that hold code, by extension. Prose and data are not searched
/// for definitions: "type " in a README is not a type.
const CODE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "py", "go", "java", "kt", "kts",
    "rb", "swift", "c", "h", "cc", "cpp", "hpp", "cs", "scala", "php",
];

/// How a hit was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HitProvenance {
    /// A language server said this place refers to the symbol.
    ExactLsp,
    /// The symbol's name appears here as a whole word.
    TextMatch,
}

impl HitProvenance {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ExactLsp => "EXACT (LSP)",
            Self::TextMatch => "TEXT MATCH",
        }
    }
}

/// A name a PR defines, removes, or changes the body of.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedSymbol {
    pub name: String,
    pub file_path: String,
    /// 1-based: the definition's line in the new file where the diff shows
    /// it, else the first changed line attributed to it.
    pub line: usize,
}

/// One place a changed symbol's name is used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlastHit {
    pub symbol: String,
    pub file_path: String,
    /// 1-based.
    pub line: usize,
    /// The line, trimmed and shortened.
    pub snippet: String,
    /// Whether the PR changes the file the hit is in.
    pub in_diff: bool,
    pub is_test: bool,
    pub provenance: HitProvenance,
}

/// What one changed file's symbols reach.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileBlastRadius {
    pub file_path: String,
    pub changed_symbols: Vec<ChangedSymbol>,
    /// Uses in files the PR leaves alone, other than tests: exact hits
    /// first, at most [`MAX_EXTERNAL_CALLERS`].
    pub external_callers: Vec<BlastHit>,
    /// Uses in tests, changed by the PR or not: exact hits first, at most
    /// [`MAX_REACHING_TESTS`].
    pub reaching_tests: Vec<BlastHit>,
}

/// What a whole PR's changed symbols reach.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrBlastRadius {
    /// Keyed by the changed file's path.
    pub by_file: HashMap<String, FileBlastRadius>,
    /// Files outside the PR, other than tests, that use a changed symbol,
    /// sorted.
    pub unchanged_affected_files: Vec<String>,
    /// How many changed symbols some test reaches.
    pub tested_symbols: usize,
    pub total_symbols: usize,
}

/// Whether a path is a test file, by the conventions of the common
/// languages.
pub fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let mut parts: Vec<&str> = lower.split('/').collect();
    let name = parts.pop().unwrap_or_default();
    if parts.iter().any(|dir| matches!(*dir, "tests" | "test" | "__tests__" | "spec" | "specs")) {
        return true;
    }
    let original_name = path.rsplit('/').next().unwrap_or(path);
    name.contains(".test.")
        || name.contains(".spec.")
        || name.ends_with("_test.rs")
        || name.ends_with("_test.py")
        || name.ends_with("_test.go")
        || name.ends_with("_spec.rb")
        || name == "conftest.py"
        || (name.starts_with("test_") && (name.ends_with(".rs") || name.ends_with(".py")))
        || original_name.ends_with("Test.java")
        || original_name.ends_with("Tests.java")
        || original_name.ends_with("Test.kt")
}

fn is_code_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| CODE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `word` appears in `text` with no word character either side,
/// as `git grep -w` reads a word.
fn contains_word(text: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(at) = text[from..].find(word) {
        let start = from + at;
        let end = start + word.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
            return true;
        }
        from = start + text[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn is_generic(name: &str) -> bool {
    name.len() < 3 || GENERIC_NAMES.contains(&name.to_ascii_lowercase().as_str())
}

/// The name a line of code defines, if it is a definition: a function,
/// method, type, class, trait, interface or exported constant, in Rust,
/// TypeScript/JavaScript, Python, Go, Java, Kotlin, Swift or Ruby.
fn definition_name(line: &str) -> Option<String> {
    let mut rest = line.trim_start();
    if rest.starts_with("//")
        || rest.starts_with('#')
        || rest.starts_with('*')
        || rest.starts_with("/*")
    {
        return None;
    }
    let mut exported = false;
    // Modifiers that may come before the keyword, in any order.
    loop {
        if let Some(after) = rest.strip_prefix("pub(") {
            let close = after.find(')')?;
            rest = after[close + 1..].trim_start();
            continue;
        }
        if let Some(after) = rest.strip_prefix("extern \"")
            && let Some(close) = after.find('"')
        {
            rest = after[close + 1..].trim_start();
            continue;
        }
        let Some((word, after)) = rest.split_once(char::is_whitespace) else {
            break;
        };
        let modifier = matches!(
            word,
            "pub"
                | "export"
                | "default"
                | "async"
                | "unsafe"
                | "static"
                | "public"
                | "private"
                | "protected"
                | "internal"
                | "abstract"
                | "final"
                | "override"
                | "open"
                | "declare"
                | "data"
                | "sealed"
                | "inline"
                | "suspend"
                | "extern"
        ) || (word == "const" && after.trim_start().starts_with("fn "));
        if !modifier {
            break;
        }
        exported |= word == "export";
        rest = after.trim_start();
    }
    let (keyword, after) = rest.split_once(char::is_whitespace)?;
    let mut after = after.trim_start();
    match keyword {
        "fn" | "function" | "def" | "func" | "fun" | "class" | "struct" | "enum" | "trait"
        | "interface" | "type" | "protocol" | "module" | "object" | "function*" => {}
        "const" | "let" | "var" if exported => {}
        _ => return None,
    }
    // `function* name`, and Go's receiver: `func (s *Server) Name(`.
    after = after.strip_prefix('*').unwrap_or(after).trim_start();
    if keyword == "func" && after.starts_with('(') {
        let close = after.find(')')?;
        after = after[close + 1..].trim_start();
    }
    let name: String = after.chars().take_while(|c| is_word_char(*c)).collect();
    let first = name.chars().next()?;
    (first.is_ascii_alphabetic() || first == '_').then_some(name)
}

/// The function a hunk header names, as git writes it after the second
/// `@@`: `@@ -10,4 +10,5 @@ fn parse(input: &str) {`.
fn hunk_context_name(header: &str) -> Option<String> {
    let rest = header.strip_prefix("@@")?;
    let (_, context) = rest.split_once("@@")?;
    definition_name(context)
}

fn changed_line(row: &Row) -> Option<usize> {
    row.new_line.or(row.old_line)
}

/// Read the symbols one file's diff touches: definitions it adds or
/// removes first, then the functions its other changes are inside of.
fn file_symbols(file: &DiffFile) -> Vec<ChangedSymbol> {
    let mut defined: Vec<(String, usize)> = Vec::new();
    let mut enclosing: Vec<(String, usize)> = Vec::new();
    // The function the rows being read are in, as far as the diff shows,
    // and its definition's line if the diff shows that too.
    let mut current: Option<(String, Option<usize>)> = None;
    for row in &file.rows {
        match row.kind {
            RowKind::Gap => current = hunk_context_name(&row.text).map(|name| (name, None)),
            RowKind::Context => {
                if let Some(name) = definition_name(&row.text) {
                    current = Some((name, row.new_line));
                }
            }
            RowKind::Added | RowKind::Removed => {
                let Some(line) = changed_line(row) else {
                    continue;
                };
                if let Some(name) = definition_name(&row.text) {
                    // The new side's line, where the definition is now.
                    let at = if row.kind == RowKind::Added { line } else { 0 };
                    defined.push((name.clone(), at));
                    if row.kind == RowKind::Added {
                        current = Some((name, Some(line)));
                    }
                } else if row.text.trim().is_empty() {
                    continue;
                } else if let Some((name, defined_at)) = &current {
                    enclosing.push((name.clone(), defined_at.unwrap_or(line)));
                }
            }
        }
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut found: Vec<ChangedSymbol> = Vec::new();
    for (name, line) in defined.into_iter().chain(enclosing) {
        if is_generic(&name) {
            continue;
        }
        if let Some(&index) = seen.get(&name) {
            // A removed definition seen first, added again later: the
            // added one says where it is now.
            if found[index].line == 0 {
                found[index].line = line;
            }
            continue;
        }
        if found.len() == MAX_SYMBOLS_PER_FILE {
            continue;
        }
        seen.insert(name.clone(), found.len());
        found.push(ChangedSymbol { name, file_path: file.path.clone(), line });
    }
    found
}

/// The symbols a PR's diff touches, from the files that hold code and are
/// not mechanical or tests: names it defines or removes, and the functions
/// its hunks change the inside of. Names too short or too common to search
/// for are left out. At most 8 a file and 40 in all, none twice in a file.
/// A symbol known only from a removed definition has line 0.
pub fn extract_changed_symbols(files: &[DiffFile], signals: &DiffSignals) -> Vec<ChangedSymbol> {
    let mut found = Vec::new();
    for (index, file) in files.iter().enumerate() {
        if signals.is_mechanical(index)
            || file.binary
            || !is_code_path(&file.path)
            || is_test_path(&file.path)
        {
            continue;
        }
        for symbol in file_symbols(file) {
            if found.len() == MAX_SYMBOLS_PER_PR {
                return found;
            }
            found.push(symbol);
        }
    }
    found
}

/// A line of `git grep -z -n` output: `path\0line\0text`.
fn parse_grep_line(line: &str) -> Option<(&str, usize, &str)> {
    let mut parts = line.splitn(3, '\0');
    let path = parts.next()?;
    let number = parts.next()?.parse().ok()?;
    Some((path, number, parts.next()?))
}

/// A line of `git grep -z -n [rev]` output: `<rev>:<path>\0<line>\0<text>` when
/// searching a tree revision, or `<path>\0<line>\0<text>` on the working tree.
fn parse_grep_line_for_rev<'a>(
    line: &'a str,
    rev: Option<&str>,
) -> Option<(&'a str, usize, &'a str)> {
    let rest = match rev {
        Some(r) => line.strip_prefix(r)?.strip_prefix(':')?,
        None => line,
    };
    parse_grep_line(rest)
}

fn snippet(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_SNIPPET_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// `git grep` over the checkout (or a committed revision `rev`) for every
/// pattern at once, read line by line. Empty when nothing matches or git
/// fails: the blast radius is a hint, and its absence is not an error.
fn git_grep(
    tools: &Tools,
    repo_path: &Path,
    rev: Option<&str>,
    flags: &[&str],
    patterns: &[&str],
) -> Vec<String> {
    let mut args: Vec<&str> = vec!["grep", "--no-color", "-I", "-n", "-z", "--fixed-strings"];
    args.extend_from_slice(flags);
    for pattern in patterns {
        args.push("-e");
        args.push(pattern);
    }
    if let Some(rev) = rev {
        args.push(rev);
    }
    args.extend_from_slice(&[
        "--",
        ":(exclude)*.lock",
        ":(exclude)*.min.js",
        ":(exclude)*.snap",
        ":(exclude)package-lock.json",
    ]);
    match tools.git.output(&args, repo_path) {
        // 1 is "nothing found".
        Ok(output) if output.code == 0 => {
            output.stdout.lines().take(MAX_GREP_LINES).map(str::to_owned).collect()
        }
        _ => Vec::new(),
    }
}

/// Where each Rust file's inline tests begin: the first `#[cfg(test)]`
/// line, for the files among `paths`.
fn rust_test_module_starts(
    tools: &Tools,
    repo_path: &Path,
    rev: Option<&str>,
    paths: &[&str],
) -> HashMap<String, usize> {
    let rust: Vec<&str> = paths.iter().copied().filter(|path| path.ends_with(".rs")).collect();
    let mut starts = HashMap::new();
    if rust.is_empty() {
        return starts;
    }
    let mut args: Vec<&str> =
        vec!["grep", "--no-color", "-I", "-n", "-z", "--fixed-strings", "-e", "#[cfg(test)]"];
    if let Some(rev) = rev {
        args.push(rev);
    }
    args.push("--");
    // Cap path args so huge PRs never exceed OS argv limits.
    args.extend(rust.iter().take(500));
    if let Ok(output) = tools.git.output(&args, repo_path)
        && output.code == 0
    {
        for line in output.stdout.lines() {
            if let Some((path, number, _)) = parse_grep_line_for_rev(line, rev) {
                starts
                    .entry(path.to_owned())
                    .and_modify(|first: &mut usize| *first = (*first).min(number))
                    .or_insert(number);
            }
        }
    }
    starts
}

/// Prefer `head_oid` when that commit is present in `repo_path`'s Git object
/// store; otherwise fall back to committed `HEAD` so dirty/staged local files
/// are never scanned.
fn resolve_committed_rev<'a>(tools: &Tools, repo_path: &Path, head_oid: &'a str) -> &'a str {
    if is_commit_oid(head_oid) {
        let spec = format!("{head_oid}^{{commit}}");
        if tools.git.output(&["cat-file", "-e", &spec], repo_path).is_ok_and(|out| out.code == 0) {
            return head_oid;
        }
    }
    "HEAD"
}

/// The order hits are shown in: exact first, then by place.
fn hit_order(hit: &BlastHit) -> (HitProvenance, &str, usize, &str) {
    (hit.provenance, hit.file_path.as_str(), hit.line, hit.symbol.as_str())
}

/// Keep at most `cap` hits, spread across symbols so that every symbol
/// with a hit keeps one while there is room, exact hits picked first; the
/// kept ones in [`hit_order`].
fn cap_spread(hits: &mut Vec<BlastHit>, cap: usize) {
    hits.sort_by(|a, b| hit_order(a).cmp(&hit_order(b)));
    hits.dedup_by(|a, b| a.symbol == b.symbol && a.file_path == b.file_path && a.line == b.line);
    if hits.len() <= cap {
        return;
    }
    let mut by_symbol: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, hit) in hits.iter().enumerate() {
        by_symbol.entry(hit.symbol.as_str()).or_default().push(index);
    }
    let mut keep: Vec<usize> = Vec::with_capacity(cap);
    let mut round = 0;
    while keep.len() < cap {
        let mut took = false;
        for indices in by_symbol.values() {
            if let Some(&index) = indices.get(round) {
                keep.push(index);
                took = true;
                if keep.len() == cap {
                    break;
                }
            }
        }
        if !took {
            break;
        }
        round += 1;
    }
    keep.sort_unstable();
    let mut index = 0;
    hits.retain(|_| {
        let kept = keep.binary_search(&index).is_ok();
        index += 1;
        kept
    });
}

/// File a hit where it belongs: tests reach the change; uses in files the
/// PR leaves alone are its callers; other uses inside the PR are part of
/// the change itself and left out.
fn file_hit(file: &mut FileBlastRadius, hit: BlastHit) {
    if hit.is_test {
        file.reaching_tests.push(hit);
    } else if !hit.in_diff {
        file.external_callers.push(hit);
    }
}

fn recount(radius: &mut PrBlastRadius) {
    radius.total_symbols = radius.by_file.values().map(|file| file.changed_symbols.len()).sum();
    radius.tested_symbols = radius
        .by_file
        .values()
        .map(|file| {
            file.changed_symbols
                .iter()
                .filter(|symbol| file.reaching_tests.iter().any(|hit| hit.symbol == symbol.name))
                .count()
        })
        .sum();
}

/// The blast radius of a PR from its diff and a checkout of the repository
/// (on the PR's head, ideally): where else the names it changes appear,
/// found with one `git grep -w` for all of them. Only hits in code files
/// count. Works with no language
/// server; [`merge_lsp_hits`] adds a server's exact answers after.
pub fn compute_text_blast_radius(
    tools: &Tools,
    repo_path: &Path,
    files: &[DiffFile],
    signals: &DiffSignals,
) -> PrBlastRadius {
    compute_text_blast_radius_inner(tools, repo_path, None, files, signals)
}

/// Like [`compute_text_blast_radius`], but searches a committed Git tree:
/// `head_oid` when that commit is present in `repo_path`, else committed `HEAD`.
/// Never reads unstaged or staged-only local files from the working tree.
pub fn compute_text_blast_radius_at_commit(
    tools: &Tools,
    repo_path: &Path,
    head_oid: &str,
    files: &[DiffFile],
    signals: &DiffSignals,
) -> PrBlastRadius {
    let rev = resolve_committed_rev(tools, repo_path, head_oid);
    compute_text_blast_radius_inner(tools, repo_path, Some(rev), files, signals)
}

fn compute_text_blast_radius_inner(
    tools: &Tools,
    repo_path: &Path,
    rev: Option<&str>,
    files: &[DiffFile],
    signals: &DiffSignals,
) -> PrBlastRadius {
    let symbols = extract_changed_symbols(files, signals);
    let diff_paths: HashSet<&str> = files
        .iter()
        .flat_map(|file| std::iter::once(file.path.as_str()).chain(file.old_path.as_deref()))
        .collect();

    let mut radius = PrBlastRadius::default();
    for symbol in &symbols {
        radius
            .by_file
            .entry(symbol.file_path.clone())
            .or_insert_with(|| FileBlastRadius {
                file_path: symbol.file_path.clone(),
                ..Default::default()
            })
            .changed_symbols
            .push(symbol.clone());
    }
    if symbols.is_empty() {
        return radius;
    }

    let mut names: Vec<&str> = symbols.iter().map(|symbol| symbol.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    // Every file defining a name, and where: a name shared by two changed
    // files is credited to both.
    let mut owners: HashMap<&str, Vec<&ChangedSymbol>> = HashMap::new();
    for symbol in &symbols {
        owners.entry(symbol.name.as_str()).or_default().push(symbol);
    }

    let lines = git_grep(tools, repo_path, rev, &["-w"], &names);
    let parsed: Vec<(&str, usize, &str)> =
        lines.iter().filter_map(|line| parse_grep_line_for_rev(line, rev)).collect();
    let mut hit_paths: Vec<&str> = parsed.iter().map(|(path, _, _)| *path).collect();
    hit_paths.sort_unstable();
    hit_paths.dedup();
    let test_modules = rust_test_module_starts(tools, repo_path, rev, &hit_paths);

    let mut affected: HashSet<String> = HashSet::new();
    for (path, line, text) in parsed {
        // Prose and data that mention a name do not call it.
        if !is_code_path(path) {
            continue;
        }
        let in_diff = diff_paths.contains(path);
        let is_test =
            is_test_path(path) || test_modules.get(path).is_some_and(|&start| line > start);
        for name in &names {
            if !contains_word(text, name) {
                continue;
            }
            for owner in &owners[name] {
                // The definition itself is not a use of it.
                if path == owner.file_path && line == owner.line {
                    continue;
                }
                let hit = BlastHit {
                    symbol: (*name).to_owned(),
                    file_path: path.to_owned(),
                    line,
                    snippet: snippet(text),
                    in_diff,
                    is_test,
                    provenance: HitProvenance::TextMatch,
                };
                if !is_test && !in_diff {
                    affected.insert(path.to_owned());
                }
                if let Some(file) = radius.by_file.get_mut(&owner.file_path) {
                    file_hit(file, hit);
                }
            }
        }
    }
    for file in radius.by_file.values_mut() {
        cap_spread(&mut file.external_callers, MAX_EXTERNAL_CALLERS);
        cap_spread(&mut file.reaching_tests, MAX_REACHING_TESTS);
    }
    radius.unchanged_affected_files = affected.into_iter().collect();
    radius.unchanged_affected_files.sort();
    recount(&mut radius);
    radius
}

/// Merge a language server's answer for one changed symbol of
/// `file_path` into the blast radius: a text hit at the same place becomes
/// exact, and places the text search missed are added. Exact hits are put
/// first and the caps applied again. `diff_paths` are the paths the PR
/// changes; whether a hit is in one is worked out here, and whether it is a
/// test from its path (or what the hit already says).
pub fn merge_lsp_hits(
    radius: &mut PrBlastRadius,
    file_path: &str,
    symbol: &str,
    lsp_hits: Vec<BlastHit>,
    diff_paths: &HashSet<String>,
) {
    let file = radius.by_file.entry(file_path.to_owned()).or_insert_with(|| FileBlastRadius {
        file_path: file_path.to_owned(),
        ..Default::default()
    });
    for mut hit in lsp_hits {
        hit.symbol = symbol.to_owned();
        hit.provenance = HitProvenance::ExactLsp;
        hit.in_diff = diff_paths.contains(&hit.file_path);
        hit.is_test |= is_test_path(&hit.file_path);
        // The declaration itself, if the server included it.
        if file.changed_symbols.iter().any(|known| {
            known.name == symbol && known.file_path == hit.file_path && known.line == hit.line
        }) {
            continue;
        }
        let same = |known: &BlastHit| {
            known.symbol == hit.symbol && known.file_path == hit.file_path && known.line == hit.line
        };
        if let Some(known) = file
            .external_callers
            .iter_mut()
            .chain(file.reaching_tests.iter_mut())
            .find(|known| same(known))
        {
            known.provenance = HitProvenance::ExactLsp;
            continue;
        }
        if !hit.is_test && !hit.in_diff && !radius.unchanged_affected_files.contains(&hit.file_path)
        {
            radius.unchanged_affected_files.push(hit.file_path.clone());
        }
        file_hit(file, hit);
    }
    cap_spread(&mut file.external_callers, MAX_EXTERNAL_CALLERS);
    cap_spread(&mut file.reaching_tests, MAX_REACHING_TESTS);
    radius.unchanged_affected_files.sort();
    recount(radius);
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;

    use super::*;
    use crate::config::{AppConfig, PathResolver};
    use crate::pr::signals::analyze_diff;
    use crate::pr::unified_diff::parse_unified_diff_raw;

    fn names(symbols: &[ChangedSymbol]) -> Vec<&str> {
        symbols.iter().map(|symbol| symbol.name.as_str()).collect()
    }

    fn extract(diff: &str) -> Vec<ChangedSymbol> {
        let files = parse_unified_diff_raw(diff);
        extract_changed_symbols(&files, &analyze_diff(&files))
    }

    #[test]
    fn definitions_are_read_across_languages() {
        let cases = [
            ("pub fn parse_config(input: &str) {", Some("parse_config")),
            ("    pub(crate) async fn load_all() -> Result<()> {", Some("load_all")),
            ("pub const fn limit() -> usize {", Some("limit")),
            ("unsafe extern \"C\" fn callback() {}", Some("callback")),
            ("pub struct Session {", Some("Session")),
            ("enum Status {", Some("Status")),
            ("pub trait Render {", Some("Render")),
            ("type Callback = Box<dyn Fn()>;", Some("Callback")),
            ("export function renderPage(props) {", Some("renderPage")),
            ("export default async function handler(req) {", Some("handler")),
            ("export const fetchUser = async () => {", Some("fetchUser")),
            ("function* walk(tree) {", Some("walk")),
            ("export interface Options {", Some("Options")),
            ("export class Widget extends Base {", Some("Widget")),
            ("    def compute_total(self, items):", Some("compute_total")),
            ("async def fetch_rows():", Some("fetch_rows")),
            ("class Invoice(Base):", Some("Invoice")),
            ("func (s *Server) HandleRequest(w http.ResponseWriter) {", Some("HandleRequest")),
            ("func ParseFlags() error {", Some("ParseFlags")),
            ("type Handler struct {", Some("Handler")),
            ("    public static void process(Order o) {", None),
            ("const local = 3;", None),
            ("let total = compute();", None),
            ("// fn commented_out() {}", None),
            ("# def not_this():", None),
            ("x = type(value)", None),
            ("return fn_ptr(arg);", None),
        ];
        for (line, expected) in cases {
            assert_eq!(definition_name(line).as_deref(), expected, "{line}");
        }
    }

    #[test]
    fn changed_symbols_come_from_definitions_and_hunk_context() {
        let diff = "\
diff --git a/src/config.rs b/src/config.rs
--- a/src/config.rs
+++ b/src/config.rs
@@ -10,4 +10,5 @@ pub fn load_settings(path: &Path) -> Settings {
     let text = read(path);
-    parse(text)
+    let value = parse(text);
+    validate(value)
 }
@@ -40,2 +41,6 @@ impl Settings {
+pub fn merge_layers(a: Settings, b: Settings) -> Settings {
+    a.or(b)
+}
+
+fn new() -> Self { Self }
diff --git a/web/api.ts b/web/api.ts
--- a/web/api.ts
+++ b/web/api.ts
@@ -1,3 +1,3 @@
 export async function fetchUser(id: string) {
-  return get(`/u/${id}`);
+  return get(`/users/${id}`);
 }
diff --git a/app/models.py b/app/models.py
--- a/app/models.py
+++ b/app/models.py
@@ -5,2 +5,2 @@ class Invoice:
     def total_due(self):
-        return self.amount
+        return self.amount - self.paid
diff --git a/cmd/serve.go b/cmd/serve.go
--- a/cmd/serve.go
+++ b/cmd/serve.go
@@ -20,2 +20,3 @@ func (s *Server) Start() error {
 \ts.ready = true
+\ts.log(\"started\")
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1 +1,2 @@
+type something here
diff --git a/src/config_test.rs b/src/config_test.rs
--- a/src/config_test.rs
+++ b/src/config_test.rs
@@ -1 +1,2 @@
+fn checks_merge_layers() {}
diff --git a/Cargo.lock b/Cargo.lock
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1 +1,2 @@
+fn not_code_either() {}
";
        let found = extract(diff);
        assert_eq!(
            names(&found),
            ["merge_layers", "load_settings", "fetchUser", "total_due", "Start"],
            "definitions first; generic `new`, prose, tests and lockfiles left out"
        );
        let merge = &found[0];
        assert_eq!((merge.file_path.as_str(), merge.line), ("src/config.rs", 41));
        // Inside a function the hunk header names: the first changed line.
        assert_eq!(found[1].line, 11);
        assert_eq!(found[2].file_path, "web/api.ts");
        // A context definition inside the hunk goes over the header's class.
        assert_eq!((found[3].file_path.as_str(), found[3].line), ("app/models.py", 5));
    }

    #[test]
    fn symbols_are_deduplicated_and_capped() {
        let mut diff = String::from(
            "diff --git a/src/many.rs b/src/many.rs\n--- a/src/many.rs\n+++ b/src/many.rs\n@@ -1,2 +1,30 @@\n",
        );
        diff.push_str("-fn handle_one() {}\n");
        for index in 0..20 {
            diff.push_str(&format!("+fn handler_{index}() {{}}\n"));
        }
        diff.push_str("+fn handle_one() {}\n");
        let found = extract(&diff);
        assert_eq!(found.len(), MAX_SYMBOLS_PER_FILE);
        assert_eq!(found[0].name, "handle_one");
        assert_eq!(found[0].line, 21, "the re-added definition says where it is now");

        let mut many = String::new();
        for file in 0..10 {
            many.push_str(&format!(
                "diff --git a/src/f{file}.rs b/src/f{file}.rs\n--- a/src/f{file}.rs\n+++ b/src/f{file}.rs\n@@ -1 +1,9 @@\n"
            ));
            for index in 0..8 {
                many.push_str(&format!("+fn item_{file}_{index}() {{}}\n"));
            }
        }
        assert_eq!(extract(&many).len(), MAX_SYMBOLS_PER_PR);
    }

    #[test]
    fn test_paths_are_recognized_across_languages() {
        for path in [
            "tests/integration.rs",
            "crates/core/tests/api.rs",
            "src/parser_test.rs",
            "src/test_helpers.rs",
            "web/button.test.tsx",
            "web/button.spec.ts",
            "web/__tests__/button.tsx",
            "app/test_models.py",
            "app/models_test.py",
            "app/conftest.py",
            "cmd/serve_test.go",
            "src/test/java/com/acme/Thing.java",
            "src/main/java/com/acme/ThingTest.java",
            "app/src/main/kotlin/ThingTest.kt",
            "spec/models/user_spec.rb",
            "lib/user_spec.rb",
        ] {
            assert!(is_test_path(path), "{path}");
        }
        for path in [
            "src/main.rs",
            "src/testing.rs",
            "web/contest.ts",
            "app/attestation.py",
            "cmd/serve.go",
            "src/main/java/com/acme/Testimony.java",
            "lib/inspect.rb",
        ] {
            assert!(!is_test_path(path), "{path}");
        }
    }

    #[test]
    fn whole_words_are_found_as_git_grep_finds_them() {
        assert!(contains_word("let x = parse_config(a);", "parse_config"));
        assert!(contains_word("parse_config", "parse_config"));
        assert!(!contains_word("reparse_config()", "parse_config"));
        assert!(!contains_word("parse_configs()", "parse_config"));
        assert!(contains_word("reparse_config(); parse_config()", "parse_config"));
        assert!(contains_word("é parse_config é", "parse_config"));
        assert_eq!(parse_grep_line("a b.rs\u{0}12\u{0}  foo()"), Some(("a b.rs", 12, "  foo()")));
        assert_eq!(parse_grep_line("garbage"), None);
        assert!(snippet(&"x".repeat(300)).ends_with('…'));
    }

    #[test]
    fn capping_keeps_a_hit_for_every_symbol_and_puts_exact_first() {
        let hit = |symbol: &str, line, provenance| BlastHit {
            symbol: symbol.to_owned(),
            file_path: "src/a.rs".to_owned(),
            line,
            snippet: String::new(),
            in_diff: false,
            is_test: false,
            provenance,
        };
        let mut hits: Vec<BlastHit> =
            (1..=10).map(|line| hit("common", line, HitProvenance::TextMatch)).collect();
        hits.push(hit("rare", 50, HitProvenance::TextMatch));
        hits.push(hit("common", 99, HitProvenance::ExactLsp));
        cap_spread(&mut hits, 3);
        let kept: Vec<(&str, usize)> =
            hits.iter().map(|hit| (hit.symbol.as_str(), hit.line)).collect();
        assert_eq!(kept, [("common", 99), ("common", 1), ("rare", 50)]);
    }

    /// A scratch repository with a library, a caller elsewhere, tests, and
    /// a change to the library.
    struct Repo {
        dir: tempfile::TempDir,
        tools: Tools,
    }

    impl Repo {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            crate::vcs::test_support::init_empty_git_repo(dir.path());
            Self { tools: Tools::new(&AppConfig::default(), &PathResolver::default()), dir }
        }

        fn path(&self) -> PathBuf {
            self.dir.path().to_path_buf()
        }

        fn write(&self, path: &str, text: &str) {
            let full = self.dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }

        fn git(&self, args: &[&str]) -> String {
            let done =
                Command::new("git").args(args).current_dir(self.dir.path()).output().unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).into_owned()
        }
    }

    #[test]
    fn a_real_repository_shows_unchanged_callers_and_reaching_tests() {
        let repo = Repo::new();
        repo.write(
            "src/pricing.rs",
            "pub fn apply_discount(total: u32) -> u32 {\n    total - 1\n}\n\npub fn untouched_helper() {}\n",
        );
        repo.write(
            "src/checkout.rs",
            "use crate::pricing::apply_discount;\n\npub fn finish() -> u32 {\n    apply_discount(10)\n}\n\
             \n#[cfg(test)]\nmod tests {\n    #[test]\n    fn discounts() {\n        assert_eq!(super::apply_discount(2), 1);\n    }\n}\n",
        );
        repo.write(
            "src/cart.rs",
            "fn cart_total() -> u32 {\n    crate::pricing::apply_discount(3)\n}\n",
        );
        repo.write("src/unrelated.rs", "fn reapply_discount_rules() {}\n");
        repo.write(
            "tests/pricing.rs",
            "#[test]\nfn discount_is_one() { assert_eq!(apply_discount(5), 4); }\n",
        );
        repo.write("README.md", "Call apply_discount to discount.\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-q", "-m", "base"]);
        // The PR: change the body of apply_discount, and touch cart.rs.
        repo.write(
            "src/pricing.rs",
            "pub fn apply_discount(total: u32) -> u32 {\n    total.saturating_sub(1)\n}\n\npub fn untouched_helper() {}\n",
        );
        repo.write(
            "src/cart.rs",
            "fn cart_total() -> u32 {\n    crate::pricing::apply_discount(4)\n}\n",
        );
        let diff = repo.git(&["diff", "-U1"]);
        let files = parse_unified_diff_raw(&diff);
        let signals = analyze_diff(&files);

        let mut radius = compute_text_blast_radius(&repo.tools, &repo.path(), &files, &signals);
        // cart_total changes too, and nothing tests it.
        assert_eq!(radius.total_symbols, 2);
        assert_eq!(radius.tested_symbols, 1);
        let cart = &radius.by_file["src/cart.rs"];
        assert_eq!(names(&cart.changed_symbols), ["cart_total"]);
        assert!(cart.external_callers.is_empty() && cart.reaching_tests.is_empty());
        let pricing = &radius.by_file["src/pricing.rs"];
        assert_eq!(names(&pricing.changed_symbols), ["apply_discount"]);

        let places = |hits: &[BlastHit]| -> Vec<(String, usize)> {
            hits.iter().map(|hit| (hit.file_path.clone(), hit.line)).collect()
        };
        assert_eq!(pricing.changed_symbols[0].line, 1, "the definition the diff shows in context");
        // checkout.rs is outside the PR: its import and call are callers;
        // cart.rs is in the PR, the definition is not a use of itself, and
        // the README only mentions it.
        assert_eq!(
            places(&pricing.external_callers),
            [("src/checkout.rs".to_owned(), 1), ("src/checkout.rs".to_owned(), 4)]
        );
        assert!(pricing.external_callers.iter().all(|hit| !hit.in_diff && !hit.is_test));
        assert!(
            pricing.external_callers.iter().all(|hit| hit.provenance == HitProvenance::TextMatch)
        );
        // The inline test module and the tests folder both reach it.
        assert_eq!(
            places(&pricing.reaching_tests),
            [("src/checkout.rs".to_owned(), 11), ("tests/pricing.rs".to_owned(), 2)]
        );
        assert_eq!(radius.unchanged_affected_files, ["src/checkout.rs"]);
        assert_eq!(pricing.external_callers[1].snippet, "apply_discount(10)");

        // A language server confirms the call, and finds one text missed.
        let lsp = |file_path: &str, line| BlastHit {
            symbol: String::new(),
            file_path: file_path.to_owned(),
            line,
            snippet: "lsp".to_owned(),
            in_diff: false,
            is_test: false,
            provenance: HitProvenance::TextMatch,
        };
        let diff_paths: HashSet<String> = files.iter().map(|file| file.path.clone()).collect();
        merge_lsp_hits(
            &mut radius,
            "src/pricing.rs",
            "apply_discount",
            vec![
                lsp("src/checkout.rs", 4),
                lsp("src/billing.rs", 7),
                lsp("tests/pricing.rs", 2),
                // The declaration, and a use inside the PR: neither is listed.
                lsp("src/pricing.rs", 1),
                lsp("src/cart.rs", 2),
            ],
            &diff_paths,
        );
        let pricing = &radius.by_file["src/pricing.rs"];
        let ordered: Vec<(&str, usize, HitProvenance)> = pricing
            .external_callers
            .iter()
            .map(|hit| (hit.file_path.as_str(), hit.line, hit.provenance))
            .collect();
        assert_eq!(
            ordered,
            [
                ("src/billing.rs", 7, HitProvenance::ExactLsp),
                ("src/checkout.rs", 4, HitProvenance::ExactLsp),
                ("src/checkout.rs", 1, HitProvenance::TextMatch),
            ]
        );
        assert_eq!(pricing.external_callers[1].snippet, "apply_discount(10)", "upgraded in place");
        assert_eq!(pricing.reaching_tests[0].file_path, "tests/pricing.rs");
        assert_eq!(pricing.reaching_tests[0].provenance, HitProvenance::ExactLsp);
        assert!(pricing.reaching_tests[0].is_test);
        assert_eq!(pricing.reaching_tests.len(), 2);
        assert_eq!(radius.unchanged_affected_files, ["src/billing.rs", "src/checkout.rs"]);
        assert_eq!((radius.tested_symbols, radius.total_symbols), (1, 2));
        assert_eq!(HitProvenance::ExactLsp.label(), "EXACT (LSP)");
        assert_eq!(HitProvenance::TextMatch.label(), "TEXT MATCH");
    }

    #[test]
    fn a_diff_with_nothing_to_search_for_searches_nothing() {
        let repo = Repo::new();
        let files = parse_unified_diff_raw(
            "diff --git a/notes.md b/notes.md\n--- a/notes.md\n+++ b/notes.md\n@@ -1 +1,2 @@\n+fn looks_like_code() {}\n",
        );
        let radius =
            compute_text_blast_radius(&repo.tools, &repo.path(), &files, &analyze_diff(&files));
        assert_eq!(radius, PrBlastRadius::default());
    }

    #[test]
    fn commit_blast_radius_reads_exact_pr_commit_and_ignores_staged_local_files() {
        let repo = Repo::new();
        repo.write("src/pricing.rs", "pub fn settle_invoice() {}\n");
        repo.write("src/base_caller.rs", "fn run() { settle_invoice(); }\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "base"]);
        let base_oid = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();

        // Commit a PR branch caller, then check out the base commit again so the
        // main checkout does not have `src/pr_caller.rs` in its working tree.
        repo.git(&["checkout", "-qb", "pr-branch"]);
        repo.write("src/pr_caller.rs", "fn pr_only() { settle_invoice(); }\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "pr commit"]);
        let pr_oid = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
        repo.git(&["checkout", "-q", &base_oid]);

        // Stage an unpublished local-only file in the working tree.
        repo.write("src/local_secret.rs", "fn unpublished() { settle_invoice(); }\n");
        repo.git(&["add", "src/local_secret.rs"]);

        let files = parse_unified_diff_raw(
            "diff --git a/src/pricing.rs b/src/pricing.rs\n\
             --- a/src/pricing.rs\n\
             +++ b/src/pricing.rs\n\
             @@ -1,1 +1,2 @@\n\
             -pub fn settle_invoice() {}\n\
             +pub fn settle_invoice() { /* updated */ }\n",
        );
        let signals = analyze_diff(&files);

        // Searching at the PR commit sees `src/pr_caller.rs` even from the base
        // checkout, and never leaks the staged unpublished `src/local_secret.rs`.
        let at_pr = compute_text_blast_radius_at_commit(
            &repo.tools,
            &repo.path(),
            &pr_oid,
            &files,
            &signals,
        );
        assert!(at_pr.unchanged_affected_files.contains(&"src/pr_caller.rs".to_owned()));
        assert!(at_pr.unchanged_affected_files.contains(&"src/base_caller.rs".to_owned()));
        assert!(
            !at_pr.unchanged_affected_files.contains(&"src/local_secret.rs".to_owned()),
            "staged unpublished file must not appear: {:?}",
            at_pr.unchanged_affected_files
        );

        // Unknown commit OID falls back to committed HEAD, still ignoring staged files.
        let at_head = compute_text_blast_radius_at_commit(
            &repo.tools,
            &repo.path(),
            "deadbeefdeadbeef",
            &files,
            &signals,
        );
        assert!(at_head.unchanged_affected_files.contains(&"src/base_caller.rs".to_owned()));
        assert!(!at_head.unchanged_affected_files.contains(&"src/local_secret.rs".to_owned()));
    }
}
