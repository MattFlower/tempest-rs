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

use super::{Defaults, NewPr, Tools, parse_github_remote};
use crate::host_worktrees::{HostRunner, NETWORK, QUICK, SLOW};

/// Run git in `folder` on the host and return what it printed, trimmed
/// of the newline at its end. A failure carries what git said.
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
    if out.truncated {
        return Err(format!("The host's answer to git {} was cut short.", args.join(" ")));
    }
    Ok(out.stdout.trim_end_matches(['\n', '\r']).to_owned())
}

/// `owner/repo` of the host folder's `origin`, read there.
pub fn origin_slug(runner: &dyn HostRunner, folder: &str) -> Result<String, String> {
    // Out of reach is said as such; a git that answers "no" is no origin.
    let out = runner.run(&["git", "remote", "get-url", "origin"], Some(folder), QUICK)?;
    if !out.succeeded() || out.truncated {
        return Err("Could not get git remote 'origin'.".to_owned());
    }
    let remote = out.stdout.trim();
    parse_github_remote(remote)
        .ok_or_else(|| format!("Could not parse GitHub remote from '{remote}'"))
}

/// The branch the host folder is on. `None` with a detached HEAD, or
/// when the host could not be asked.
pub fn current_branch(runner: &dyn HostRunner, folder: &str) -> Option<String> {
    git(runner, folder, &["rev-parse", "--abbrev-ref", "HEAD"], QUICK)
        .ok()
        .map(|branch| branch.trim().to_owned())
        .filter(|branch| !branch.is_empty() && branch != "HEAD")
}

/// The branch, or why a pull request cannot be opened from it.
fn branch_for_pr(runner: &dyn HostRunner, folder: &str) -> Result<String, String> {
    let branch = git(runner, folder, &["rev-parse", "--abbrev-ref", "HEAD"], QUICK)?;
    let branch = branch.trim();
    if branch.is_empty() || branch == "HEAD" {
        return Err("This worktree is not on a branch.".to_owned());
    }
    Ok(branch.to_owned())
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

/// Push the host folder's branch to `origin`, from the host.
fn push(runner: &dyn HostRunner, folder: &str) -> Result<(), String> {
    git(runner, folder, &["push", "-u", "origin", "HEAD"], NETWORK).map(|_| ())
}

/// Push the host folder's work from the host and open a pull request
/// for it from here. `gh_cwd` is where `gh` runs on this Mac; the
/// repository is named, so it need not be a checkout. Returns the pull
/// request's address.
pub fn open_pr(
    tools: &Tools,
    runner: &dyn HostRunner,
    folder: &str,
    new: &NewPr,
    gh_cwd: &Path,
) -> Result<String, String> {
    // Both before pushing, so that a remote that is not GitHub, or a
    // detached HEAD, fails before the remote is changed.
    let owner_repo = origin_slug(runner, folder)?;
    let head = branch_for_pr(runner, folder)?;
    push(runner, folder)?;
    super::create_on_github(tools, &owner_repo, &head, new, gh_cwd).map_err(|error| error.0)
}

/// Push more work from the host folder to the pull request it has.
pub fn update_pr(runner: &dyn HostRunner, folder: &str) -> Result<(), String> {
    branch_for_pr(runner, folder)?;
    push(runner, folder)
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
        fn new(gh_script: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let gh = root.join("gh");
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\npwd > '{}'\n{gh_script}\n",
                root.join("gh.log").display(),
                root.join("gh.cwd").display(),
            );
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

        fn gh_args(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("gh.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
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
        let fixture = Fixture::new("echo https://github.com/owner/repo/pull/7");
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
            fixture.gh_args(),
            [
                "pr",
                "create",
                "--draft",
                "--repo",
                "owner/repo",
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
        assert!(ran.contains(&["git", "push", "-u", "origin", "HEAD"].map(str::to_owned).to_vec()));
        assert!(!Path::new(&folder).join("x").exists());

        // More work goes to the same branch.
        fixture.commit("c.txt", "More");
        update_pr(&fixture.host, &folder).unwrap();
        let head = fixture.git(Path::new(&folder), &["rev-parse", "HEAD"]);
        assert_eq!(fixture.pushed("feature/a;touch${IFS}x"), head);
    }

    #[test]
    fn a_branchs_pull_request_is_found_from_here() {
        let fixture = Fixture::new("echo '{\"url\": \"https://github.com/owner/repo/pull/12\"}'");
        let folder = fixture.folder();
        fixture.commit("a.txt", "base");
        fixture.git(Path::new(&folder), &["checkout", "-q", "-b", "feature/x"]);
        let (url, head) =
            lookup_pr_url(&fixture.tools, &fixture.host, &folder, &fixture.gh_cwd()).unwrap();
        assert_eq!(url, "https://github.com/owner/repo/pull/12");
        assert_eq!(head, "feature/x");
        assert_eq!(
            fixture.gh_args(),
            ["pr", "view", "feature/x", "--repo", "owner/repo", "--json", "url"]
        );
    }

    #[test]
    fn what_cannot_be_done_says_why_before_anything_is_pushed() {
        let fixture = Fixture::new("echo https://github.com/owner/repo/pull/1");
        let folder = fixture.folder();
        fixture.commit("a.txt", "base");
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
            update_pr(&fixture.host, &folder).unwrap_err(),
            "This worktree is not on a branch."
        );
        fixture.git(Path::new(&folder), &["checkout", "-q", "main"]);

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
        assert!(fixture.gh_args().is_empty(), "gh was never asked");
        let bare = fixture.dir.path().join("origin.git");
        let refs = fixture.git(&bare, &["for-each-ref"]);
        assert!(refs.is_empty(), "nothing was pushed: {refs}");

        // Out of reach.
        assert!(
            open_pr(&fixture.tools, &Unreachable, &folder, &new, &gh_cwd)
                .unwrap_err()
                .contains("out of reach")
        );
        assert_eq!(current_branch(&Unreachable, &folder), None);
        assert!(update_pr(&Unreachable, &folder).unwrap_err().contains("out of reach"));
    }

    #[test]
    fn renames_count_once_among_uncommitted_files() {
        let fixture = Fixture::new("true");
        let folder = fixture.folder();
        fixture.commit("a.txt", "base");
        fixture.git(Path::new(&folder), &["mv", "a.txt", "b.txt"]);
        assert_eq!(uncommitted_files(&fixture.host, &folder).unwrap(), 1);
    }
}
