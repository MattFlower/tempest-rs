### Fixed

- Archiving a Jujutsu workspace in a colocated repository (one with both `.jj` and `.git`) no longer deletes a Git worktree located inside its folder. Tempest now checks Git's worktrees as well as Jujutsu's before removing the workspace, keeping it and naming the worktree inside.
