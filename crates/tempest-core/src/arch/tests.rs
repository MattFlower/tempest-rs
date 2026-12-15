use std::fs;
use std::path::Path;
use std::process::Command;

use super::check::*;
use super::config::*;
use super::graph::Graph;
use super::move_item::move_file_and_rewrite_imports as move_file;
use super::syntax::parse;

fn put(root: &Path, path: &str, text: &str) {
    let dest = root.join(path);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, text).unwrap();
}

const POLICY: &str = r#"
version = 1
[[modules]]
name="a"
paths=["a/**"]
entrypoints=["a/index.ts"]
remediation="Use a's public API."
[[modules]]
name="b"
paths=["b/**"]
entrypoints=["b/index.ts"]
allow_deps=["a"]
remediation="Use b's public API."
"#;

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

fn rust_repo(root: &Path) {
    put(root, "Cargo.toml", "[workspace]\nmembers=['app','shared']\n");
    put(
        root,
        "app/Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n[dependencies]\ncommon={path='../shared',package='shared-crate'}",
    );
    put(
        root,
        "shared/Cargo.toml",
        "[package]\nname='shared-crate'\nversion='1.0.0'\n[lib]\npath='lib/lib.rs'",
    );
    put(root, "shared/lib/lib.rs", "pub mod service;");
    put(root, "shared/lib/service.rs", "pub fn call() {}");
    put(root, "app/src/lib.rs", "pub mod front;\npub mod back;\n");
    put(root, "app/src/front/mod.rs", "pub mod old;\npub mod sibling;\n");
    put(root, "app/src/front/sibling.rs", "pub fn helper() {}");
    put(
        root,
        "app/src/front/old.rs",
        "use super::sibling::helper;\npub(crate) fn work() { helper(); }\n",
    );
    put(
        root,
        "app/src/back.rs",
        "use crate::front::{old::work, sibling::helper};\nuse common::service::call;\nfn go(){ work(); helper(); call(); }\n",
    );
}

#[test]
fn rust_cargo_root_alias_modules_groups_and_inline_scopes() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    rust_repo(r);
    put(r, "app/src/extra.rs", "pub struct Extra;");
    put(
        r,
        "app/src/lib.rs",
        "pub mod front; pub mod back; #[path=\"extra.rs\"] mod different; mod nested {use super::different::Extra;}\n",
    );
    let g = Graph::build(r, None).unwrap();
    for (a, b) in [
        ("app/src/lib.rs", "app/src/extra.rs"),
        ("app/src/back.rs", "app/src/front/old.rs"),
        ("app/src/front/old.rs", "app/src/front/sibling.rs"),
        ("app/src/back.rs", "shared/lib/service.rs"),
    ] {
        assert!(g.edges.iter().any(|e| e.from_file == a && e.to_file == b), "{a} -> {b}");
    }
    assert!(g.files["app/src/front/old.rs"].facts.exports.iter().any(|e| e.symbol == "work"));
    assert!(g.references("work").any(|(path, s)| path == "app/src/back.rs" && s.line == 3));
}

#[test]
fn ts_barrels_aliases_dynamic_imports_and_cache_invalidation() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    let cache = tempfile::tempdir().unwrap();
    put(r, "tsconfig.json", r#"{"compilerOptions":{"baseUrl":".","paths":{"~/*":["src/*"]}}}"#);
    put(r, "src/lib/index.ts", "export { value } from './value.js';");
    put(r, "src/lib/value.ts", "export const value=1;");
    put(
        r,
        "src/use.tsx",
        "import { value } from '~/lib';\nconst load=()=>import('./later');\nexport const v=<i>{value}</i>;",
    );
    let graph = Graph::build(r, Some(cache.path())).unwrap();
    assert_eq!(graph.stats.cached, 0);
    assert!(
        graph.edges.iter().any(|e| e.to_file == "src/lib/index.ts" && e.from_file == "src/use.tsx")
    );
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.to_file == "src/lib/value.ts" && e.from_file == "src/lib/index.ts")
    );
    assert!(graph.files["src/lib/index.ts"].facts.exports.iter().any(|s| s.symbol == "value"));
    put(r, "src/later.jsx", "export const later=<b/>;");
    let warm = Graph::build(r, Some(cache.path())).unwrap();
    assert_eq!((warm.stats.parsed, warm.stats.cached), (1, 3));
    assert!(warm.edges.iter().any(|e| e.line == 2 && e.to_file == "src/later.jsx"));
    put(
        r,
        "tsconfig.json",
        r#"{"compilerOptions":{"baseUrl":"src","paths":{"~/*":["missing/*"]}}}"#,
    );
    assert!(
        !Graph::build(r, Some(cache.path()))
            .unwrap()
            .edges
            .iter()
            .any(|e| e.to_file == "src/lib/index.ts")
    );
}

#[test]
fn metrics_hashes_and_path_only_changes() {
    let rust = "#[tokio::test]\n#[ignore]\nasync fn behavior(){if ready(){while active(){assert_eq!(a,b);}}}";
    let before = parse("rs", rust).unwrap();
    assert_eq!(
        (
            before.tests.test_fn_count,
            before.tests.ignored_or_skipped_count,
            before.tests.assertion_count
        ),
        (1, 1, 1)
    );
    let f = &before.items[0];
    assert_eq!(f.complexity, Some(3));
    let pretty = rust.replace("if ready()", "/* hello */ if   ready()");
    assert_eq!(f.ast_hash, parse("rs", &pretty).unwrap().items[0].ast_hash);
    assert_ne!(f.ast_hash, parse("rs", &rust.replace("(a,b)", "(b,a)")).unwrap().items[0].ast_hash);
    let a = parse("rs", "use crate::a::Helper;\nfn go(){}").unwrap();
    assert!(
        a.differs_only_in_import_paths(&parse("rs", "use crate::b::Helper;\nfn go(){}").unwrap())
    );
    assert!(
        !a.differs_only_in_import_paths(&parse("rs", "use crate::b::Other;\nfn go(){}").unwrap())
    );
    let js = "import { x } from './a';\ntest.skip('x',()=>{expect(x).toBe(1);});";
    let a = parse("js", js).unwrap();
    assert_eq!(
        (a.tests.test_fn_count, a.tests.ignored_or_skipped_count, a.tests.assertion_count),
        (1, 1, 1)
    );
    assert!(a.differs_only_in_import_paths(&parse("js", &js.replace("'./a'", "'../b'")).unwrap()));
    assert!(
        !a.differs_only_in_import_paths(&parse("js", &js.replace("test.skip", "test")).unwrap())
    );
}

#[test]
fn check_freeze_tighten_and_scc_growth_in_files_and_modules() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, ARCHITECTURE, POLICY);
    put(r, "a/index.ts", "export * from '../b/internal';");
    put(r, "b/internal.ts", "export * from '../a';");
    let before = check_workspace(r, None, false).unwrap();
    assert_eq!(before.violations.len(), 4);
    let frozen = freeze_ratchet(r, None).unwrap();
    assert_eq!((frozen.allowed_legacy_edges.len(), frozen.allowed_legacy_sccs.len()), (2, 2));
    assert!(check_workspace(r, None, true).unwrap().passed());
    let bytes = fs::read(r.join(RATCHET)).unwrap();
    freeze_ratchet(r, None).unwrap();
    assert_eq!(fs::read(r.join(RATCHET)).unwrap(), bytes);
    put(r, "b/internal.ts", "export * from '../a'; export * from './other';");
    put(r, "b/other.ts", "export * from './internal';");
    let next = check_workspace(r, None, false).unwrap();
    assert!(
        next.violations
            .iter()
            .any(|v| matches!(v,Violation::Cycle{component,..} if component.members.len()==3))
    );
    assert_eq!(tighten_ratchet(r, None).unwrap(), frozen);
    put(r, "a/index.ts", "export const a=1;");
    assert!(check_workspace(r, None, true).unwrap().stale_ratchet);
    let tight = tighten_ratchet(r, None).unwrap();
    assert!(tight.allowed_legacy_edges.is_empty() && tight.allowed_legacy_sccs.is_empty());
    assert!(
        check_workspace(r, None, false)
            .unwrap()
            .violations
            .iter()
            .any(|v| matches!(v, Violation::Cycle { .. }))
    );
}

#[test]
fn new_internal_edge_in_existing_component_fails() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, ARCHITECTURE, "version=1\nmodules=[]");
    for (a, b) in [("a", "b"), ("b", "c"), ("c", "a")] {
        put(r, &format!("{a}.ts"), &format!("import './{b}';"));
    }
    freeze_ratchet(r, None).unwrap();
    put(r, "a.ts", "import './b'; import './c';");
    assert!(
        matches!(&check_workspace(r,None,false).unwrap().violations[..],[Violation::Cycle{component,..}] if component.max_edges==4)
    );
}

#[test]
fn diff_uses_base_ratchet_and_filters_unrelated_existing_debt() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    git(r, &["init", "-q"]);
    put(r, ARCHITECTURE, POLICY);
    put(r, "a/index.ts", "export * from '../b/internal';");
    put(r, "b/internal.ts", "export const value=42;");
    freeze_ratchet(r, None).unwrap();
    put(r, "a/untouched.ts", "export * from '../b/internal';");
    git(r, &["add", "."]);
    git(
        r,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-qm",
            "base",
        ],
    );
    put(r, "a/new.ts", "export * from '../b/internal';");
    freeze_ratchet(r, None).unwrap();
    let check = check_diff(r, "HEAD", None, false).unwrap();
    assert_eq!(check.violations.len(), 2);
    assert!(
        check
            .violations
            .iter()
            .all(|v| matches!(v,Violation::Edge{edge,..} if edge.from_file=="a/new.ts"))
    );
    assert!(check_diff(r, "missing-ref", None, false).is_err());
}

#[test]
fn cooldown_checks_real_source_lines_and_changed_hash() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, "doc", &format!("intent starts\n  here\n{}", "other\n".repeat(40)));
    assert!(verify_quote(r, "doc", 16, "intent starts here"));
    assert!(!verify_quote(r, "doc", 17, "intent starts here"));
    assert!(!verify_quote(r, "../doc", 1, "intent"));
    assert!(!verify_quote(r, "doc", 0, "intent"));
    let mut f = CooldownFile::default();
    f.insert(CooldownEntry {
        candidate_id: "c".into(),
        signal_kind: "dead".into(),
        files_hash: "h".into(),
        status: CooldownStatus::Intentional,
        quote_file: "doc".into(),
        quote_line: 1,
        quote_text: "intent starts".into(),
        decided_at: "now".into(),
    });
    f.save(r).unwrap();
    let f = CooldownFile::load(r).unwrap();
    assert!(f.get("c", "h").is_some() && f.get("c", "new").is_none());
    let g = ArchitectureConfig::parse(POLICY).unwrap().gardener;
    assert_eq!(
        (
            g.max_open_worktrees,
            g.max_non_mechanical_files,
            g.hotspot_window_days,
            g.hotspot_top_churn_pct
        ),
        (2, 8, 90, 25)
    );
}

#[test]
fn move_ts_preserves_outgoing_incoming_aliases_and_unrelated_strings() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, "tsconfig.json", r#"{"compilerOptions":{"paths":{"~/*":["./lib/*"]}}}"#);
    put(r, "lib/old.ts", "import { h } from './helper.js'; export {h};");
    put(r, "lib/helper.ts", "export const h=0;");
    let src = "export {h} from '~/old';\nconst lazy = () => import('./lib/old.js');\nconst note='./lib/old.js';";
    put(r, "main.ts", src);
    let preview = move_file(r, "lib/old.ts", "moved/new.ts", true, None).unwrap();
    assert_eq!(preview.files_changed.len(), 3);
    assert!(!r.join("moved").exists());
    assert_eq!(fs::read_to_string(r.join("main.ts")).unwrap(), src);
    move_file(r, "lib/old.ts", "moved/new.ts", false, None).unwrap();
    assert_eq!(
        fs::read_to_string(r.join("main.ts")).unwrap(),
        "export {h} from './moved/new';\nconst lazy = () => import('./moved/new.js');\nconst note='./lib/old.js';"
    );
    assert!(fs::read_to_string(r.join("moved/new.ts")).unwrap().contains("../lib/helper.js"));
    assert!(!r.join("lib/old.ts").exists());
    assert!(move_file(r, "moved/new.ts", "main.ts", false, None).is_err());
    assert!(move_file(r, "moved/new.ts", "../escape.ts", false, None).is_err());
}

#[test]
fn move_rust_relocates_declaration_and_grouped_import_and_rebases_super() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    rust_repo(r);
    move_file(r, "app/src/front/old.rs", "app/src/back/new.rs", false, None).unwrap();
    assert!(!fs::read_to_string(r.join("app/src/front/mod.rs")).unwrap().contains("mod old;"));
    let back = fs::read_to_string(r.join("app/src/back.rs")).unwrap();
    assert!(
        back.contains("pub mod new;")
            && back.contains("crate::back::new::work")
            && back.contains("crate::front::sibling::helper"),
        "{back}"
    );
    assert!(
        fs::read_to_string(r.join("app/src/back/new.rs"))
            .unwrap()
            .contains("use crate::front::sibling::helper;")
    );
    let graph = Graph::build(r, None).unwrap();
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.from_file == "app/src/back.rs" && e.to_file == "app/src/back/new.rs")
    );
}

#[test]
#[ignore = "times cold and warm parse caches on the current Tempest checkout"]
fn benchmark_workspace() {
    let cache = tempfile::tempdir().unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for label in ["cold", "warm"] {
        let graph = Graph::build(&root, Some(cache.path())).unwrap();
        eprintln!("{label} graph: {:?}, {} dependency locations", graph.stats, graph.edges.len());
    }
}

#[test]
fn moving_a_rust_parent_preserves_children_attributes_and_compiles() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(
        r,
        "lib.rs",
        "#[cfg(not(test))]\npub mod old;\npub mod next;\nfn call(){old::child::grand::run();}\n",
    );
    put(r, "old.rs", "pub mod child;\n");
    put(r, "old/child.rs", "pub mod grand;\n");
    put(r, "old/child/grand.rs", "pub fn run() {}");
    put(r, "next.rs", "");
    move_file(r, "old.rs", "next/renamed.rs", false, None).unwrap();
    assert!(!fs::read_to_string(r.join("lib.rs")).unwrap().contains("#[cfg"));
    assert!(fs::read_to_string(r.join("next.rs")).unwrap().contains("#[cfg(not(test))]"));
    let out = Command::new("rustc")
        .args(["--crate-type", "lib", "lib.rs"])
        .current_dir(r)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let rebuilt = Graph::build(r, None).unwrap();
    assert!(
        rebuilt.edges.iter().any(|e| e.from_file == "lib.rs" && e.to_file == "old/child/grand.rs")
    );
}

#[test]
fn external_bridge_does_not_preserve_an_obsolete_legacy_cycle() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, ARCHITECTURE, "version=1\nmodules=[]");
    put(r, "a.ts", "import './b';");
    put(r, "b.ts", "import './a';");
    freeze_ratchet(r, None).unwrap();
    put(r, "b.ts", "import './c';");
    put(r, "c.ts", "import './a';");
    assert!(tighten_ratchet(r, None).unwrap().allowed_legacy_sccs.is_empty());
    assert!(!check_workspace(r, None, false).unwrap().passed());
}

#[test]
fn move_to_a_dependency_rewrites_the_callers_crate_alias() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    rust_repo(r);
    put(r, "app/src/lib.rs", "pub mod tool; pub fn go(){tool::run();}");
    put(r, "app/src/tool.rs", "pub fn run(){}");
    move_file(r, "./app/src/tool.rs", "shared/lib/tool.rs", false, None).unwrap();
    assert!(fs::read_to_string(r.join("app/src/lib.rs")).unwrap().contains("common::tool::run()"));
    assert!(fs::read_to_string(r.join("shared/lib/lib.rs")).unwrap().contains("pub mod tool;"));
}

#[test]
fn diff_require_tight_accepts_a_ticket_that_prunes_obsolete_allowances() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    git(r, &["init", "-q"]);
    put(r, ARCHITECTURE, POLICY);
    put(r, "a/index.ts", "export * from '../b/internal';");
    put(r, "b/internal.ts", "export const b=0;");
    freeze_ratchet(r, None).unwrap();
    git(r, &["add", "."]);
    git(
        r,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-qm",
            "base",
        ],
    );
    put(r, "a/index.ts", "export const a=0;");
    assert!(check_diff(r, "HEAD", None, true).unwrap().stale_ratchet);
    tighten_ratchet(r, None).unwrap();
    assert!(check_diff(r, "HEAD", None, true).unwrap().passed());
}

#[test]
fn init_is_reproducible_bounds_clusters_and_freezes_a_green_policy() {
    use super::init::{InitOptions, initialize};
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    for i in 0..8 {
        put(r, &format!("group{i}/index.ts"), "export {f} from './internal';");
        put(
            r,
            &format!("group{i}/internal.ts"),
            &format!("import '../group{}/index';\nexport function f(){{}}", (i + 1) % 8),
        );
    }
    let preview =
        InitOptions { dry_run: true, diagram_path: Some(r.join("map.html")), ..Default::default() };
    let first = initialize(r, None, &preview, None).unwrap();
    assert!((5..=15).contains(&first.module_count));
    assert!(first.mermaid.unwrap().starts_with("flowchart LR"));
    assert!(fs::read_to_string(r.join("map.html")).unwrap().contains("Architecture dependencies"));
    assert!(!r.join(ARCHITECTURE).exists());
    assert!(!r.join(RATCHET).exists());
    let draft =
        initialize(r, None, &InitOptions { no_freeze: true, ..Default::default() }, None).unwrap();
    assert_eq!(draft.architecture_toml, first.architecture_toml);
    assert!(!r.join(RATCHET).exists());
    let ready = initialize(r, None, &InitOptions::default(), None).unwrap();
    assert!(ready.frozen && ready.legacy_cycles > 0);
    assert_eq!(ready.architecture_toml, first.architecture_toml);
    let config = ArchitectureConfig::load(r).unwrap();
    let dag = config
        .modules
        .iter()
        .flat_map(|m| m.allow_deps.iter().map(|to| (m.name.as_str(), to.as_str())));
    assert!(super::graph::components(dag).is_empty());
    let graph = Graph::build(r, None).unwrap();
    let owned = config.ownership(graph.files.keys()).unwrap();
    assert_eq!(owned.len(), 16);
    assert!(owned.iter().filter(|(p, _)| p.ends_with("/index.ts")).all(|(_, (_, entry))| *entry));
    assert!(check_workspace(r, None, true).unwrap().passed());
}

fn fixture_commit(root: &Path) {
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "-qm",
            "update",
        ],
    );
}

#[test]
fn scanner_combines_hotspots_cochanges_checklists_and_content_keyed_cooldown() {
    use super::scan::{Signal, scan};
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    git(r, &["init", "-q", "-b", "main"]);
    put(r, ARCHITECTURE, POLICY);
    put(
        r,
        "package.json",
        r#"{"main":"./a/index.ts","exports":"./b/cli.ts","bin":{"runner":"./b/bin.ts"}}"#,
    );
    put(r, "a/index.ts", "export * from './left';");
    put(r, "b/index.ts", "export * from './right';");
    put(r, "b/cli.ts", "export const cli=1;");
    put(r, "b/bin.ts", "export const bin=1;");
    put(r, "a/lost.ts", "export const orphan=1;");
    put(r, "a/sanity.test.ts", "import './testhelper';");
    put(r, "a/testhelper.ts", "export const helper=1;");
    put(r, "b/other.ts", "export const used=0;");
    put(r, "b/otherCaller.ts", "import {used} from './other';");
    put(r, "b/cold.ts", "import '../a/lost';");
    put(r, "a/cold.ts", "import '../b/cli';");
    // Four correlated changes to the legacy pair and a legitimate entrypoint pair.
    for i in 0..4 {
        put(
            r,
            "a/left.ts",
            &format!(
                "import {{\n used as alias\n}} from '../b/right';\nexport const value=alias+{i};"
            ),
        );
        put(r, "b/right.ts", &format!("import '../a/left';\nexport const used={i};"));
        put(r, "b/legal.ts", &format!("import '../a/index';\nexport const n={i};"));
        put(r, "a/index.ts", &format!("export * from './left';\nexport const m={i};"));
        fixture_commit(r);
    }
    freeze_ratchet(r, None).unwrap();
    let all = scan(r, None, None, false).unwrap();
    assert!(all.windows(2).all(|v| v[0].score >= v[1].score));
    assert!(all.iter().any(|c| c.signal_kind == Signal::DeleteDead && c.files == ["a/lost.ts"]));
    assert!(!all.iter().any(|c| c.signal_kind == Signal::DeleteDead
        && c.files.iter().any(|p| matches!(
            p.as_str(),
            "b/cli.ts" | "b/bin.ts" | "a/testhelper.ts" | "a/sanity.test.ts" | "a/index.ts"
        ))));
    assert!(
        all.iter()
            .any(|c| c.signal_kind == Signal::BreakRatchetEdge && c.evidence.contains("cycle"))
    );
    assert!(!all.iter().any(|c| c.signal_kind == Signal::BreakRatchetEdge
        && !c.evidence.contains("cycle")
        && c.files.iter().any(|p| p.ends_with("cold.ts"))));
    let shared = all
        .iter()
        .find(|c| {
            c.signal_kind == Signal::ExtractSharedContract && c.files == ["a/left.ts", "b/right.ts"]
        })
        .unwrap();
    assert_eq!(shared.recent_commits, 4);
    assert!(shared.evidence.contains("Jaccard 1.000"));
    assert!(shared.reference_checklist.iter().any(|s| s.file == "a/left.ts"
        && s.line == 2
        && s.symbol == "used"
        && s.target_file == "b/right.ts"));
    assert!(shared.reference_checklist.iter().any(|s| s.file == "a/left.ts"
        && s.line == 4
        && s.symbol == "used"
        && s.target_file == "b/right.ts"));
    assert!(!shared.reference_checklist.iter().any(|s| s.file == "b/otherCaller.ts"));
    assert!(!all.iter().any(|c| c.signal_kind == Signal::ExtractSharedContract
        && c.files == ["a/index.ts", "b/legal.ts"]));
    let mut cooldown = CooldownFile::default();
    cooldown.insert(CooldownEntry {
        candidate_id: shared.candidate_id.clone(),
        signal_kind: "ExtractSharedContract".into(),
        files_hash: shared.files_hash.clone(),
        status: CooldownStatus::Dismissed,
        quote_file: "a/left.ts".into(),
        quote_line: 1,
        quote_text: String::new(),
        decided_at: String::new(),
    });
    cooldown.save(r).unwrap();
    assert!(
        !scan(r, None, None, false).unwrap().iter().any(|c| c.candidate_id == shared.candidate_id)
    );
    put(r, "b/right.ts", "import '../a/left';\nexport const used=42;");
    let again = scan(r, None, None, false).unwrap();
    assert!(
        again
            .iter()
            .any(|c| c.candidate_id == shared.candidate_id && c.files_hash != shared.files_hash)
    );
    assert_eq!(scan(r, None, Some(1), false).unwrap()[0].candidate_id, again[0].candidate_id);
}

#[test]
fn scan_cochange_excludes_bulk_commits_and_low_jaccard() {
    use super::scan::{Signal, scan};
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    git(r, &["init", "-q", "-b", "main"]);
    put(r, ARCHITECTURE, POLICY);
    for i in 0..12 {
        put(r, "a/sparse.ts", &format!("export const a={i};"));
        if i < 4 {
            put(r, "b/sparse.ts", &format!("export const b={i};"));
        }
        fixture_commit(r);
    }
    for i in 0..4 {
        for j in 0..31 {
            put(r, &format!("docs/{j}.txt"), &i.to_string());
        }
        put(r, "a/bulk.ts", &format!("export const a={i};"));
        put(r, "b/bulk.ts", &format!("export const b={i};"));
        fixture_commit(r);
    }
    let out = scan(r, None, None, false).unwrap();
    assert!(out.iter().all(|c| c.signal_kind != Signal::ExtractSharedContract));
}

#[test]
fn compiler_witness_finds_private_dead_symbol_and_keeps_crate_and_test_roots() {
    use super::scan::{Signal, scan};
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, ARCHITECTURE, "version=1\nmodules=[]");
    put(r, "Cargo.toml", "[package]\nname='witness'\nversion='0.1.0'\nedition='2021'\n");
    put(r, "src/lib.rs", "mod inside;\nfn hidden_root() {}");
    put(r, "src/inside.rs", "fn private_unused() {}\npub(crate) fn exclusive() {}\n");
    put(r, "examples/example.rs", "fn main() {}");
    let graph_only = scan(r, None, None, false).unwrap();
    assert!(graph_only.iter().any(|c| c.symbol.as_deref() == Some("exclusive")));
    assert!(!graph_only.iter().any(|c| c.symbol.as_deref() == Some("private_unused")));
    let witnessed = scan(r, None, None, true).unwrap();
    assert!(witnessed.iter().any(|c| c.signal_kind == Signal::DeleteDead
        && c.symbol.as_deref() == Some("private_unused")
        && c.line == Some(1)
        && c.evidence.contains("dead_code")));
    assert!(
        !witnessed.iter().any(|c| c.files == ["src/lib.rs"] || c.files == ["examples/example.rs"])
    );
}

#[test]
fn init_refinement_gets_metadata_in_an_empty_directory_and_rejects_a_cycle() {
    use super::init::{InitOptions, initialize};
    use crate::config::{AppConfig, PathResolver};
    use crate::pr::understanding::{AgentContext, AgentInvocation, CommandRunner, ReviewAgentKind};
    use serde_json::{Value, json};
    struct Refiner {
        cyclic: bool,
    }
    impl CommandRunner for Refiner {
        fn run(
            &self,
            inv: &AgentInvocation,
            cwd: &Path,
            _: std::time::Duration,
        ) -> Result<String, String> {
            assert_eq!(fs::read_dir(cwd).unwrap().count(), 0);
            let prompt = inv.stdin.as_deref().unwrap();
            assert!(prompt.contains("publicFn") && !prompt.contains("BODY_ONLY_MARKER"));
            let groups: Vec<Value> =
                serde_json::from_str(prompt.split_once('\n').unwrap().1).unwrap();
            let modules:Vec<_>=groups.iter().enumerate().map(|(i,_)| {
                let deps:Vec<_>=if self.cyclic || i+1<groups.len() {vec![(i+1)%groups.len()]} else {vec![]};
                json!({"id":i,"name":format!("layer-{i}"),"allow_deps":deps,"remediation":"Call the public adapter."})
            }).collect();
            Ok(json!({"modules":modules}).to_string())
        }
    }
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    for i in 0..6 {
        put(
            r,
            &format!("group{i}/index.ts"),
            "export function publicFn(arg: number) {return 'BODY_ONLY_MARKER';}",
        );
    }
    let settings = AppConfig { claude_path: Some("/usr/bin/true".into()), ..Default::default() };
    let resolver = PathResolver::default();
    let options = InitOptions { dry_run: true, ..Default::default() };
    let deterministic = initialize(r, None, &options, None).unwrap();
    for cyclic in [false, true] {
        let context = AgentContext {
            config: &settings,
            resolver: &resolver,
            secrets: None,
            runner: &Refiner { cyclic },
        };
        let refined =
            initialize(r, None, &options, Some((&context, ReviewAgentKind::Claude))).unwrap();
        if cyclic {
            assert!(refined.refinement.contains("cyclic"), "{}", refined.refinement);
            assert_eq!(refined.architecture_toml, deterministic.architecture_toml);
        } else {
            assert_eq!(refined.refinement, "Claude");
            let policy = ArchitectureConfig::parse(&refined.architecture_toml).unwrap();
            assert!(policy.modules.iter().all(
                |m| m.name.starts_with("layer-") && m.remediation == "Call the public adapter."
            ));
        }
    }
}

#[test]
fn checklist_tracks_local_aliases_without_name_matches_in_shadowing_functions() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, "origin.ts", "export const value=1;");
    put(
        r,
        "caller.ts",
        "import {value as local} from './origin';\nexport const first=local;\nexport function other(local:number){\nreturn local;\n}\nexport const last=local;",
    );
    let g = Graph::build(r, None).unwrap();
    let all = g.reference_sites();
    let lines: Vec<_> =
        all["origin.ts"].iter().filter(|s| s.symbol == "value").map(|s| s.line).collect();
    assert_eq!(lines, [1, 2, 6]);
}

#[test]
fn scanner_distinguishes_private_named_exports_from_opaque_namespace_and_public_api() {
    use super::scan::scan;
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, ARCHITECTURE, POLICY);
    put(
        r,
        "a/index.ts",
        "import {called} from './internal';\nexport * from './api';\nexport const total=called();",
    );
    put(
        r,
        "a/internal.ts",
        "export function called(){return 2;}\nexport function redundantInternal(){}",
    );
    put(r, "a/api.ts", "export function externalContract(){}");
    let result = scan(r, None, None, false).unwrap();
    assert_eq!(
        result.iter().filter_map(|c| c.symbol.as_deref()).collect::<Vec<_>>(),
        ["redundantInternal"]
    );
}

#[test]
fn scan_keeps_literal_includes_and_skips_compiler_warnings_within_tests() {
    use super::scan::scan;
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, ARCHITECTURE, "version=1\nmodules=[]");
    put(r, "Cargo.toml", "[package]\nname='include_test'\nversion='0.1.0'\nedition='2021'");
    put(r, "src/lib.rs", "mod tests_and_helpers;\ninclude!(\"included.rs\");");
    put(r, "src/included.rs", "pub fn actual_api(){}");
    put(r, "src/tests_and_helpers.rs", "#[test]\nfn example(){ let never_read = 3; }");
    let out = scan(r, None, None, true).unwrap();
    assert!(
        out.iter()
            .all(|c| c.symbol.as_deref() != Some("never_read") && c.files != ["src/included.rs"])
    );
}

#[test]
fn checklists_follow_named_and_star_barrels_to_the_export() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, "source.ts", "export const original=1;");
    put(r, "barrel.ts", "export {original as api} from './source';");
    put(r, "index.ts", "export * from './barrel';");
    put(r, "user.ts", "import {api} from './index';\nexport const value=api;");
    let g = Graph::build(r, None).unwrap();
    let sites = g.reference_sites();
    assert!(
        sites["source.ts"]
            .iter()
            .any(|s| s.file == "user.ts" && s.line == 2 && s.symbol == "original")
    );
}

#[test]
fn review_page_collapses_only_verified_moves_and_keeps_semantics_visible() {
    use super::review_page::{build_review_page_html, classify};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    put(root, ARCHITECTURE, POLICY);
    put(root, "a/index.ts", "export {caller} from './caller';\n");
    put(root, "a/orphan.ts", "export const unused=3;");
    put(
        root,
        "a/old.ts",
        "export function kept(){ return 1; }\nexport function changed(){ return 2; }\n",
    );
    put(
        root,
        "a/caller.ts",
        "import {kept} from './old';\nexport function caller(){return kept();}\n",
    );
    fixture_commit(root);
    let before = Graph::build(root, None).unwrap();
    let candidate = super::scan::scan(root, None, None, false).unwrap().into_iter().next().unwrap();
    put(root, "a/new.ts", "export function kept(){\nreturn 1;\n}\n");
    put(root, "a/old.ts", "export function changed(){ return '<script>unsafe</script>'; }\n");
    put(
        root,
        "a/caller.ts",
        "import {kept} from './new';\nexport function caller(){return kept();}\n",
    );
    fs::remove_file(root.join("a/orphan.ts")).unwrap();
    git(root, &["add", "-A"]);
    let after = Graph::build(root, None).unwrap();
    let changes = classify(root, "HEAD", &before, &after).unwrap();
    assert!(changes.moves.iter().any(|(m, _)| m.contains("kept") && m.contains("a/new.ts:1–3")));
    // Each move says where it landed, and deleted files are named.
    assert_eq!(changes.move_targets.len(), changes.moves.len());
    assert!(changes.move_targets.contains(&("a/new.ts".to_owned(), 1)));
    assert_eq!(changes.deleted, ["a/orphan.ts"]);
    assert_eq!(changes.imports.len(), 1);
    assert_eq!(changes.imports[0].0, "a/caller.ts");
    let visible = changes.semantic.iter().map(|(_, s)| s.as_str()).collect::<String>();
    assert!(visible.contains("<script>") && !visible.contains("return 1;"));
    let html = build_review_page_html(
        "Review <API>",
        &candidate,
        "-1 legacy edge",
        &[],
        &[],
        &changes,
        Path::new("/some/tree"),
    );
    assert!(html.contains("&lt;script&gt;") && !html.contains("<script>"));
    assert!(html.find("Semantic changes").unwrap() < html.find("<details>").unwrap());
}

#[test]
fn cochange_gate_needs_a_new_common_legal_contract_for_both_files() {
    use super::{
        gates::{Baseline, evaluate_deterministic_gates},
        scan::{Signal, scan},
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    put(
        root,
        ARCHITECTURE,
        "version=1\nverify_cmd='true'\n[[modules]]\nname='a'\npaths=['a/**']\nentrypoints=['a/index.ts']\nallow_deps=['shared']\n[[modules]]\nname='b'\npaths=['b/**']\nentrypoints=['b/index.ts']\nallow_deps=['shared']\n[[modules]]\nname='shared'\npaths=['shared/**']\nentrypoints=['shared/*.ts']",
    );
    for m in ["a", "b"] {
        put(root, &format!("shared/{m}.ts"), "export const value=1;");
    }
    for i in 0..4 {
        for m in ["a", "b"] {
            put(
                root,
                &format!("{m}/index.ts"),
                &format!("import {{value}} from '../shared/{m}';\nexport const amount=value+{i};"),
            );
        }
        fixture_commit(root);
    }
    let candidate = scan(root, None, None, false)
        .unwrap()
        .into_iter()
        .find(|c| {
            c.signal_kind == Signal::ExtractSharedContract
                && c.files == ["a/index.ts", "b/index.ts"]
        })
        .unwrap();
    let base = Baseline::capture(root, None).unwrap();
    put(root, "shared/contract.ts", "export const value=1;");
    let update = "import {value} from '../shared/contract';\nexport const amount=value+3;";
    put(root, "a/index.ts", update);
    let gates = evaluate_deterministic_gates(root, &base, &candidate, None).unwrap();
    assert_eq!(gates.last().map(|g| (g.number, g.passed)), Some((2, false)));
    put(root, "b/index.ts", update);
    let gates = evaluate_deterministic_gates(root, &base, &candidate, None).unwrap();
    assert_eq!(gates.len(), 4, "{gates:?}");
    assert!(gates.iter().all(|g| g.passed), "{gates:?}");
}

#[test]
fn unavailable_parse_cache_allows_check_and_move() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, ARCHITECTURE, POLICY);
    put(r, "a/index.ts", "import './old';");
    put(r, "a/old.ts", "export {};");
    put(r, "cache", "not a directory");
    let cache = r.join("cache");
    assert!(check_workspace(r, Some(&cache), false).unwrap().passed());
    move_file(r, "a/old.ts", "a/new.ts", false, Some(&cache)).unwrap();
    assert_eq!(fs::read_to_string(r.join("a/index.ts")).unwrap(), "import './new';");
}

#[test]
fn move_preserves_runtime_extensions_for_ts_module_families() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    for (i, (runtime, source)) in
        [("jsx", "tsx"), ("mjs", "mts"), ("cjs", "cts"), ("js", "ts"), ("js", "tsx")]
            .into_iter()
            .enumerate()
    {
        put(r, &format!("m{i}.{source}"), "export {};");
        put(r, &format!("client{i}.ts"), &format!("import './m{i}.{runtime}';"));
        move_file(r, &format!("m{i}.{source}"), &format!("lib/m{i}.{source}"), false, None)
            .unwrap();
        assert_eq!(
            fs::read_to_string(r.join(format!("client{i}.ts"))).unwrap(),
            format!("import './lib/m{i}.{runtime}';")
        );
    }
}

#[test]
fn move_keeps_query_and_fragment_on_incoming_and_asset_imports() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, "src/old.ts", "import './template.html?raw#main';");
    put(r, "src/template.html", "<p>hi</p>");
    put(r, "client.ts", "import './src/old.js#worker';");
    move_file(r, "src/old.ts", "lib/new.ts", false, None).unwrap();
    assert_eq!(
        fs::read_to_string(r.join("lib/new.ts")).unwrap(),
        "import '../src/template.html?raw#main';"
    );
    assert_eq!(fs::read_to_string(r.join("client.ts")).unwrap(), "import './lib/new.js#worker';");
}

#[test]
fn moving_rust_keeps_literal_includes_and_refuses_computed_includes() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    rust_repo(r);
    for (name, content) in [("piece.rs", "const I:u8=0;"), ("data.txt", "hi")] {
        put(r, &format!("app/src/front/{name}"), content);
    }
    put(
        r,
        "app/src/front/old.rs",
        r##"include!("piece.rs"); pub(crate) fn work(){let _=include_str!(r#"data.txt"#);let _=include_bytes!("data.txt"); println!("{}",include_str!("data.txt"));}"##,
    );
    move_file(r, "app/src/front/old.rs", "app/src/back/new.rs", false, None).unwrap();
    let new = fs::read_to_string(r.join("app/src/back/new.rs")).unwrap();
    assert!(new.contains("../front/piece.rs") && new.matches("../front/data.txt").count() == 3);
    put(r, "app/src/back/new.rs", r#"include!(concat!("part",".rs"));"#);
    assert!(
        move_file(r, "app/src/back/new.rs", "app/src/front/again.rs", false, None)
            .unwrap_err()
            .contains("computed Rust include")
    );
    assert!(r.join("app/src/back/new.rs").exists());
}

#[test]
fn conditional_backings_both_resolve_children_and_follow_module_moves() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, "Cargo.toml", "[package]\nname='both'\nversion='0.1.0'");
    put(
        r,
        "src/lib.rs",
        r#"#[cfg(unix)] #[path="unix/platform.rs"] pub mod platform;
#[cfg(not(unix))] #[path="win/platform.rs"] pub mod platform;
pub mod common; pub fn go(){ crate::platform::child::run(); }"#,
    );
    put(r, "src/common.rs", "pub fn go(){}");
    for os in ["win", "unix"] {
        put(r, &format!("src/{os}/platform.rs"), "pub mod child;");
        put(r, &format!("src/{os}/child.rs"), "use crate::common::go; pub fn run(){go();}");
    }
    let graph = Graph::build(r, None).unwrap();
    for os in ["win", "unix"] {
        assert!(
            graph
                .edges
                .iter()
                .any(|e| e.from_file == "src/lib.rs" && e.to_file == format!("src/{os}/child.rs"))
        );
    }
    move_file(r, "src/common.rs", "src/renamed.rs", false, None).unwrap();
    for os in ["win", "unix"] {
        assert!(
            fs::read_to_string(r.join(format!("src/{os}/child.rs")))
                .unwrap()
                .contains("crate::renamed::go")
        );
    }
    move_file(r, "src/win/platform.rs", "src/windows/impl.rs", false, None).unwrap();
    let graph = Graph::build(r, None).unwrap();
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.from_file == "src/windows/impl.rs" && e.to_file == "src/win/child.rs")
    );
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.from_file == "src/unix/platform.rs" && e.to_file == "src/unix/child.rs")
    );
}

#[test]
fn forbidden_entrypoint_edge_does_not_suppress_cochange_candidate() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    git(r, &["init", "-q"]);
    put(r, ARCHITECTURE, POLICY);
    for i in 0..4 {
        put(r, "a/client.ts", &format!("import '../b/index'; export const a={i};"));
        put(r, "b/index.ts", &format!("export const b={i};"));
        fixture_commit(r);
    }
    let candidates = super::scan::scan(r, None, None, false).unwrap();
    assert!(candidates.iter().any(|c| c.signal_kind == super::scan::Signal::ExtractSharedContract
        && c.files == ["a/client.ts", "b/index.ts"]));
}

#[test]
fn gate_one_checks_only_published_rust_members_and_full_signatures() {
    use super::{
        gates::{Baseline, evaluate_deterministic_gates},
        scan::scan,
    };
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    git(r, &["init", "-q"]);
    put(r, ARCHITECTURE, "version=1\nmodules=[]");
    put(r, "Cargo.toml", "[package]\nname='api'\nversion='0.1.0'");
    put(r, "src/orphan.rs", "pub fn unused(){}");
    let fields = (0..40).map(|n| format!("pub field{n}: u8,")).collect::<String>();
    let original = format!(
        "pub struct Named {{ {fields} pub last: u8 }}\npub struct Pair(bool, pub u16);\npub enum Color {{ Red, Blue }}\npub trait Read {{ fn read(&self); }}\npub(crate) fn hidden(){{}}"
    );
    put(r, "src/lib.rs", &original);
    fixture_commit(r);
    let c = scan(r, None, None, false)
        .unwrap()
        .into_iter()
        .find(|c| c.files == ["src/orphan.rs"])
        .unwrap();
    let base = Baseline::capture(r, None).unwrap();
    for (was, now, allowed) in [
        ("pub(crate) fn hidden(){}", "pub(in crate) fn internal(){}", true),
        ("pub last: u8", "last: u8", false),
        ("pub u16", "u16", false),
        ("Red, Blue", "Red", false),
        ("fn read(&self);", "", false),
    ] {
        put(r, "src/lib.rs", &original.replace(was, now));
        let gates = evaluate_deterministic_gates(r, &base, &c, None).unwrap();
        assert_eq!(gates[0].passed, allowed, "{was}: {gates:?}");
    }
}

#[test]
fn focus_modifiers_and_test_manifest_changes_fail_gate_one() {
    use super::{
        gates::{Baseline, evaluate_deterministic_gates},
        scan::scan,
    };
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    git(r, &["init", "-q"]);
    put(r, ARCHITECTURE, POLICY);
    put(r, "package.json", r#"{"scripts":{"test":"vitest"}}"#);
    let cargo = "[package]\nname='verify'\nversion='0.1.0'";
    put(r, "Cargo.toml", cargo);
    put(r, "src/lib.rs", "");
    put(r, "a/index.ts", "export const entry=1;");
    put(r, "a/unused.ts", "export const unused=1;");
    let tests = "describe('all',()=>{it('one',()=>{});test('two',()=>{});});";
    put(r, "a/a.test.ts", tests);
    freeze_ratchet(r, None).unwrap();
    fixture_commit(r);
    let base = Baseline::capture(r, None).unwrap();
    let c = scan(r, None, None, false).unwrap().remove(0);
    for (p, text) in [
        ("a/a.test.ts", tests.replace("it(", "it.only(")),
        ("a/a.test.ts", tests.replace("test(", "test.only(")),
        ("a/a.test.ts", tests.replace("describe(", "describe.only(")),
        ("package.json", r#"{"scripts":{"test":"true"}}"#.into()),
        ("Cargo.toml", format!("{cargo}\nautotests=false")),
        ("Cargo.toml", format!("{cargo}\n[[test]]\nname='foo'\npath='foo.rs'")),
        (ARCHITECTURE, format!("{POLICY}\n# change")),
        (RATCHET, "{}".into()),
    ] {
        put(r, p, &text);
        let gates = evaluate_deterministic_gates(r, &base, &c, None).unwrap();
        assert!(!gates[0].passed, "Gate 1 accepted {text}");
        git(r, &["restore", "--staged", "--worktree", "--", p]);
    }
}

#[test]
fn moving_a_private_parent_keeps_existing_callers_and_descendant_super_paths_valid() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    put(
        root,
        "lib.rs",
        "mod old; pub mod next; pub fn helper() {} pub fn call(){old::child::run();}",
    );
    put(root, "old.rs", "pub mod child;");
    put(root, "old/child.rs", "use super::super::helper; pub fn run(){helper();}");
    put(root, "next.rs", "");
    move_file(root, "old.rs", "next/new.rs", false, None).unwrap();
    assert!(fs::read_to_string(root.join("next.rs")).unwrap().contains("pub(crate) mod new"));
    assert!(fs::read_to_string(root.join("old/child.rs")).unwrap().contains("use crate::helper"));
    let out = Command::new("rustc")
        .args(["--crate-type", "lib", "lib.rs"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn package_manifest_targets_are_immovable_and_scripts_are_reachable() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    put(r, ARCHITECTURE, POLICY);
    put(r, "a/src/widget.ts", "export {};");
    for field in ["main", "module", "exports", "bin", "types"] {
        let v = if matches!(field, "exports" | "bin") {
            serde_json::json!({"x":"./src/widget.js"})
        } else {
            serde_json::json!("./src/widget.js")
        };
        put(r, "a/package.json", &serde_json::json!({field:v}).to_string());
        assert!(
            move_file(r, "a/src/widget.ts", "a/src/new.ts", false, None)
                .unwrap_err()
                .contains("package.json"),
            "{field}"
        );
        assert!(r.join("a/src/widget.ts").is_file());
    }
    put(r, "a/package.json", r#"{"exports":{"./*":"./src/*.js"}}"#);
    assert!(
        move_file(r, "a/src/widget.ts", "a/src/new.ts", true, None)
            .unwrap_err()
            .contains("package.json")
    );
    put(
        r,
        "a/package.json",
        r#"{"main":"./src/widget.js","scripts":{"release":"node './scripts/release script.js' && node scripts/publish.ts"}}"#,
    );
    put(r, "a/scripts/release script.js", "import './helper.js';");
    put(r, "a/scripts/publish.ts", "export {};");
    put(r, "a/scripts/helper.js", "export {};");
    put(r, "a/scripts/dead.js", "export {};");
    let dead: Vec<_> = super::scan::scan(r, None, None, false)
        .unwrap()
        .into_iter()
        .filter(|c| c.signal_kind == super::scan::Signal::DeleteDead)
        .flat_map(|c| c.files)
        .collect();
    assert_eq!(dead, ["a/scripts/dead.js"]);
}

#[test]
fn moves_rewrite_incoming_rust_includes_for_js_and_rust_files() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(
        r,
        "lib.rs",
        r##"mod part; mod next; const A:&str=include_str!("assets/widget.ts"); const B:&[u8]=include_bytes!(r#"assets/widget.ts"#); include!("part.rs");"##,
    );
    put(r, "assets/widget.ts", "export {};");
    put(r, "part.rs", "");
    put(r, "next.rs", "");
    move_file(r, "assets/widget.ts", "ui/widget.ts", false, None).unwrap();
    move_file(r, "part.rs", "next/part.rs", false, None).unwrap();
    let src = fs::read_to_string(r.join("lib.rs")).unwrap();
    assert_eq!(src.matches("ui/widget.ts").count(), 2);
    assert!(src.contains("include!(\"next/part.rs\")"), "{src}");
}

#[test]
fn escaped_imports_are_resolved_and_rewritten_without_shadowing_or_changing_the_string() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(r, "src/Widget.tsx", "export {};");
    put(r, "lib/Widget.ts", "export {};");
    put(r, "client.ts", r#"import './src/\u0057\x69\u{64}get';"#);
    move_file(r, "src/Widget.tsx", "lib/Widget.tsx", false, None).unwrap();
    assert_eq!(fs::read_to_string(r.join("client.ts")).unwrap(), "import './lib/Widget.tsx';");
    let name = "lib/it's\\a\"widget.tsx";
    move_file(r, "lib/Widget.tsx", name, false, None).unwrap();
    let graph = Graph::build(r, None).unwrap();
    assert!(graph.edges.iter().any(|e| e.from_file == "client.ts" && e.to_file == name));
    assert!(!graph.files["client.ts"].facts.has_parse_errors);
}

#[test]
fn cargo_target_flags_limit_implicit_roots_and_keep_explicit_targets() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    put(
        r,
        "Cargo.toml",
        "[package]\nname='test-crate'\nversion='0.1.0'\nautobins=false\nautotests=false\nautoexamples=false\nautobenches=false\n[[example]]\nname='kept'\npath='examples/kept.rs'\n[[test]]\nname='integration'",
    );
    for file in [
        "src/main.rs",
        "src/bin/no.rs",
        "tests/no.rs",
        "examples/no.rs",
        "benches/no.rs",
        "examples/kept.rs",
        "tests/integration/main.rs",
    ] {
        put(r, file, "fn main(){}");
    }
    let graph = Graph::build(r, None).unwrap();
    assert_eq!(
        graph.rust.files.keys().collect::<Vec<_>>(),
        ["examples/kept.rs", "tests/integration/main.rs"]
    );
}

#[test]
fn local_child_shadows_dependency_and_undeclared_libraries_do_not_resolve() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    rust_repo(r);
    put(r, "app/src/lib.rs", "mod common; use common::Thing; use shared_crate::unavailable;");
    put(r, "app/src/common.rs", "pub struct Thing;");
    put(r, "shared/lib/lib.rs", "pub struct Thing; pub fn unavailable(){}");
    let g = Graph::build(r, None).unwrap();
    assert!(
        g.edges.iter().any(|e| e.from_file == "app/src/lib.rs" && e.to_file == "app/src/common.rs")
    );
    assert!(
        !g.edges
            .iter()
            .any(|e| e.from_file == "app/src/lib.rs" && e.to_file == "shared/lib/lib.rs")
    );
}

#[test]
fn gate_signatures_include_modifiers_generics_alias_targets_and_const_types() {
    for (a, b) in [
        ("pub fn f(){}", "pub async fn f(){}"),
        ("pub fn f(){}", "pub unsafe fn f(){}"),
        ("pub fn f(){}", "pub const fn f(){}"),
        ("pub fn f(){}", "pub extern \"C\" fn f(){}"),
        ("pub fn f<T>(){}", "pub fn f<T: Copy>(){}"),
        ("pub fn f<T>(){}", "pub fn f<T>() where T: Copy {}"),
        ("pub type Id=u32;", "pub type Id=String;"),
        ("pub const ID:u32=1;", "pub const ID:u64=1;"),
    ] {
        assert_ne!(
            parse("rs", a).unwrap().public_signatures,
            parse("rs", b).unwrap().public_signatures,
            "{b}"
        );
    }
    let sig = parse("ts", "export function f(arg: `PRIVATE_PARAM`): `PRIVATE_RESULT` {throw 0;}")
        .unwrap()
        .public_signatures
        .join(" ");
    assert!(!sig.contains("PRIVATE") && sig.contains("f"), "{sig}");
}

#[test]
fn a_proposal_writes_nothing_until_its_edited_policy_is_adopted() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("repo");
    put(&root, "a/index.ts", "export const a = 1;");
    put(&root, "a/inner.ts", "import { b } from '../b/inner';\nexport const c = b;");
    put(&root, "b/index.ts", "export * from './inner';");
    put(&root, "b/inner.ts", "export const b = 1;");
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "."]);
    git(&root, &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-qm", "start"]);
    let paths = crate::config::Paths::new(t.path().join("state"));
    let super::workbench::Proposed { report: proposal, state } =
        super::workbench::propose(&root, &paths, false).unwrap();
    assert_eq!(proposal.refinement, "deterministic");
    assert!(proposal.mermaid.is_some());
    assert!(!proposal.frozen);
    assert!(!root.join(ARCHITECTURE).exists() && !root.join(RATCHET).exists());
    assert!(!super::workbench::configured(&root));

    // A policy that does not parse is refused and nothing is written.
    assert!(super::workbench::confirm(&root, &paths, "version = 2", &state).is_err());
    assert!(!root.join(ARCHITECTURE).exists());

    // The preview of the edited policy is what confirming freezes.
    let (preview, mermaid) = super::workbench::measure(&root, &paths, POLICY).unwrap();
    assert!(mermaid.starts_with("flowchart"));
    assert!(!root.join(ARCHITECTURE).exists());

    // A policy written by someone else after the proposal is not replaced.
    put(&root, ".tempest/architecture.toml", POLICY);
    let error = super::workbench::confirm(&root, &paths, POLICY, &state).unwrap_err();
    assert!(error.contains("changed after this proposal"), "{error}");
    assert!(!root.join(RATCHET).exists());
    fs::remove_file(root.join(ARCHITECTURE)).unwrap();

    // The owner's edited policy is written as given, with today's debt frozen.
    let debt = super::workbench::confirm(&root, &paths, POLICY, &state).unwrap();
    assert_eq!(debt, preview);
    assert_eq!(fs::read_to_string(root.join(ARCHITECTURE)).unwrap(), POLICY);
    assert_eq!(RatchetFile::load(&root).unwrap(), debt);
    assert!(!debt.allowed_legacy_edges.is_empty());
    let health = super::workbench::health(&root, &paths).unwrap();
    assert!(health.report.violations.is_empty() && !health.report.stale_ratchet);
    assert_eq!(health.legacy_edges, debt.allowed_legacy_edges.len());
    assert_eq!(health.gardening.open, 0);

    // Fixing the deep import leaves an allowance that tightening removes.
    put(&root, "a/inner.ts", "export const c = 1;");
    assert!(super::workbench::health(&root, &paths).unwrap().report.stale_ratchet);
    let tightened = super::workbench::tighten(&root, &paths).unwrap();
    assert!(tightened.allowed_legacy_edges.is_empty());
    assert!(!super::workbench::health(&root, &paths).unwrap().report.stale_ratchet);
}

#[test]
fn scan_skips_locked_root_pub_mod_edges_but_keeps_use_and_private_mod_edges() {
    use super::scan::{Signal, scan};
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    git(r, &["init", "-q", "-b", "main"]);
    put(
        r,
        ARCHITECTURE,
        r#"
version = 1
[[modules]]
name = "root"
paths = ["src/lib.rs", "src/caller.rs"]
entrypoints = ["src/lib.rs"]
allow_deps = ["other"]
[[modules]]
name = "other"
paths = ["src/locked.rs", "src/private_child.rs", "src/entry.rs", "src/entry/**"]
entrypoints = ["src/entry.rs"]
"#,
    );
    put(r, "Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n");
    put(r, "src/locked.rs", "pub fn val() -> u8 { 1 }\n");
    put(r, "src/private_child.rs", "pub fn hidden() -> u8 { 2 }\n");
    put(r, "src/entry.rs", "pub mod imported;\n");
    put(r, "src/entry/imported.rs", "pub fn thing() -> u8 { 3 }\n");
    put(r, "src/caller.rs", "use crate::locked::val;\npub fn run() -> u8 { val() }\n");
    let lib = "pub mod caller;\npub mod entry;\npub mod locked;\nmod private_child;\nuse crate::entry::imported::thing;\npub fn top() -> u8 { private_child::hidden() + thing() }\n";
    put(r, "src/lib.rs", lib);
    freeze_ratchet(r, None).unwrap();
    fixture_commit(r);
    // Make src/lib.rs and src/caller.rs the top churn hotspots.
    put(r, "src/lib.rs", &format!("// touch\n{lib}"));
    put(r, "src/caller.rs", "// touch\nuse crate::locked::val;\npub fn run() -> u8 { val() }\n");
    fixture_commit(r);

    let candidates = scan(r, None, None, false).unwrap();
    let subjects: Vec<_> = candidates
        .iter()
        .filter(|c| c.signal_kind == Signal::BreakRatchetEdge)
        .map(|c| c.subject.as_str())
        .collect();
    assert!(
        !subjects.contains(&"DeepImport:src/lib.rs→src/locked.rs"),
        "pub mod on crate root cannot pass Gate 1 + Gate 2: {subjects:?}"
    );
    assert!(
        subjects.contains(&"DeepImport:src/lib.rs→src/private_child.rs"),
        "private mod declaration stays in the queue: {subjects:?}"
    );
    assert!(
        subjects.contains(&"DeepImport:src/lib.rs→src/entry/imported.rs"),
        "non-mod use import from crate root stays in the queue: {subjects:?}"
    );
    assert!(
        subjects.contains(&"DeepImport:src/caller.rs→src/locked.rs"),
        "regular caller import stays in the queue: {subjects:?}"
    );
}

#[test]
fn shell_env_merges_search_path_ahead_of_existing_path_without_duplicates() {
    let env = shell_env("/custom/bin::/usr/bin:/custom/bin:");
    let path = env.get("PATH").unwrap();
    assert!(path.starts_with("/custom/bin:/usr/bin"), "{path}");
    let entries: Vec<_> = path.split(':').collect();
    assert!(entries.iter().all(|entry| !entry.is_empty()), "empty PATH entry in {path}");
    let unique: std::collections::BTreeSet<_> = entries.iter().copied().collect();
    assert_eq!(entries.len(), unique.len(), "duplicate PATH entries in {path}");
}
