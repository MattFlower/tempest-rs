//! The command palette's state and list. `AppView` owns it, feeds it keys
//! and runs what it picks.

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::{
    App, ClickEvent, Entity, IntoElement, ScrollHandle, SharedString, Window, div, prelude::*, px,
};
use tempest_core::attention::Activity;
use tempest_core::commands::{COMMANDS, Command, KeybindingOverrides, effective_keystroke_for};
use tempest_core::fuzzy::fuzzy_match;
use tempest_core::keystroke::format_keystroke;

use std::sync::Arc;

use tempest_ui::theme;
use unicode_normalization::UnicodeNormalization;

/// Text with the characters a query matched picked out.
fn marked(text: &str, matched: &[usize]) -> gpui_kit::StyledText {
    let style = gpui_kit::HighlightStyle {
        color: Some(theme::blue()),
        font_weight: Some(gpui_kit::FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let highlights = marked_ranges(text, matched).into_iter().map(|range| (range, style));
    gpui_kit::StyledText::new(text.to_owned()).with_highlights(highlights.collect::<Vec<_>>())
}

/// The bytes of the characters at some positions, runs joined.
fn marked_ranges(text: &str, matched: &[usize]) -> Vec<std::ops::Range<usize>> {
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for (index, (start, c)) in text.char_indices().enumerate() {
        if !matched.contains(&index) {
            continue;
        }
        let end = start + c.len_utf8();
        match ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => ranges.push(start..end),
        }
    }
    ranges
}

/// The files "Go to File" chooses from.
pub struct FileList {
    /// The worktree they are in.
    pub root: String,
    /// Which editor the chosen file opens in; `None` follows the settings.
    pub editor: Option<tempest_core::pane::EditorType>,
    /// Paths relative to the worktree.
    pub files: Arc<Vec<String>>,
    /// The worktree is still being read.
    pub loading: bool,
    /// The list is of files opened lately, newest first, as full paths.
    pub recent: bool,
    /// Set when the list is of scripts to run, not files: one for each
    /// entry of `files`, which then holds what is shown for it.
    pub scripts: Option<Arc<Vec<ScriptChoice>>>,
}

/// A script "Run Script" offers.
#[derive(Clone, Debug)]
pub struct ScriptChoice {
    /// Where it is declared: the repository's settings or a build file.
    pub source: &'static str,
    pub name: String,
    pub script: Option<String>,
    pub script_path: Option<String>,
    pub parameters: Vec<tempest_core::config::ScriptParameter>,
    pub output_behavior: tempest_core::types::ScriptOutputBehavior,
}

impl ScriptChoice {
    /// What the list shows and matches: the source, then the name.
    pub fn shown(&self) -> String {
        format!("{}/{}", self.source, self.name)
    }
}

/// What a click on a row of the palette does, given the row's place.
pub type Pick<'a> = &'a mut dyn FnMut(usize) -> OnClick;

/// What a click does.
pub type OnClick = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// How many files are offered at once.
const MAX_FILE_MATCHES: usize = 50;

/// One file offered, with the characters of it the query matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMatch {
    pub file: String,
    pub matched: Vec<usize>,
}

/// The files that matched a query, best first: what the list shows and
/// the keys choose from, until the query or the files change.
pub struct FileMatches {
    pub query: String,
    /// The list they were found in, to tell when it has been replaced.
    files: Arc<Vec<String>>,
    pub found: Vec<FileMatch>,
}

/// The files matching a query, best first, as Tempest 2 ranks them. With
/// no query, the first few. Run off the main thread: the list can be long.
pub fn match_files(query: &str, files: &[String], recent: bool) -> Vec<FileMatch> {
    let query = query.trim();
    if query.is_empty() {
        let first = files.iter().take(MAX_FILE_MATCHES);
        return first.map(|file| FileMatch { file: file.clone(), matched: Vec::new() }).collect();
    }
    let mut scored: Vec<(i32, &String, Vec<usize>)> = files
        .iter()
        .filter_map(|file| {
            let found = fuzzy_match(query, file)?;
            Some((found.score, file, found.indices))
        })
        .collect();
    // Recent files stay newest first: that order is their point.
    if !recent {
        // Among equals, the shorter path is the likelier target.
        scored.sort_by_key(|(score, file, _)| (std::cmp::Reverse(*score), file.len()));
    }
    scored
        .into_iter()
        .take(MAX_FILE_MATCHES)
        .map(|(_, file, matched)| FileMatch { file: file.clone(), matched })
        .collect()
}

/// An open pull request shown for a worktree in Worktree Search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreePr {
    pub number: u64,
    pub is_draft: bool,
}

/// A worktree offered by Worktree Search across all listed repositories and hosts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeChoice {
    /// Local path or `ssh://<machine>/<path>`, passed to `select_worktree`.
    pub path: String,
    /// Display label in the sidebar (`worktree.title` when set, else `worktree.name` / `folder.name`).
    pub label: String,
    /// Underlying folder/worktree name (`worktree.name` or `folder.name`).
    pub name: String,
    /// Local repository id, when listed under a local repository in the sidebar.
    pub repo_id: Option<String>,
    /// Repository name (or host machine name for standalone host folders).
    pub repo_name: String,
    /// Checked-out branch or jj bookmark, if known.
    pub branch: Option<String>,
    /// Remote folder path for standalone or detached SSH folders (as shown in the sidebar).
    pub host_path: Option<String>,
    /// Open (including draft) pull requests shown for this worktree.
    pub prs: Vec<WorktreePr>,
    /// Linked issue/ticket display label (`TEM-47` or `#42`), if any.
    pub issue_label: Option<String>,
    /// Linked issue/ticket number (`47` or `42`), if any.
    pub issue_number: Option<u64>,
    /// SSH machine name when the worktree lives on a remote host.
    pub host_machine: Option<String>,
    /// Whether this worktree is tucked into the sidebar's Hidden section.
    pub hidden: bool,
    /// Whether this worktree is currently selected in this window.
    pub is_current: bool,
    /// Active (non-idle) agent status for its indicator dot.
    pub activity: Option<Activity>,
}

/// One worktree that matched a search query, with per-field highlights.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeMatch<'a> {
    pub choice: &'a WorktreeChoice,
    pub label_indices: Vec<usize>,
    pub name_indices: Vec<usize>,
    pub branch_indices: Vec<usize>,
    pub host_path_indices: Vec<usize>,
    pub repo_indices: Vec<usize>,
    pub host_machine_indices: Vec<usize>,
    pub issue_indices: Vec<usize>,
    pub matched_prs: Vec<u64>,
}

/// Cached worktree match referencing `Palette::worktrees[choice_index]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedWorktreeMatch {
    pub choice_index: usize,
    pub label_indices: Vec<usize>,
    pub name_indices: Vec<usize>,
    pub branch_indices: Vec<usize>,
    pub host_path_indices: Vec<usize>,
    pub repo_indices: Vec<usize>,
    pub host_machine_indices: Vec<usize>,
    pub issue_indices: Vec<usize>,
    pub matched_prs: Vec<u64>,
}

/// Cached results of `match_worktrees` for the most recent query.
pub struct WorktreeMatchesCache {
    pub query: String,
    pub found: Vec<CachedWorktreeMatch>,
}

fn is_numeric_or_pr_number_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("pr#")
        .or_else(|| lower.strip_prefix("pr"))
        .or_else(|| lower.strip_prefix('#'))
        .unwrap_or(&lower);
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

fn is_hangul_l(c: char) -> bool {
    ('\u{1100}'..='\u{1112}').contains(&c)
}

fn is_hangul_v(c: char) -> bool {
    ('\u{1161}'..='\u{1175}').contains(&c)
}

fn is_hangul_t(c: char) -> bool {
    ('\u{11A8}'..='\u{11C2}').contains(&c)
}

fn is_hangul_lv_syllable(c: char) -> bool {
    let cp = u32::from(c);
    (0xAC00..=0xD7A3).contains(&cp) && (cp - 0xAC00) % 28 == 0
}

/// Case-fold a single Unicode character, unifying Greek final sigma (`ς`) with
/// medial sigma (`σ`) so `ΟΣ` matches `ος`.
fn case_fold_char(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase().map(|lc| if lc == 'ς' { 'σ' } else { lc })
}

fn case_fold_chars(text: &str) -> Vec<char> {
    text.chars().flat_map(case_fold_char).collect()
}

/// Normalize `text` to NFC while mapping each NFC character back to the range
/// of original character indices in `text` that produced it, so canonically
/// equivalent strings (e.g. NFD `Cafe\u{0301}` vs NFC `Café`, or Hangul Jamo
/// `가` vs `가`) match and produce accurate highlight indices on the original
/// string without widening non-composing marks onto unmatched base letters.
fn nfc_with_orig_ranges(text: &str) -> (String, Vec<std::ops::Range<usize>>) {
    if text.is_ascii() {
        let ranges = (0..text.len()).map(|i| i..(i + 1)).collect();
        return (text.to_owned(), ranges);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut nfc = String::with_capacity(text.len());
    let mut ranges = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let start = i;
        let first = chars[i];
        i += 1;
        // Group conjoining Hangul Jamo (L + V + optional T, or LV + T) so
        // canonical Hangul composition runs within the cluster.
        if is_hangul_l(first) && i < chars.len() && is_hangul_v(chars[i]) {
            i += 1;
            if i < chars.len() && is_hangul_t(chars[i]) {
                i += 1;
            }
        } else if is_hangul_lv_syllable(first) && i < chars.len() && is_hangul_t(chars[i]) {
            i += 1;
        }
        while i < chars.len()
            && unicode_normalization::char::canonical_combining_class(chars[i]) != 0
        {
            i += 1;
        }
        let orig = &chars[start..i];
        let cluster: String = orig.iter().collect();
        let nfc_chars: Vec<char> = cluster.nfc().collect();
        if nfc_chars == orig {
            for (offset, nc) in nfc_chars.into_iter().enumerate() {
                nfc.push(nc);
                ranges.push((start + offset)..(start + offset + 1));
            }
        } else if nfc_chars.len() == 1 {
            nfc.push(nfc_chars[0]);
            ranges.push(start..i);
        } else if nfc_chars.len() == orig.len() {
            let mut used = vec![false; orig.len()];
            for (offset, nc) in nfc_chars.into_iter().enumerate() {
                nfc.push(nc);
                let matched_offset = if orig[offset] == nc && !used[offset] {
                    Some(offset)
                } else {
                    orig.iter().enumerate().position(|(k, &oc)| oc == nc && !used[k])
                };
                if let Some(pos) = matched_offset {
                    used[pos] = true;
                    ranges.push((start + pos)..(start + pos + 1));
                } else {
                    ranges.push(start..i);
                }
            }
        } else {
            // Partial composition (e.g. base + 2 marks -> composed base + 1 trailing mark):
            // keep any trailing unchanged marks mapped to their own indices and map
            // the composed prefix to the remaining original span.
            let mut tail = 0;
            while tail < nfc_chars.len()
                && tail < orig.len()
                && nfc_chars[nfc_chars.len() - 1 - tail] == orig[orig.len() - 1 - tail]
            {
                tail += 1;
            }
            let composed_nfc_len = nfc_chars.len() - tail;
            let composed_orig_end = i - tail;
            for &nc in &nfc_chars[..composed_nfc_len] {
                nfc.push(nc);
                ranges.push(start..composed_orig_end);
            }
            for (k, &nc) in nfc_chars[composed_nfc_len..].iter().enumerate() {
                nfc.push(nc);
                let orig_pos = composed_orig_end + k;
                ranges.push(orig_pos..(orig_pos + 1));
            }
        }
    }
    (nfc, ranges)
}

fn expand_nfc_indices(nfc_indices: &[usize], ranges: &[std::ops::Range<usize>]) -> Vec<usize> {
    let mut out = Vec::new();
    for &idx in nfc_indices {
        if let Some(range) = ranges.get(idx) {
            out.extend(range.clone());
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Find a contiguous case-insensitive substring match of `needle` inside
/// `haystack` (canonically NFC-normalized), returning the matched character
/// indices in the original `haystack`. Prefers matches at index 0 or right
/// after a word/path separator.
fn find_substring_indices(needle: &str, haystack: &str) -> Option<Vec<usize>> {
    let (haystack_nfc, orig_ranges) = nfc_with_orig_ranges(haystack);
    let needle_nfc: String = needle.nfc().collect();
    find_substring_indices_nfc(&needle_nfc, &haystack_nfc)
        .map(|indices| expand_nfc_indices(&indices, &orig_ranges))
}

fn find_substring_indices_nfc(needle_nfc: &str, haystack_nfc: &str) -> Option<Vec<usize>> {
    let needle_chars = case_fold_chars(needle_nfc);
    if needle_chars.is_empty() {
        return Some(Vec::new());
    }
    let haystack_lower: Vec<(usize, char)> = haystack_nfc
        .chars()
        .enumerate()
        .flat_map(|(idx, c)| case_fold_char(c).map(move |lc| (idx, lc)))
        .collect();
    if needle_chars.len() > haystack_lower.len() {
        return None;
    }
    let haystack_chars: Vec<char> = haystack_nfc.chars().collect();
    let mut fallback: Option<Vec<usize>> = None;
    for start in 0..=(haystack_lower.len() - needle_chars.len()) {
        if haystack_lower[start..start + needle_chars.len()]
            .iter()
            .zip(&needle_chars)
            .all(|((_, hc), nc)| hc == nc)
        {
            let mut indices: Vec<usize> = haystack_lower[start..start + needle_chars.len()]
                .iter()
                .map(|(idx, _)| *idx)
                .collect();
            indices.dedup();
            let orig_start = indices[0];
            let at_boundary = orig_start == 0
                || matches!(haystack_chars.get(orig_start - 1), Some(' ' | '-' | '_' | '/' | '.'));
            if at_boundary {
                return Some(indices);
            }
            if fallback.is_none() {
                fallback = Some(indices);
            }
        }
    }
    fallback
}

/// Cap fuzzy-match score bonuses so a long subsequence can never outrank an
/// exact, prefix, or contiguous substring match.
const MAX_FUZZY_SCORE_BONUS: i32 = 3_000;

fn match_text_field(
    token: &str,
    text: &str,
    exact_bonus: i32,
    prefix_bonus: i32,
    substr_bonus: i32,
    fuzzy_bonus: i32,
) -> Option<(i32, Vec<usize>)> {
    if text.is_empty() {
        return None;
    }
    let (text_nfc, orig_ranges) = nfc_with_orig_ranges(text);
    let token_nfc: String = token.nfc().collect();
    if let Some(nfc_indices) = find_substring_indices_nfc(&token_nfc, &text_nfc) {
        let text_chars: Vec<char> = text_nfc.chars().collect();
        let exact = case_fold_chars(&text_nfc) == case_fold_chars(&token_nfc);
        let score = if exact {
            exact_bonus
        } else if nfc_indices.first() == Some(&0) {
            prefix_bonus
        } else if nfc_indices.first().is_some_and(|&i| {
            i > 0 && matches!(text_chars.get(i - 1), Some(' ' | '-' | '_' | '/' | '.'))
        }) {
            prefix_bonus - 1_000
        } else {
            substr_bonus
        };
        let len_bonus = (50 - text_chars.len() as i32).max(0);
        return Some((score + len_bonus, expand_nfc_indices(&nfc_indices, &orig_ranges)));
    }
    // Numeric and compact PR queries (e.g. `139`, `#47`, `pr139`, `pr#139`)
    // shouldn't fuzzy-scatter across unrelated letters/digits in long branch names.
    if is_numeric_or_pr_number_token(token) {
        return None;
    }
    let found = fuzzy_match(&token_nfc, &text_nfc)?;
    let bounded = found.score.clamp(0, MAX_FUZZY_SCORE_BONUS);
    Some((fuzzy_bonus + bounded, expand_nfc_indices(&found.indices, &orig_ranges)))
}

fn match_pr_token(token: &str, prs: &[WorktreePr]) -> Option<(i32, Vec<u64>)> {
    if prs.is_empty() {
        return None;
    }
    let lower = token.to_ascii_lowercase();
    if lower == "pr" {
        return Some((2_000, Vec::new()));
    }
    let explicit_pr = lower.strip_prefix("pr#").or_else(|| {
        lower
            .strip_prefix("pr")
            .filter(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
    });
    let hash_num = lower
        .strip_prefix('#')
        .filter(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()));
    let bare_num =
        (!lower.is_empty() && lower.chars().all(|c| c.is_ascii_digit())).then_some(lower.as_str());
    let digits = explicit_pr.or(hash_num).or(bare_num)?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let explicit_bonus = if explicit_pr.is_some() { 1_000 } else { 0 };
    let mut best: Option<i32> = None;
    let mut matched = Vec::new();
    for pr in prs {
        let s = pr.number.to_string();
        let score = if s == digits {
            Some(60_000 + explicit_bonus)
        } else if s.starts_with(digits) {
            Some(35_000 + explicit_bonus)
        } else if s.contains(digits) {
            Some(22_000 + explicit_bonus)
        } else {
            None
        };
        if let Some(score) = score {
            matched.push(pr.number);
            best = Some(best.map_or(score, |prev| prev.max(score)));
        }
    }
    best.map(|score| (score, matched))
}

fn match_issue_token(
    token: &str,
    issue_label: Option<&str>,
    issue_number: Option<u64>,
) -> Option<(i32, Vec<usize>)> {
    if issue_label.is_none() && issue_number.is_none() {
        return None;
    }
    let lower = token.to_ascii_lowercase();
    if lower == "issue" || lower == "ticket" {
        return Some((2_000, Vec::new()));
    }
    if let Some(label) = issue_label {
        let (label_nfc, orig_ranges) = nfc_with_orig_ranges(label);
        let token_nfc: String = token.nfc().collect();
        let char_count = label.chars().count();
        if case_fold_chars(&label_nfc) == case_fold_chars(&token_nfc) {
            return Some((60_000, (0..char_count).collect()));
        }
        if let Some(nfc_indices) = find_substring_indices_nfc(&token_nfc, &label_nfc) {
            let exact_num =
                issue_number.is_some_and(|n| lower == n.to_string() || lower == format!("#{n}"));
            let score = if exact_num {
                58_000
            } else if nfc_indices.first() == Some(&0) {
                36_000
            } else {
                24_000
            };
            return Some((score, expand_nfc_indices(&nfc_indices, &orig_ranges)));
        }
        if let Some(num) = issue_number
            && let Some(digits) = lower
                .strip_prefix('#')
                .filter(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        {
            let ns = num.to_string();
            if ns == digits {
                let indices = find_substring_indices(&ns, label).unwrap_or_default();
                return Some((56_000, indices));
            }
            if ns.starts_with(digits) {
                let indices = find_substring_indices(digits, label).unwrap_or_default();
                return Some((34_000, indices));
            }
        }
        if !is_numeric_or_pr_number_token(token)
            && let Some(found) = fuzzy_match(&token_nfc, &label_nfc)
        {
            return Some((
                10_000 + found.score.clamp(0, MAX_FUZZY_SCORE_BONUS),
                expand_nfc_indices(&found.indices, &orig_ranges),
            ));
        }
        return None;
    }
    let num = issue_number?;
    let digits = lower.strip_prefix('#').unwrap_or(&lower);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let ns = num.to_string();
    if ns == digits {
        Some((58_000, Vec::new()))
    } else if ns.starts_with(digits) {
        Some((34_000, Vec::new()))
    } else {
        None
    }
}

fn extend_unique_sorted(target: &mut Vec<usize>, extra: Vec<usize>) {
    target.extend(extra);
    target.sort_unstable();
    target.dedup();
}

/// Parsed search term: either a qualifier bound to its following argument
/// (`pr 139`, `issue 47`, `ticket tem-47`) or an unrestricted token.
enum QueryTerm<'a> {
    Pr(&'a str),
    Issue(&'a str),
    Any(&'a str),
}

fn is_bare_or_hash_digits(token: &str) -> bool {
    let digits = token.strip_prefix('#').unwrap_or(token);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

fn looks_like_issue_arg(token: &str) -> bool {
    if is_bare_or_hash_digits(token) {
        return true;
    }
    // Tracker identifiers such as `TEM-47`, `ENG-123`, `tem47`.
    token.chars().any(|c| c.is_ascii_digit())
        && token.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '#'))
}

fn parse_query_terms<'a>(tokens: &[&'a str]) -> Vec<QueryTerm<'a>> {
    let mut terms = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let lower = tokens[i].to_ascii_lowercase();
        if lower == "pr"
            && let Some(&next) = tokens.get(i + 1)
            && is_bare_or_hash_digits(next)
        {
            terms.push(QueryTerm::Pr(next));
            i += 2;
            continue;
        }
        if (lower == "issue" || lower == "ticket")
            && let Some(&next) = tokens.get(i + 1)
            && looks_like_issue_arg(next)
        {
            terms.push(QueryTerm::Issue(next));
            i += 2;
            continue;
        }
        terms.push(QueryTerm::Any(tokens[i]));
        i += 1;
    }
    terms
}

fn match_worktrees_cached(query: &str, worktrees: &[WorktreeChoice]) -> Vec<CachedWorktreeMatch> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.is_empty() {
        return (0..worktrees.len())
            .map(|choice_index| CachedWorktreeMatch {
                choice_index,
                label_indices: Vec::new(),
                name_indices: Vec::new(),
                branch_indices: Vec::new(),
                host_path_indices: Vec::new(),
                repo_indices: Vec::new(),
                host_machine_indices: Vec::new(),
                issue_indices: Vec::new(),
                matched_prs: Vec::new(),
            })
            .collect();
    }

    let terms = parse_query_terms(&tokens);
    let mut scored: Vec<(i64, bool, usize, CachedWorktreeMatch)> = Vec::new();
    for (orig_index, choice) in worktrees.iter().enumerate() {
        let mut total_score = 0i64;
        let mut label_indices = Vec::new();
        let mut name_indices = Vec::new();
        let mut branch_indices = Vec::new();
        let mut host_path_indices = Vec::new();
        let mut repo_indices = Vec::new();
        let mut host_machine_indices = Vec::new();
        let mut issue_indices = Vec::new();
        let mut matched_prs = Vec::new();
        let mut all_matched = true;

        for term in &terms {
            let mut token_best: Option<i32> = None;
            let mut record = |score: i32| {
                token_best = Some(token_best.map_or(score, |prev| prev.max(score)));
            };

            match *term {
                QueryTerm::Pr(arg) => {
                    if let Some((score, prs)) = match_pr_token(arg, &choice.prs) {
                        record(score + 1_000);
                        for pr in prs {
                            if !matched_prs.contains(&pr) {
                                matched_prs.push(pr);
                            }
                        }
                    }
                }
                QueryTerm::Issue(arg) => {
                    if let Some((score, indices)) =
                        match_issue_token(arg, choice.issue_label.as_deref(), choice.issue_number)
                    {
                        record(score + 1_000);
                        extend_unique_sorted(&mut issue_indices, indices);
                    }
                }
                QueryTerm::Any(token) => {
                    if let Some((score, prs)) = match_pr_token(token, &choice.prs) {
                        record(score);
                        for pr in prs {
                            if !matched_prs.contains(&pr) {
                                matched_prs.push(pr);
                            }
                        }
                    }
                    if let Some((score, indices)) =
                        match_issue_token(token, choice.issue_label.as_deref(), choice.issue_number)
                    {
                        record(score);
                        extend_unique_sorted(&mut issue_indices, indices);
                    }
                    if let Some((score, indices)) =
                        match_text_field(token, &choice.label, 50_000, 30_000, 20_000, 5_000)
                    {
                        record(score);
                        extend_unique_sorted(&mut label_indices, indices);
                    }
                    if choice.name != choice.label
                        && let Some((score, indices)) =
                            match_text_field(token, &choice.name, 49_000, 29_500, 19_500, 4_900)
                    {
                        record(score);
                        extend_unique_sorted(&mut name_indices, indices);
                    }
                    if let Some(branch) = &choice.branch
                        && let Some((score, indices)) =
                            match_text_field(token, branch, 48_000, 29_000, 19_000, 4_800)
                    {
                        record(score);
                        extend_unique_sorted(&mut branch_indices, indices);
                    }
                    if let Some(host_path) = &choice.host_path
                        && let Some((score, indices)) =
                            match_text_field(token, host_path, 40_000, 24_000, 16_000, 3_500)
                    {
                        record(score);
                        extend_unique_sorted(&mut host_path_indices, indices);
                    }
                    if let Some((score, indices)) =
                        match_text_field(token, &choice.repo_name, 15_000, 12_000, 9_000, 1_000)
                    {
                        record(score);
                        extend_unique_sorted(&mut repo_indices, indices);
                    }
                    if let Some(machine) = choice
                        .host_machine
                        .as_deref()
                        .filter(|machine| *machine != choice.repo_name.as_str())
                        && let Some((score, indices)) =
                            match_text_field(token, machine, 14_000, 11_000, 8_000, 900)
                    {
                        record(score);
                        extend_unique_sorted(&mut host_machine_indices, indices);
                    }
                }
            }

            match token_best {
                Some(score) => total_score += i64::from(score),
                None => {
                    all_matched = false;
                    break;
                }
            }
        }

        if all_matched {
            scored.push((
                total_score,
                choice.hidden,
                orig_index,
                CachedWorktreeMatch {
                    choice_index: orig_index,
                    label_indices,
                    name_indices,
                    branch_indices,
                    host_path_indices,
                    repo_indices,
                    host_machine_indices,
                    issue_indices,
                    matched_prs,
                },
            ));
        }
    }

    scored.sort_by_key(|(score, hidden, orig_index, _)| {
        (std::cmp::Reverse(*score), *hidden, *orig_index)
    });
    scored.into_iter().map(|(_, _, _, matched)| matched).collect()
}

/// Match worktrees against `query` across worktree title/name, branch name,
/// PR numbers, linked ticket/issue identifiers and numbers, and repository/host
/// name. Whitespace-separated tokens use AND semantics (with paired `pr <num>`
/// and `issue/ticket <id>` qualifiers scoped to their respective fields); an
/// empty query returns every worktree in sidebar order.
pub fn match_worktrees<'a>(query: &str, worktrees: &'a [WorktreeChoice]) -> Vec<WorktreeMatch<'a>> {
    match_worktrees_cached(query, worktrees)
        .into_iter()
        .map(|cached| WorktreeMatch {
            choice: &worktrees[cached.choice_index],
            label_indices: cached.label_indices,
            name_indices: cached.name_indices,
            branch_indices: cached.branch_indices,
            host_path_indices: cached.host_path_indices,
            repo_indices: cached.repo_indices,
            host_machine_indices: cached.host_machine_indices,
            issue_indices: cached.issue_indices,
            matched_prs: cached.matched_prs,
        })
        .collect()
}

fn activity_dot_color(activity: Activity) -> gpui_kit::Hsla {
    match activity {
        Activity::NeedsInput => theme::red(),
        Activity::DoneUnseen => theme::blue(),
        Activity::Working => theme::green(),
        Activity::Idle => theme::overlay(),
    }
}

pub struct Palette {
    pub input: Entity<InputState>,
    pub selected: usize,
    pub scroll: ScrollHandle,
    /// Set when the palette is choosing a file rather than a command.
    pub files: Option<FileList>,
    /// Set when the palette is choosing a worktree across repositories.
    pub worktrees: Option<Vec<WorktreeChoice>>,
    /// Cached matches for the current worktree search query.
    pub worktree_matches_cache: Option<WorktreeMatchesCache>,
    /// The files that matched the query last looked for.
    pub file_matches: Option<FileMatches>,
    /// The query and list being looked in, and the looking, dropped (and
    /// so stopped) when another begins.
    pub matching: Option<(String, Arc<Vec<String>>, gpui_kit::Task<()>)>,
    /// What to do once the files matching the query as it is are found.
    pub pending: Option<Pending>,
}

/// An action asked for while the matches were still being looked for,
/// with what it was asked for in: done only if they are still so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub action: PaletteAction,
    /// The query when it was asked for.
    pub query: String,
    /// The worktree selected when it was asked for.
    pub worktree: Option<String>,
}

/// What was asked of a file palette before its matches were found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    /// Open the file selected (Enter).
    Choose,
    /// Open it in a pane to one side.
    Beside { left: bool },
}

impl Palette {
    pub fn new(files: Option<FileList>, window: &mut Window, cx: &mut App) -> Self {
        use tempest_core::pane::EditorType;
        let placeholder = match files.as_ref().map(|list| list.editor) {
            _ if files.as_ref().is_some_and(|list| list.scripts.is_some()) => "Run a script…",
            _ if files.as_ref().is_some_and(|list| list.recent) => "Open a recent file…",
            Some(Some(EditorType::Neovim)) => "Open with Neovim…",
            Some(Some(EditorType::BuiltIn)) => "Open with the built-in editor…",
            Some(None) => "Go to file…",
            None => "Type a command…",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        Self {
            input,
            selected: 0,
            scroll: ScrollHandle::new(),
            files,
            worktrees: None,
            worktree_matches_cache: None,
            file_matches: None,
            matching: None,
            pending: None,
        }
    }

    pub fn new_worktrees(
        worktrees: Vec<WorktreeChoice>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search worktrees by name, branch, PR, or issue…")
        });
        let found = match_worktrees_cached("", &worktrees);
        Self {
            input,
            selected: 0,
            scroll: ScrollHandle::new(),
            files: None,
            worktrees: Some(worktrees),
            worktree_matches_cache: Some(WorktreeMatchesCache { query: String::new(), found }),
            file_matches: None,
            matching: None,
            pending: None,
        }
    }

    /// Recompute cached worktree matches only when the query changed.
    pub fn refresh_worktree_matches(&mut self, cx: &App) {
        let Some(worktrees) = self.worktrees.as_deref() else {
            return;
        };
        let query = self.query(cx);
        if self.worktree_matches_cache.as_ref().is_some_and(|cache| cache.query == query) {
            return;
        }
        let found = match_worktrees_cached(&query, worktrees);
        self.selected = self.selected.min(found.len().saturating_sub(1));
        self.worktree_matches_cache = Some(WorktreeMatchesCache { query, found });
    }

    /// Replace the live worktree list if it changed, recomputing cached matches
    /// for the current query and keeping the highlighted worktree selected when
    /// it is still present.
    pub fn set_worktrees(&mut self, worktrees: Vec<WorktreeChoice>, cx: &App) {
        if self.worktrees.as_ref() == Some(&worktrees) {
            return;
        }
        let previously_selected = self.selected_worktree().map(|choice| choice.path.clone());
        let query = self.query(cx);
        let found = match_worktrees_cached(&query, &worktrees);
        self.selected = previously_selected
            .as_deref()
            .and_then(|path| found.iter().position(|m| worktrees[m.choice_index].path == path))
            .unwrap_or_else(|| self.selected.min(found.len().saturating_sub(1)));
        self.worktrees = Some(worktrees);
        self.worktree_matches_cache = Some(WorktreeMatchesCache { query, found });
    }

    /// Cached worktree matches for the last refreshed query (O(1)).
    pub fn cached_worktree_matches(&self) -> &[CachedWorktreeMatch] {
        self.worktree_matches_cache.as_ref().map_or(&[], |cache| cache.found.as_slice())
    }

    /// Currently highlighted worktree choice from the cached matches (O(1)).
    pub fn selected_worktree(&self) -> Option<&WorktreeChoice> {
        let worktrees = self.worktrees.as_deref()?;
        let cached = self.cached_worktree_matches().get(self.selected)?;
        worktrees.get(cached.choice_index)
    }

    /// Resolve a cached match entry to its worktree path.
    pub fn cached_worktree_path(&self, index: usize) -> Option<&str> {
        let worktrees = self.worktrees.as_deref()?;
        let cached = self.cached_worktree_matches().get(index)?;
        worktrees.get(cached.choice_index).map(|choice| choice.path.as_str())
    }

    /// The query as typed, without the spaces around it.
    pub fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_owned()
    }

    /// The files matching the query, best first, as last found: those of
    /// an earlier query while a newer one is still being looked for.
    pub fn file_matches(&self) -> &[FileMatch] {
        self.file_matches.as_ref().map_or(&[], |matches| matches.found.as_slice())
    }

    /// The query and list to look for files in, when what was found is
    /// not of them: `None` when it is, or the palette is not of files.
    pub fn file_matches_wanted(&self, cx: &App) -> Option<(String, Arc<Vec<String>>, bool)> {
        let list = self.files.as_ref()?;
        let query = self.query(cx);
        let current = self.file_matches.as_ref().is_some_and(|matches| {
            matches.query == query && Arc::ptr_eq(&matches.files, &list.files)
        });
        (!current).then(|| (query, list.files.clone(), list.recent))
    }

    /// Keep what was found for a query in a list, if they are still the
    /// palette's. Returns whether they were.
    pub fn found_files(
        &mut self,
        query: String,
        files: Arc<Vec<String>>,
        found: Vec<FileMatch>,
        cx: &App,
    ) -> bool {
        let still = self.query(cx) == query
            && self.files.as_ref().is_some_and(|list| Arc::ptr_eq(&list.files, &files));
        if still {
            // A selection moved through the rows of an earlier query stays
            // on one that is there.
            self.selected = self.selected.min(found.len().saturating_sub(1));
            self.file_matches = Some(FileMatches { query, files, found });
        }
        still
    }

    /// The list of files, for the palette in its file mode.
    pub fn render_files(&self, pick: Pick) -> impl IntoElement {
        let matches = self.file_matches();
        let mut list = div()
            .id("palette-files")
            .max_h(px(360.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .py_1();
        let scripts = self.files.as_ref().is_some_and(|list| list.scripts.is_some());
        if matches.is_empty() {
            let loading = self.files.as_ref().is_some_and(|list| list.loading);
            list = list.child(div().px_3().py_2().text_color(theme::overlay()).child(if loading {
                "Reading the worktree…"
            } else if scripts {
                "No matching scripts"
            } else if self.files.as_ref().is_some_and(|list| list.recent) {
                "No recent files"
            } else {
                "No matching files"
            }));
        }
        for (index, FileMatch { file, matched }) in matches.iter().enumerate() {
            // A script's name may hold a slash; its source does not.
            let split = if scripts { file.split_once('/') } else { file.rsplit_once('/') };
            let (folder, name) = match split {
                Some((folder, name)) => (folder.to_owned(), name.to_owned()),
                None => (String::new(), file.clone()),
            };
            // The characters that matched, in the name and in the folder.
            let name_starts = file.chars().count() - name.chars().count();
            let in_name: Vec<usize> =
                matched.iter().filter_map(|index| index.checked_sub(name_starts)).collect();
            let whole_folder = folder.chars().count();
            // A recent file's folder is shown from the worktree down.
            let root = self.files.as_ref().map(|list| list.root.as_str()).unwrap_or_default();
            let folder = match folder.strip_prefix(root) {
                Some(inside) if !root.is_empty() => inside.trim_start_matches('/').to_owned(),
                _ => folder,
            };
            // The folder may be shown without the worktree's part of it.
            let hidden = whole_folder - folder.chars().count();
            let in_folder: Vec<usize> = matched
                .iter()
                .filter(|index| **index < whole_folder)
                .filter_map(|index| index.checked_sub(hidden))
                .collect();
            list = list.child(
                div()
                    .id(SharedString::from(format!("palette-file-{index}")))
                    .mx_1()
                    .px_3()
                    .py_1p5()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded_md()
                    .text_size(px(13.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(pick(index))
                    .when(index == self.selected, |row| row.bg(theme::surface1()))
                    .child(div().flex_none().child(marked(&name, &in_name)))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child(marked(&folder, &in_folder)),
                    ),
            );
        }
        self.frame(list)
    }

    fn frame(&self, list: impl IntoElement) -> impl IntoElement {
        div()
            .w(px(560.))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .child(div().p_2().child(Input::new(&self.input).appearance(false)))
            .child(div().h(px(1.)).bg(theme::surface1()))
            .child(list)
    }

    /// Commands matching the query, best first. With no query, registry order.
    pub fn matches(&self, available: &dyn Fn(&str) -> bool, cx: &App) -> Vec<&'static Command> {
        let query = self.input.read(cx).value();
        let query = query.trim();
        let mut scored: Vec<(i32, &'static Command)> = COMMANDS
            .iter()
            .filter(|command| available(command.id))
            .filter_map(|command| Some((fuzzy_match(query, command.label)?.score, command)))
            .collect();
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        scored.into_iter().map(|(_, command)| command).collect()
    }

    pub fn move_selection(&mut self, step: isize, count: usize) {
        if count > 0 {
            self.selected = (self.selected as isize + step).rem_euclid(count as isize) as usize;
            self.scroll.scroll_to_item(self.selected);
        }
    }

    /// The list of matching worktrees, for the palette in its worktree-search mode.
    pub fn render_worktrees(&self, pick: Pick) -> impl IntoElement {
        let worktrees = self.worktrees.as_deref().unwrap_or(&[]);
        let matches = self.cached_worktree_matches();
        let mut list = div()
            .id("palette-worktrees")
            .debug_selector(|| "palette-worktrees".to_owned())
            .max_h(px(360.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .py_1();
        if matches.is_empty() {
            let empty_text =
                if worktrees.is_empty() { "No worktrees" } else { "No matching worktrees" };
            list = list.child(
                div()
                    .debug_selector(|| "palette-worktrees-empty".to_owned())
                    .px_3()
                    .py_2()
                    .text_color(theme::overlay())
                    .child(empty_text),
            );
        }
        for (index, item) in matches.iter().enumerate() {
            let Some(choice) = worktrees.get(item.choice_index) else {
                continue;
            };
            let dot = div()
                .w(px(14.))
                .h(px(18.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(match choice.activity {
                    Some(activity) => {
                        div().size(px(7.)).rounded_full().bg(activity_dot_color(activity))
                    }
                    None => {
                        div().size(px(7.)).rounded_full().border_1().border_color(theme::surface1())
                    }
                });

            let mut badges = div().flex_none().flex().items_center().gap_1p5();
            for pr in &choice.prs {
                let is_matched = item.matched_prs.contains(&pr.number);
                let color = if is_matched {
                    theme::blue()
                } else if pr.is_draft {
                    theme::overlay()
                } else {
                    theme::green()
                };
                let border = if is_matched { theme::blue() } else { theme::surface1() };
                badges = badges.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_1p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(border)
                        .text_size(px(10.))
                        .text_color(color)
                        .child(
                            Icon::new(IconName::GitPullRequest)
                                .with_size(px(10.))
                                .text_color(color),
                        )
                        .child(format!("#{}", pr.number)),
                );
            }
            if let Some(issue) = &choice.issue_label {
                let border =
                    if item.issue_indices.is_empty() { theme::surface1() } else { theme::blue() };
                badges = badges.child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(border)
                        .bg(theme::base())
                        .text_size(px(10.))
                        .text_color(theme::blue())
                        .child(marked(issue, &item.issue_indices)),
                );
            }
            if choice.hidden {
                badges = badges.child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(theme::surface1())
                        .text_size(px(10.))
                        .text_color(theme::overlay())
                        .child("Hidden"),
                );
            }
            let repo_badge = div()
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(marked(&choice.repo_name, &item.repo_indices))
                .when_some(
                    choice
                        .host_machine
                        .as_deref()
                        .filter(|machine| *machine != choice.repo_name.as_str()),
                    |el, machine| el.child("·").child(marked(machine, &item.host_machine_indices)),
                );
            badges = badges.child(repo_badge);

            let has_second_line = choice.branch.is_some()
                || choice.host_path.is_some()
                || choice.name != choice.label
                || choice.is_current;
            let row_sel = format!("palette-worktree-{index}");
            list =
                list.child(
                    div()
                        .id(SharedString::from(row_sel.clone()))
                        .debug_selector(move || row_sel.clone())
                        .mx_1()
                        .px_3()
                        .py_1p5()
                        .flex()
                        .items_start()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::surface1()))
                        .when(index == self.selected, |row| row.bg(theme::surface1()))
                        .on_click(pick(index))
                        .child(dot)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .text_size(px(13.))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .child(marked(&choice.label, &item.label_indices)),
                                        )
                                        .child(badges),
                                )
                                .when(has_second_line, |col| {
                                    col.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .text_size(px(11.))
                                            .text_color(theme::overlay())
                                            .children(choice.branch.as_ref().map(|branch| {
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .child(
                                                        Icon::new(IconName::GitBranch)
                                                            .with_size(px(10.))
                                                            .flex_none(),
                                                    )
                                                    .child(div().truncate().child(marked(
                                                        branch,
                                                        &item.branch_indices,
                                                    )))
                                            }))
                                            .children(choice.host_path.as_ref().map(|host_path| {
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .child(
                                                        Icon::new(IconName::Folder)
                                                            .with_size(px(10.))
                                                            .flex_none(),
                                                    )
                                                    .child(div().truncate().child(marked(
                                                        host_path,
                                                        &item.host_path_indices,
                                                    )))
                                            }))
                                            .when(choice.name != choice.label, |row| {
                                                row.child(
                                                    div()
                                                        .flex_none()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1()
                                                        .child(
                                                            Icon::new(IconName::Folder)
                                                                .with_size(px(10.))
                                                                .flex_none(),
                                                        )
                                                        .child(marked(
                                                            &choice.name,
                                                            &item.name_indices,
                                                        )),
                                                )
                                            })
                                            .when(choice.is_current, |row| {
                                                row.child(
                                                    div()
                                                        .flex_none()
                                                        .text_size(px(10.))
                                                        .text_color(theme::overlay())
                                                        .child("current"),
                                                )
                                            }),
                                    )
                                }),
                        ),
                );
        }
        self.frame(list)
    }

    pub fn render(
        &self,
        matches: &[&'static Command],
        query: &str,
        overrides: Option<&KeybindingOverrides>,
        pick: Pick,
    ) -> impl IntoElement {
        let mut list = div()
            .id("palette-list")
            .max_h(px(360.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .py_1();
        if matches.is_empty() {
            list = list.child(
                div().px_3().py_2().text_color(theme::overlay()).child("No matching commands"),
            );
        }
        for (index, command) in matches.iter().enumerate() {
            let shortcut = effective_keystroke_for(command.id, overrides)
                .map(format_keystroke)
                .unwrap_or_default();
            list = list.child(
                div()
                    .id(SharedString::from(format!("palette-{}", command.id)))
                    .mx_1()
                    .px_3()
                    .py_1p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .rounded_md()
                    .text_size(px(13.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(pick(index))
                    .when(index == self.selected, |row| row.bg(theme::surface1()))
                    .child(marked(
                        command.label,
                        &fuzzy_match(query.trim(), command.label)
                            .map(|found| found.indices)
                            .unwrap_or_default(),
                    ))
                    .child(div().text_size(px(12.)).text_color(theme::overlay()).child(shortcut)),
            );
        }
        self.frame(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matched_characters_become_byte_ranges() {
        assert_eq!(marked_ranges("palette", &[0, 1, 4]), [0..2, 4..5]);
        // Positions count characters; ranges count bytes.
        assert_eq!(marked_ranges("été.rs", &[1, 2, 5]), [2..5, 7..8]);
        assert!(marked_ranges("abc", &[9]).is_empty());
    }

    #[test]
    fn files_are_ranked_by_score_then_length_and_recent_ones_keep_their_order() {
        let files: Vec<String> =
            ["src/lib/main.rs", "src/main.rs", "main.rs", "docs/notes.md", "src/mainly.rs"]
                .into_iter()
                .map(str::to_owned)
                .collect();
        let shown = |found: Vec<FileMatch>| -> Vec<String> {
            found.into_iter().map(|found| found.file).collect()
        };
        // What the list showed before matching moved off the main thread.
        let mut expected: Vec<(i32, &String)> = files
            .iter()
            .filter_map(|file| Some((fuzzy_match("main", file)?.score, file)))
            .collect();
        expected.sort_by_key(|(score, file)| (std::cmp::Reverse(*score), file.len()));
        let expected: Vec<String> = expected.into_iter().map(|(_, file)| file.clone()).collect();
        assert_eq!(shown(match_files(" main ", &files, false)), expected);
        assert!(!expected.contains(&"docs/notes.md".to_owned()));
        // Recent files are filtered, not reordered.
        assert_eq!(
            shown(match_files("main", &files, true)),
            ["src/lib/main.rs", "src/main.rs", "main.rs", "src/mainly.rs"]
        );
        // The characters matched come with each, for the highlight.
        let found = match_files("main", &files, false);
        for found in &found {
            assert_eq!(
                Some(&found.matched),
                fuzzy_match("main", &found.file).map(|f| f.indices).as_ref()
            );
        }
        // No query: the first few, as listed.
        let many: Vec<String> = (0..80).map(|n| format!("f{n}")).collect();
        let first = shown(match_files("", &many, false));
        assert_eq!(first, many[..MAX_FILE_MATCHES]);
    }

    fn choice(
        path: &str,
        label: &str,
        name: &str,
        repo_name: &str,
        branch: Option<&str>,
        pr_numbers: &[u64],
        issue: Option<(&str, u64)>,
    ) -> WorktreeChoice {
        WorktreeChoice {
            path: path.to_owned(),
            label: label.to_owned(),
            name: name.to_owned(),
            repo_id: Some(format!("repo-{repo_name}")),
            repo_name: repo_name.to_owned(),
            branch: branch.map(str::to_owned),
            host_path: None,
            prs: pr_numbers.iter().map(|&number| WorktreePr { number, is_draft: false }).collect(),
            issue_label: issue.map(|(l, _)| l.to_owned()),
            issue_number: issue.map(|(_, n)| n),
            host_machine: None,
            hidden: false,
            is_current: false,
            activity: None,
        }
    }

    #[test]
    fn worktrees_match_by_name_title_branch_pr_issue_and_repo() {
        let items = vec![
            choice("/a/default", "default", "default", "tempest3", Some("main"), &[], None),
            choice(
                "/a/tem-47",
                "Worktree Search",
                "tem-47-worktree-search",
                "tempest3",
                Some("mattflower/tem-47-worktree-search"),
                &[139, 145],
                Some(("TEM-47", 47)),
            ),
            choice(
                "/b/oauth",
                "oauth-login",
                "oauth-login",
                "backend",
                Some("feature/oauth-flow"),
                &[204],
                Some(("#88", 88)),
            ),
            choice(
                "/b/noise",
                "fix-1-and-3-and-9",
                "fix-1-and-3-and-9",
                "backend",
                Some("fix-1-and-3-and-9"),
                &[],
                None,
            ),
        ];

        let paths = |q: &str| -> Vec<&str> {
            match_worktrees(q, &items).into_iter().map(|m| m.choice.path.as_str()).collect()
        };

        // Empty query preserves sidebar order.
        assert_eq!(paths(""), ["/a/default", "/a/tem-47", "/b/oauth", "/b/noise"]);
        assert_eq!(paths("   "), ["/a/default", "/a/tem-47", "/b/oauth", "/b/noise"]);

        // By custom title and underlying worktree folder name.
        assert_eq!(paths("Worktree Search"), ["/a/tem-47"]);
        assert_eq!(paths("tem-47-worktree"), ["/a/tem-47"]);

        // By branch name (exact, substring, fuzzy).
        assert_eq!(paths("main"), ["/a/default"]);
        assert_eq!(paths("oauth-flow"), ["/b/oauth"]);
        assert_eq!(paths("oflow"), ["/b/oauth"]);

        // By PR number: bare digits, #number, pr number, pr#number, prefix, second PR.
        // Pure numeric query does NOT scatter-match "fix-1-and-3-and-9".
        assert_eq!(paths("139"), ["/a/tem-47"]);
        assert_eq!(paths("#139"), ["/a/tem-47"]);
        assert_eq!(paths("pr 139"), ["/a/tem-47"]);
        assert_eq!(paths("pr#139"), ["/a/tem-47"]);
        assert_eq!(paths("pr139"), ["/a/tem-47"]);
        assert_eq!(paths("#13"), ["/a/tem-47"]);
        let m145 = match_worktrees("145", &items);
        assert_eq!(m145.len(), 1);
        assert_eq!(m145[0].choice.path, "/a/tem-47");
        assert_eq!(m145[0].matched_prs, vec![145]);

        // By ticket/issue number: Linear identifier, compact fuzzy, bare number, #number, keyword.
        assert_eq!(paths("TEM-47"), ["/a/tem-47"]);
        assert_eq!(paths("tem-47"), ["/a/tem-47"]);
        assert_eq!(paths("tem47"), ["/a/tem-47"]);
        assert_eq!(paths("47"), ["/a/tem-47"]);
        assert_eq!(paths("#47"), ["/a/tem-47"]);
        assert_eq!(paths("ticket 47"), ["/a/tem-47"]);
        assert_eq!(paths("issue 47"), ["/a/tem-47"]);

        // GitHub issue #88.
        assert_eq!(paths("#88"), ["/b/oauth"]);
        assert_eq!(paths("88"), ["/b/oauth"]);
        assert_eq!(paths("issue 88"), ["/b/oauth"]);

        // Cross-repo multi-token queries (AND across tokens).
        assert_eq!(paths("backend 204"), ["/b/oauth"]);
        assert_eq!(paths("tempest3 main"), ["/a/default"]);
        assert!(paths("backend main").is_empty());
    }

    #[test]
    fn worktrees_ranking_hidden_tiebreak_and_unicode_highlights() {
        let mut hidden =
            choice("/a/hidden-alpha", "alpha", "alpha", "repo-a", Some("alpha"), &[], None);
        hidden.hidden = true;
        let visible =
            choice("/b/visible-alpha", "alpha", "alpha", "repo-b", Some("alpha"), &[], None);
        let unicode =
            choice("/c/cafe", "Café API", "cafe-api", "repo-c", Some("feat/café-v2"), &[], None);
        let exact_pr =
            choice("/d/pr-42", "refactor", "refactor", "repo-d", Some("refactor"), &[42], None);
        let branch_42 =
            choice("/e/branch-42", "misc", "misc", "repo-e", Some("exp/42-cleanup"), &[], None);

        // Visible sorts ahead of hidden on equal match score.
        let alpha_items = [hidden, visible];
        let alpha = match_worktrees("alpha", &alpha_items);
        assert_eq!(
            alpha.iter().map(|m| m.choice.path.as_str()).collect::<Vec<_>>(),
            ["/b/visible-alpha", "/a/hidden-alpha"]
        );

        // Exact PR number ranks ahead of a branch containing that number.
        let forty_two_items = [branch_42, exact_pr];
        let forty_two = match_worktrees("42", &forty_two_items);
        assert_eq!(
            forty_two.iter().map(|m| m.choice.path.as_str()).collect::<Vec<_>>(),
            ["/d/pr-42", "/e/branch-42"]
        );

        // Unicode substring highlighting produces valid character indices.
        let unicode_items = [unicode];
        let cafe = match_worktrees("café", &unicode_items);
        assert_eq!(cafe.len(), 1);
        assert_eq!(cafe[0].label_indices, [0, 1, 2, 3]);
        assert_eq!(
            marked_ranges(&cafe[0].choice.label, &cafe[0].label_indices),
            std::slice::from_ref(&(0..5))
        );
    }

    #[test]
    fn worktrees_exact_name_beats_long_fuzzy_nfd_matches_nfc_and_compact_pr_no_scatter() {
        // Exact long name must outrank a longer fuzzy match with boundary/consecutive bonuses.
        let exact = choice(
            "/a/exact",
            "abcdefghijklmnopqrstuvwxyz1234567890",
            "abcdefghijklmnopqrstuvwxyz1234567890",
            "repo",
            None,
            &[],
            None,
        );
        let fuzzy = choice(
            "/a/fuzzy",
            "abcdefghijklmnopqr-stuvwxyz1234567890",
            "abcdefghijklmnopqr-stuvwxyz1234567890",
            "repo",
            None,
            &[],
            None,
        );
        let long_items = [fuzzy, exact];
        let matched = match_worktrees("abcdefghijklmnopqrstuvwxyz1234567890", &long_items);
        assert_eq!(
            matched.iter().map(|m| m.choice.path.as_str()).collect::<Vec<_>>(),
            ["/a/exact", "/a/fuzzy"]
        );

        // NFD stored title (`Cafe\u{0301}`) matches NFC query (`Café`) and highlights the whole cluster.
        let nfd_item = choice("/a/nfd", "Cafe\u{0301}", "docs", "manual", None, &[], None);
        let nfd_items = [nfd_item];
        let nfd_matched = match_worktrees("Café", &nfd_items);
        assert_eq!(nfd_matched.len(), 1);
        assert_eq!(nfd_matched[0].choice.path, "/a/nfd");
        assert_eq!(nfd_matched[0].label_indices, [0, 1, 2, 3, 4]);
        assert_eq!(
            marked_ranges(&nfd_matched[0].choice.label, &nfd_matched[0].label_indices),
            std::slice::from_ref(&(0.."Cafe\u{0301}".len()))
        );

        // Compact PR queries (`pr139`, `pr#139`) do not scatter-match unrelated branches.
        let scattered =
            choice("/a/scattered", "work", "work", "repo", Some("pr-1-fix-3-part-9"), &[], None);
        let scattered_items = [scattered];
        assert!(match_worktrees("pr139", &scattered_items).is_empty());
        assert!(match_worktrees("pr#139", &scattered_items).is_empty());

        // Plain SSH folders with the same basename are disambiguated and searchable by host_path.
        let mut client_api = choice("/ssh/client", "api", "api", "buildbox", None, &[], None);
        client_api.host_path = Some("/srv/client/api".into());
        client_api.host_machine = Some("buildbox".into());
        let mut internal_api = choice("/ssh/internal", "api", "api", "buildbox", None, &[], None);
        internal_api.host_path = Some("/srv/internal/api".into());
        internal_api.host_machine = Some("buildbox".into());
        let host_items = [client_api, internal_api];
        let found = match_worktrees("internal", &host_items);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].choice.path, "/ssh/internal");
        assert!(!found[0].host_path_indices.is_empty());
    }

    #[test]
    fn worktrees_scoped_qualifiers_korean_combining_greek_and_host_machine_highlights() {
        // Explicit `issue 47` / `pr 47` qualifiers stay scoped to their respective field.
        let issue_47 =
            choice("/a/issue47", "work-a", "work-a", "repo", None, &[], Some(("#47", 47)));
        let pr_47_issue_88 =
            choice("/b/pr47", "work-b", "work-b", "repo", None, &[47], Some(("#88", 88)));
        let qualifier_items = [pr_47_issue_88, issue_47];
        assert_eq!(
            match_worktrees("issue 47", &qualifier_items)
                .iter()
                .map(|m| m.choice.path.as_str())
                .collect::<Vec<_>>(),
            ["/a/issue47"]
        );
        assert_eq!(
            match_worktrees("pr 47", &qualifier_items)
                .iter()
                .map(|m| m.choice.path.as_str())
                .collect::<Vec<_>>(),
            ["/b/pr47"]
        );

        // Hangul Jamo decomposed title `가` matches precomposed `가` and itself.
        let hangul = choice("/a/ko", "\u{1100}\u{1161}", "docs", "api", None, &[], None);
        let hangul_items = [hangul];
        let ko_pre = match_worktrees("가", &hangul_items);
        assert_eq!(ko_pre.len(), 1);
        assert_eq!(ko_pre[0].label_indices, [0, 1]);
        let ko_jamo = match_worktrees("\u{1100}\u{1161}", &hangul_items);
        assert_eq!(ko_jamo.len(), 1);
        assert_eq!(ko_jamo[0].label_indices, [0, 1]);

        // Searching only a non-composing combining accent highlights only the accent, not `x`.
        let accent = choice("/a/x", "x\u{0301}", "docs", "api", None, &[], None);
        let accent_items = [accent];
        let accent_match = match_worktrees("\u{0301}", &accent_items);
        assert_eq!(accent_match.len(), 1);
        assert_eq!(accent_match[0].label_indices, [1]);

        // Greek uppercase `ΟΣ` matches ordinary lowercase `ος` (final sigma).
        let greek = choice("/a/gr", "ΟΣ", "docs", "api", None, &[], None);
        let greek_items = [greek];
        let gr_match = match_worktrees("ος", &greek_items);
        assert_eq!(gr_match.len(), 1);
        assert_eq!(gr_match[0].label_indices, [0, 1]);

        // SSH host machine match populates `host_machine_indices` for repository rows.
        let mut remote_repo = choice("/ssh/api", "api", "api", "backend", None, &[], None);
        remote_repo.host_machine = Some("buildbox".into());
        let remote_items = [remote_repo];
        let machine_match = match_worktrees("buildbox", &remote_items);
        assert_eq!(machine_match.len(), 1);
        assert_eq!(machine_match[0].host_machine_indices, [0, 1, 2, 3, 4, 5, 6, 7]);
    }
}
