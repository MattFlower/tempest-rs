### Fixed

- A worktree on an SSH host that is gone together with its repository can be taken
  out of the sidebar with Delete again.
- **Keep this one works for fan-out contestants on an SSH host that are not in the
  sidebar yet.** They were shown and treated as deleted. **Agent Runs** and
  **Keep** ask the host now, and say so when it does not answer. A contestant whose
  folder is gone is no longer kept.
- A busy SSH host is less likely to have a worktree shown under the wrong
  repository, or with the branch of another worktree.
- **A new worktree's folder on an SSH host is no longer named after a password.** When
  a repository there was in a folder named like its address, sign-in included, its
  worktrees' folder had the sign-in in its name too, which the sidebar, `tempest` and
  agents' tools show. Worktrees that exist already keep their folders.
- **Keep this one** deletes the contestants on this Mac when the one you keep is on an
  SSH host. It said that the kept worktree was missing.
