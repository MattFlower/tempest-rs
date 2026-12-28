### Fixed

- **Archiving a worktree no longer deletes files written after Tempest looked for
  uncommitted changes.** A file written while the worktree was being archived, for
  example by the repository's archive script or by a command that was still
  running, was deleted with it, and nothing said so. Tempest now looks again right
  before it removes the worktree. If changes turned up that nobody agreed to lose,
  the worktree is kept: the Archive and Delete dialogs ask whether to discard them,
  and a notice tells you when a worktree was being archived because an agent asked
  or because its pull request was done. Windows that show the worktree get its tabs
  back. Automatic archiving goes on once the changes are dealt with. If your archive
  script leaves files behind on purpose, have it write them outside the worktree or
  to files that Git ignores, or Tempest will ask each time.
- **Keep this one runs the archive script once per worktree.** If changes turned up
  after the script, confirming that they can be deleted ran it a second time.
- **Keep this one can delete the other worktrees of a repository with submodules.**
  It stopped with "working trees containing submodules cannot be moved or removed".

### Changed

- **The Archive and Delete dialogs say whether the worktree has uncommitted
  changes.** Until now they gave the same warning for every worktree.
