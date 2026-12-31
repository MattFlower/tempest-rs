### Added

- **Tempest can start work for a paired phone.** A phone app that supports it can start an agent in one of your worktrees, or make a new worktree in a repository Tempest already has, with or without an agent. You choose the agent, model, effort and first prompt. The new worktree and agent show up in the sidebar without taking focus. A phone cannot add repositories, and cannot start anything on an SSH host.
- Agents started from a phone always keep their permission checks, even if the arguments you set for them in Settings turn those off. Claude starts in the default mode from your own Claude settings, or in plan mode. An agent whose checks cannot be guaranteed, such as Pi, is not started, and the phone is told why. The same holds for any agent that one starts with Tempest's tools or the `tempest` command line, and for Scheduled Work: it cannot add, change, enable or run a schedule whose agent works without those checks, and a schedule it adds, edits or enables keeps its permission checks on every run until you set that schedule to bypass them yourself. Your own schedules run as before.

### Fixed

- Launching Claude with a one-word prompt that is also the name of one of its commands, such as `update` or `mcp`, now sends it as the prompt instead of running that command.
