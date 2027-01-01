### Fixed

- Deleting a worktree on an SSH host with × when it has other worktrees inside it is
  now refused right away, with its tabs left open. Before, its tabs were closed first
  and only then was it refused. The same goes for one whose repository cannot be read,
  such as one that was moved.
- When an agent asks for its worktree to be archived, the list of busy tabs it gets
  hides passwords and tokens in the tabs' names, on this Mac and on SSH hosts.
- An agent on an SSH host that asks for its worktree to be archived is told of every
  busy tab there, also of one whose terminal has the same ID as one on this Mac, and
  no longer loses its answer to an earlier request that failed late.
