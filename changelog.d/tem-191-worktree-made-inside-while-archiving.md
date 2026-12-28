### Fixed

- **Archiving a worktree no longer deletes another worktree that was made inside it in
  the meantime.** Tempest keeps a worktree that has other worktrees in its folder, but
  looked for them only before the archive began. One that the repository's archive
  script, or a command still running, made after that (for example in
  `.claude/worktrees`) was deleted with the outer one, along with its uncommitted
  files. Tempest now looks again right before it removes the worktree. If there is one
  inside, the outer worktree is kept, and the Archive or Delete dialog, or a notice,
  tells you which one it is. This also finds Jujutsu workspaces that were made outside
  Tempest's own folder, with Jujutsu 0.40 or newer.
