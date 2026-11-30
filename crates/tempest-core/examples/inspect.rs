//! Print what tempest-core reads from a Tempest data directory: repositories,
//! their workspaces, and the saved session. Read-only, apart from renaming a
//! session file it cannot parse, so point it at a copy:
//!
//! ```sh
//! cp -R ~/.config/tempest /tmp/tempest-copy
//! TEMPEST_CONFIG_DIR=/tmp/tempest-copy cargo run -p tempest-core --example inspect
//! ```

use tempest_core::config::{PathResolver, Paths};
use tempest_core::session_state::SessionStateStore;
use tempest_core::workspace::WorkspaceManager;

fn main() {
    let paths = Paths::from_env();
    println!("data directory: {}", paths.root().display());

    let mut session = SessionStateStore::new(&paths);
    session.load();
    let manager = WorkspaceManager::load(paths, PathResolver::default(), &|id| {
        session.is_repo_collapsed(id)
    });
    let config = manager.config();
    println!("workspace root: {}", config.workspace_root);
    println!("default pane:   {:?}", config.default_pane_kind);
    println!(
        "unknown config keys: {:?}",
        config.unknown.keys().collect::<Vec<_>>()
    );

    for repo in manager.repos() {
        let fold = if repo.is_expanded { "" } else { " (collapsed)" };
        println!("\n{} [{:?}] {}{fold}", repo.name, repo.vcs_type, repo.path);
        for workspace in manager.workspaces(&repo.id) {
            let tabs = session
                .pane_state(&workspace.path)
                .map(|tree| {
                    let kinds: Vec<&str> =
                        tree.tabs().iter().map(|tab| tab.kind.as_str()).collect();
                    format!("  tabs: {}", kinds.join(", "))
                })
                .unwrap_or_default();
            println!("  {:<28} {}{tabs}", workspace.name, workspace.path);
        }
    }

    match session.state() {
        Some(state) => println!(
            "\nsession: {} saved layouts, selected {:?}, dirty after load: {}",
            state.workspaces.len(),
            state.selected_workspace_path,
            session.is_dirty()
        ),
        None => println!("\nsession: none"),
    }
}
