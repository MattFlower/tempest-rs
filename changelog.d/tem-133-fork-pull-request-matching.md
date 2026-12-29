### Fixed

- In a repository with both a fork and the original as remotes, a pull request
  is no longer taken for a worktree's own because its branch has the same name
  in the other repository. Tempest now checks which repository the worktree's
  branch is pushed to. Before, such a worktree could show that pull request in
  the sidebar and in the session panel, View PR in Browser could open it, and
  its agent could be sent the feedback.
