### Added

- **Agents on SSH hosts can archive their own worktree.** When you ask an agent
  that runs on a host to archive its worktree, the `archive_worktree` tool now
  deletes it on that host, closes its tabs and takes it out of the sidebar; before,
  the tool refused. As on this Mac, the branch is kept, a linked ticket may move to
  Done, and nothing is deleted while other tabs are busy or work would be lost until
  you agree to it. The repository's archive script does not run on hosts.

### Fixed

- Deleting a worktree on an SSH host that has other worktrees of its repository
  inside it, such as in `.claude/worktrees`, is refused and says which ones.
  Before, those in an ignored folder were deleted with it without a warning.
