### Fixed

- Uncertain-ownership deletion notices and path-resolution timeout errors on SSH hosts now hide sign-ins (including scheme-less folder sign-ins), queries, tokens and escape-sequence-split schemes in the folder's path.
- Archiving a worktree that contains nested worktrees now hides queries and tokens in a nested worktree's path even when the address scheme starts in the outer worktree's path.
