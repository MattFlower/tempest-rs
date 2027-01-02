//! Pull requests for a folder on another machine.
//!
//! The work is split where the access is. What reads or moves the work
//! itself runs on the host, in its clone, with the host's own access to
//! the remote (as placement's clones do): the branch, the remote's
//! address, the last commit's message, what is uncommitted, and the
//! push. What only needs `owner/repo` and a branch name runs here, with
//! this Mac's `gh` and its login: finding the branch's pull request,
//! asking GitHub about it, and opening one. Nothing is ever put into a
//! shell line on the host: every value goes there as an argument
//! ([`HostRunner`] has no shell between).
//!
//! Everything here blocks.

use std::path::Path;

use super::review::PushTarget;
use super::{Defaults, NewPr, Tools, parse_github_remote};
use crate::host_worktrees::{HostRunner, NETWORK, QUICK, SLOW, shown_address};

/// Run git in `folder` on the host and return what it printed, less
/// the one newline git ends a record with. A failure carries what git
/// said; an answer cut short or not valid UTF-8 is refused, since what is
/// read here names the refs that are pushed.
fn git(
    runner: &dyn HostRunner,
    folder: &str,
    args: &[&str],
    within: std::time::Duration,
) -> Result<String, String> {
    let mut argv = vec!["git"];
    argv.extend_from_slice(args);
    let out = runner.run(&argv, Some(folder), within)?;
    if !out.succeeded() {
        let said = out.reason();
        return Err(if said.is_empty() {
            format!("Command failed on the host: git {}", args.join(" "))
        } else {
            said
        });
    }
    if !out.is_complete_utf8() {
        return Err(format!(
            "The host's answer to git {} was cut short or not UTF-8.",
            args.join(" ")
        ));
    }
    let stdout = out.stdout.strip_suffix('\n').unwrap_or(&out.stdout);
    Ok(stdout.to_owned())
}

/// `owner/repo` of the host folder's `origin`, read there.
pub fn origin_slug(runner: &dyn HostRunner, folder: &str) -> Result<String, String> {
    // Out of reach is said as such; a git that answers "no" is no origin.
    let out = runner.run(&["git", "remote", "get-url", "origin"], Some(folder), QUICK)?;
    if !out.succeeded() || !out.is_complete_utf8() {
        return Err("Could not get git remote 'origin'.".to_owned());
    }
    let remote = out.stdout.trim();
    parse_github_remote(remote)
        .ok_or_else(|| format!("Could not parse GitHub remote from '{}'", shown_address(remote)))
}

/// Refuse when `origin` pushes to another GitHub repository than the one
/// its pull requests are asked of (a fork as the push address): the
/// branch would be published in one and looked for in the other.
fn check_push_urls(runner: &dyn HostRunner, folder: &str, owner_repo: &str) -> Result<(), String> {
    let urls = git(runner, folder, &["remote", "get-url", "--push", "--all", "origin"], QUICK)?;
    for url in urls.lines().map(str::trim).filter(|url| !url.is_empty()) {
        if let Some(slug) = parse_github_remote(url)
            && !slug.eq_ignore_ascii_case(owner_repo)
        {
            return Err(format!(
                "origin pushes to {slug} but fetches from {owner_repo}; Tempest opens pull requests only when both are the same repository. Nothing was pushed."
            ));
        }
    }
    Ok(())
}

/// The branch the host folder is on. `None` with a detached HEAD, or
/// when the host could not be asked.
pub fn current_branch(runner: &dyn HostRunner, folder: &str) -> Option<String> {
    current_branch_checked(runner, folder).ok().flatten()
}

/// Like [`current_branch`], distinguishing a confirmed detached HEAD
/// (`Ok(None)`) from a host/git error (`Err`).
pub fn current_branch_checked(
    runner: &dyn HostRunner,
    folder: &str,
) -> Result<Option<String>, String> {
    let branch = git(runner, folder, &["rev-parse", "--abbrev-ref", "HEAD"], QUICK)?;
    let branch = branch.trim_end_matches(['\r', '\n']);
    Ok((!branch.is_empty() && branch != "HEAD").then(|| branch.to_owned()))
}

/// What reading a host folder's branch and push target yielded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostBranchState {
    /// Checked out on `name`, pushed to `to`.
    OnBranch { name: String, to: PushTarget },
    /// Confirmed detached HEAD, or `git` ran on the host and reported no
    /// repository or unreadable output.
    Unread,
    /// The host could not be reached or the runner refused to execute.
    Unreachable,
}

/// Where `branch` checked out in `folder` on the host is pushed to,
/// using the same rule as on this Mac.
pub fn push_target(runner: &dyn HostRunner, folder: &str, branch: &str) -> PushTarget {
    push_target_checked(runner, folder, branch).unwrap_or(PushTarget::Unread)
}

/// Like [`push_target`], returning `Err(())` if the host became unreachable
/// (or the runner refused) while reading git state.
fn push_target_checked(
    runner: &dyn HostRunner,
    folder: &str,
    branch: &str,
) -> Result<PushTarget, ()> {
    let unreachable = std::cell::Cell::new(false);
    let run_git = |args: &[&str]| -> Option<String> {
        let mut argv = vec!["git", "-C", folder];
        argv.extend_from_slice(args);
        let out = match runner.run(&argv, None, QUICK) {
            Ok(out) => out,
            Err(_) => {
                unreachable.set(true);
                return None;
            }
        };
        (out.succeeded() && out.is_complete_utf8()).then_some(out.stdout)
    };
    let run_git_config = |args: &[&str]| -> Option<String> {
        let mut argv = vec!["git", "-C", folder];
        argv.extend_from_slice(args);
        let out = match runner.run(&argv, None, QUICK) {
            Ok(out) => out,
            Err(_) => {
                unreachable.set(true);
                return None;
            }
        };
        if !out.is_complete_utf8() {
            return None;
        }
        match out.code {
            Some(0) => Some(out.stdout),
            // Git says so when there are none.
            Some(1) => Some(String::new()),
            _ => None,
        }
    };
    let ssh_host = |name: &str| -> Option<String> {
        if name.is_empty() {
            return None;
        }
        let out = runner.run(&["ssh", "-G", "--", name], None, QUICK).ok()?;
        if !out.succeeded() || !out.is_complete_utf8() {
            return None;
        }
        out.stdout.lines().find_map(|line| line.strip_prefix("hostname ")).map(str::to_owned)
    };
    let target = super::review::push_target_from_git(branch, &run_git, &run_git_config, &ssh_host);
    if unreachable.get() {
        return Err(());
    }
    Ok(target.unwrap_or(PushTarget::Unread))
}

/// The GitHub repositories `branch` checked out in `folder` on the host
/// is pushed to, in lower case. Empty when that is not known; `None`
/// when it could not be read.
pub fn branch_slugs(runner: &dyn HostRunner, folder: &str, branch: &str) -> Option<Vec<String>> {
    push_target(runner, folder, branch).slugs()
}

/// Whether `branch` checked out in `folder` on the host is not the one of
/// that name in `owner_repo`, or nothing says it is: the pull request
/// there is then another's.
pub fn is_pushed_elsewhere(
    runner: &dyn HostRunner,
    folder: &str,
    branch: &str,
    owner_repo: &str,
) -> bool {
    let local = branch.trim_end_matches(['*', '?']);
    push_target(runner, folder, branch).branch_in(owner_repo, local) != Some(local)
}

/// Read both the checked-out branch and where it is pushed to for `folder`
/// on a host, distinguishing an unreachable host from a detached HEAD, a
/// non-repository or missing directory, or a subdirectory inside an enclosing
/// checkout.
pub fn read_branch_and_push_target(runner: &dyn HostRunner, folder: &str) -> HostBranchState {
    // Run `git -C <folder>` with `cwd: None` so a deleted folder fails with
    // git exit 128 (`Unread`) instead of a runner chdir error (`Unreachable`).
    // Checking `--is-inside-work-tree` and `--show-prefix` in the same call
    // refuses bare repos and subdirectories inside an enclosing checkout.
    let Ok(out) = runner.run(
        &[
            "git",
            "-C",
            folder,
            "rev-parse",
            "--is-inside-work-tree",
            "--show-prefix",
            "--abbrev-ref",
            "HEAD",
        ],
        None,
        QUICK,
    ) else {
        return HostBranchState::Unreachable;
    };
    if !out.succeeded() || !out.is_complete_utf8() {
        return HostBranchState::Unread;
    }
    let trimmed = out.stdout.strip_suffix('\n').unwrap_or(&out.stdout);
    let mut lines = trimmed.split('\n').map(|line| line.trim_end_matches('\r'));
    let (Some("true"), Some(""), Some(branch), None) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return HostBranchState::Unread;
    };
    if branch.is_empty() || branch == "HEAD" {
        return HostBranchState::Unread;
    }
    match push_target_checked(runner, folder, branch) {
        Ok(to) => HostBranchState::OnBranch { name: branch.to_owned(), to },
        Err(()) => HostBranchState::Unreachable,
    }
}

/// The branch, or why a pull request cannot be opened from it.
fn branch_for_pr(runner: &dyn HostRunner, folder: &str) -> Result<String, String> {
    current_branch_checked(runner, folder)?
        .ok_or_else(|| "This worktree is not on a branch.".to_owned())
}

/// The title and body a pull request for the host folder would start
/// with: the last commit's subject and body.
pub fn default_title_and_body(runner: &dyn HostRunner, folder: &str) -> Result<Defaults, String> {
    Ok(Defaults {
        title: git(runner, folder, &["log", "--format=%s", "-1"], QUICK)?.trim().to_owned(),
        body: git(runner, folder, &["log", "--format=%b", "-1"], QUICK)?.trim().to_owned(),
        bookmark_name: None,
    })
}

/// How many files have changes not yet committed (untracked ones too),
/// which a pull request would not carry.
pub fn uncommitted_files(runner: &dyn HostRunner, folder: &str) -> Result<usize, String> {
    let status =
        git(runner, folder, &["status", "--porcelain=v1", "-z", "--untracked-files=all"], SLOW)?;
    let mut fields = status.split('\0').filter(|field| !field.is_empty());
    let mut files = 0;
    while let Some(entry) = fields.next() {
        files += 1;
        // A rename or copy is followed by the name it had.
        if matches!(entry.as_bytes().first(), Some(b'R' | b'C')) {
            fields.next();
        }
    }
    Ok(files)
}

/// Push `local` to `remote` on `origin`, from the host. The branches are named
/// as full refs, not HEAD, so a checkout made meanwhile cannot send another
/// branch than the one GitHub is told about and a name can never be read as an
/// option. Sets `-u` only when pushing under the same name so explicit push
/// mappings are not overwritten.
fn push_as(runner: &dyn HostRunner, folder: &str, local: &str, remote: &str) -> Result<(), String> {
    let refspec = format!("refs/heads/{local}:refs/heads/{remote}");
    if local == remote {
        git(runner, folder, &["push", "-u", "origin", &refspec], NETWORK).map(|_| ())
    } else {
        git(runner, folder, &["push", "origin", &refspec], NETWORK).map(|_| ())
    }
}

fn push(runner: &dyn HostRunner, folder: &str, branch: &str) -> Result<(), String> {
    push_as(runner, folder, branch, branch)
}

/// Run `gh` here and return what it printed, trimmed.
fn gh(tools: &Tools, args: &[&str], cwd: &Path) -> Result<String, String> {
    super::run(&tools.gh, args, cwd).map_err(|error| error.0)
}

/// Push the host folder's work from the host and open a pull request
/// for it from here. `gh_cwd` is where `gh` runs on this Mac; the
/// repository is named, so it need not be a checkout. Returns the pull
/// request's address.
///
/// Everything that can refuse is asked before the push, so a refusal
/// leaves the remote as it was: a remote that is not GitHub or pushes to
/// another repository, a detached HEAD, the repository's default branch
/// (the push would land on it directly), and a branch that already has
/// an open pull request.
pub fn open_pr(
    tools: &Tools,
    runner: &dyn HostRunner,
    folder: &str,
    new: &NewPr,
    gh_cwd: &Path,
) -> Result<String, String> {
    let owner_repo = origin_slug(runner, folder)?;
    check_push_urls(runner, folder, &owner_repo)?;
    let head = branch_for_pr(runner, folder)?;
    let base = gh(
        tools,
        &[
            "repo",
            "view",
            &owner_repo,
            "--json",
            "defaultBranchRef",
            "--jq",
            ".defaultBranchRef.name",
        ],
        gh_cwd,
    )?;
    if base.is_empty() {
        return Err(format!("GitHub did not say what {owner_repo}'s default branch is."));
    }
    if head == base {
        return Err(format!(
            "This worktree is on {base}, the repository's default branch: make a branch for the pull request first. Nothing was pushed."
        ));
    }
    let head_arg = format!("--head={head}");
    let existing = gh(
        tools,
        &[
            "pr",
            "list",
            &head_arg,
            "--state=open",
            "--limit=1",
            "--repo",
            &owner_repo,
            "--json",
            "url",
            "--jq",
            ".[0].url // empty",
        ],
        gh_cwd,
    )?;
    if !existing.is_empty() {
        return Err(format!(
            "{head} already has a pull request: {existing}. Link it with Link Existing Pull Request…, then Create Pull Request pushes to it."
        ));
    }
    push(runner, folder, &head)?;
    let mut args = vec!["pr", "create"];
    if new.draft {
        args.push("--draft");
    }
    args.extend([
        "--repo",
        &owner_repo,
        "--base",
        &base,
        "--head",
        &head,
        "--title",
        &new.title,
        "--body",
        &new.body,
    ]);
    gh(tools, &args, gh_cwd)
}

/// Push more work from the host folder to the pull request `pr_url`,
/// once it is shown to be this folder's: in the repository `origin`
/// names, from that repository (not a fork), and from the branch the
/// folder is on. Otherwise nothing is pushed.
pub fn update_pr(
    tools: &Tools,
    runner: &dyn HostRunner,
    folder: &str,
    pr_url: &str,
    gh_cwd: &Path,
) -> Result<(), String> {
    let owner_repo = origin_slug(runner, folder)?;
    check_push_urls(runner, folder, &owner_repo)?;
    let head = branch_for_pr(runner, folder)?;
    let target = push_target(runner, folder, &head);
    if matches!(target, super::review::PushTarget::Unread) {
        return Err(format!(
            "Could not read Git push configuration for {head} on this host. Nothing was pushed."
        ));
    }
    let expected_head = target
        .branch_in(&owner_repo, &head)
        .ok_or_else(|| {
            format!(
                "Branch {head} is not configured to push to a branch in {owner_repo}. Nothing was pushed."
            )
        })?
        .to_owned();
    let (owner, repo, number) = super::review::parse_pr_reference(pr_url)
        .ok_or_else(|| format!("Not a pull request's address: {pr_url}"))?;
    let linked = format!("{owner}/{repo}");
    if !linked.eq_ignore_ascii_case(&owner_repo) {
        return Err(format!(
            "The linked pull request is in {linked}, but this folder's origin is {owner_repo}. Nothing was pushed."
        ));
    }
    let number = number.to_string();
    let viewed = gh(
        tools,
        &["pr", "view", &number, "--repo", &owner_repo, "--json", "headRefName,isCrossRepository"],
        gh_cwd,
    )?;
    let viewed: serde_json::Value = serde_json::from_str(&viewed)
        .map_err(|_| "Could not read the pull request from GitHub CLI output.".to_owned())?;
    let their_head = viewed["headRefName"].as_str().unwrap_or_default();
    if viewed["isCrossRepository"].as_bool() != Some(false) || their_head != expected_head {
        return Err(format!(
            "Pull request #{number} is from {their_head}, not from {expected_head} in {owner_repo}, the branch this folder is on. Nothing was pushed."
        ));
    }
    push_as(runner, folder, &head, &expected_head)
}

/// The address of the pull request the host folder's branch has, and
/// that branch.
pub fn lookup_pr_url(
    tools: &Tools,
    runner: &dyn HostRunner,
    folder: &str,
    gh_cwd: &Path,
) -> Result<(String, String), String> {
    let owner_repo = origin_slug(runner, folder)?;
    let head = branch_for_pr(runner, folder)?;
    let url = super::lookup_pr_url_in(tools, &owner_repo, &head, gh_cwd)?;
    Ok((url, head))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, PathResolver};
    use crate::host_worktrees::RunOutput;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::sync::Mutex;
    use std::time::Duration;

    /// A stand-in host: runs the program here, with no shell between,
    /// in a scratch home, and notes every argv it was given.
    struct Scratch {
        home: std::path::PathBuf,
        ran: Mutex<Vec<Vec<String>>>,
    }

    impl HostRunner for Scratch {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            _within: Duration,
        ) -> Result<RunOutput, String> {
            self.ran.lock().unwrap().push(argv.iter().map(|arg| (*arg).to_owned()).collect());
            let (program, arguments) = argv.split_first().ok_or("Nothing to run")?;
            let mut command = Command::new(program);
            command
                .args(arguments)
                .env("HOME", &self.home)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .stdin(std::process::Stdio::null());
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            let out = command.output().map_err(|error| error.to_string())?;
            Ok(RunOutput {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                truncated: false,
                stdout_lossy: false,
            })
        }
    }

    /// A machine that cannot be reached.
    struct Unreachable;

    impl HostRunner for Unreachable {
        fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
            Err("far: the machine is out of reach".to_owned())
        }
    }

    /// A checkout "on the host" whose `origin` says GitHub but pushes to
    /// a bare repository beside it, and a stand-in `gh` here that notes
    /// its arguments and the directory it ran in.
    struct Fixture {
        dir: tempfile::TempDir,
        tools: Tools,
        host: Scratch,
    }

    impl Fixture {
        /// `gh` notes each call's arguments by its subcommand
        /// (`gh-pr-create.log`), and answers from files set with
        /// [`Self::answer`]: `default` (the default branch, `main`),
        /// `existing` (an open pull request's address) and `view`.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let gh = root.join("gh");
            let script = format!(
                r#"#!/bin/sh
d='{}'
printf '%s\n' "$@" > "$d/gh-$1-$2.log"
pwd > "$d/gh.cwd"
case "$1 $2" in
"repo view") cat "$d/default" ;;
"pr list") cat "$d/existing" 2>/dev/null || true ;;
"pr view") cat "$d/view" ;;
"pr create") echo https://github.com/owner/repo/pull/7 ;;
esac
"#,
                root.display(),
            );
            std::fs::write(root.join("default"), "main\n").unwrap();
            std::fs::write(&gh, script).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let config = AppConfig {
                gh_path: Some(gh.to_string_lossy().into_owned()),
                // Git on this Mac must not be what is asked.
                git_path: Some("/nonexistent/git".into()),
                ..Default::default()
            };
            let home = root.join("home");
            std::fs::create_dir_all(&home).unwrap();
            let fixture = Self {
                tools: Tools::new(&config, &PathResolver::default()),
                host: Scratch { home, ran: Mutex::new(Vec::new()) },
                dir,
            };
            let bare = root.join("origin.git");
            fixture.git(&root, &["init", "-q", "--bare", "-b", "main", &bare.to_string_lossy()]);
            let work = fixture.folder();
            std::fs::create_dir_all(&work).unwrap();
            fixture.git(Path::new(&work), &["init", "-q", "-b", "main"]);
            for (key, value) in [
                ("user.name", "Tester"),
                ("user.email", "t@example.com"),
                ("commit.gpgsign", "false"),
            ] {
                fixture.git(Path::new(&work), &["config", key, value]);
            }
            fixture.git(
                Path::new(&work),
                &["remote", "add", "origin", "git@github.com:owner/repo.git"],
            );
            fixture.git(
                Path::new(&work),
                &["remote", "set-url", "--push", "origin", &bare.to_string_lossy()],
            );
            fixture
        }

        fn folder(&self) -> String {
            self.dir.path().join("work").to_string_lossy().into_owned()
        }

        fn git(&self, cwd: &Path, args: &[&str]) -> String {
            let done = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).trim().to_owned()
        }

        fn commit(&self, file: &str, message: &str) {
            let work = self.folder();
            std::fs::write(Path::new(&work).join(file), message).unwrap();
            self.git(Path::new(&work), &["add", "-A"]);
            self.git(Path::new(&work), &["commit", "-q", "-m", message]);
        }

        fn answer(&self, name: &str, text: &str) {
            std::fs::write(self.dir.path().join(name), text).unwrap();
        }

        /// The arguments of the last `gh <kind>` call, e.g. `pr-create`.
        fn gh_args(&self, kind: &str) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join(format!("gh-{kind}.log")))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn nothing_pushed(&self) {
            let bare = self.dir.path().join("origin.git");
            let refs = self.git(&bare, &["for-each-ref"]);
            assert!(refs.is_empty(), "nothing was pushed: {refs}");
        }

        fn pushed(&self, branch: &str) -> String {
            self.git(&self.dir.path().join("origin.git"), &["rev-parse", branch])
        }

        /// Where `gh` runs here: not the host folder, which is not here.
        fn gh_cwd(&self) -> std::path::PathBuf {
            let cwd = self.dir.path().join("here");
            std::fs::create_dir_all(&cwd).unwrap();
            cwd
        }
    }

    #[test]
    fn a_pull_request_is_pushed_from_the_host_and_opened_from_here() {
        let fixture = Fixture::new();
        let folder = fixture.folder();
        fixture.commit("a.txt", "base");
        fixture.git(Path::new(&folder), &["checkout", "-q", "-b", "feature/a;touch${IFS}x"]);
        fixture.commit("b.txt", "Fix the login\n\nIt failed on empty passwords.");
        std::fs::write(Path::new(&folder).join("loose.txt"), "not committed").unwrap();
        std::fs::write(Path::new(&folder).join("b.txt"), "changed").unwrap();

        let defaults = default_title_and_body(&fixture.host, &folder).unwrap();
        assert_eq!(defaults.title, "Fix the login");
        assert_eq!(defaults.body, "It failed on empty passwords.");
        assert_eq!(uncommitted_files(&fixture.host, &folder).unwrap(), 2);
        assert_eq!(
            current_branch(&fixture.host, &folder).as_deref(),
            Some("feature/a;touch${IFS}x")
        );

        let new = NewPr {
            title: "Fix the login; $(rm -rf ~)".into(),
            body: "Why.\n\n`How`.".into(),
            draft: true,
            bookmark_name: None,
        };
        let gh_cwd = fixture.gh_cwd();
        let url = open_pr(&fixture.tools, &fixture.host, &folder, &new, &gh_cwd).unwrap();
        assert_eq!(url, "https://github.com/owner/repo/pull/7");
        assert_eq!(
            fixture.gh_args("pr-create"),
            [
                "pr",
                "create",
                "--draft",
                "--repo",
                "owner/repo",
                "--base",
                "main",
                "--head",
                "feature/a;touch${IFS}x",
                "--title",
                "Fix the login; $(rm -rf ~)",
                "--body",
                "Why.",
                "",
                "`How`."
            ]
        );
        let ran_in = std::fs::read_to_string(fixture.dir.path().join("gh.cwd")).unwrap();
        assert_eq!(
            std::fs::canonicalize(ran_in.trim()).unwrap(),
            std::fs::canonicalize(&gh_cwd).unwrap()
        );
        // Pushed from the host, before the pull request was asked for.
        let head = fixture.git(Path::new(&folder), &["rev-parse", "HEAD"]);
        assert_eq!(fixture.pushed("feature/a;touch${IFS}x"), head);
        // Every command on the host went as arguments, git's own.
        let ran = fixture.host.ran.lock().unwrap().clone();
        assert!(ran.iter().all(|argv| argv[0] == "git"), "{ran:?}");
        let refspec = "refs/heads/feature/a;touch${IFS}x:refs/heads/feature/a;touch${IFS}x";
        assert!(
            ran.contains(&["git", "push", "-u", "origin", refspec].map(str::to_owned).to_vec())
        );
        assert!(!Path::new(&folder).join("x").exists());

        // More work goes to the same branch, once GitHub says the
        // pull request is that branch's.
        fixture.commit("c.txt", "More");
        let url = "https://github.com/owner/repo/pull/7";
        fixture.answer(
            "view",
            r#"{"headRefName": "feature/a;touch${IFS}x", "isCrossRepository": false}"#,
        );
        update_pr(&fixture.tools, &fixture.host, &folder, url, &gh_cwd).unwrap();
        let head = fixture.git(Path::new(&folder), &["rev-parse", "HEAD"]);
        assert_eq!(fixture.pushed("feature/a;touch${IFS}x"), head);
        assert_eq!(
            fixture.gh_args("pr-view"),
            ["pr", "view", "7", "--repo", "owner/repo", "--json", "headRefName,isCrossRepository"]
        );

        // Not when it is another branch's, a fork's, or another repository's.
        fixture.commit("d.txt", "Even more");
        let pushed = fixture.pushed("feature/a;touch${IFS}x");
        fixture.answer("view", r#"{"headRefName": "other", "isCrossRepository": false}"#);
        let error = update_pr(&fixture.tools, &fixture.host, &folder, url, &gh_cwd).unwrap_err();
        assert!(error.contains("is from other"), "{error}");
        fixture.answer(
            "view",
            r#"{"headRefName": "feature/a;touch${IFS}x", "isCrossRepository": true}"#,
        );
        assert!(update_pr(&fixture.tools, &fixture.host, &folder, url, &gh_cwd).is_err());
        let elsewhere = "https://github.com/someone/else/pull/7";
        let error =
            update_pr(&fixture.tools, &fixture.host, &folder, elsewhere, &gh_cwd).unwrap_err();
        assert!(error.contains("someone/else"), "{error}");
        assert_eq!(fixture.pushed("feature/a;touch${IFS}x"), pushed, "nothing more pushed");

        // When a host branch pushes under another name (`remote.origin.push`),
        // update_pr checks GitHub against that remote name and pushes to it.
        fixture.git(Path::new(&folder), &["checkout", "-q", "-b", "topic"]);
        fixture.git(
            Path::new(&folder),
            &["config", "remote.origin.push", "refs/heads/topic:refs/heads/alice-topic"],
        );
        fixture.commit("e.txt", "Host renamed push");
        fixture.answer("view", r#"{"headRefName": "topic", "isCrossRepository": false}"#);
        let err = update_pr(&fixture.tools, &fixture.host, &folder, url, &gh_cwd).unwrap_err();
        assert!(err.contains("not from alice-topic"), "{err}");
        fixture.answer("view", r#"{"headRefName": "alice-topic", "isCrossRepository": false}"#);
        update_pr(&fixture.tools, &fixture.host, &folder, url, &gh_cwd).unwrap();
        let head = fixture.git(Path::new(&folder), &["rev-parse", "HEAD"]);
        assert_eq!(fixture.pushed("alice-topic"), head);

        // If reading push configuration on the host is truncated/incomplete,
        // update_pr must refuse rather than falling back to the local branch name
        // and bypassing a non-branch push refspec such as `refs/for/main`.
        fixture.git(
            Path::new(&folder),
            &["config", "remote.origin.push", "refs/heads/topic:refs/for/main"],
        );
        fixture.commit("f.txt", "Non-branch push with truncated config");
        fixture.answer("view", r#"{"headRefName": "topic", "isCrossRepository": false}"#);
        struct TruncatedConfigHost<'a>(&'a Scratch);
        impl HostRunner for TruncatedConfigHost<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                if argv.contains(&"config") && argv.contains(&"--get-regexp") {
                    return Ok(RunOutput {
                        code: Some(0),
                        stdout: String::new(),
                        truncated: true,
                        ..Default::default()
                    });
                }
                self.0.run(argv, cwd, within)
            }
        }
        let err =
            update_pr(&fixture.tools, &TruncatedConfigHost(&fixture.host), &folder, url, &gh_cwd)
                .unwrap_err();
        assert!(err.contains("Could not read Git push configuration"), "{err}");
        let topic_exists = Command::new("git")
            .args(["rev-parse", "--verify", "refs/heads/topic"])
            .current_dir(fixture.dir.path().join("origin.git"))
            .output()
            .unwrap()
            .status
            .success();
        assert!(!topic_exists, "truncated host config must not push topic to origin");
    }

    #[test]
    fn a_branchs_pull_request_is_found_from_here() {
        let fixture = Fixture::new();
        fixture.answer("view", r#"{"url": "https://github.com/owner/repo/pull/12"}"#);
        let folder = fixture.folder();
        fixture.commit("a.txt", "base");
        fixture.git(Path::new(&folder), &["checkout", "-q", "-b", "feature/x"]);
        let (url, head) =
            lookup_pr_url(&fixture.tools, &fixture.host, &folder, &fixture.gh_cwd()).unwrap();
        assert_eq!(url, "https://github.com/owner/repo/pull/12");
        assert_eq!(head, "feature/x");
        assert_eq!(
            fixture.gh_args("pr-view"),
            ["pr", "view", "feature/x", "--repo", "owner/repo", "--json", "url"]
        );
    }

    #[test]
    fn what_cannot_be_done_says_why_before_anything_is_pushed() {
        let fixture = Fixture::new();
        let folder = fixture.folder();
        fixture.commit("a.txt", "base");
        let url = "https://github.com/owner/repo/pull/1";
        let new =
            NewPr { title: "T".into(), body: String::new(), draft: false, bookmark_name: None };
        let gh_cwd = fixture.gh_cwd();

        // Detached: nothing to open it from.
        let head = fixture.git(Path::new(&folder), &["rev-parse", "HEAD"]);
        fixture.git(Path::new(&folder), &["checkout", "-q", &head]);
        assert_eq!(current_branch(&fixture.host, &folder), None);
        assert_eq!(
            open_pr(&fixture.tools, &fixture.host, &folder, &new, &gh_cwd).unwrap_err(),
            "This worktree is not on a branch."
        );
        assert_eq!(
            update_pr(&fixture.tools, &fixture.host, &folder, url, &gh_cwd).unwrap_err(),
            "This worktree is not on a branch."
        );
        fixture.git(Path::new(&folder), &["checkout", "-q", "main"]);

        // The default branch: the push would land on it directly.
        let error = open_pr(&fixture.tools, &fixture.host, &folder, &new, &gh_cwd).unwrap_err();
        assert!(error.contains("default branch"), "{error}");
        fixture.git(Path::new(&folder), &["checkout", "-q", "-b", "topic"]);

        // A branch that already has an open pull request.
        fixture.answer("existing", url);
        let error = open_pr(&fixture.tools, &fixture.host, &folder, &new, &gh_cwd).unwrap_err();
        assert!(error.contains("already has a pull request"), "{error}");
        std::fs::remove_file(fixture.dir.path().join("existing")).unwrap();

        // origin pushes to a fork.
        fixture.git(
            Path::new(&folder),
            &["remote", "set-url", "--push", "origin", "git@github.com:me/repo.git"],
        );
        let error = open_pr(&fixture.tools, &fixture.host, &folder, &new, &gh_cwd).unwrap_err();
        assert!(error.contains("pushes to me/repo"), "{error}");
        let error = update_pr(&fixture.tools, &fixture.host, &folder, url, &gh_cwd).unwrap_err();
        assert!(error.contains("pushes to me/repo"), "{error}");
        assert!(fixture.gh_args("pr-create").is_empty(), "no pull request was asked for");
        fixture.nothing_pushed();

        // Not GitHub.
        fixture.git(
            Path::new(&folder),
            &["remote", "set-url", "origin", "https://example.com/owner/repo.git"],
        );
        assert_eq!(
            open_pr(&fixture.tools, &fixture.host, &folder, &new, &gh_cwd).unwrap_err(),
            "Could not parse GitHub remote from 'https://example.com/owner/repo.git'"
        );
        // No remote.
        fixture.git(Path::new(&folder), &["remote", "remove", "origin"]);
        assert_eq!(
            lookup_pr_url(&fixture.tools, &fixture.host, &folder, &gh_cwd).unwrap_err(),
            "Could not get git remote 'origin'."
        );
        fixture.nothing_pushed();

        // Out of reach.
        assert!(
            open_pr(&fixture.tools, &Unreachable, &folder, &new, &gh_cwd)
                .unwrap_err()
                .contains("out of reach")
        );
        assert_eq!(current_branch(&Unreachable, &folder), None);
        assert!(
            update_pr(&fixture.tools, &Unreachable, &folder, url, &gh_cwd)
                .unwrap_err()
                .contains("out of reach")
        );
    }

    #[test]
    fn renames_count_once_among_uncommitted_files() {
        let fixture = Fixture::new();
        let folder = fixture.folder();
        fixture.commit("a.txt", "base");
        fixture.git(Path::new(&folder), &["mv", "a.txt", "b.txt"]);
        assert_eq!(uncommitted_files(&fixture.host, &folder).unwrap(), 1);
    }

    #[test]
    fn a_host_branch_belongs_to_the_repository_it_is_pushed_to() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        std::fs::create_dir_all(&root).unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let host = Scratch { home, ran: Mutex::new(Vec::new()) };
        let folder = root.to_string_lossy().into_owned();
        let git = |args: &[&str]| {
            let done = Command::new("git")
                .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        let config = |branch: &str, setting: &str, value: &str| {
            git(&["config", &format!("branch.{branch}.{setting}"), value]);
        };
        let is_on = |remote: &str, branch: &str, how: &str| {
            let reference = format!("refs/remotes/{remote}/{branch}");
            git(&["update-ref", "--create-reflog", "-m", how, &reference, "HEAD"]);
        };
        const PUSHED: &str = "update by push";
        const FETCHED: &str = "fetch: storing head";
        let on = |slug: &str| Some(vec![slug.to_owned()]);

        git(&["init", "-q", "-b", "topic"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        // No remotes yet.
        assert_eq!(branch_slugs(&host, &folder, "topic"), None);
        assert_eq!(
            read_branch_and_push_target(&host, &folder),
            HostBranchState::OnBranch { name: "topic".into(), to: PushTarget::Unread }
        );

        // Single remote: the only place it can go.
        git(&["remote", "add", "origin", "git@github.com:Me/App.git"]);
        assert_eq!(branch_slugs(&host, &folder, "topic"), on("me/app"));
        assert!(!is_pushed_elsewhere(&host, &folder, "topic", "Me/App"));
        assert!(is_pushed_elsewhere(&host, &folder, "topic", "acme/app"));
        assert_eq!(
            read_branch_and_push_target(&host, &folder),
            HostBranchState::OnBranch {
                name: "topic".into(),
                to: PushTarget::Known {
                    slugs: vec!["me/app".into()],
                    branch: Some("topic".into())
                },
            }
        );

        // Multiple remotes: unpushed or tracking trunk stays Unknown (counts as pushed elsewhere).
        git(&["remote", "add", "upstream", "https://github.com/Acme/App"]);
        git(&["remote", "add", "backup", "https://git.example.com/me/app"]);
        assert_eq!(push_target(&host, &folder, "topic"), PushTarget::Unknown);
        assert!(is_pushed_elsewhere(&host, &folder, "topic", "acme/app"));
        config("topic", "remote", "upstream");
        config("topic", "merge", "refs/heads/main");
        assert_eq!(push_target(&host, &folder, "topic"), PushTarget::Unknown);
        is_on("upstream", "topic", FETCHED);
        assert_eq!(push_target(&host, &folder, "topic"), PushTarget::Unknown);

        // Pushed to fork in reflog: belongs to fork, not upstream.
        is_on("origin", "topic", PUSHED);
        assert_eq!(branch_slugs(&host, &folder, "topic"), on("me/app"));
        assert!(!is_pushed_elsewhere(&host, &folder, "topic", "me/app"));
        assert!(is_pushed_elsewhere(&host, &folder, "topic", "acme/app"));

        // remote.pushDefault and branch.<name>.pushRemote follow Git's precedence.
        git(&["config", "remote.pushDefault", "upstream"]);
        assert_eq!(branch_slugs(&host, &folder, "topic"), on("acme/app"));
        config("topic", "pushRemote", "origin");
        assert_eq!(branch_slugs(&host, &folder, "topic"), on("me/app"));
        config("topic", "pushRemote", "backup");
        assert_eq!(
            push_target(&host, &folder, "topic"),
            PushTarget::Known { slugs: Vec::new(), branch: None }
        );
        assert!(is_pushed_elsewhere(&host, &folder, "topic", "me/app"));

        // Push URL pointing to a fork overrides fetch URL.
        git(&["config", "--unset", "branch.topic.pushRemote"]);
        git(&["remote", "set-url", "--push", "upstream", "https://github.com/me/app"]);
        assert_eq!(branch_slugs(&host, &folder, "topic"), on("me/app"));
        git(&["remote", "set-url", "--delete", "--push", "upstream", "me/app"]);
        git(&["config", "--unset", "remote.pushDefault"]);

        // An unrelated branch's non-UTF-8 config value does not disturb `topic`.
        config("topic", "pushRemote", "origin");
        let config_path = root.join(".git/config");
        let mut raw_config = std::fs::read(&config_path).unwrap();
        raw_config.extend_from_slice(b"\n[branch \"unrelated\"]\n\tremote = \xff\n");
        std::fs::write(&config_path, raw_config).unwrap();
        assert_eq!(branch_slugs(&host, &folder, "topic"), on("me/app"));
        assert!(is_pushed_elsewhere(&host, &folder, "topic", "acme/app"));

        // SSH config alias is resolved on the host via `ssh -G`.
        struct SshAliasHost<'a> {
            inner: &'a Scratch,
            resolved: &'a str,
        }
        impl HostRunner for SshAliasHost<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                if argv.first() == Some(&"ssh") {
                    return Ok(RunOutput {
                        code: Some(0),
                        stdout: format!("hostname {}\n", self.resolved),
                        ..Default::default()
                    });
                }
                self.inner.run(argv, cwd, within)
            }
        }
        git(&["remote", "add", "alias", "git@work.example:me/app.git"]);
        config("topic", "pushRemote", "alias");
        let github_alias = SshAliasHost { inner: &host, resolved: "github.com" };
        assert_eq!(push_target(&github_alias, &folder, "topic"), PushTarget::Unknown);
        let other_alias = SshAliasHost { inner: &host, resolved: "git.example.com" };
        assert_eq!(
            push_target(&other_alias, &folder, "topic"),
            PushTarget::Known { slugs: Vec::new(), branch: None }
        );

        // Detached HEAD and non-git directories report Unread; unreachable reports Unreachable.
        let head =
            Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&root).output().unwrap();
        let head = String::from_utf8_lossy(&head.stdout).trim().to_owned();
        git(&["checkout", "-q", &head]);
        assert_eq!(read_branch_and_push_target(&host, &folder), HostBranchState::Unread);

        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            read_branch_and_push_target(&host, &plain.to_string_lossy()),
            HostBranchState::Unread
        );

        // Subdirectory inside a checkout, bare repo, and missing directory all report Unread
        // (never inheriting the enclosing checkout or stopping a machine's probe loop).
        git(&["checkout", "-q", "topic"]);
        let sub = root.join("docs");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            read_branch_and_push_target(&host, &sub.to_string_lossy()),
            HostBranchState::Unread
        );
        let newline_sub = root.join("\nrelease\nnotes");
        if std::fs::create_dir_all(&newline_sub).is_ok() {
            assert_eq!(
                read_branch_and_push_target(&host, &newline_sub.to_string_lossy()),
                HostBranchState::Unread
            );
        }
        let missing = dir.path().join("deleted-folder");
        assert_eq!(
            read_branch_and_push_target(&host, &missing.to_string_lossy()),
            HostBranchState::Unread
        );
        let bare = dir.path().join("bare.git");
        let done = Command::new("git")
            .args(["init", "-q", "--bare", "-b", "topic", &bare.to_string_lossy()])
            .output()
            .unwrap();
        assert!(done.status.success());
        assert_eq!(
            read_branch_and_push_target(&host, &bare.to_string_lossy()),
            HostBranchState::Unread
        );

        assert_eq!(
            read_branch_and_push_target(&Unreachable, &folder),
            HostBranchState::Unreachable
        );
        assert_eq!(push_target(&Unreachable, &folder, "topic"), PushTarget::Unread);
        assert!(!is_pushed_elsewhere(&Unreachable, &folder, "topic", "acme/app"));

        // Truncated or lossy git output is refused as Unread.
        struct TruncatedHost;
        impl HostRunner for TruncatedHost {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                Ok(RunOutput {
                    code: Some(0),
                    stdout: "topic\n".into(),
                    truncated: true,
                    ..Default::default()
                })
            }
        }
        assert_eq!(read_branch_and_push_target(&TruncatedHost, &folder), HostBranchState::Unread);
        assert_eq!(push_target(&TruncatedHost, &folder, "topic"), PushTarget::Unread);
    }
}
