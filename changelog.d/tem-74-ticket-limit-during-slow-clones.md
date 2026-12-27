### Fixed

- **Automatic pickup keeps to a repository's ticket limit while a host is
  cloning.** Making a ticket's worktree on an SSH host can take minutes, the
  first time above all. If you made a worktree from an issue yourself meanwhile
  and that took the repository's last place, both went ahead, one more than the
  limit. The ticket now goes back to the tracker, to be picked up when there is
  room, and its worktree is removed from the host. If it was the same ticket you
  began yourself, only your worktree is kept.
