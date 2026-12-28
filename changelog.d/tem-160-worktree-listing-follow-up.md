### Fixed

- **One worktree on a disk that hangs no longer keeps the others of its
  repository on an SSH host from being listed.** Tempest now waits only a few
  seconds to find out whose worktree is at each path.
- Tabs stay open when a clone made with `--separate-git-dir` takes the place of a
  deleted worktree on an SSH host. It is shown as a plain folder.
- **Move Worktree to Host** chooses another name when there is already something
  in the place of the new worktree, such as a worktree of another repository. It
  could fail part way before.
