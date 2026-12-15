//! Syntax facts independent of filenames and the surrounding module graph.
//! These are the only facts stored in the content-addressed parse cache.
use std::ops::Range;

use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser};

use super::digest;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolLocation {
    pub line: usize,
    pub symbol: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    pub kind: String,
    pub end_line: usize,
    pub start_column: usize,
    pub end_column: usize,
    pub name: String,
    pub line: usize,
    pub ast_hash: String,
    /// Present for functions, closures and methods.
    pub complexity: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TestMetrics {
    pub test_fn_count: usize,
    pub ignored_or_skipped_count: usize,
    pub assertion_count: usize,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum SiteKind {
    Js,
    Module,
    Use,
    Qualified,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Leaf {
    pub names: Vec<String>,
    pub line: usize,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Site {
    pub kind: SiteKind,
    pub range: Range<usize>,
    pub line: usize,
    pub scope: Vec<String>,
    pub leaves: Vec<Leaf>,
    pub js_bindings: Vec<SymbolLocation>,
    pub(crate) bound_uses: Vec<(usize, SymbolLocation)>,
    js_locals: Vec<String>,
    /// Imported and publicly exposed names at this site, including star re-exports.
    pub(crate) forwarded: Vec<(String, String)>,
    pub(crate) public_use: bool,
    pub(crate) published_use: bool,
    /// Unrestricted `pub mod name;` declaration, which Gate 1 locks on root files.
    pub(crate) published_mod: bool,
    /// Explicit Rust #[path] on a module declaration.
    pub path_attr: Option<String>,
    pub path_attribute_span: Option<Range<usize>>,
    pub declaration: Option<Range<usize>>,
    pub private_mod_at: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileFacts {
    pub exports: Vec<SymbolLocation>,
    pub restricted_exports: Vec<SymbolLocation>,
    pub(crate) published_names: Vec<String>,
    pub public_signatures: Vec<String>,
    pub references: Vec<SymbolLocation>,
    pub items: Vec<Item>,
    pub tests: TestMetrics,
    pub(crate) test_names: Vec<String>,
    pub(crate) assertions: Vec<String>,
    pub(crate) skips: Vec<String>,
    pub(crate) tree_hash: String,
    pub(crate) test_ranges: Vec<std::ops::RangeInclusive<usize>>,
    pub(crate) include_literals: Vec<(Range<usize>, String)>,
    pub(crate) computed_include: bool,
    pub(crate) included_files: Vec<String>,
    pub has_parse_errors: bool,
    mechanical_hash: String,
    pub(crate) sites: Vec<Site>,
}

impl FileFacts {
    pub fn differs_only_in_import_paths(&self, other: &Self) -> bool {
        !self.has_parse_errors
            && !other.has_parse_errors
            && self.mechanical_hash == other.mechanical_hash
    }
}

fn source<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    &src[node.byte_range()]
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.named_child_count()).filter_map(move |i| node.named_child(i as u32))
}

fn unrestricted(node: Node<'_>, src: &str) -> bool {
    children(node).any(|c| c.kind() == "visibility_modifier" && source(c, src) == "pub")
}

fn signature_tokens(n: Node<'_>, src: &str, out: &mut Vec<u8>) {
    if n.is_extra() || n.kind() == "block" {
        return;
    }
    if n.child_count() == 0 {
        out.extend_from_slice(source(n, src).as_bytes());
        out.push(0);
    } else {
        for i in 0..n.child_count() {
            signature_tokens(n.child(i as u32).unwrap(), src, out);
        }
    }
}

// Hash only public member declarations. Method implementations and private fields
// may change in a behavior-preserving refactoring.
fn member_signature(item: Node<'_>, src: &str) -> Option<String> {
    let body = item.child_by_field_name("body")?;
    let mut bytes = Vec::new();
    match body.kind() {
        "field_declaration_list" => {
            for f in children(body).filter(|f| unrestricted(*f, src)) {
                signature_tokens(f, src, &mut bytes);
            }
        }
        "ordered_field_declaration_list" => {
            let mut pos = 0usize;
            for i in 0..body.child_count() {
                if body.field_name_for_child(i as u32) == Some("type") {
                    let ty = body.child(i as u32).unwrap();
                    if ty.prev_named_sibling().is_some_and(|v| source(v, src) == "pub") {
                        bytes.extend_from_slice(&pos.to_le_bytes());
                        signature_tokens(ty, src, &mut bytes);
                    }
                    pos += 1;
                }
            }
        }
        "enum_variant_list" | "declaration_list"
            if matches!(item.kind(), "trait_item" | "enum_item") =>
        {
            signature_tokens(body, src, &mut bytes)
        }
        _ => return None,
    }
    Some(digest(&bytes))
}
// ECMAScript strings contain UTF-16 code units, including escaped surrogate pairs.
fn js_string(text: &str) -> Option<String> {
    let mut units = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(mut c) = chars.next() {
        if c == '\\' {
            c = match chars.next()? {
                '\n' | '\u{2028}' | '\u{2029}' => continue,
                '\r' => {
                    chars.next_if_eq(&'\n');
                    continue;
                }
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'v' => '\u{b}',
                '0' if !chars.peek().is_some_and(char::is_ascii_digit) => '\0',
                'u' if chars.next_if_eq(&'{').is_some() => {
                    let mut value = 0u32;
                    let mut seen = false;
                    loop {
                        let digit = chars.next()?;
                        if digit == '}' {
                            break;
                        }
                        seen = true;
                        value = value.checked_mul(16)?.checked_add(digit.to_digit(16)?)?;
                    }
                    if !seen {
                        return None;
                    }
                    char::from_u32(value)?
                }
                k @ ('x' | 'u') => {
                    let mut value = 0;
                    for _ in 0..if k == 'x' { 2 } else { 4 } {
                        value = value * 16 + chars.next()?.to_digit(16)?;
                    }
                    units.push(value as u16);
                    continue;
                }
                '0'..='9' => return None,
                other => other,
            };
        }
        units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    }
    String::from_utf16(&units).ok()
}
fn prev_attrs<'a>(mut node: Node<'_>, src: &'a str) -> Vec<&'a str> {
    let mut attrs = Vec::new();
    while let Some(prev) = node.prev_named_sibling() {
        node = prev;
        match prev.kind() {
            "attribute_item" => attrs.push(source(prev, src)),
            "line_comment" | "block_comment" => (),
            _ => break,
        }
    }
    attrs
}

fn segments(text: &str) -> Vec<String> {
    text.split("::").map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// Flatten a grouped use into its leaves, retaining every local binding.
fn use_leaves(node: Node<'_>, prefix: &[String], src: &str, out: &mut Vec<Leaf>) {
    let field = |name| node.child_by_field_name(name);
    match node.kind() {
        "scoped_use_list" => {
            let mut path = prefix.to_vec();
            if let Some(part) = field("path") {
                path.extend(segments(source(part, src)));
            }
            if let Some(list) = field("list") {
                use_leaves(list, &path, src, out);
            }
        }
        "use_list" => {
            for child in children(node).filter(|c| !c.is_extra()) {
                use_leaves(child, prefix, src, out);
            }
        }
        "use_as_clause" => {
            if let (Some(path), Some(alias)) = (field("path"), field("alias")) {
                let before = out.len();
                use_leaves(path, prefix, src, out);
                if let Some(leaf) = out.get_mut(before) {
                    leaf.alias = Some(source(alias, src).into());
                }
            }
        }
        _ => {
            let mut names = prefix.to_vec();
            if node.kind() != "self" || names.is_empty() {
                names.extend(segments(source(node, src)));
            }
            if !names.is_empty() {
                out.push(Leaf { names, line: node.start_position().row + 1, alias: None });
            }
        }
    }
}

fn test_identity(node: Node<'_>, src: &str) -> String {
    node.child_by_field_name("name")
        .or_else(|| node.child_by_field_name("arguments").and_then(|a| a.named_child(0)))
        .map(|n| source(n, src).to_owned())
        .unwrap_or_default()
}

struct Collector<'a> {
    src: &'a str,
    rust: bool,
    facts: FileFacts,
    // Node kind and token boundaries make different token sequences distinct.
    tokens: Vec<u8>,
    attribute_starts: std::collections::BTreeMap<usize, usize>,
    mechanical_edits: Vec<(Range<usize>, String)>,
}

impl Collector<'_> {
    fn site(
        &mut self,
        kind: SiteKind,
        node: Node<'_>,
        scope: &[String],
        leaves: Vec<Leaf>,
    ) -> Site {
        Site {
            kind,
            range: node.byte_range(),
            line: node.start_position().row + 1,
            scope: scope.to_vec(),
            leaves,
            js_bindings: vec![],
            js_locals: vec![],
            forwarded: vec![],
            public_use: false,
            published_use: false,
            published_mod: false,
            bound_uses: vec![],
            path_attr: None,
            path_attribute_span: None,
            declaration: None,
            private_mod_at: None,
        }
    }

    fn js_site(&mut self, node: Node<'_>) {
        if node.kind() != "string" {
            return;
        }
        let text = source(node, self.src);
        if text.len() < 2 {
            return;
        }
        let Some(specifier) = js_string(&text[1..text.len() - 1]) else {
            return;
        };
        let mut site = self.site(
            SiteKind::Js,
            node,
            &[],
            vec![Leaf { line: node.start_position().row + 1, names: vec![specifier], alias: None }],
        );
        if let Some(stmt) =
            node.parent().filter(|p| matches!(p.kind(), "import_statement" | "export_statement"))
        {
            let mut stack: Vec<_> = children(stmt)
                .filter(|c| {
                    matches!(c.kind(), "import_clause" | "export_clause" | "namespace_export")
                })
                .collect();
            while let Some(part) = stack.pop() {
                match part.kind() {
                    "import_specifier" | "export_specifier" => {
                        if let Some(name) = part.child_by_field_name("name") {
                            if stmt.kind() == "import_statement" {
                                let local = part.child_by_field_name("alias").unwrap_or(name);
                                site.js_locals.push(source(local, self.src).into());
                            } else {
                                let exposed = part.child_by_field_name("alias").unwrap_or(name);
                                site.forwarded.push((
                                    source(name, self.src).into(),
                                    source(exposed, self.src).into(),
                                ));
                            }
                            site.js_bindings.push(SymbolLocation {
                                line: name.start_position().row + 1,
                                symbol: source(name, self.src).into(),
                            });
                        }
                    }
                    "namespace_import" | "namespace_export" => {
                        if part.kind() == "namespace_import"
                            && let Some(name) = part.named_child(0)
                        {
                            site.js_locals.push(source(name, self.src).into());
                        }
                        site.js_bindings.push(SymbolLocation {
                            line: part.start_position().row + 1,
                            symbol: "*".into(),
                        })
                    }
                    "identifier" => {
                        site.js_locals.push(source(part, self.src).into());
                        site.js_bindings.push(SymbolLocation {
                            line: part.start_position().row + 1,
                            symbol: "default".into(),
                        });
                    }
                    _ => stack.extend(children(part)),
                }
            }
            if stmt.kind() == "export_statement" && site.js_bindings.is_empty() {
                site.forwarded.push(("*".into(), "*".into()));
            }
        }
        site.range = (site.range.start + 1)..(site.range.end - 1);
        self.mechanical_edits.push((site.range.clone(), "#source".into()));
        self.facts.sites.push(site);
    }

    fn rust_site(&mut self, node: Node<'_>, scope: &[String], in_path: bool) {
        let field = |key| node.child_by_field_name(key);
        match node.kind() {
            "use_declaration" => {
                if let Some(arg) = field("argument") {
                    let mut leaves = Vec::new();
                    use_leaves(arg, &[], self.src, &mut leaves);
                    // Preserve leaf names, aliases and comments in the mechanical comparison.
                    if !source(arg, self.src).contains('/') {
                        let bindings: Vec<_> =
                            leaves.iter().map(|l| (l.names.last(), &l.alias)).collect();
                        self.mechanical_edits.push((arg.byte_range(), format!("{bindings:?}")));
                    }
                    let mut site = self.site(SiteKind::Use, arg, scope, leaves);
                    site.public_use = scope.is_empty()
                        && children(node).any(|c| c.kind() == "visibility_modifier");
                    site.published_use = scope.is_empty() && unrestricted(node, self.src);

                    self.facts.sites.push(site);
                }
            }
            "mod_item" if field("body").is_none() => {
                if let Some(name) = field("name") {
                    let mut site = self.site(
                        SiteKind::Module,
                        name,
                        scope,
                        vec![Leaf {
                            line: name.start_position().row + 1,
                            names: vec![source(name, self.src).into()],
                            alias: None,
                        }],
                    );
                    let mut start = node.start_byte();
                    let mut before = node.prev_named_sibling();
                    while let Some(n) = before {
                        let text = source(n, self.src);
                        if n.kind() == "attribute_item" {
                            if let Some((key, value)) =
                                text.trim_start_matches("#[").trim_end_matches(']').split_once('=')
                                && key.trim() == "path"
                            {
                                site.path_attr = Some(value.trim().trim_matches('"').into());
                                site.path_attribute_span = Some(n.byte_range());
                            }
                        } else if !text.starts_with("///") && !text.starts_with("/**") {
                            break;
                        }
                        start = n.start_byte();
                        before = n.prev_named_sibling();
                    }
                    if !children(node).any(|c| c.kind() == "visibility_modifier") {
                        site.private_mod_at = Some(node.start_byte());
                    }
                    site.published_mod = unrestricted(node, self.src);
                    site.declaration = Some(start..node.end_byte());
                    self.facts.sites.push(site);
                }
            }
            "scoped_identifier" | "scoped_type_identifier" if !in_path => {
                // Generics are separate syntax nodes. Only replace a contiguous plain path.
                let mut path = node;
                while !simple_path(source(path, self.src)) {
                    let Some(next) = path
                        .child_by_field_name("path")
                        .or_else(|| path.child_by_field_name("type"))
                    else {
                        return;
                    };
                    path = next;
                }
                let names = segments(source(path, self.src));
                if names.len() > 1 {
                    let site = self.site(
                        SiteKind::Qualified,
                        path,
                        scope,
                        vec![Leaf { line: path.start_position().row + 1, names, alias: None }],
                    );
                    self.facts.sites.push(site);
                }
            }
            _ => {}
        }
    }

    fn record_exports(&mut self, n: Node<'_>) {
        let k = n.kind();
        let src = self.src;
        let field = |key| n.child_by_field_name(key);
        let name = field("name").map(|n| source(n, src));
        let loc = |symbol: &str| SymbolLocation {
            line: n.start_position().row + 1,
            symbol: symbol.into(),
        };
        let public = self.rust
            && (k.ends_with("_item") || k == "use_declaration")
            && children(n).any(|c| c.kind() == "visibility_modifier");
        let exported = if public && unrestricted(n, src) {
            Some(n)
        } else if k == "export_statement" {
            field("declaration")
        } else {
            None
        };
        if let Some(item) = exported
            && let Some(name) = item.child_by_field_name("name")
        {
            // Only signature fields enter an initializer prompt. Do not copy
            // literal initializers, default argument expressions or bodies.
            let visibility = children(item)
                .find(|c| c.kind() == "visibility_modifier")
                .map(|c| source(c, src))
                .unwrap_or("");
            let mut signature = format!("{} {} {}", visibility, item.kind(), source(name, src))
                .trim_start()
                .to_owned();
            if let Some(params) = item.child_by_field_name("parameters") {
                let types = children(params)
                    .map(|param| {
                        let ty = param
                            .child_by_field_name("type")
                            .map(|x| source(x, src))
                            .unwrap_or("_");
                        if ty.contains(['{', '=', '\n', '"', '\'', '`']) { "_" } else { ty }
                    })
                    .collect::<Vec<_>>();
                signature.push_str(&format!("({})", types.join(", ")));
            }
            if let Some(ret) = item.child_by_field_name("return_type") {
                let ty = source(ret, src);
                if !ty.contains(['{', '=', '\n', '"', '\'', '`']) {
                    signature.push(' ');
                    signature.push_str(ty);
                }
            }
            if self.rust {
                let mut contract = Vec::new();
                for part in children(item).filter(|n| {
                    matches!(n.kind(), "function_modifiers" | "type_parameters" | "where_clause")
                        || matches!(item.kind(), "type_item" | "const_item")
                            && item.child_by_field_name("type") == Some(*n)
                }) {
                    signature_tokens(part, src, &mut contract);
                }
                if !contract.is_empty() {
                    signature.push(' ');
                    signature.push_str(&digest(&contract));
                }
            }
            if let Some(hash) = member_signature(item, src) {
                signature.push(' ');
                signature.push_str(&hash);
            }
            self.facts.public_signatures.push(signature);
        }
        if public {
            if let Some(name) = name {
                self.facts.exports.push(loc(name));
                if unrestricted(n, src) {
                    self.facts.published_names.push(name.into());
                }
                if n.parent().is_some_and(|p| p.kind() == "source_file")
                    && matches!(
                        k,
                        "function_item"
                            | "const_item"
                            | "static_item"
                            | "type_item"
                            | "struct_item"
                            | "enum_item"
                    )
                    && children(n)
                        .any(|c| c.kind() == "visibility_modifier" && source(c, src).contains('('))
                    && prev_attrs(n, src).is_empty()
                {
                    self.facts.restricted_exports.push(loc(name));
                }
            }
            if k == "use_declaration"
                && let Some(site) = self.facts.sites.last()
            {
                if unrestricted(n, src) {
                    self.facts.published_names.extend(
                        site.leaves
                            .iter()
                            .filter_map(|l| l.alias.as_ref().or(l.names.last()))
                            .cloned(),
                    );
                }
                self.facts.exports.extend(
                    site.leaves
                        .iter()
                        .filter_map(|l| l.alias.as_ref().or(l.names.last()))
                        .map(|s| loc(s)),
                );
            }
        }
        if !self.rust && k == "export_statement" {
            if let Some(decl) = field("declaration") {
                if let Some(name) = decl.child_by_field_name("name") {
                    self.facts.exports.push(loc(source(name, src)));
                }
                for d in children(decl).filter(|c| c.kind() == "variable_declarator") {
                    if let Some(name) = d.child_by_field_name("name") {
                        self.facts.exports.push(loc(source(name, src)));
                    }
                }
            }
            if (0..n.child_count()).filter_map(|i| n.child(i as u32)).any(|c| c.kind() == "default")
            {
                self.facts.exports.push(loc("default"));
            }
        }
        if k == "export_specifier"
            && let Some(export) = field("alias").or_else(|| field("name"))
        {
            self.facts.exports.push(loc(source(export, src)));
        }
        if k == "namespace_export"
            && let Some(name) = n.named_child(0)
        {
            self.facts.exports.push(loc(source(name, src)));
        }
    }

    fn record_include(&mut self, args: Node<'_>) {
        // A macro nested in another macro's tokens has no macro_invocation
        // node. Its identifier, bang and argument tree are still siblings.
        let mut prev = args.prev_sibling();
        let mut previous = || {
            while prev.is_some_and(|p| p.is_extra()) {
                prev = prev.and_then(|p| p.prev_sibling());
            }
            let p = prev?;
            prev = p.prev_sibling();
            Some(p)
        };
        if previous().is_none_or(|p| source(p, self.src) != "!") {
            return;
        }
        let Some(name) = previous() else { return };
        if !matches!(
            source(name, self.src).rsplit("::").next(),
            Some("include" | "include_str" | "include_bytes")
        ) {
            return;
        }
        let literal = children(args).find(|p| !p.is_extra());
        let path = literal.and_then(|node| {
            let text = source(node, self.src);
            match node.kind() {
                "string_literal" => serde_json::from_str::<String>(text).ok(),
                "raw_string_literal" => {
                    text.find('"').zip(text.rfind('"')).map(|(a, b)| text[a + 1..b].into())
                }
                _ => None,
            }
            .map(|path| (node.byte_range(), path))
        });
        if let Some((span, path)) = path {
            self.facts.include_literals.push((span, path.clone()));
            self.facts.included_files.push(path);
        } else {
            self.facts.computed_include = true;
        }
    }

    fn record_tests(&mut self, n: Node<'_>) {
        let k = n.kind();
        let src = self.src;
        let field = |key| n.child_by_field_name(key);
        if k == "function_item" {
            let attrs = prev_attrs(n, src);
            if attrs.iter().any(|a| {
                let tag = a.trim_start_matches("#[").split(['(', ']']).next().unwrap_or("").trim();
                tag.rsplit("::").next() == Some("test")
            }) {
                self.facts.tests.test_fn_count += 1;
                self.facts.test_names.push(test_identity(n, src));
                self.facts
                    .test_ranges
                    .push((n.start_position().row + 1)..=(n.end_position().row + 1));
                if attrs.iter().any(|a| {
                    a.trim_start_matches("#[")
                        .split(['=', ']'])
                        .next()
                        .is_some_and(|tag| tag.trim() == "ignore")
                        || (a.contains("cfg_attr")
                            && a.split(|c: char| !c.is_alphanumeric() && c != '_')
                                .any(|w| w == "ignore"))
                }) {
                    self.facts.tests.ignored_or_skipped_count += 1;
                    self.facts.skips.push(test_identity(n, src));
                }
            }
        }
        if k == "macro_invocation"
            && let Some(mac) = field("macro")
        {
            let mac = source(mac, src).rsplit("::").next().unwrap_or("");
            if matches!(
                mac,
                "assert"
                    | "assert_eq"
                    | "assert_ne"
                    | "assert_matches"
                    | "debug_assert"
                    | "debug_assert_eq"
                    | "debug_assert_ne"
            ) {
                self.facts.tests.assertion_count += 1;
                let mut assertion = n;
                while let Some(parent) = assertion.parent().filter(|p| {
                    matches!(p.kind(), "member_expression" | "call_expression" | "await_expression")
                }) {
                    assertion = parent;
                }
                self.facts.assertions.push(digest(source(assertion, src).as_bytes()));
            }
        }
        if !self.rust
            && k == "call_expression"
            && let Some(callee) = field("function")
        {
            let func = source(callee, src);
            if matches!(func, "import" | "require")
                && let Some(s) = field("arguments").and_then(|a| a.named_child(0))
            {
                self.js_site(s);
            }
            let mut chain = func.split('.');
            let head = chain.next().unwrap_or("");
            let modifiers: Vec<_> = chain.collect();
            if matches!(head, "test" | "it" | "xtest" | "xit" | "fit" | "describe" | "xdescribe")
                && modifiers.iter().all(|v| {
                    matches!(
                        *v,
                        "skip"
                            | "todo"
                            | "only"
                            | "each"
                            | "concurrent"
                            | "serial"
                            | "fails"
                            | "failing"
                            | "skipIf"
                            | "runIf"
                    )
                })
            {
                if !matches!(head, "describe" | "xdescribe") {
                    self.facts.tests.test_fn_count += 1;
                    self.facts.test_names.push(test_identity(n, src));
                }
                if head.starts_with('x')
                    || head == "fit"
                    || modifiers.iter().any(|m| matches!(*m, "skip" | "skipIf" | "todo" | "only"))
                {
                    self.facts.tests.ignored_or_skipped_count += 1;
                    self.facts.skips.push(test_identity(n, src));
                }
            }
            if func == "expect" || func == "assert" || func.starts_with("assert.") {
                self.facts.tests.assertion_count += 1;
                let mut assertion = n;
                while let Some(parent) = assertion.parent().filter(|p| {
                    matches!(p.kind(), "member_expression" | "call_expression" | "await_expression")
                }) {
                    assertion = parent;
                }
                self.facts.assertions.push(digest(source(assertion, src).as_bytes()));
            }
        }
    }

    fn visit(&mut self, n: Node<'_>, scope: &mut Vec<String>, in_path: bool, depth: u32) -> u32 {
        let k = n.kind();
        if matches!(k, "line_comment" | "block_comment" | "comment" | "html_comment") {
            return 0;
        }
        let src = self.src;
        let txt = || source(n, src);
        let field = |name| n.child_by_field_name(name);
        let line = n.start_position().row + 1;
        let name = field("name").map(|x| source(x, src));
        if self.rust {
            if k == "token_tree" {
                self.record_include(n);
            }
            self.rust_site(n, scope, in_path);
        }
        if !self.rust
            && matches!(k, "import_statement" | "export_statement")
            && let Some(s) = field("source")
        {
            self.js_site(s);
        }
        let loc = |s: &str| SymbolLocation { line, symbol: s.to_owned() };
        self.record_exports(n);
        self.record_tests(n);
        if matches!(
            k,
            "identifier"
                | "type_identifier"
                | "field_identifier"
                | "shorthand_property_identifier"
                | "property_identifier"
        ) {
            // Exclude declaration names. Keep lexical references even when type inference is unavailable.
            let declaration = n.parent().is_some_and(|p| {
                p.child_by_field_name("name") == Some(n)
                    && (p.kind().ends_with("_item")
                        || p.kind().ends_with("_declaration")
                        || matches!(p.kind(), "method_definition" | "variable_declarator"))
            });
            if !declaration {
                self.facts.references.push(loc(txt()));
            }
        }
        let function = matches!(
            k,
            "function_item"
                | "closure_expression"
                | "function_declaration"
                | "function_expression"
                | "arrow_function"
                | "method_definition"
                | "generator_function"
                | "generator_function_declaration"
        );
        let item = function
            || (self.rust
                && ((k.ends_with("_item") && name.is_some())
                    || matches!(k, "impl_item" | "macro_definition")))
            || (!self.rust
                && (k.ends_with("_declaration") || k == "variable_declarator")
                && name.is_some());
        let token_start = self.tokens.len();
        // Rust attributes are siblings, but change the meaning of the item.
        // Their own tokens were already normalized during traversal.
        let mut hash_start = token_start;
        if item && self.rust {
            let mut previous = n.prev_named_sibling();
            while let Some(p) = previous {
                if matches!(p.kind(), "line_comment" | "block_comment") {
                    previous = p.prev_named_sibling();
                    continue;
                }
                if p.kind() != "attribute_item" {
                    break;
                }
                if let Some(start) = self.attribute_starts.get(&p.start_byte()) {
                    hash_start = *start;
                }
                previous = p.prev_named_sibling();
            }
        }
        if k == "attribute_item" {
            self.attribute_starts.insert(n.start_byte(), token_start);
        }
        self.tokens.extend_from_slice(&n.kind_id().to_le_bytes());
        if n.child_count() == 0
            || matches!(
                k,
                "string_literal" | "raw_string_literal" | "string" | "char_literal" | "regex"
            )
        {
            self.tokens.extend_from_slice(&(n.end_byte() - n.start_byte()).to_le_bytes());
            self.tokens.extend_from_slice(txt().as_bytes());
        }
        let branch = matches!(
            k,
            "if_expression"
                | "match_expression"
                | "match_arm"
                | "for_expression"
                | "while_expression"
                | "loop_expression"
                | "if_statement"
                | "switch_case"
                | "for_statement"
                | "for_in_statement"
                | "while_statement"
                | "do_statement"
                | "catch_clause"
                | "ternary_expression"
        );
        let depth = if function { 0 } else { depth };
        let mut complexity = if branch { 1 + depth } else { 0 };
        let inline = k == "mod_item" && field("body").is_some() && name.is_some();
        if inline {
            scope.push(name.unwrap().into());
        }
        let in_path = in_path
            || matches!(k, "use_declaration" | "scoped_identifier" | "scoped_type_identifier");
        for c in n.children(&mut n.walk()) {
            complexity += self.visit(c, scope, in_path, depth + u32::from(branch));
        }
        if inline {
            scope.pop();
        }
        self.tokens.push(0xff);
        if item {
            let label = name
                .or_else(|| {
                    n.parent().and_then(|p| p.child_by_field_name("name")).map(|x| source(x, src))
                })
                .unwrap_or(k);
            self.facts.items.push(Item {
                kind: k.into(),
                end_line: n.end_position().row + 1,
                start_column: n.start_position().column,
                end_column: n.end_position().column,
                name: label.into(),
                line,
                ast_hash: digest(&self.tokens[hash_start..]),
                complexity: function.then_some(complexity),
            });
        }
        if function { 0 } else { complexity }
    }
}

fn simple_path(path: &str) -> bool {
    path.chars().all(|c| c.is_alphanumeric() || matches!(c, ':' | '_' | '#') || c.is_whitespace())
}

fn tree(ext: &str, src: &str) -> Result<tree_sitter::Tree, String> {
    let lang = match ext {
        "rs" => tree_sitter_rust::LANGUAGE,
        "ts" | "mts" | "cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX,
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE,
        _ => return Err(format!("Unsupported language {ext}")),
    };
    let mut parser = Parser::new();
    parser.set_language(&lang.into()).map_err(|e| e.to_string())?;
    parser.parse(src, None).ok_or_else(|| "Parser cancelled".into())
}

/// Search only comment nodes in the cited line window. An import or string
/// literal that repeats the checker's quote does not establish written intent.
pub(crate) fn quoted_comment(ext: &str, src: &str, line: usize, quote: &str) -> bool {
    let Ok(tree) = tree(ext, src) else { return false };
    let first = line.saturating_sub(16);
    let last = line.saturating_add(14);
    let mut pending = vec![tree.root_node()];
    let mut comments = Vec::new();
    while let Some(node) = pending.pop() {
        let start = node.start_position().row;
        if start > last || node.end_position().row < first {
            continue;
        }
        if matches!(node.kind(), "line_comment" | "block_comment" | "comment") {
            for (offset, text) in source(node, src).lines().enumerate() {
                if (first..=last).contains(&(start + offset)) {
                    comments.push((
                        start + offset,
                        text.trim().trim_matches('/').trim_matches('*').trim(),
                    ));
                }
            }
        } else {
            pending.extend(children(node));
        }
    }
    comments.sort_by_key(|(row, _)| *row);
    let q = quote.split_whitespace().collect::<Vec<_>>().join(" ");
    !q.is_empty()
        && comments.chunk_by(|a, b| b.0 <= a.0 + 1).any(|block| {
            block
                .iter()
                .flat_map(|(_, s)| s.split_whitespace())
                .collect::<Vec<_>>()
                .join(" ")
                .contains(&q)
        })
}

pub(crate) fn parse(ext: &str, src: &str) -> Result<FileFacts, String> {
    let tree = tree(ext, src)?;
    let mut c = Collector {
        src,
        rust: ext == "rs",
        facts: FileFacts::default(),
        tokens: Vec::new(),
        attribute_starts: Default::default(),
        mechanical_edits: Vec::new(),
    };
    c.facts.has_parse_errors = tree.root_node().has_error();
    c.visit(tree.root_node(), &mut Vec::new(), false, 0);
    c.facts.tree_hash = digest(&c.tokens);
    let mut text = String::new();
    let mut end = 0;
    for (span, replacement) in c.mechanical_edits {
        text.push_str(&src[end..span.start]);
        text.push_str(&replacement);
        end = span.end;
    }
    text.push_str(&src[end..]);
    c.facts.mechanical_hash = digest(text.as_bytes());
    bind_references(tree.root_node(), src, &mut c.facts.sites);
    Ok(c.facts)
}

/// Resolve lexical uses only against imports visible in this file. Declarations
/// in a narrower block or function shadow the imported name in that scope.
fn bind_references(root: Node<'_>, src: &str, sites: &mut [Site]) {
    use std::collections::HashMap;
    struct Binding {
        owner: Range<usize>,
        site: usize,
        leaf: usize,
        original: String,
    }
    fn scope(node: Node<'_>) -> Node<'_> {
        std::iter::successors(Some(node), |p| p.parent())
            .find(|p| {
                matches!(
                    p.kind(),
                    "block" | "statement_block" | "declaration_list" | "program" | "source_file"
                )
            })
            .unwrap_or(node)
    }
    let mut imports: HashMap<String, Vec<Binding>> = HashMap::new();
    for (index, site) in sites.iter().enumerate() {
        match site.kind {
            SiteKind::Js => {
                for (name, local) in site.js_bindings.iter().zip(&site.js_locals) {
                    imports.entry(local.clone()).or_default().push(Binding {
                        owner: root.byte_range(),
                        site: index,
                        leaf: 0,
                        original: name.symbol.clone(),
                    });
                }
            }
            SiteKind::Use => {
                let Some(node) = root.descendant_for_byte_range(site.range.start, site.range.end)
                else {
                    continue;
                };
                for (i, leaf) in site.leaves.iter().enumerate() {
                    let Some(name) = leaf.names.last() else { continue };
                    let local = leaf.alias.as_ref().unwrap_or(name);
                    imports.entry(local.clone()).or_default().push(Binding {
                        owner: scope(node).byte_range(),
                        site: index,
                        leaf: i,
                        original: name.clone(),
                    });
                }
            }
            _ => (),
        }
    }
    if imports.is_empty() {
        return;
    }
    let mut shadows: HashMap<&str, Vec<Range<usize>>> = HashMap::new();
    let mut uses = Vec::new();
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "import_statement" | "use_declaration" => continue,
            "export_clause"
                if node.parent().is_some_and(|p| p.child_by_field_name("source").is_some()) =>
            {
                continue;
            }
            "identifier" | "type_identifier" | "shorthand_property_identifier" => (),
            _ => {
                pending.extend(children(node));
                continue;
            }
        }
        let name = source(node, src);
        if !imports.contains_key(name) {
            continue;
        }
        let Some(parent) = node.parent() else { continue };
        let mut ancestor = node;
        // Destructuring and typed parameters nest the binding identifier.
        while ancestor.parent().is_some_and(|p| {
            matches!(
                p.kind(),
                "tuple_pattern"
                    | "object_pattern"
                    | "array_pattern"
                    | "mut_pattern"
                    | "reference_pattern"
            )
        }) {
            ancestor = ancestor.parent().unwrap();
        }
        let decl = ancestor.parent().unwrap_or(parent);
        let is_param = matches!(decl.kind(), "formal_parameters" | "closure_parameters")
            || (matches!(
                decl.kind(),
                "required_parameter" | "optional_parameter" | "parameter" | "arrow_function"
            ) && ["pattern", "parameter", "name"]
                .iter()
                .any(|key| decl.child_by_field_name(key) == Some(ancestor)));
        let declared = decl.child_by_field_name("pattern") == Some(ancestor)
            || decl.child_by_field_name("name") == Some(ancestor)
                && (decl.kind().ends_with("_item")
                    || decl.kind().ends_with("_declaration")
                    || decl.kind() == "variable_declarator");
        if is_param {
            if let Some(fun) = std::iter::successors(Some(decl), |p| p.parent()).find(|p| {
                p.kind().contains("function")
                    || matches!(p.kind(), "method_definition" | "closure_expression")
            }) {
                shadows.entry(name).or_default().push(fun.byte_range());
            }
        } else if declared {
            let mut range = scope(decl).byte_range();
            if decl.kind() == "let_declaration" {
                range.start = decl.end_byte();
            }
            shadows.entry(name).or_default().push(range);
        } else if !matches!(parent.kind(), "attribute_item" | "use_as_clause")
            && !(matches!(parent.kind(), "scoped_identifier" | "scoped_type_identifier")
                && parent.child_by_field_name("name") == Some(node))
        {
            uses.push((name, node));
        }
    }
    for (name, node) in uses {
        let pos = node.start_byte();
        if shadows.get(name).is_some_and(|rs| rs.iter().any(|r| r.contains(&pos))) {
            continue;
        }
        let mut existing =
            imports[name].iter().filter(|b| b.owner.contains(&pos)).collect::<Vec<_>>();
        existing.sort_by_key(|b| b.owner.len());
        let Some(b) = existing.first() else { continue };
        if existing.get(1).is_some_and(|other| other.owner == b.owner) {
            continue;
        }
        let member = node
            .parent()
            .filter(|p| {
                p.kind() == "member_expression" && p.child_by_field_name("object") == Some(node)
            })
            .and_then(|p| p.child_by_field_name("property"));
        let symbol = if b.original == "*" {
            member.map(|p| source(p, src)).unwrap_or("*")
        } else {
            &b.original
        };
        sites[b.site].bound_uses.push((
            b.leaf,
            SymbolLocation { symbol: symbol.into(), line: node.start_position().row + 1 },
        ));
    }
}
