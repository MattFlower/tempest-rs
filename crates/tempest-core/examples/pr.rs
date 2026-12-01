//! Try the pull request functions against a real repository:
//!
//! ```sh
//! cargo run -p tempest-core --example pr -- defaults <workspace>
//! cargo run -p tempest-core --example pr -- open <workspace> <title> <body>
//! cargo run -p tempest-core --example pr -- update <workspace>
//! cargo run -p tempest-core --example pr -- lookup <workspace> <branch>
//! cargo run -p tempest-core --example pr -- detail <workspace> <branch>
//! ```
//!
//! `open` pushes the workspace's branch and opens a draft pull request,
//! so point it only at a repository meant for that.

use std::path::Path;

use tempest_core::config::{AppConfig, PathResolver};
use tempest_core::pr::{NewPr, Tools, default_title_and_body, lookup_pr_url, open_pr, update_pr};
use tempest_core::vcs::detect_vcs_type;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(command), Some(workspace)) = (args.first(), args.get(1)) else {
        eprintln!("usage: pr defaults|open|update|lookup|detail <workspace> ...");
        std::process::exit(2);
    };
    let workspace = Path::new(workspace);
    let tools = Tools::new(&AppConfig::default(), &PathResolver::default());
    let vcs = detect_vcs_type(workspace).expect("not a repository");
    let defaults = default_title_and_body(&tools, workspace, vcs);
    let outcome = match command.as_str() {
        "defaults" => defaults.map(|defaults| format!("{defaults:#?}")).map_err(|error| error.0),
        "open" => {
            let new = NewPr {
                title: args.get(2).cloned().unwrap_or_default(),
                body: args.get(3).cloned().unwrap_or_default(),
                draft: true,
                bookmark_name: defaults.ok().and_then(|defaults| defaults.bookmark_name),
            };
            open_pr(&tools, workspace, workspace, vcs, &new).map_err(|error| error.0)
        }
        "update" => {
            let bookmark = defaults.ok().and_then(|defaults| defaults.bookmark_name);
            update_pr(&tools, workspace, vcs, bookmark.as_deref())
                .map(|()| "pushed".to_owned())
                .map_err(|error| error.0)
        }
        "lookup" => lookup_pr_url(&tools, workspace, args.get(2).map_or("", String::as_str)),
        "detail" => tempest_core::pr::detail::fetch(
            &tools,
            workspace,
            args.get(2).map_or("", String::as_str),
        )
        .map(|detail| format!("{detail:#?}"))
        .ok_or_else(|| "no pull request".to_owned()),
        other => Err(format!("unknown command {other}")),
    };
    match outcome {
        Ok(text) => println!("{text}"),
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    }
}
