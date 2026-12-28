### Changed

- **On an SSH host, filing a follow-up as a ticket always asks you where it goes,**
  unless you have said. If the host had old Tempest settings of its own for the
  repository, the agent could file it with the wrong team without asking.
- `tempest review --worktree` on an SSH host takes the folder as Tempest shows it,
  such as `ssh://my-host/home/me/project`.

### Fixed

- **A change review's report no longer has a key in it when a reviewer prints one.**
  If Claude or Codex failed and repeated its key in the error, the key was saved with
  the report and shown to the agent that asked for the review. It now says
  `[REDACTED]`. This covers the variables you set for each agent in **Settings →
  Environment**, on your Mac and on SSH hosts.
- Reviewers on an SSH host no longer get access to the browser panes of the terminal
  the review was started from.
