### Fixed

- **A worktree automatic ticket pickup made on an SSH host no longer goes missing from the
  sidebar when its launch could not be recorded beforehand.** When saving the pending launch
  failed (for example, because its mark file could not be created) and the worktree on the
  host could not be removed either, Tempest started the agent at once without keeping a
  record until the worktree was saved to `hosts.json`. If Tempest quit before then, the next
  run did not list the worktree in the sidebar. Tempest now records the started launch once
  the agent is running, whether or not the ticket has images, so the next run still lists
  the worktree without starting a second agent.
