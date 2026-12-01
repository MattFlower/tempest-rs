//! Try the pull request functions against a real repository:
//!
//! ```sh
//! cargo run -p tempest-core --example pr -- defaults <workspace>
//! cargo run -p tempest-core --example pr -- open <workspace> <title> <body>
//! cargo run -p tempest-core --example pr -- update <workspace>
//! cargo run -p tempest-core --example pr -- lookup <workspace> <branch>
//! cargo run -p tempest-core --example pr -- detail <workspace> <branch>
//! cargo run -p tempest-core --example pr -- lists .
//! cargo run -p tempest-core --example pr -- review . <owner>/<repo> <number>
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
        // `workspace` is not used by these two; pass any directory.
        "lists" => {
            let lists = tempest_core::pr::review::fetch_lists(&tools);
            let line = |name: &str, prs: &[tempest_core::pr::review::ListedPr]| {
                let titles: Vec<String> = prs
                    .iter()
                    .take(3)
                    .map(|pr| format!("{}/{}#{}", pr.owner, pr.repo, pr.number))
                    .collect();
                format!("{name}: {} ({})", prs.len(), titles.join(", "))
            };
            match lists.error {
                Some(error) => Err(error),
                None => Ok([
                    line("authored", &lists.authored),
                    line("needs my review", &lists.needs_my_review),
                    line("needs team review", &lists.needs_team_review),
                ]
                .join("\n")),
            }
        }
        // `ready` and `comment` change the pull request: scratch repositories only.
        "ready" | "comment" => {
            let (owner, repo) =
                args.get(2).and_then(|slug| slug.split_once('/')).unwrap_or(("", ""));
            let number = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(0);
            use tempest_core::pr::review::{ReviewEvent, mark_ready, submit_review};
            let done = if command == "ready" {
                mark_ready(&tools, owner, repo, number)
            } else {
                let body = args.get(4).map_or("", String::as_str);
                submit_review(&tools, owner, repo, number, ReviewEvent::Comment, body)
            };
            done.map(|()| "done".to_owned())
        }
        // Fetches the pull request's head into tempest/pr-<number> in the workspace's repository.
        "fetch-review" => {
            let number = args.get(2).and_then(|n| n.parse().ok()).unwrap_or(0);
            tempest_core::pr::review::fetch_review_branch(&tools, workspace, None, number)
                .map(|review| format!("{review:#?}"))
        }
        "review" => {
            let (owner, repo) =
                args.get(2).and_then(|slug| slug.split_once('/')).unwrap_or(("", ""));
            let number = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(0);
            tempest_core::pr::review::fetch_detail(&tools, &[], owner, repo, number)
                .map(|detail| format!("{detail:#?}"))
        }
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
