### Fixed

- Matching a pull request from a fork to a worktree now compares the fork's full repository name (`owner/repo`) rather than only its account owner, so a pull request from another repository under the same GitHub account with the same branch name is no longer mistaken for the worktree's own. Forks that were renamed on GitHub continue to match even if the local remote still uses the old name.
