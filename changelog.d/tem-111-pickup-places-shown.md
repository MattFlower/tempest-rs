### Fixed

- **The sidebar and Settings no longer show a free place for a ticket when there
  is none.** If Tempest quit just after it made a ticket's worktree on an SSH
  host, and the host was out of reach the next time it ran, automatic pickup
  counted that worktree and rightly took no other ticket. The numbers did not:
  a repository with a limit of one said **Auto 0/1** in the sidebar, and
  **0/1 active** in Settings → Linear or Settings → ptrack, until the host could
  be reached again. They now count it too, from the moment Tempest opens, and
  stop when its ticket is given up.
