### Fixed

- **A clone of Tempest's that you deleted on an SSH host is always the one made
  again.** Automatic pickup and New Worktree could use another clone on the host
  in its place, even one that belongs to another repository in the sidebar with
  the same remote.
- When automatic pickup makes a deleted clone again under another name, a second
  ticket picked up at the same time goes there too. It used to fail, with a
  message to delete the first ticket's worktree.
- New Worktree does not make a deleted clone again while a ticket's worktree is
  there that the sidebar does not list yet.
