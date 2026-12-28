### Fixed

- **A worktree on an SSH host is no longer made in another project that was just
  put in the place of the repository's clone.** Tempest compared the clone's
  remote before a ticket's worktree was made, but not again when making it, so
  the worktree and the ticket's branch could end up in the other project. It now
  looks again right before, and makes nothing if the folder or its remote
  changed.
- When this Mac is busy and Tempest chooses the SSH host for a new worktree, it
  no longer uses a clone there whose remote has changed, as that may be another
  project. The error says so; if it is still the right clone, choose the host
  under **Where** in New Worktree.
