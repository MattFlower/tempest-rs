### Fixed

- **Worktrees on an SSH host stay in the sidebar when you delete the clone they
  were made from.** If Tempest had made that clone, automatic pickup made a new
  one in its place, and worktrees of the old one that were still there left the
  sidebar with what was open in them. Now nothing is cloned while such a worktree
  is there, and Tempest says which one it is.
- **New Worktree clones a repository to an SSH host again if you deleted the
  clone Tempest had made there.** It used to fail.
- Automatic pickup and New Worktree use another clone you have of the repository
  on the host, if there is one, before making a new one in place of one you
  deleted.
