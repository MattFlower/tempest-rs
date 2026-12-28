### Fixed

- A Jujutsu repository's worktree is no longer put on an SSH host by
  **Automatic** when the bookmark it starts from has commits you have not
  pushed. It used to be made there without them.
- In New Worktree, a bookmark typed under **Start from bookmark** is where a
  worktree on an SSH host starts even if you type it before the list has loaded,
  or without `@origin`. It used to become a new branch from the remote's
  default branch.
- When an SSH host cannot fetch a bookmark, New Worktree shows why, with advice
  about SSH keys, instead of asking you to push what you have already pushed. A
  bookmark that was never pushed is refused before the repository is cloned.
- Turning on colocation (`jj git colocation enable`) makes SSH hosts available
  for a Jujutsu repository without restarting Tempest.
- Agents started later in a Jujutsu repository's worktree on an SSH host, with
  `launch_agent` or `tempest`, are told to use git too, as are those whose prompt
  begins with a file's path.
- A clone on an SSH host that has been replaced by another project is no longer
  linked to the repository it used to be a clone of.
