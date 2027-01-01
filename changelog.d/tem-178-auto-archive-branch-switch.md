### Fixed

- **Automatic archiving no longer removes a worktree that switched to another branch
  while archiving.** When a pull request was merged or closed, Tempest checked that the
  worktree was still on the pull request's branch only before running the repository's
  archive script. If the script or something else switched the worktree to another
  branch (or detached `HEAD`) pointing at a commit in the pull request, Tempest removed
  the worktree anyway. Tempest now checks the branch again right before removing the
  worktree and keeps it, with a notice, when it is no longer on the pull request's
  branch.
