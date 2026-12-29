### Fixed

- **Archiving a worktree no longer deletes a submodule's unpushed commit without asking in
  four more cases.** The submodule was still on an amended commit that Git had dropped
  from its log; a damaged worktree of the submodule was still on the commit; Git was set
  to drop log entries sooner than after 30 days, in a submodule that uses reftable; or
  the submodule's log was damaged. Where damage keeps Tempest from telling what a
  submodule has, it now says so, and automatic archiving keeps the worktree. This also
  goes for worktrees on SSH hosts.
- **Archiving no longer asks about commits in a submodule that has none of its own only
  because Git has cleaned up its logs.** This happened when the submodule had a worktree at
  a tag that is on no remote branch.
