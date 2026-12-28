### Fixed

- When Git fails on an SSH host, the message no longer shows a password or token
  from the remote's address in three more cases: the address has no path and an
  `@` after its `?`, the server repeats a token with spaces where the address has
  `+`, or the remote was removed before Tempest could look its address up.
- The warning that a Linear or ptrack ticket could not be moved to Done when its
  worktree was archived no longer shows your key as the name of the connected
  workspace. Once you have signed out of the tracker, Tempest cannot check for an
  old key any more, and the warning names only the ticket.
