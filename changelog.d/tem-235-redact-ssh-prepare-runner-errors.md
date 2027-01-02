### Fixed

- When a repository's prepare script cannot be started on an SSH host (for
  example during Move Worktree to Host, automatic ticket pickup, or fan-out),
  credentials, tokens, and sign-ins in the transport or runner error are now
  redacted before the error is shown or saved.
