### Fixed

- **Show the `default` worktree for Jujutsu repositories.** Adding a Jujutsu repository on Jujutsu 0.45 and newer omitted its `default` worktree (and dropped the `default` working-copy badge in the Jujutsu view) because `jj workspace list` began annotating the active workspace with `(current)` and its root path; Tempest now reads workspaces with an explicit template and handles both formats.
