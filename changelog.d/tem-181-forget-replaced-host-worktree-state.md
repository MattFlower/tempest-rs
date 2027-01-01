### Fixed

- Automatic ticket pickup and **Move Worktree to Host** now forget the previous repository's pull request state and watches—and, for **Move Worktree to Host**, the previous linked ticket—when creating a worktree on an SSH host at a path another repository previously used, while keeping pickup's own linked ticket and leaving other listed worktrees untouched.
