### Added

- **Watched pull requests management in Settings → Agents.** A new **Watched pull requests** section under **Settings → Agents** lists every pull request Tempest is currently watching across all worktrees (including ones whose worktree or agent is no longer open), shows active watch options and any Auto-fix trouble message, and lets you jump to the worktree, open the pull request in PR Review, turn off Auto-fix, or stop watching with one click.

### Fixed

- **Actionable Auto-fix notifications and cleanup when worktrees are removed.** Previously, when PR Auto-fix could not reach an agent (for example because the agent had exited, was paused at a prompt, or belonged to a deleted worktree), the red notice did not say which pull request or worktree was affected and could only be dismissed temporarily, causing it to come back without any way to cancel Auto-fix. Auto-fix notices now name the pull request and worktree, explain the issue clearly, and include **Turn off Auto-fix**, **Go to Worktree** (when the worktree is still open), **View PR**, and **Dismiss** buttons directly on the notice. Archiving or deleting a worktree now also automatically turns off Auto-fix and Auto-archive for pull requests bound to that worktree (keeping **Merge when ready** intact), and resolving the issue or merging/closing the pull request automatically clears the notice.
