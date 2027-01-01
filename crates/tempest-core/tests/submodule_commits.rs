//! What deleting a worktree would lose of its submodules, looked for in one here
//! ([`GitProvider`]) and in one on a host ([`host_worktrees`]). Neither knows of
//! the other, and both have to find the same.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tempest_core::config::PathResolver;
use tempest_core::host_worktrees::{self, HostRunner, RunOutput};
use tempest_core::vcs::{GitProvider, SubmoduleWork, Tool, VcsProvider};

/// A host that is this machine.
struct Here;

impl HostRunner for Here {
    fn run(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        _within: std::time::Duration,
    ) -> Result<RunOutput, String> {
        let mut command = std::process::Command::new(argv[0]);
        command.args(&argv[1..]).current_dir(cwd.unwrap());
        let out = command.output().map_err(|error| error.to_string())?;
        Ok(RunOutput {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            truncated: false,
            stdout_lossy: std::str::from_utf8(&out.stdout).is_err(),
        })
    }
}

fn on_host(path: &Path) -> Result<bool, String> {
    host_worktrees::has_commits_only_in_submodules(&Here, path.to_str().unwrap())
}

fn sh(dir: &Path, script: &str) {
    let script = format!(
        "set -e; export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
         GIT_CONFIG_COUNT=7 GIT_CONFIG_KEY_0=user.name GIT_CONFIG_VALUE_0=t \
         GIT_CONFIG_KEY_1=user.email GIT_CONFIG_VALUE_1=t@e.test \
         GIT_CONFIG_KEY_2=protocol.file.allow GIT_CONFIG_VALUE_2=always \
         GIT_CONFIG_KEY_3=commit.gpgsign GIT_CONFIG_VALUE_3=false \
         GIT_CONFIG_KEY_4=gc.auto GIT_CONFIG_VALUE_4=0 \
         GIT_CONFIG_KEY_5=maintenance.auto GIT_CONFIG_VALUE_5=false \
         GIT_CONFIG_KEY_6=core.fsmonitor GIT_CONFIG_VALUE_6=false\n\
         new() {{ git commit -q --allow-empty -m \"$1\"; }}
         ago() {{ export GIT_COMMITTER_DATE=\"$(($(date +%s) - $1 * 86400)) +0000\"; }}
         drop_kept() {{
           git reflog expire --expire=90.days --expire-unreachable=${{1:-30.days}} --all
           git reflog HEAD | grep -q clone:
           if git reflog HEAD | grep -q ': kept'; then exit 1; fi
         }}
         {script}"
    );
    let mut shell = std::process::Command::new("sh");
    let out = shell.args(["-c", &script]).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A pre-initialized `{lib/, app/, wt/}` directory tree where `wt` is a linked
/// worktree of `app` with both `tagged` and `shallow` submodules initialized,
/// plus the relative paths of the few small text files that embed the template
/// root path so copying into a fresh test directory rewrites them without
/// spawning `git worktree add` and `git submodule update --init` per case.
struct Template {
    _dir: tempfile::TempDir,
    root: PathBuf,
    root_str: String,
    rewrite: Vec<PathBuf>,
}

fn find_git_metadata_containing(base: &Path, dir: &Path, needle: &[u8], out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let path = entry.path();
        if kind.is_dir() {
            find_git_metadata_containing(base, &path, needle, out);
        } else if kind.is_file() {
            let rel = path.strip_prefix(base).unwrap();
            let in_git_meta = rel.components().any(|c| c.as_os_str() == ".git");
            if in_git_meta
                && let Ok(bytes) = std::fs::read(&path)
                && bytes.windows(needle.len()).any(|w| w == needle)
            {
                out.push(rel.to_path_buf());
            }
        }
    }
}

fn build_template(push_v1_branch: bool) -> Template {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    // One submodule at a tag that is on no branch, and a shallow one at a
    // commit that is not the last of its branch.
    sh(
        &root,
        "git init -q -b main lib; cd lib; new a; new b; new c
         echo x > x; git add x; git checkout -q -b topic; new topic; git commit -q --amend -m x
         git checkout -q main 2> /dev/null; git checkout -q --detach; new release; git tag v1
         git checkout -q main; cd ..
         git init -q -b main app; cd app; git remote add origin \"file://$PWD\"; new first
         for name in tagged shallow; do git submodule --quiet add ../lib $name; done
         git -C tagged checkout -q v1; git -C shallow checkout -q HEAD~1
         git config -f .gitmodules submodule.shallow.shallow true; git add -A; new submodules",
    );
    if push_v1_branch {
        // Mirror the state after the "pushed" case: `lib` now has a branch
        // (`own`) whose history includes the tagged commit `v1`. Use a distinct
        // message so it never shares an OID with a test commit made in the same second.
        sh(
            &root.join("app"),
            "git worktree add -q --detach ../wt-seed; cd ../wt-seed
             git submodule --quiet update --init
             cd tagged; new pushed-v1; git push -q origin HEAD:refs/heads/own
             cd ../../app; git worktree remove -f ../wt-seed",
        );
    }
    sh(
        &root.join("app"),
        "git worktree add -q --detach ../wt; cd ../wt; git submodule --quiet update --init",
    );
    let root_str = root.to_str().unwrap().to_owned();
    let mut rewrite = Vec::new();
    find_git_metadata_containing(&root, &root, root_str.as_bytes(), &mut rewrite);
    Template { _dir: dir, root, root_str, rewrite }
}

fn template_before_pushed() -> &'static Template {
    static T: OnceLock<Template> = OnceLock::new();
    T.get_or_init(|| build_template(false))
}

fn template_after_pushed() -> &'static Template {
    static T: OnceLock<Template> = OnceLock::new();
    T.get_or_init(|| build_template(true))
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let target = dst.join(entry.file_name());
        if kind.is_symlink() {
            if let Ok(link) = std::fs::read_link(entry.path()) {
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(link, &target);
            }
        } else if kind.is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Copy `template` into a fresh `TempDir` and rewrite the embedded template
/// root path in its `.git` / config files.
fn instantiate(template: &Template) -> (tempfile::TempDir, PathBuf, GitProvider) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    copy_dir_all(&template.root, &root);
    let root_str = root.to_str().unwrap();
    for rel in &template.rewrite {
        let path = root.join(rel);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace(&template.root_str, root_str)).unwrap();
    }
    let search = PathResolver::with_search_path(std::env::var("PATH").unwrap_or_default());
    let git = Tool::new("git", None, search);
    let provider = GitProvider::new(&root.join("app"), git);
    (dir, root, provider)
}

fn run_cases(template: &Template, cases: &[(&str, &str, bool)]) {
    for &(what, script, expected) in cases {
        let (_dir, root, provider) = instantiate(template);
        let path = root.join("wt");
        sh(&path, script);
        assert_eq!(provider.has_commits_only_in_submodules(&path), Ok(expected), "{what}");
        assert_eq!(on_host(&path), Ok(expected), "on a host: {what}");
    }
}

#[test]
fn submodule_commits_basic_and_worktrees() {
    run_cases(
        template_before_pushed(),
        &[
            ("as it was cloned", "true", false),
            ("fetched since", "git -C shallow fetch -q; git -C tagged fetch -q", false),
            ("a commit left without a branch", "cd tagged; new own; git checkout -q v1", true),
            ("still on it", "cd shallow; new own", true),
            (
                "one that is called what git calls a move",
                "cd tagged; new 'Refuse a pull (start) that is no fast-forward'",
                true,
            ),
            ("one that is called just that", "cd tagged; new Fast-forward", true),
            (
                "one that is called what an entry of a log ends with",
                "cd tagged; new 'Parse Jo <jo@e.test> 1700000000 +0000'",
                true,
            ),
            (
                "the same, pushed",
                "cd tagged; new 'Parse Jo <jo@e.test> 1700000000 +0000'
                 git push -q origin HEAD:refs/heads/parse; git -C ../../lib branch -q -D parse",
                false,
            ),
            (
                "an initial commit whose subject ends like a log entry, pushed",
                "git init -q -b main ../init-remote-$$
                 git -C ../init-remote-$$ config receive.denyCurrentBranch ignore
                 echo vendor/ > .gitignore && git add .gitignore && new ignore
                 git init -q -b main vendor/init-sub
                 cd vendor/init-sub
                 git remote add origin \"file://$PWD/../../../init-remote-$$\"
                 new 'Parse Jo <jo@e.test> 1700000000 +0000'
                 git push -q origin HEAD:refs/heads/main",
                false,
            ),
            (
                "in a worktree of the submodule",
                "cd tagged; git worktree add -q --detach ../../linked; cd ../../linked; new own",
                true,
            ),
            (
                "a worktree of the submodule without any, and a stray file beside it",
                "cd tagged; git worktree add -q --detach ../../unchanged
                 touch \"$(git rev-parse --absolute-git-dir)/worktrees/.DS_Store\"",
                false,
            ),
            (
                "a tagged cherry-pick",
                "cd tagged; git checkout -q -b own; git cherry-pick --allow-empty origin/topic
                 git tag own; git checkout -q v1; git branch -q -D own",
                true,
            ),
            (
                "one that was thrown away",
                "cd tagged; git checkout -q -b own; new own; git checkout -q v1; git branch -q -D own",
                false,
            ),
            (
                "one that was thrown away with a reset",
                "cd tagged; new own; git reset -q --hard v1",
                false,
            ),
        ],
    );
}

#[test]
fn submodule_commits_reset_and_recorded() {
    run_cases(
        template_before_pushed(),
        &[
            (
                "left with a reset, and recorded",
                "cd tagged; new own; cd ..; git add tagged; new own; git -C tagged reset -q --hard v1",
                true,
            ),
            (
                "left with a reset, and only in the index",
                "cd tagged; new own; cd ..; git add tagged; git -C tagged reset -q --hard v1",
                true,
            ),
            (
                "left with a reset, and recorded by an earlier commit",
                "cd tagged; new own; cd ..; git add tagged; new own
                 git -C tagged reset -q --hard v1; git add tagged; new back",
                true,
            ),
            (
                "the same, and git is set not to show submodules or the first commit",
                "cd tagged; new own; cd ..; git add tagged; new own
                 git -C tagged reset -q --hard v1; git add tagged; new back
                 git config extensions.worktreeConfig true
                 git config --worktree diff.ignoreSubmodules all
                 git config --worktree log.showRoot false",
                true,
            ),
            (
                "left with a reset, and recorded by an earlier commit of another branch",
                "git checkout -q -b other-$$; cd tagged; new own; cd ..; git add tagged; new own
                 git -C tagged reset -q --hard v1; git add tagged; new back; git checkout -q --detach main",
                true,
            ),
            (
                "left with a reset, and recorded by the first commit",
                "cd tagged; new own; cd ..; git checkout -q --orphan first-$$; git add tagged; new own
                 git -C tagged reset -q --hard v1; git add tagged; new back",
                true,
            ),
            (
                "left with a reset, and recorded by an earlier merge only",
                "git checkout -q -b side-$$; git -C tagged checkout -q origin/topic; git add tagged; new side
                 git checkout -q --detach main; git -C tagged checkout -q origin/main; git add tagged
                 new this; git merge -q --no-commit -s ours side-$$ > /dev/null
                 cd tagged; new own; cd ..; git add tagged; new merged
                 git -C tagged reset -q --hard v1; git add tagged; new back",
                true,
            ),
            (
                "left with a reset, and what recorded it was thrown away too",
                "cd tagged; new own; cd ..; git add tagged; new own
                 git -C tagged reset -q --hard v1; git reset -q --hard HEAD~1",
                false,
            ),
            (
                "recorded by an earlier commit, pushed and left with a reset",
                "cd tagged; new pushed; git push -q origin HEAD:refs/heads/pushed; cd ..
                 git add tagged; new own; git -C tagged reset -q --hard v1; git add tagged; new back
                 git -C ../lib branch -q -D pushed",
                false,
            ),
            (
                "left with a reset, recorded by an earlier commit, and its log is gone",
                "git -C tagged fetch -q origin v1:refs/remotes/origin/v1; cd tagged; new own; cd ..
                 git add tagged; new own; git -C tagged reset -q --hard v1; git add tagged; new back
                 rm \"$(git -C tagged rev-parse --absolute-git-dir)/logs/HEAD\"",
                true,
            ),
            (
                "left with a reset, recorded by an earlier commit, and not checked out",
                "cd tagged; new own; cd ..; git add tagged; new own
                 git -C tagged reset -q --hard v1; git add tagged; new back
                 git submodule --quiet deinit -f tagged",
                true,
            ),
        ],
    );
}

#[test]
fn submodule_commits_nested_and_deinit() {
    run_cases(
        template_before_pushed(),
        &[
            (
                "left with a reset, and recorded by an earlier commit of a submodule",
                "cd tagged; git submodule --quiet add \"file://$PWD/../../lib\" inner; new inner
                 cd inner; new own; cd ..; git add inner; new recorded
                 git -C inner reset -q --hard HEAD~1; git add inner; new back
                 git push -q origin HEAD:refs/heads/nested; cd ..; git -C ../lib branch -q -D nested",
                true,
            ),
            (
                "the same, and that submodule is not checked out",
                "cd tagged; git submodule --quiet add \"file://$PWD/../../lib\" inner; new inner
                 cd inner; new own; cd ..; git add inner; new recorded
                 git -C inner reset -q --hard HEAD~1; git add inner; new back
                 git push -q origin HEAD:refs/heads/nested; cd ..; git -C ../lib branch -q -D nested
                 git submodule --quiet deinit -f tagged",
                true,
            ),
            (
                "recorded, and its branch is gone",
                "cd tagged; git checkout -q -b own; new own; cd ..; git add tagged; new own
                 cd tagged; git checkout -q v1; git branch -q -D own",
                true,
            ),
            (
                "recorded, pushed and left with a reset",
                "cd tagged; new pushed; git push -q origin HEAD:refs/heads/pushed; cd ..
                 git add tagged; new own; git -C tagged reset -q --hard v1
                 git -C ../lib branch -q -D pushed",
                false,
            ),
            (
                "left with a reset, recorded, and not checked out",
                "cd tagged; new own; cd ..; git add tagged; new own; git -C tagged reset -q --hard v1
                 git submodule --quiet deinit -f tagged",
                true,
            ),
            (
                "left with a reset, and recorded by a submodule that is not checked out",
                "cd tagged; git submodule --quiet add \"file://$PWD/../../lib\" inner; new inner
                 cd inner; new own; cd ..; git add inner; new recorded
                 git push -q origin HEAD:refs/heads/nested; git -C inner reset -q --hard HEAD~1
                 cd ..; git submodule --quiet deinit -f tagged; git -C ../lib branch -q -D nested",
                true,
            ),
            (
                "left with a reset, recorded, and another is checked out there now",
                "cd tagged; new own; cd ..; git add tagged; new own; git -C tagged reset -q --hard v1
                 rm -r tagged; git clone -q ../lib tagged; git add tagged",
                true,
            ),
        ],
    );
}

#[test]
fn submodule_commits_removed_and_ignored() {
    run_cases(
        template_before_pushed(),
        &[
            (
                "taken out of the index",
                "git clone -q ../lib own; git add own 2> /dev/null; new own
                 echo y > own/x; git -C own add x; git -C own stash -q; git rm -q --cached own",
                true,
            ),
            (
                "taken out of the index, and nothing in it",
                "git clone -q ../lib own; git add own 2> /dev/null; new own; git rm -q --cached own",
                false,
            ),
            (
                "taken out of the index, and ignored",
                "mkdir in; git clone -q ../lib in/own; git add in/own 2> /dev/null; new own
                 git -C in/own commit -q --allow-empty -m own; git rm -q --cached in/own
                 echo in/ > .gitignore",
                true,
            ),
            (
                "taken out with a commit, in a folder that is untracked now",
                "mkdir in; git clone -q ../lib 'in/o wn'; git add in 2> /dev/null; new own
                 git -C 'in/o wn' commit -q --allow-empty -m own; git rm -q --cached 'in/o wn'; new out",
                true,
            ),
            (
                "taken out with a commit, and ignored",
                "git clone -q ../lib own; git add own 2> /dev/null; new own
                 echo y > own/x; git -C own add x; git -C own stash -q
                 git rm -q --cached own; echo own/ > .gitignore; git add .gitignore; new out
                 test -z \"$(git status --porcelain --ignore-submodules=none)\"",
                true,
            ),
            (
                "taken out with a commit, deep in a folder that is ignored",
                "mkdir -p in/deep; git clone -q ../lib 'in/deep/o wn'; git add in 2> /dev/null; new own
                 git -C 'in/deep/o wn' commit -q --allow-empty -m own; git rm -q -r --cached in
                 echo in/ > .gitignore; git add .gitignore; new out",
                true,
            ),
            (
                "in a repository inside one that is ignored, by its own rules",
                "echo in/ > .gitignore; git add .gitignore; new ignore; git clone -q ../lib in/own
                 echo inner/ >> \"$(git -C in/own rev-parse --git-path info/exclude | sed 's|^|in/own/|')\"
                 git clone -q ../lib in/own/inner; git -C in/own/inner commit -q --allow-empty -m own",
                true,
            ),
            (
                "ignored repositories with nothing in them, and one that is damaged",
                "echo in/ > .gitignore; git add .gitignore; new ignore; git clone -q ../lib in/own
                 git clone -q --branch v1 ../lib in/tagged 2> /dev/null; git init -q in/unborn
                 mkdir in/none in/broken in/empty in/empty/.git; echo 'gitdir: /none' > in/broken/.git",
                false,
            ),
            (
                "an ignored worktree of a repository that stays",
                "echo in/ > .gitignore; git add .gitignore; new ignore; git init -q ../kept-$$
                 cd ../kept-$$; new own; git worktree add -q --detach \"$OLDPWD/in/beside\"",
                false,
            ),
            ("a submodule whose folder was renamed", "mv tagged renamed", false),
            (
                "in a repository inside one that was renamed",
                "git clone -q ../lib tagged/own; git -C tagged/own commit -q --allow-empty -m own
                 mv tagged renamed",
                true,
            ),
            (
                "an untracked worktree of a repository that stays",
                "git init -q ../stays-$$; cd ../stays-$$; new own
                 git worktree add -q --detach \"$OLDPWD/beside\"",
                false,
            ),
        ],
    );
}

#[test]
fn submodule_commits_logs_tabs_and_pushed() {
    run_cases(
        template_before_pushed(),
        &[
            ("the log is gone", "rm \"$(git -C tagged rev-parse --absolute-git-dir)/logs/HEAD\"", true),
            (
                "a worktree of the submodule without any, once git has looked for old entries",
                "cd tagged; git worktree add -q --detach ../../looked-at
                 git reflog expire --expire=90.days --all",
                false,
            ),
            (
                "a worktree of another repository, which has a tag that is on no branch",
                "git clone -q ../lib ../beside-$$; git rm -q --cached tagged; rm -rf tagged
                 git -C ../beside-$$ worktree add -q --detach \"$PWD/tagged\" v1; git add tagged",
                false,
            ),
            (
                "a worktree of the submodule that git no longer knows the place of",
                "cd tagged; git worktree add -q --detach ../../lost
                 rm \"$(git rev-parse --absolute-git-dir)\"/worktrees/*/gitdir",
                false,
            ),
            (
                "a log with a tab in a name and in a message",
                "cd tagged; git checkout -q --detach
                 GIT_COMMITTER_NAME=$(printf 'a\\tb') git checkout -q origin/main; git checkout -q v1
                 log=\"$(git rev-parse --absolute-git-dir)/logs/HEAD\"
                 sed 's/moving from/moving%from/' \"$log\" | tr '%' '\\t' > ../tabs; mv ../tabs \"$log\"",
                false,
            ),
            ("pushed", "cd tagged; new own; git push -q origin HEAD:refs/heads/own", false),
        ],
    );
}

#[test]
fn submodule_commits_damaged_worktrees_and_expired_logs() {
    run_cases(
        template_after_pushed(),
        &[
            (
                "in a worktree of the submodule that is damaged",
                "cd tagged; git worktree add -q --detach ../../damaged; cd ../../damaged; new damaged
                 git checkout -q v1; cd \"$(git rev-parse --absolute-git-dir)\"; rm HEAD gitdir",
                true,
            ),
            (
                "in a damaged worktree of the submodule that is still on it",
                "cd tagged; git worktree add -q --detach ../../damaged-on; cd ../../damaged-on
                 new damaged-on; cd \"$(git rev-parse --absolute-git-dir)\"; rm HEAD gitdir",
                true,
            ),
            (
                "still on it, and dropped from the end of the log",
                "rm -rf tagged; git clone -q ../lib tagged; cd tagged; git checkout -q --detach v1
                 ago 40; new draft; git commit -q --amend --allow-empty -m kept; drop_kept",
                true,
            ),
            (
                "still on it, and of its line in the log only where it started is left",
                "cd tagged; new cut-off; log=\"$(git rev-parse --absolute-git-dir)/logs/HEAD\"
                 sed '$d' \"$log\" > ../cut; git rev-parse HEAD~1 | tr -d '\\n' >> ../cut; mv ../cut \"$log\"",
                true,
            ),
            (
                "the same, and another worktree was made there",
                "rm -rf tagged; git clone -q ../lib tagged; cd tagged; git checkout -q --detach v1
                 ago 40; new draft; git commit -q --amend --allow-empty -m kept
                 unset GIT_COMMITTER_DATE; git worktree add -q --detach ../../sibling; drop_kept",
                true,
            ),
            (
                "left, and its line in the log says no more than the commits",
                "cd tagged; new bare; log=\"$(git rev-parse --absolute-git-dir)/logs/HEAD\"
                 sed '$s/commit: .*//' \"$log\" | tr -d '\\t' > ../bare
                 sed '$d' \"$log\" > ../all; tail -1 ../bare >> ../all; mv ../all \"$log\"; git checkout -q v1",
                true,
            ),
        ],
    );
}

#[test]
fn submodule_commits_with_tagged_commit_on_remote_branch() {
    run_cases(
        template_after_pushed(),
        &[
            (
                "made without a message, and first in what is left of the log",
                "cd tagged; made=$(git commit-tree -p HEAD -m own HEAD^{tree}); git update-ref HEAD $made
                 git checkout -q origin/main; log=\"$(git rev-parse --absolute-git-dir)/logs/HEAD\"
                 tail -2 \"$log\" > ../rest; mv ../rest \"$log\"",
                true,
            ),
            (
                "a worktree of the submodule that was not made to the end",
                "cd tagged; git worktree add -q --detach ../../half
                 cd \"$(git rev-parse --absolute-git-dir)\"/worktrees/*; rm logs/HEAD
                 git rev-parse HEAD | sed 's/./0/g' > zero; mv zero HEAD",
                false,
            ),
            (
                "the log is gone, and nothing with it",
                "rm \"$(git -C tagged rev-parse --absolute-git-dir)/logs/HEAD\"",
                false,
            ),
            (
                "tagged, and the log is gone",
                "cd tagged; git checkout -q -b own; new kept; git tag own; git checkout -q v1
                 git branch -q -D own; rm \"$(git rev-parse --absolute-git-dir)/logs/HEAD\"",
                true,
            ),
            (
                "tagged, and dropped from the middle of the log",
                "rm -rf tagged; git clone -q ../lib tagged; cd tagged; git checkout -q --detach v1
                 ago 40; new draft; git commit -q --amend --allow-empty -m kept; git tag kept
                 git checkout -q v1; drop_kept",
                true,
            ),
            (
                "in a repository inside a submodule",
                "cd tagged; git init -q inner; cd inner; new own; cd ..
                 git -c advice.addEmbeddedRepo=false add inner; new inner
                 git push -q origin HEAD:refs/heads/inner",
                true,
            ),
            (
                "an author name ending in a hex suffix followed by a Unicode space before <email>",
                "cd tagged
                 a=$(git rev-parse v1); b=$(git rev-parse origin/main)
                 git checkout -q origin/main
                 log=\"$(git rev-parse --absolute-git-dir)/logs/HEAD\"
                 nbsp=$(printf '\\302\\240')
                 printf '%s %s Jo%s %s <j@e.test> 1 +0000\\tcheckout: moving\\n' \"$a\" \"$a\" \"$b\" \"$nbsp\" > \"$log\"
                 printf '%s %s t <t@e.test> 2 +0000\\tcheckout: moving\\n' \"$b\" \"$b\" >> \"$log\"",
                false,
            ),
        ],
    );
}

#[test]
fn submodule_commits_damaged_branch_head_and_unsure_logs() {
    let template = template_after_pushed();

    // Of a damaged branch or `HEAD` it cannot be told, which is no "no".
    for (name, leave) in [("branch", "git checkout -q v1"), ("head", "git checkout -q --detach")] {
        let (_dir, root, provider) = instantiate(template);
        let path = root.join("wt");
        let script = format!(
            "cd tagged; git checkout -q -b own; new one; new two; lost=$(git rev-parse HEAD)
             {leave}; test {name} = branch || git branch -q -D own
             rm -f \"$(git rev-parse --absolute-git-dir)/objects/$(echo $lost | sed 's|^..|&/|')\""
        );
        sh(&path, &script);
        assert!(provider.has_commits_only_in_submodules(&path).is_err(), "{name}");
        assert!(on_host(&path).is_err(), "on a host: {name}");
    }

    // Nor of damage to a worktree of the submodule or to a log, if nothing is found.
    let linked = "git worktree add -q --detach \"../../$(basename \"$PWD\")-$$\"
                  cd \"$(git rev-parse --absolute-git-dir)\"/worktrees/*";
    let own = "new own; git tag own; log=\"$(git rev-parse --absolute-git-dir)/logs/HEAD\"";
    for (what, script) in [
        ("no HEAD", format!("{linked}; rm HEAD")),
        (
            "a log that cannot be read",
            format!("{own}; git tag -d own; git checkout -q v1; chmod 0 \"$log\""),
        ),
        ("a folder of logs that cannot be looked in", format!("{linked}; chmod 0 logs")),
        ("a file in place of that folder", format!("{linked}; rm -r logs; touch logs")),
        // Its first commit is lost, and it goes on in the entry before it.
        (
            "a log in which an entry lost its start",
            format!(
                "{own}; git tag -d own > /dev/null; git checkout -q v1
                 awk '/commit: own$/ {{ sub(/^[0-9a-f]+ /, \"\"); sub(/moving from .*/, \"mov\", last)
                                       last = last $0; next }}
                      NR > 1 {{ print last }} {{ last = $0 }} END {{ print last }}' $log > cut
                 grep -q 'checkout: mov[0-9a-f]* t <.*commit: own$' cut; mv cut $log"
            ),
        ),
        // Where it says that the commit was left.
        (
            "a log that was cut off",
            format!(
                "{own}; git tag -d own > /dev/null; git checkout -q v1
                 sed '$s/moving from .*/mov/' \"$log\" | tr '\\n' '%' | sed 's/%$//' | tr '%' '\\n' > cut
                 test -n \"$(tail -c 1 cut)\"; mv cut \"$log\""
            ),
        ),
        (
            "a log that went on after it was cut off",
            format!(
                "{own}; git tag -d own > /dev/null; git checkout -q v1
                 sed '$s/moving from .*/mov/' \"$log\" | tr '\\n' '%' | sed 's/%$//' | tr '%' '\\n' > cut
                 test -n \"$(tail -c 1 cut)\"; mv cut \"$log\"; git checkout -q origin/main"
            ),
        ),
        (
            "a log whose author name carries another entry's commit id before a mismatch",
            "a=$(git rev-parse v1); b=$(git rev-parse origin/main)
             log=\"$(git rev-parse --absolute-git-dir)/logs/HEAD\"
             git checkout -q v1
             printf '%s %s Jo%s K <k@e> 2 +0000\\tcommit: own\\n' \"$a\" \"$b\" \"$a\" > \"$log\""
                .to_owned(),
        ),
    ] {
        let (_dir, root, provider) = instantiate(template);
        let path = root.join("wt");
        sh(&path.join("tagged"), &script);
        assert!(provider.has_commits_only_in_submodules(&path).is_err(), "{what}");
        assert!(on_host(&path).is_err(), "on a host: {what}");
        sh(&root, "chmod -R u+rwX app/.git"); // For it to be deleted.
    }

    // A host ends the log with a NUL. One in it is not the end, and hides nothing.
    {
        let (_dir, root, provider) = instantiate(template);
        let path = root.join("wt");
        sh(
            &path,
            "cd tagged; new nul; git checkout -q v1
             printf '\\0L' >> \"$(git rev-parse --absolute-git-dir)/logs/HEAD\"",
        );
        assert_eq!(provider.has_commits_only_in_submodules(&path), Ok(true));
        assert!(on_host(&path).is_err());
    }
    // Nor does it name another repository to look for the commit in.
    {
        let (_dir, root, _provider) = instantiate(template);
        let path = root.join("wt");
        sh(
            &path,
            "cd tagged; new around; cd ..; git add tagged; new own
             git -C tagged reset -q --hard v1; git add tagged; new back
             printf '\\0A%s' \"$PWD/../lib/.git\" >> \"$(git -C tagged rev-parse --absolute-git-dir)/logs/HEAD\"",
        );
        assert!(on_host(&path).is_err());
    }
}

fn git_has_reftable() -> bool {
    let git = std::process::Command::new("git").args(["init", "-h"]).output().unwrap();
    let usage = [git.stdout, git.stderr].concat();
    String::from_utf8_lossy(&usage).contains("--ref-format")
}

#[test]
fn submodule_commits_reftable_basics_and_expired_tags() {
    if !git_has_reftable() {
        eprintln!("skipped: git has no reftable");
        return;
    }
    let (_dir, root, provider) = instantiate(template_after_pushed());
    let path = root.join("app/reftable");
    sh(
        &root.join("app"),
        "cd ../lib; git checkout -q --detach v1; new another; git tag v2; git checkout -q main
         cd ../app; git clone -q --ref-format=reftable ../lib reftable
         git -C reftable checkout -q v2; git -C reftable worktree add -q --detach ../../beside
         git add reftable 2> /dev/null; new reftable",
    );
    // Tags that are on no branch came with it.
    let has_own = || {
        let found = provider.has_commits_only_in_submodules(&root.join("app"));
        assert_eq!(on_host(&root.join("app")).ok(), found.clone().ok());
        found
    };
    assert_eq!(has_own(), Ok(false));
    for (script, expected) in [
        ("new own", true),
        ("git checkout -q v2", true),
        ("git push -q origin HEAD@{1}:refs/heads/kept", false),
        ("cd ../../beside; new beside", true),
    ] {
        sh(&path, script);
        assert_eq!(has_own(), Ok(expected), "{script}");
    }
    sh(&path, "cd ../../beside; git push -q origin HEAD:refs/heads/beside");
    assert_eq!(has_own(), Ok(false));
    // One that is called what an entry of a log ends with, or all of one.
    for (ids, branch) in [("", "end"), ("$(git rev-parse HEAD) $(git rev-parse HEAD) ", "all")] {
        sh(&path, &format!("new \"Parse {ids}Jo <jo@e.test> 1700000000 +0000\""));
        assert_eq!(has_own(), Ok(true), "{ids}");
        // Only the log tells of it then.
        sh(&path, "git checkout -q v2");
        assert_eq!(has_own(), Ok(true), "left: {ids}");
        sh(
            &path,
            &format!(
                "git push -q origin HEAD@{{1}}:refs/heads/{branch}
                 git -C ../../lib branch -q -D {branch}"
            ),
        );
        assert_eq!(has_own(), Ok(false), "{ids}");
    }
    // Its first entries are dropped, so where the tagged ones came from is not known.
    sh(&path, "cd ../../lib; git checkout -q --detach v1; new unpushed; git tag v3");
    sh(&path, "git fetch -q --tags; git reflog expire --expire=all --all");
    assert_eq!(has_own(), Ok(true));
}

#[test]
fn submodule_commits_reftable_reflog_expiry_and_damage() {
    if !git_has_reftable() {
        eprintln!("skipped: git has no reftable");
        return;
    }
    let (_dir, root, provider) = instantiate(template_after_pushed());
    // The entries of a tagged one are dropped, but not the first. Only a checkout
    // tells where it was before, so any log that is old enough counts as such.
    for (name, days, leave) in [
        ("left", 0, "git checkout -q main; drop_kept now"),
        ("reset", 40, "git reset -q --hard origin/main; drop_kept"),
        // It is told to drop them sooner than it does by itself.
        (
            "sooner",
            10,
            "git reset -q --hard origin/main; git config gc.reflogExpireUnreachable 7.days
             drop_kept 7.days",
        ),
        (
            "sooner-for-head",
            10,
            "git reset -q --hard origin/main; git config gc.HEAD.reflogExpireUnreachable 7.days
             drop_kept 7.days",
        ),
        ("still-on-it", 0, "drop_kept now"),
        // The clone is newer than what came after it says.
        ("backdated", 0, "ago 40; git reset -q --hard origin/main; drop_kept now"),
    ] {
        let script = format!(
            "git init -q -b main app-{name}; cd app-{name}; new first; ago {days}
             git clone -q --no-tags --ref-format=reftable ../lib sub; cd sub
             git checkout -q --detach; new draft; git commit -q --amend --allow-empty -m kept
             git tag kept; {leave}; cd ..; git add sub 2> /dev/null; new sub"
        );
        sh(&root, &script);
        let app = root.join(format!("app-{name}"));
        assert_eq!(provider.has_commits_only_in_submodules(&app), Ok(true), "{name}");
        assert_eq!(on_host(&app), Ok(true), "on a host: {name}");
    }
    // One without a commit has no log. One that is damaged has, but git cannot read it.
    sh(&root, "git init -q -b main app-new; git init -q --ref-format=reftable app-new/sub");
    let app = root.join("app-new");
    assert_eq!(provider.has_commits_only_in_submodules(&app), Ok(false));
    assert_eq!(on_host(&app), Ok(false));
    sh(
        &root,
        "git init -q -b main app-harmed; cd app-harmed; new first
         git clone -q --no-tags --ref-format=reftable ../lib sub; cd sub
         git worktree add -q --detach ../../harmed; cd ../../harmed; new own
         git checkout -q origin/main; cd \"$(git rev-parse --absolute-git-dir)\"; rm HEAD",
    );
    let app = root.join("app-harmed");
    assert!(provider.has_commits_only_in_submodules(&app).is_err());
    assert!(on_host(&app).is_err());
    // Git says nothing of a log that is not there though there is a commit, nor of one
    // that it cannot read in full. One of which all was dropped is still there.
    for (name, script, expected) in [
        (
            "none",
            "git -c core.logAllRefUpdates=false clone -q --no-tags --ref-format=reftable ../lib sub",
            None,
        ),
        (
            "dropped",
            "git clone -q --no-tags --ref-format=reftable ../lib sub; cd sub
          git reflog expire --expire=all --all; cd ..",
            Some(false),
        ),
    ] {
        let script = format!(
            "git init -q -b main app-log-{name}; cd app-log-{name}; new first; {script}
             git add sub 2> /dev/null; new sub"
        );
        sh(&root, &script);
        let app = root.join(format!("app-log-{name}"));
        assert_eq!(provider.has_commits_only_in_submodules(&app).ok(), expected, "{name}");
        assert_eq!(on_host(&app).ok(), expected, "on a host: {name}");
    }
    // A table that a crash left empty is not a worktree that has no commit yet. One made
    // long ago has none of its own, though its log is not trusted any more.
    for (name, script, expected) in [
        (
            "emptied",
            "git worktree add -q --detach ../../emptied; cd ../../emptied; new own
             for it in \"$(git rev-parse --absolute-git-dir)\"/reftable/*.ref; do : > \"$it\"; done",
            None,
        ),
        (
            "long-ago",
            "git branch -q gone origin/topic; ago 40; git worktree add -q --detach ../../long-ago gone
             git branch -q -D gone; git update-ref -d refs/remotes/origin/topic
             cd ../../long-ago; git checkout -q --detach origin/main",
            Some(false),
        ),
    ] {
        let script = format!(
            "git init -q -b main app-{name}; cd app-{name}; new first
             git clone -q --no-tags --ref-format=reftable ../lib sub; git add sub 2> /dev/null
             new sub; cd sub; {script}"
        );
        sh(&root, &script);
        let app = root.join(format!("app-{name}"));
        assert_eq!(provider.has_commits_only_in_submodules(&app).ok(), expected, "{name}");
        assert_eq!(on_host(&app).ok(), expected, "on a host: {name}");
    }
}

/// All four ignored-repository cases from TEM-223, checked here and on a host:
/// bare repositories, uncommitted edits, separate Git directories inside the
/// worktree, and deinitialized submodules of ignored clones.
#[test]
fn work_in_ignored_repositories_is_found_here_and_on_a_host() {
    let on_host = |path: &Path| host_worktrees::submodule_work(&Here, path.to_str().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let sh = |dir: &Path, script: &str| {
        let script = format!(
            "set -e; export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
             GIT_CONFIG_COUNT=4 GIT_CONFIG_KEY_0=user.name GIT_CONFIG_VALUE_0=t \
             GIT_CONFIG_KEY_1=user.email GIT_CONFIG_VALUE_1=t@e.test \
             GIT_CONFIG_KEY_2=protocol.file.allow GIT_CONFIG_VALUE_2=always \
             GIT_CONFIG_KEY_3=commit.gpgsign GIT_CONFIG_VALUE_3=false\n\
             new() {{ git commit -q --allow-empty -m \"$1\"; }}
             {script}"
        );
        let mut shell = std::process::Command::new("sh");
        let out = shell.args(["-c", &script]).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
    };
    sh(
        &root,
        "git init -q -b main lib; cd lib; echo base > a.txt; git add a.txt; git commit -q -m base; cd ..
         git init -q -b main app; cd app; new first
         echo vendor/ > .gitignore; git add .gitignore; new ignore
         git submodule --quiet add \"file://$PWD/../lib\" sub; new sub",
    );
    let search = PathResolver::with_search_path(std::env::var("PATH").unwrap_or_default());
    let git = Tool::new("git", None, search);
    let provider = GitProvider::new(&root.join("app"), git);
    let work = |commits, uncommitted| SubmoduleWork { commits, uncommitted };

    let cases = [
        // Case 1: bare repositories
        (
            "a bare repository in an ignored folder with a local commit",
            "git init -q --bare vendor/cache.git
             git -C ../lib push -q \"$PWD/vendor/cache.git\" main:refs/heads/only-here",
            work(true, false),
        ),
        (
            "a bare clone in an ignored folder with no remote-tracking refs",
            "git clone -q --bare ../lib vendor/cache.git",
            work(true, false),
        ),
        (
            "a bare repository in an ignored folder whose commits are all on its remote",
            "git init -q --bare vendor/cache.git
             git --git-dir vendor/cache.git remote add origin ../lib
             git --git-dir vendor/cache.git fetch -q origin
             git --git-dir vendor/cache.git update-ref refs/heads/main refs/remotes/origin/main",
            work(false, false),
        ),
        (
            "an empty bare repository in an ignored folder",
            "git init -q --bare vendor/empty.git",
            work(false, false),
        ),
        (
            "an untracked bare repository with a local commit",
            "git clone -q --bare ../lib cache.git",
            work(true, false),
        ),
        (
            "a bare repository inside an ignored clone",
            "git clone -q ../lib vendor/lib
             echo cache.git/ >> vendor/lib/.git/info/exclude
             git clone -q --bare ../lib vendor/lib/cache.git",
            work(true, false),
        ),
        (
            "a non-git folder in an ignored folder that has HEAD and objects",
            "mkdir -p vendor/fake/objects vendor/fake/refs
             echo not-a-git-repo > vendor/fake/HEAD",
            work(false, false),
        ),
        (
            "a bare repository whose HEAD file is tracked while its folder is ignored",
            "git init -q --bare vendor/cache.git
             git -C ../lib push -q \"$PWD/vendor/cache.git\" main:refs/heads/only-here
             git add -f vendor/cache.git/HEAD
             git commit -q -m track-head",
            work(true, false),
        ),
        (
            "a bare repository whose symlink HEAD is tracked while its folder is ignored",
            "git -c core.preferSymlinkRefs=true init -q --bare vendor/cache.git 2> /dev/null
             git -C ../lib push -q \"$PWD/vendor/cache.git\" main:refs/heads/only-here
             git --git-dir vendor/cache.git pack-refs --all
             git add -f vendor/cache.git/HEAD
             git commit -q -m track-symlink-head",
            work(true, false),
        ),
        (
            "an ignored non-repo HEAD file inside a folder whose name contains a tab",
            "dir=$(printf 'vendor/build\\tcache')
             mkdir -p \"$dir\"
             echo not-a-git-repo > \"$dir/HEAD\"",
            work(false, false),
        ),
        (
            "a bare repository in an ignored folder whose name contains a tab",
            "dir=$(printf 'vendor/real\\tcache.git')
             git init -q --bare \"$dir\"
             git -C ../lib push -q \"$PWD/$dir\" main:refs/heads/only-here",
            work(true, false),
        ),
        (
            "a symlink in an ignored folder to a bare repository outside the worktree",
            "git clone -q --bare ../lib ../outside-bare-$$.git
             mkdir -p vendor
             ln -s \"$PWD/../outside-bare-$$.git\" vendor/link.git",
            work(false, false),
        ),
        // Case 2: uncommitted edits in ignored repositories
        (
            "an edited tracked file in an ignored repository",
            "git clone -q ../lib vendor/lib; echo edited >> vendor/lib/a.txt",
            work(false, true),
        ),
        (
            "a staged file in an ignored repository",
            "git clone -q ../lib vendor/lib; echo staged > vendor/lib/b.txt
             git -C vendor/lib add b.txt",
            work(false, true),
        ),
        (
            "an untracked file in an ignored repository",
            "git clone -q ../lib vendor/lib; echo draft > vendor/lib/draft.txt",
            work(false, true),
        ),
        (
            "both a stash and an edited file in an ignored repository",
            "git clone -q ../lib vendor/lib
             echo stashed >> vendor/lib/a.txt; git -C vendor/lib stash -q
             echo edited >> vendor/lib/a.txt",
            work(true, true),
        ),
        (
            "an edited file in a tracked submodule of an ignored repository",
            "git clone -q ../lib vendor/lib
             git -C vendor/lib submodule --quiet add \"file://$PWD/../lib\" dep
             git -C vendor/lib commit -q -m dep
             git -C vendor/lib push -q origin HEAD:refs/heads/with-dep
             git -C ../lib branch -q -D with-dep
             echo edited >> vendor/lib/dep/a.txt",
            work(false, true),
        ),
        (
            "an edited file in an ignored repository inside a tracked submodule",
            "echo ignored/ >> \"$(git -C sub rev-parse --git-path info/exclude)\"
             git clone -q ../lib sub/ignored/inner
             echo edited >> sub/ignored/inner/a.txt",
            work(false, true),
        ),
        (
            "an ignored file inside an ignored repository",
            "git clone -q ../lib vendor/lib
             echo build/ >> vendor/lib/.git/info/exclude
             mkdir vendor/lib/build; echo out > vendor/lib/build/out.o",
            work(false, false),
        ),
        (
            "an edited file in an ignored linked worktree of a repository that stays",
            "git init -q -b main ../kept-edit-$$; cd ../kept-edit-$$
             echo base > a.txt; git add a.txt; git commit -q -m own
             git worktree add -q --detach \"$OLDPWD/vendor/beside\"
             echo edited >> \"$OLDPWD/vendor/beside/a.txt\"",
            work(false, true),
        ),
        // Case 3: separate Git directory elsewhere in the same worktree
        (
            "an ignored repository with a separate git directory in the same worktree and a stash",
            "git clone -q --separate-git-dir vendor/metadata ../lib vendor/lib
             echo stashed >> vendor/lib/a.txt; git -C vendor/lib stash -q",
            work(true, false),
        ),
        (
            "an ignored repository with a separate git directory in the same worktree and nothing own",
            "git clone -q --separate-git-dir vendor/metadata ../lib vendor/lib",
            work(false, false),
        ),
        (
            "an ignored repository with a relative gitdir file pointing inside the worktree",
            "git clone -q --separate-git-dir vendor/metadata ../lib vendor/lib
             printf 'gitdir: ../metadata\\n' > vendor/lib/.git
             echo stashed >> vendor/lib/a.txt; git -C vendor/lib stash -q",
            work(true, false),
        ),
        (
            "an ignored repository with a separate git directory outside the worktree",
            "git clone -q --separate-git-dir ../outside-meta-$$ ../lib vendor/lib
             echo stashed >> vendor/lib/a.txt; git -C vendor/lib stash -q",
            work(false, false),
        ),
        (
            "an ignored repository with a newline in its external gitdir path and an edited ignored child",
            "meta=$(printf '../meta\\nstore-%s' \"$$\")
             git clone -q --separate-git-dir \"$meta\" ../lib vendor/lib
             echo child/ >> \"$meta/info/exclude\"
             git clone -q ../lib vendor/lib/child
             echo edited >> vendor/lib/child/a.txt",
            work(false, true),
        ),
        (
            "a clean ignored linked worktree of a repository that stays",
            "git init -q -b main ../kept-clean-$$; cd ../kept-clean-$$; new own
             git worktree add -q --detach \"$OLDPWD/vendor/beside\"",
            work(false, false),
        ),
        (
            "a linked worktree of an ignored clone inside the same worktree with a commit",
            "git clone -q ../lib vendor/main
             git -C vendor/main worktree add -q --detach \"$PWD/vendor/wt\"
             git -C vendor/wt commit -q --allow-empty -m own",
            work(true, false),
        ),
        (
            "a clean linked worktree of an ignored clone inside the same worktree",
            "git clone -q ../lib vendor/main
             git -C vendor/main worktree add -q --detach \"$PWD/vendor/wt\"",
            work(false, false),
        ),
        // Case 4: deinitialized submodule of an ignored clone
        (
            "a deinitialized submodule of an ignored clone with a stash",
            "git clone -q ../lib vendor/lib
             git -C vendor/lib submodule --quiet add \"file://$PWD/../lib\" dep
             git -C vendor/lib commit -q -m dep
             git -C vendor/lib push -q origin HEAD:refs/heads/with-dep-4
             git -C ../lib branch -q -D with-dep-4
             echo stashed >> vendor/lib/dep/a.txt; git -C vendor/lib/dep stash -q
             git -C vendor/lib submodule --quiet deinit -f dep",
            work(true, false),
        ),
        (
            "a deinitialized submodule of an ignored clone with nothing of its own",
            "git clone -q ../lib vendor/lib
             git -C vendor/lib submodule --quiet add \"file://$PWD/../lib\" dep
             git -C vendor/lib commit -q -m dep
             git -C vendor/lib push -q origin HEAD:refs/heads/with-dep-clean
             git -C ../lib branch -q -D with-dep-clean
             git -C vendor/lib submodule --quiet deinit -f dep",
            work(false, false),
        ),
        (
            "a deinitialized submodule of an ignored separate-git-dir clone with a stash",
            "git clone -q --separate-git-dir vendor/metadata ../lib vendor/lib
             git -C vendor/lib submodule --quiet add \"file://$PWD/../lib\" dep
             git -C vendor/lib commit -q -m dep
             git -C vendor/lib push -q origin HEAD:refs/heads/with-dep-sep
             git -C ../lib branch -q -D with-dep-sep
             echo stashed >> vendor/lib/dep/a.txt; git -C vendor/lib/dep stash -q
             git -C vendor/lib submodule --quiet deinit -f dep",
            work(true, false),
        ),
    ];

    for (number, (what, script, expected)) in cases.into_iter().enumerate() {
        let path = root.join(format!("wt-{number}"));
        let add = format!(
            "git worktree add -q --detach ../wt-{number}; cd ../wt-{number}; git submodule --quiet update --init"
        );
        sh(&root.join("app"), &add);
        sh(&path, script);
        assert_eq!(provider.submodule_work(&path), Ok(expected), "{what}");
        assert_eq!(on_host(&path), Ok(expected), "on a host: {what}");
    }
}
