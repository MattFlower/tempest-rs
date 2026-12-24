### Fixed

- **New worktrees of a Jujutsu repository include your unpushed commits again.**
  With jj 0.48, a new worktree started from the closest pushed commit, so
  commits you had not pushed were missing from it. Files listed in
  `.worktreeinclude`, such as `.env`, were also not copied when the
  `.gitignore` that covers them was in one of those commits.
