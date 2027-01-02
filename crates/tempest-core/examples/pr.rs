//! Try the pull request functions against a real repository:
//!
//! ```sh
//! cargo run -p tempest-core --example pr -- defaults <worktree>
//! cargo run -p tempest-core --example pr -- open <worktree> <title> <body>
//! cargo run -p tempest-core --example pr -- update <worktree>
//! cargo run -p tempest-core --example pr -- lookup <worktree> <branch>
//! cargo run -p tempest-core --example pr -- detail <worktree> <branch>
//! cargo run -p tempest-core --example pr -- lists .
//! cargo run -p tempest-core --example pr -- review . <owner>/<repo> <number>
//! cargo run -p tempest-core --example pr -- threads . <owner>/<repo> <number>
//! cargo run -p tempest-core --example pr -- line-comment . <owner>/<repo> <number> <path> <line> <LEFT|RIGHT> <body>
//! cargo run -p tempest-core --example pr -- reply . <owner>/<repo> <number> <comment-id> <body>
//! ```
//!
//! `open` pushes the worktree's branch and opens a draft pull request,
//! so point it only at a repository meant for that.

use std::path::Path;

use tempest_core::config::{AppConfig, PathResolver};
use tempest_core::pr::{NewPr, Tools, default_title_and_body, lookup_pr_url, open_pr, update_pr};
use tempest_core::vcs::detect_vcs_type;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(command), Some(worktree)) = (args.first(), args.get(1)) else {
        eprintln!("usage: pr defaults|open|update|lookup|detail <worktree> ...");
        std::process::exit(2);
    };
    let worktree = Path::new(worktree);
    let tools = Tools::new(&AppConfig::default(), &PathResolver::default());
    let vcs = detect_vcs_type(worktree).expect("not a repository");
    let defaults = default_title_and_body(&tools, worktree, vcs);
    let outcome = match command.as_str() {
        "defaults" => defaults.map(|defaults| format!("{defaults:#?}")).map_err(|error| error.0),
        "open" => {
            let new = NewPr {
                title: args.get(2).cloned().unwrap_or_default(),
                body: args.get(3).cloned().unwrap_or_default(),
                draft: true,
                bookmark_name: defaults.ok().and_then(|defaults| defaults.bookmark_name),
            };
            open_pr(&tools, worktree, worktree, vcs, &new).map_err(|error| error.0)
        }
        "update" => {
            let bookmark = defaults.ok().and_then(|defaults| defaults.bookmark_name);
            update_pr(&tools, worktree, vcs, bookmark.as_deref(), None)
                .map(|()| "pushed".to_owned())
                .map_err(|error| error.0)
        }
        "lookup" => lookup_pr_url(&tools, worktree, args.get(2).map_or("", String::as_str)),
        "detail" => tempest_core::pr::detail::fetch(
            &tools,
            worktree,
            args.get(2).map_or("", String::as_str),
        )
        .map(|detail| format!("{detail:#?}"))
        .ok_or_else(|| "no pull request".to_owned()),
        // `worktree` is not used by these two; pass any directory.
        "lists" => {
            let lists = tempest_core::pr::review::fetch_lists(
                &tools,
                &tempest_core::pr::review::ListScope::default(),
            );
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
        // Fetches the pull request's head into tempest/pr-<number> in the worktree's repository.
        "fetch-review" => {
            let number = args.get(2).and_then(|n| n.parse().ok()).unwrap_or(0);
            tempest_core::pr::review::fetch_review_branch(&tools, worktree, None, number)
                .map(|review| format!("{review:#?}"))
        }
        "review" => {
            let (owner, repo) =
                args.get(2).and_then(|slug| slug.split_once('/')).unwrap_or(("", ""));
            let number = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(0);
            tempest_core::pr::review::fetch_detail(&tools, &[], owner, repo, number)
                .map(|detail| format!("{detail:#?}"))
        }
        "threads" => {
            let (owner, repo) =
                args.get(2).and_then(|slug| slug.split_once('/')).unwrap_or(("", ""));
            let number = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(0);
            tempest_core::pr::review::fetch_review_threads(&tools, owner, repo, number)
                .map(|threads| format!("{threads:#?}"))
        }
        // `line-comment` and `reply` post to GitHub: scratch repositories only.
        "line-comment" => {
            let (owner, repo) =
                args.get(2).and_then(|slug| slug.split_once('/')).unwrap_or(("", ""));
            let number = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(0);
            let path = args.get(4).cloned().unwrap_or_default();
            let line = args.get(5).and_then(|n| n.parse().ok()).unwrap_or(0);
            let side = match args.get(6).map(|s| s.to_ascii_uppercase()).as_deref() {
                Some("LEFT") => Ok(tempest_core::pr::review::DiffSide::Left),
                Some("RIGHT") => Ok(tempest_core::pr::review::DiffSide::Right),
                Some(other) => Err(format!("invalid side '{other}': expected LEFT or RIGHT")),
                None => Err("missing side: expected LEFT or RIGHT".to_owned()),
            };
            let body = args.get(7).cloned().unwrap_or_default();
            side.and_then(|side| {
                tempest_core::pr::review::fetch_bare_detail(&tools, owner, repo, number).and_then(
                    |detail| {
                        let comment = tempest_core::pr::review::NewLineComment {
                            commit_id: detail.head_ref_oid,
                            path,
                            line,
                            side,
                            body,
                        };
                        tempest_core::pr::review::add_line_comment(
                            &tools, owner, repo, number, &comment,
                        )
                    },
                )
            })
            .map(|()| "done".to_owned())
        }
        "reply" => {
            let (owner, repo) =
                args.get(2).and_then(|slug| slug.split_once('/')).unwrap_or(("", ""));
            let number = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(0);
            let comment_id = args.get(4).and_then(|n| n.parse().ok()).unwrap_or(0);
            let body = args.get(5).map_or("", String::as_str);
            tempest_core::pr::review::reply_to_comment(
                &tools, owner, repo, number, comment_id, body,
            )
            .map(|()| "done".to_owned())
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
