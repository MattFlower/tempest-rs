### Added

- **Change Review works on SSH hosts.** An agent in a folder on a host can now
  review its change there, before a pull request or when you ask, as **Settings →
  Agents → Change Review** says. `/tempest:change-review` works in Claude Code,
  Antigravity, Pi and Mistral Vibe on a host, `tempest:change-review` in Codex, and
  `tempest review` in a shell there. The review runs on the host with the Claude and
  Codex installed on it, so at least one of them must be signed in there. Reports
  stay on the host. Update the host's helpers in **Settings → SSH Hosts** and start
  the agent again to get it. **Review Changes** in the app is still for worktrees on
  this Mac.

### Changed

- **If the agent that checks a review's findings could not finish its own review,
  the other reviewer checks them.** When Claude was installed but not signed in, for
  example, every finding was reported as not checked.

### Fixed

- **Tempest's tools work properly in Codex on an SSH host.** Codex did not tell them
  that they were on a host, so they behaved as if they were on your Mac and could not
  find the host's agents.
