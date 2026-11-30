//! Print what agents did to a file, from the real session history:
//!
//! ```sh
//! cargo run -p tempest-history --example context -- <file> [workspace]
//! ```
//!
//! Caches are kept in `$TEMPEST_CONFIG_DIR` (or the default data directory).

use std::time::Instant;

use tempest_core::config::{PathResolver, Paths, home_dir};
use tempest_history::ai_context::{ChangeDetail, context_for_file, timeline_of};
use tempest_history::antigravity_store::AntigravityStore;
use tempest_history::claude_store::ClaudeStore;
use tempest_history::codex_store::CodexStore;
use tempest_history::pi_store::PiStore;
use tempest_history::{Aggregator, Scope};

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(file) = args.next() else {
        eprintln!("usage: context <file> [workspace]");
        std::process::exit(2);
    };
    let workspace = args.next();
    let (home, paths, resolver) = (home_dir(), Paths::from_env(), PathResolver::default());
    let mut aggregator = Aggregator::default();
    aggregator.register(Box::new(ClaudeStore::new(
        home.join(".claude"),
        paths.history_cache_file(),
        &resolver,
    )));
    aggregator.register(Box::new(CodexStore::new(
        home.join(".codex/sessions"),
        paths.codex_history_cache_file(),
        &resolver,
    )));
    aggregator.register(Box::new(PiStore::new(
        home.join(".pi/agent/sessions"),
        paths.pi_history_cache_file(),
        &resolver,
    )));
    aggregator.register(Box::new(AntigravityStore::new(
        &home.join(".gemini/antigravity-cli"),
        paths.antigravity_history_cache_file(),
        &resolver,
    )));

    let started = Instant::now();
    aggregator.initialize_all();
    for provider in aggregator.providers() {
        let count = provider.sessions(Scope::All, None).len();
        println!("{:?}: {count} sessions", provider.id());
    }
    println!("scanned in {:?}", started.elapsed());

    let started = Instant::now();
    let Some(context) = context_for_file(&mut aggregator, &file, workspace.as_deref()) else {
        println!("no agent changed {file} ({:?})", started.elapsed());
        return;
    };
    let timeline = timeline_of(&context);
    println!(
        "{} changes in {} sessions ({:?})",
        context.total_changes,
        context.sessions.len(),
        started.elapsed()
    );
    for change in &timeline.changes {
        let what = match &change.detail {
            ChangeDetail::Edit { old_string, new_string } => {
                format!(
                    "edit, {} lines for {}",
                    new_string.lines().count(),
                    old_string.lines().count()
                )
            }
            ChangeDetail::Write { full_content } => {
                format!("write, {} lines", full_content.lines().count())
            }
            ChangeDetail::Unknown { summary } => format!("unknown: {summary}"),
        };
        println!(
            "{:>3}  {}  {}  {what}",
            change.index + 1,
            change.timestamp.as_deref().unwrap_or("-"),
            change.tool_name
        );
    }
}
