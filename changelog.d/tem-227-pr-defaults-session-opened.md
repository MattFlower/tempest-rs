### Changed

- **Settings → Agents → New pull requests** defaults (Auto-fix, Merge when ready, and Auto-archive on merge or close) now apply only to pull requests opened by an agent session in the worktree or opened/linked through Tempest, not to pull requests Tempest merely discovers on GitHub for a worktree's branch.

### Added

- Pi, Antigravity, and Mistral Vibe sessions now detect pull requests they opened directly from their tool calls and results (both locally and on SSH hosts), so pull requests opened by those agents continue to receive your New pull requests defaults without turning them on for pull requests they only mentioned.
