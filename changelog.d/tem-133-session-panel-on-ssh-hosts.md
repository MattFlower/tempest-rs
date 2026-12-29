### Added

- **The Session panel works for folders on SSH hosts.** Show it with the new
  button at the right of the host toolbar, or with the same shortcut as for a
  worktree on this Mac. It shows what the agent on the host has done: how full
  its context window is, its ticket and plans, the files it changed, what it
  looked up, the folder's branch and changes, and its pull requests with their
  checks and watch options. Clicking a changed file opens it from the host with
  the session's changes marked. Nothing needs to be installed on the host. Hosts
  that run Windows are not supported yet.

### Fixed

- **Auto-fix no longer sends a pull request's feedback to an agent that only
  mentioned it.** With the Session panel open, a Pi, Antigravity or Mistral Vibe
  session that named one of your recent pull requests could be taken for the one
  that opened it, when no worktree was on its branch. The panel still lists it.
  A Claude or Codex session that only searched for or quoted `gh pr create` is no
  longer taken for one that ran it either.
