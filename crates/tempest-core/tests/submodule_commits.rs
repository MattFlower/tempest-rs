//! What deleting a worktree would lose of its submodules, looked for in one here
//! ([`GitProvider`]) and in one on a host ([`host_worktrees`]). Neither knows of
//! the other, and both have to find the same.

use std::path::Path;

use tempest_core::config::PathResolver;
use tempest_core::host_worktrees::{self, HostRunner, RunOutput};
use tempest_core::vcs::{GitProvider, Tool, VcsProvider};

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

/// Here and on a host the same is found.
#[test]
fn commits_made_in_a_submodule_are_told_from_fetched_ones() {
    let on_host =
        |path: &Path| host_worktrees::has_commits_only_in_submodules(&Here, path.to_str().unwrap());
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
    };
    // One submodule at a tag that is on no branch, and a shallow one at a
    // commit that is not the last of its branch.
    sh(
        &root,
        "git init -q -b main lib; cd lib; new a; new b; new c
         echo x > x; git add x; git checkout -q -b topic; new topic; git commit -q --amend -m x
         git checkout -q main 2> /dev/null; git checkout -q --detach; new release; git tag v1
         git checkout -q main; cd ..
         git init -q -b main app; cd app; new first
         for name in tagged shallow; do git submodule --quiet add file://$PWD/../lib $name; done
         git -C tagged checkout -q v1; git -C shallow checkout -q HEAD~1
         git config -f .gitmodules submodule.shallow.shallow true; git add -A; new submodules",
    );
    let search = PathResolver::with_search_path(std::env::var("PATH").unwrap_or_default());
    let git = Tool::new("git", None, search);
    let provider = GitProvider::new(&root.join("app"), git);
    let cases = [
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
            "in a worktree of the submodule",
            "cd tagged; git worktree add -q --detach ../../linked; cd ../../linked; new own",
            true,
        ),
        (
            "a worktree of the submodule without any, and a stray file beside it",
            "cd tagged; git worktree add -q --detach ../../unchanged
             touch $(git rev-parse --absolute-git-dir)/worktrees/.DS_Store",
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
             rm $(git -C tagged rev-parse --absolute-git-dir)/logs/HEAD",
            true,
        ),
        (
            "left with a reset, recorded by an earlier commit, and not checked out",
            "cd tagged; new own; cd ..; git add tagged; new own
             git -C tagged reset -q --hard v1; git add tagged; new back
             git submodule --quiet deinit -f tagged",
            true,
        ),
        (
            "left with a reset, and recorded by an earlier commit of a submodule",
            "cd tagged; git submodule --quiet add file://$PWD/../../lib inner; new inner
             cd inner; new own; cd ..; git add inner; new recorded
             git -C inner reset -q --hard HEAD~1; git add inner; new back
             git push -q origin HEAD:refs/heads/nested; cd ..; git -C ../lib branch -q -D nested",
            true,
        ),
        (
            "the same, and that submodule is not checked out",
            "cd tagged; git submodule --quiet add file://$PWD/../../lib inner; new inner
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
            "cd tagged; git submodule --quiet add file://$PWD/../../lib inner; new inner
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
             echo inner/ >> $(git -C in/own rev-parse --git-path info/exclude | sed 's|^|in/own/|')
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
             cd ../kept-$$; new own; git worktree add -q --detach $OLDPWD/in/beside",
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
             git worktree add -q --detach $OLDPWD/beside",
            false,
        ),
        ("the log is gone", "rm $(git -C tagged rev-parse --absolute-git-dir)/logs/HEAD", true),
        (
            "a worktree of the submodule without any, once git has looked for old entries",
            "cd tagged; git worktree add -q --detach ../../looked-at
             git reflog expire --expire=90.days --all",
            false,
        ),
        (
            "a worktree of another repository, which has a tag that is on no branch",
            "git clone -q ../lib ../beside-$$; git rm -q --cached tagged; rm -rf tagged
             git -C ../beside-$$ worktree add -q --detach $PWD/tagged v1; git add tagged",
            false,
        ),
        (
            "a worktree of the submodule that git no longer knows the place of",
            "cd tagged; git worktree add -q --detach ../../lost
             rm $(git rev-parse --absolute-git-dir)/worktrees/*/gitdir",
            false,
        ),
        (
            "a log with a tab in a name and in a message",
            "cd tagged; git checkout -q --detach
             GIT_COMMITTER_NAME=$(printf 'a\\tb') git checkout -q origin/main; git checkout -q v1
             log=$(git rev-parse --absolute-git-dir)/logs/HEAD
             sed 's/moving from/moving%from/' $log | tr '%' '\\t' > ../tabs; mv ../tabs $log",
            false,
        ),
        ("pushed", "cd tagged; new own; git push -q origin HEAD:refs/heads/own", false),
        (
            "in a worktree of the submodule that is damaged",
            "cd tagged; git worktree add -q --detach ../../damaged; cd ../../damaged; new damaged
             git checkout -q v1; cd $(git rev-parse --absolute-git-dir); rm HEAD gitdir",
            true,
        ),
        (
            "in a damaged worktree of the submodule that is still on it",
            "cd tagged; git worktree add -q --detach ../../damaged-on; cd ../../damaged-on
             new damaged-on; cd $(git rev-parse --absolute-git-dir); rm HEAD gitdir",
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
            "cd tagged; new cut-off; log=$(git rev-parse --absolute-git-dir)/logs/HEAD
             sed '$d' $log > ../cut; git rev-parse HEAD~1 | tr -d '\\n' >> ../cut; mv ../cut $log",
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
            "cd tagged; new bare; log=$(git rev-parse --absolute-git-dir)/logs/HEAD
             sed '$s/commit: .*//' $log | tr -d '\\t' > ../bare
             sed '$d' $log > ../all; tail -1 ../bare >> ../all; mv ../all $log; git checkout -q v1",
            true,
        ),
        // From here on the remote has a branch with the tagged commit.
        (
            "made without a message, and first in what is left of the log",
            "cd tagged; made=$(git commit-tree -p HEAD -m own HEAD^{tree}); git update-ref HEAD $made
             git checkout -q origin/main; log=$(git rev-parse --absolute-git-dir)/logs/HEAD
             tail -2 $log > ../rest; mv ../rest $log",
            true,
        ),
        (
            "a worktree of the submodule that was not made to the end",
            "cd tagged; git worktree add -q --detach ../../half
             cd $(git rev-parse --absolute-git-dir)/worktrees/*; rm logs/HEAD
             git rev-parse HEAD | sed 's/./0/g' > zero; mv zero HEAD",
            false,
        ),
        (
            "the log is gone, and nothing with it",
            "rm $(git -C tagged rev-parse --absolute-git-dir)/logs/HEAD",
            false,
        ),
        (
            "tagged, and the log is gone",
            "cd tagged; git checkout -q -b own; new kept; git tag own; git checkout -q v1
             git branch -q -D own; rm $(git rev-parse --absolute-git-dir)/logs/HEAD",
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
    ];
    for (number, (what, script, expected)) in cases.into_iter().enumerate() {
        let path = root.join(format!("wt-{number}"));
        let add = format!(
            "git worktree add -q --detach {0}; cd {0}; git submodule --quiet update --init",
            path.display()
        );
        sh(&root.join("app"), &add);
        sh(&path, script);
        assert_eq!(provider.has_commits_only_in_submodules(&path), Ok(expected), "{what}");
        assert_eq!(on_host(&path), Ok(expected), "on a host: {what}");
    }

    // Of a damaged branch or `HEAD` it cannot be told, which is no "no".
    for (name, leave) in [("branch", "git checkout -q v1"), ("head", "git checkout -q --detach")] {
        let path = root.join(format!("wt-damaged-{name}"));
        let add = format!(
            "git worktree add -q --detach {0}; cd {0}; git submodule --quiet update --init",
            path.display()
        );
        sh(&root.join("app"), &add);
        let script = format!(
            "cd tagged; git checkout -q -b own; new one; new two; lost=$(git rev-parse HEAD)
             {leave}; test {name} = branch || git branch -q -D own
             rm -f $(git rev-parse --absolute-git-dir)/objects/$(echo $lost | sed 's|^..|&/|')"
        );
        sh(&path, &script);
        assert!(provider.has_commits_only_in_submodules(&path).is_err(), "{name}");
        assert!(on_host(&path).is_err(), "on a host: {name}");
    }

    // Nor of damage to a worktree of the submodule or to a log, if nothing is found.
    let linked = "git worktree add -q --detach ../../$(basename $PWD)-$$
                  cd $(git rev-parse --absolute-git-dir)/worktrees/*";
    let own = "new own; git tag own; log=$(git rev-parse --absolute-git-dir)/logs/HEAD";
    for (number, (what, script)) in [
        ("no HEAD", format!("{linked}; rm HEAD")),
        ("a log that cannot be read", format!("{own}; git tag -d own; git checkout -q v1; chmod 0 $log")),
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
                 sed '$s/moving from .*/mov/' $log | tr '\\n' '%' | sed 's/%$//' | tr '%' '\\n' > cut
                 test -n \"$(tail -c 1 cut)\"; mv cut $log"
            ),
        ),
        (
            "a log that went on after it was cut off",
            format!(
                "{own}; git tag -d own > /dev/null; git checkout -q v1
                 sed '$s/moving from .*/mov/' $log | tr '\\n' '%' | sed 's/%$//' | tr '%' '\\n' > cut
                 test -n \"$(tail -c 1 cut)\"; mv cut $log; git checkout -q origin/main"
            ),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = root.join(format!("wt-unsure-{number}"));
        let add = format!(
            "git worktree add -q --detach {0}; cd {0}; git submodule --quiet update --init; cd tagged
             {script}",
            path.display()
        );
        sh(&root.join("app"), &add);
        assert!(provider.has_commits_only_in_submodules(&path).is_err(), "{what}");
        assert!(on_host(&path).is_err(), "on a host: {what}");
        sh(&root, "chmod -R u+rwX app/.git"); // For it to be deleted.
    }
    // A host ends the log with a NUL. One in it is not the end, and hides nothing.
    sh(
        &root.join("app"),
        "git worktree add -q --detach ../wt-nul; cd ../wt-nul
         git submodule --quiet update --init; cd tagged; new nul; git checkout -q v1
         printf '\\0L' >> $(git rev-parse --absolute-git-dir)/logs/HEAD",
    );
    let path = root.join("wt-nul");
    assert_eq!(provider.has_commits_only_in_submodules(&path), Ok(true));
    assert!(on_host(&path).is_err());
    // Nor does it name another repository to look for the commit in.
    sh(
        &root.join("app"),
        "git worktree add -q --detach ../wt-around; cd ../wt-around
         git submodule --quiet update --init; cd tagged; new around; cd ..; git add tagged; new own
         git -C tagged reset -q --hard v1; git add tagged; new back
         printf '\\0A%s' $PWD/../lib/.git >> $(git -C tagged rev-parse --absolute-git-dir)/logs/HEAD",
    );
    assert!(on_host(&root.join("wt-around")).is_err());

    // Without files for `HEAD` and its log.
    let path = root.join("app/reftable");
    let git = std::process::Command::new("git").args(["init", "-h"]).output().unwrap();
    let usage = [git.stdout, git.stderr].concat();
    if !String::from_utf8_lossy(&usage).contains("--ref-format") {
        eprintln!("skipped: git has no reftable");
        return;
    }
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
         git checkout -q origin/main; cd $(git rev-parse --absolute-git-dir); rm HEAD",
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
             for it in $(git rev-parse --absolute-git-dir)/reftable/*.ref; do : > $it; done",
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
    // Its first entries are dropped, so where the tagged ones came from is not known.
    sh(&path, "cd ../../lib; git checkout -q --detach v1; new unpushed; git tag v3");
    sh(&path, "git fetch -q --tags; git reflog expire --expire=all --all");
    assert_eq!(has_own(), Ok(true));
}
