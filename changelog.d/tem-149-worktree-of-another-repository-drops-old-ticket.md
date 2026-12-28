### Fixed

- **A worktree on an SSH host that is made again from another repository no longer
  keeps the old one's ticket and pull request.** If you deleted a worktree on a
  host and made one at the same path from a different repository in the sidebar,
  Tempest's regular check listed it under the new repository but left the old
  ticket on it. Deleting it then marked that ticket as done, and archiving on
  merge still followed the old pull request. Tempest now asks the host whose
  worktree is there, and forgets both once it is another repository's. A locked
  worktree whose folder is gone no longer takes the place of the one that is
  there now.
