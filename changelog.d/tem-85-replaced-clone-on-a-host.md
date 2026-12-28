### Fixed

- **A ticket is no longer given to another project on an SSH host.** Tempest
  remembers where a repository's clone is on a host. If another project had since
  been put in that folder, automatic pickup made the ticket's worktree and branch
  in that project. Tempest now checks that the clone still has the repository's
  remote, or the one it had when you last made a worktree in it. If not, the
  ticket goes to another host. If there is none, Tempest tells you what is wrong.
  If you changed the clone's remote on purpose, make one worktree in it with
  **New Worktree**, and it gets tickets again.
