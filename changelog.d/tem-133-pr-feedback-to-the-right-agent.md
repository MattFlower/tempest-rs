### Fixed

- **Auto-fix no longer sends a pull request's feedback to an agent that only
  mentioned it.** With the Session panel open, a Pi, Antigravity or Mistral Vibe
  session that named one of your recent pull requests could be taken for the one
  that opened it, when no worktree was on its branch. The panel still lists it.
  A Claude or Codex session that only searched for or quoted `gh pr create` is no
  longer taken for one that ran it either.
- A long Mistral Vibe session on an SSH host is kept up to date in the Session
  panel while the agent is writing to it, and is no longer mistaken for another
  whose ID begins with the same eight characters.
- The Session panel no longer loses a host folder's change totals when they
  cannot be counted for a moment, or shows a session on this Mac for a host that
  is out of reach.
