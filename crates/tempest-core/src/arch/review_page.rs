//! Collapsing a line requires a matching source tree or path-only import proof.
use super::{gates::Gate, graph::Graph, scan::ArchCandidate};
use crate::change_review::Finding;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    path::Path,
};

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewDiff {
    pub semantic: Vec<(String, String)>,
    pub moves: Vec<(String, String)>,
    /// Where each of `moves` landed: the destination file and first line.
    pub move_targets: Vec<(String, usize)>,
    pub import_updates: usize,
    pub imports: Vec<(String, String)>,
    /// Files the change deletes: only the base has them.
    pub deleted: Vec<String>,
}
type Locations = BTreeMap<String, BTreeSet<usize>>;

pub fn classify(
    root: &Path,
    base: &str,
    before: &Graph,
    after: &Graph,
) -> Result<ReviewDiff, String> {
    let files = super::gates::changed(root, base)?;
    let mut result = ReviewDiff::default();
    let mut old = Locations::new();
    let mut new = Locations::new();
    let mut old_text = BTreeMap::new();
    let mut new_text = BTreeMap::new();
    for p in &files {
        if before.files.contains_key(p) {
            old_text.insert(p.clone(), super::git(root, &["show", &format!("{base}:{p}")])?);
        }
        if after.files.contains_key(p) {
            new_text.insert(
                p.clone(),
                std::fs::read_to_string(root.join(p)).map_err(|e| e.to_string())?,
            );
        }
    }
    // Match one-to-one only. Identical functions that already exist elsewhere
    // are copies, not evidence that an item changed ownership.
    let index = |g: &Graph| {
        let mut map = BTreeMap::<String, Vec<(String, usize, usize, String, usize, usize)>>::new();
        for (p, f) in &g.files {
            if !f.facts.has_parse_errors {
                map.entry(format!(
                    "file:{}:{}",
                    Path::new(p).extension().unwrap_or_default().to_string_lossy(),
                    f.facts.tree_hash
                ))
                .or_default()
                .push((p.clone(), 1, usize::MAX, "file".into(), 0, usize::MAX));
                for i in &f.facts.items {
                    map.entry(format!(
                        "{}:{}:{}",
                        Path::new(p).extension().unwrap_or_default().to_string_lossy(),
                        i.kind,
                        i.ast_hash
                    ))
                    .or_default()
                    .push((
                        p.clone(),
                        i.line,
                        i.end_line,
                        format!(
                            "{} {}",
                            match i.kind.as_str() {
                                "function_item" => "fn",
                                "function_declaration" => "function",
                                "struct_item" => "struct",
                                "enum_item" => "enum",
                                kind => kind,
                            },
                            i.name
                        ),
                        i.start_column,
                        i.end_column,
                    ));
                }
            }
        }
        map
    };
    let prev = index(before);
    let next = index(after);
    let mut matches = Vec::new();
    for (key, items) in prev {
        let [a] = items.as_slice() else { continue };
        let Some([b]) = next.get(&key).map(Vec::as_slice) else { continue };
        if a.0 == b.0 {
            continue;
        }
        let (Some(orig), Some(dest)) = (old_text.get(a.0.as_str()), new_text.get(b.0.as_str()))
        else {
            continue;
        };
        let lines = |s: &str, start: usize, end: usize| {
            s.lines()
                .skip(start - 1)
                .take(end.saturating_sub(start) + 1)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let left = lines(orig, a.1, a.2);
        let right = lines(dest, b.1, b.2);
        // Hash equality proves token identity inside the node. Requiring the
        // same non-whitespace text across its entire lines also covers adjacent
        // modifiers and comments outside its AST byte range.
        let outside = |lines: &str, start: usize, end: usize| {
            let prefix = lines.lines().next().and_then(|s| s.get(..start)).unwrap_or("");
            let suffix = lines.lines().last().and_then(|s| s.get(end..)).unwrap_or("");
            (prefix.trim().to_owned(), suffix.trim().to_owned())
        };
        let identical = left == right
            || (outside(&left, a.4, a.5) == outside(&right, b.4, b.5)
                && !left.contains("//")
                && !left.contains("/*")
                && !right.contains("//")
                && !right.contains("/*")
                && left
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .eq(right.chars().filter(|c| !c.is_whitespace())));
        if identical && !left.is_empty() {
            matches.push((
                std::cmp::Reverse(left.lines().count()),
                right.lines().count(),
                a.clone(),
                b.clone(),
            ));
        }
    }
    matches.sort();
    for (std::cmp::Reverse(left_len), right_len, a, b) in matches {
        let ar = a.1..a.1 + left_len;
        let br = b.1..b.1 + right_len;
        if ar.clone().any(|n| old.get(&a.0).is_some_and(|v| v.contains(&n)))
            || br.clone().any(|n| new.get(&b.0).is_some_and(|v| v.contains(&n)))
        {
            continue;
        }
        let moved_code = new_text[b.0.as_str()]
            .lines()
            .skip(b.1 - 1)
            .take(right_len)
            .collect::<Vec<_>>()
            .join("\n");
        let label = format!(
            "Moved {} verbatim: {}:{}–{} → {}:{}–{}",
            a.3,
            a.0,
            a.1,
            ar.end - 1,
            b.0,
            b.1,
            br.end - 1
        );
        result.moves.push((label, moved_code));
        result.move_targets.push((b.0.clone(), b.1));
        old.entry(a.0).or_default().extend(ar);
        new.entry(b.0).or_default().extend(br);
    }
    for p in files {
        let patch = super::git(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "-U0",
                base,
                "--",
                &p,
            ],
        )?;
        let mechanical = before.files.get(&p).zip(after.files.get(&p)).is_some_and(|(a, b)| {
            a.hash != b.hash && a.facts.differs_only_in_import_paths(&b.facts)
        });
        let mut semantic = String::new();
        let mut import_lines = String::new();
        let (mut left, mut right) = (0, 0);
        let mut header = "";
        let mut last = "";
        for line in patch.lines() {
            if line.starts_with("@@ ") {
                let mut sides = line.split_whitespace().skip(1);
                let start = |s: &str| {
                    s.get(1..)
                        .and_then(|s| s.split(',').next())
                        .and_then(|n| n.parse::<usize>().ok())
                        .unwrap_or(0)
                };
                left = start(sides.next().unwrap_or(""));
                right = start(sides.next().unwrap_or(""));
                header = line;
                continue;
            }
            if header.is_empty() {
                if line.starts_with("deleted file mode") && !result.deleted.contains(&p) {
                    result.deleted.push(p.clone());
                }
                if line.starts_with("old mode")
                    || line.starts_with("new mode")
                    || line.starts_with("Binary files")
                    || line.starts_with("new file mode 120")
                    || line.starts_with("new file mode 100755")
                {
                    writeln!(semantic, "{line}").unwrap();
                }
                continue;
            }
            let folded = if line.starts_with('-') {
                let n = left;
                left += 1;
                old.get(&p).is_some_and(|v| v.contains(&n))
            } else if line.starts_with('+') {
                let n = right;
                right += 1;
                new.get(&p).is_some_and(|v| v.contains(&n))
            } else {
                false
            };
            if folded {
                continue;
            }
            if mechanical {
                writeln!(import_lines, "{line}").unwrap();
            } else {
                if last != header {
                    writeln!(semantic, "{header}").unwrap();
                    last = header;
                }
                writeln!(semantic, "{line}").unwrap();
            }
        }
        if !import_lines.is_empty() {
            let a = &before.files[&p].facts;
            let b = &after.files[&p].facts;
            let paths = |facts: &super::graph::FileFacts, text: &str| {
                facts
                    .sites
                    .iter()
                    .filter(|s| {
                        matches!(s.kind, super::syntax::SiteKind::Js | super::syntax::SiteKind::Use)
                    })
                    .map(|s| text[s.range.clone()].to_owned())
                    .collect::<Vec<_>>()
            };
            let left = paths(a, old_text[p.as_str()].as_str());
            let right = paths(b, new_text[p.as_str()].as_str());
            result.import_updates += left.iter().zip(&right).filter(|(a, b)| a != b).count()
                + left.len().abs_diff(right.len());
            result.imports.push((p.clone(), import_lines));
        }
        if semantic.is_empty() && !mechanical && !old.contains_key(&p) && !new.contains_key(&p) {
            // Empty files, binary files and metadata-only changes have no text hunks.
            semantic = patch;
        }
        if !semantic.is_empty() {
            result.semantic.push((p, semantic));
        }
    }
    Ok(result)
}
pub fn build_review_page_html(
    title: &str,
    c: &ArchCandidate,
    delta: &str,
    gates: &[Gate],
    asks: &[Finding],
    changes: &ReviewDiff,
    worktree: &Path,
) -> String {
    let mut html = format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>{}</title><style>body{{max-width:920px;margin:2rem auto;padding:0 1rem;font:16px/1.5 system-ui;color:#20303c}}header,details{{padding:1rem;background:#f0f5f4;border-radius:8px}}pre{{overflow:auto;background:#f4f5f6;padding:1rem}}small{{display:inline-block;background:#d8eee0;padding:.2rem .55rem;margin:.2rem}}summary{{cursor:pointer}}blockquote{{border-left:3px solid #aa8544;padding-left:.8rem}}</style><header><h1>{}</h1><p>{}</p><p>{}</p>"#,
        esc(title),
        esc(title),
        esc(&c.evidence),
        esc(delta)
    );
    for g in gates {
        write!(
            html,
            "<small>Gate {} {}</small>",
            g.number,
            if g.passed { "passed" } else { "failed" }
        )
        .unwrap();
    }
    for f in asks {
        write!(html, "<h3>Ask first · {}</h3><p>{}</p>", esc(&f.title), esc(&f.failure_scenario))
            .unwrap();
        if let Some(k) = &f.check {
            for (q, src) in [(&k.quote, &k.source), (&k.passage, &k.passage_source)] {
                if !q.is_empty() {
                    write!(html, "<blockquote>{} <cite>{}</cite></blockquote>", esc(q), esc(src))
                        .unwrap();
                }
            }
        }
    }
    let path = crate::agents::shell_quote(&worktree.to_string_lossy());
    write!(
        html,
        "<pre>tempest arch apply {}\ntempest arch dismiss {}</pre>",
        esc(&path),
        esc(&path)
    )
    .unwrap();
    html.push_str("</header><h2>Semantic changes</h2>");
    for (p, d) in &changes.semantic {
        write!(html, "<h3>{}</h3><pre>{}</pre>", esc(p), esc(d)).unwrap();
    }
    write!(
        html,
        "<details><summary>{} verified moves · {} path-only import updates</summary>",
        changes.moves.len(),
        changes.import_updates
    )
    .unwrap();
    for (label, code) in &changes.moves {
        write!(
            html,
            "<details><summary>{}</summary><pre>{}</pre></details>",
            esc(label),
            esc(code)
        )
        .unwrap();
    }
    for (p, d) in &changes.imports {
        write!(html, "<h3>{}</h3><pre>{}</pre>", esc(p), esc(d)).unwrap();
    }
    html.push_str("</details></html>");
    html
}
