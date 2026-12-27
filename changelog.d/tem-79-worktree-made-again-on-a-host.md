### Fixed

- **A worktree you make again on an SSH host stays open.** Tempest regularly
  asks a host's Git which worktrees it has, and closes the ones that are gone.
  If a worktree was deleted and you made another at the same path just then, an
  answer from before the new one could close it: it left the sidebar and its
  tabs were lost. Such an answer no longer closes a worktree that was made after
  the host was asked. The same goes for the answers Tempest gets when it makes
  or deletes another worktree, cleans up after a fan-out, or moves a worktree
  to a host.
