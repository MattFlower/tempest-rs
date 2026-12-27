### Fixed

- **Automatic ticket pickup no longer gets stuck on a branch name Git refuses.**
  When a ticket's suggested branch was `me/tem-71` and the repository already
  had a branch called `me` (or the other way round), or a part of the name ended
  in `.lock`, Tempest gave the ticket back and failed the same way at every
  later attempt. It now adds a number to the name, or names the branch after the
  worktree when a number would not help.
