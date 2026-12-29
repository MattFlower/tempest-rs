### Fixed

- A pull request that Tempest had already taken for a worktree's own, though it
  came from a branch of the same name in another repository, is now let go of:
  it leaves the sidebar, and the worktree's agent is no longer sent its feedback.
  One that a session there opened, or that you open or link with Tempest from now
  on, stays.
- In a repository with several remotes, a pull request is no longer matched to a
  worktree by its branch's name alone when nothing shows where the branch is
  pushed, for example before its first push.
- `remote.pushDefault` in Git's settings now counts when Tempest works out which
  repository a branch is pushed to, also for a branch that tracks another remote.
