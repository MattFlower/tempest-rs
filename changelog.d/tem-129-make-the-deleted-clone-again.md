### Fixed

- **A clone of Tempest's that you deleted on an SSH host is always the one made
  again.** Automatic pickup and New Worktree could use another clone on the host
  in its place, even one that belongs to another repository in the sidebar with
  the same remote.
- **Before it clones to an SSH host, Tempest looks at which clone each worktree
  there belongs to.** It clones nothing where a worktree still needs the clone
  that was there, whichever repository it is of and even if the sidebar does not
  list it yet. It no longer tells you to delete a worktree of a clone that is
  fine.
- Automatic pickup no longer clones to a place on an SSH host where another
  repository in the sidebar has its clone.
