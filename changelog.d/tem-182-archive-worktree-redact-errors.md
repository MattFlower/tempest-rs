### Fixed

- When an agent asks to archive its worktree and Tempest cannot check for
  uncommitted changes, credentials and tokens in Git or Jujutsu's error text
  (such as `Bearer` tokens, `Authorization` headers, secret assignments, or
  sign-ins in addresses—including near the truncation limit or split by
  terminal escape sequences) are now redacted before the error is placed on the
  agent's terminal label or returned by `archive_worktree`.
