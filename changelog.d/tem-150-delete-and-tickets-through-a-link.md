### Fixed

- **Delete Worktree on an SSH host removes only the folder it asks about.** For a
  worktree whose path goes through a symlink, the link could have been pointed at
  another worktree since Tempest last checked, and that one was deleted. The
  question now names the folder and branch the link leads to, and only that
  folder is removed. If it cannot be deleted, it stays in the sidebar with its
  ticket.
- A worktree on an SSH host that is reached through a symlink no longer keeps the
  ticket and pull request of another repository's worktree that was there before.
- Adding a folder on an SSH host that is already in the sidebar through a symlink
  goes to it, instead of listing it a second time.
