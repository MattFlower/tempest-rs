### Fixed

- **A clone on an SSH host that is reached through a symlink is no longer added
  twice.** If the sidebar had the clone under the symlink's path, adding its real
  folder, or one of its worktrees, listed the same repository a second time. Its
  main folder is now selected where it already is, and a worktree joins the
  repository that is there.
- When Git fails on an SSH host, the message no longer shows a password, or a
  short token from the query of the remote's address, that the server repeats on
  its own. If Tempest cannot find out which address Git went to, it hides
  everything in the message that looks like a token. Errors while Tempest looks
  for a commit on a host before it places work there are cleaned too.
- The warning that a Linear or ptrack ticket could not be moved to Done when its
  worktree was archived no longer shows your key if an earlier version of Tempest
  had saved it in the ticket's address or the worktree's name. If the Keychain
  cannot be read to check, the warning names only the ticket.
