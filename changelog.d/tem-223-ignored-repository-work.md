### Fixed

- **Deleting or archiving a worktree also warns about bare repositories, uncommitted edits,
  separate Git directories, and deinitialized submodules inside ignored folders.** Previously,
  a worktree with no changes of its own was still removed without a warning when an ignored
  folder held a bare repository with local commits, uncommitted edits inside an ignored
  repository, a repository whose Git directory was kept elsewhere inside the same worktree,
  or a deinitialized submodule of an ignored clone with stashes or unpushed commits. Tempest
  now checks all four on this Mac and on SSH hosts, reports uncommitted edits in ignored
  repositories separately from commits and stashes, and leaves such worktrees alone during
  automatic archiving.
