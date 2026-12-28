### Fixed

- **Repositories on SSH hosts with a Git older than 2.31 are recognised.** On
  such a host, as Ubuntu 20.04 and Debian 11 are, a repository you added was
  shown as a plain folder, without its branch or worktrees, and New Worktree said
  that it was not a Git repository's main checkout. Repositories added before are
  recognised the next time Tempest connects to the host. If a host's Git is too
  old to have worktrees at all (before 2.5), New Worktree now says so.
