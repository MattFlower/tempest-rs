### Fixed

- A repository on an SSH host is no longer linked to the wrong one on this Mac when
  their remotes differ only in capitals, such as `team/App` and `team/app` on your own
  Git server, where these can be two repositories. New Worktree could use the wrong
  clone then. On GitHub, GitLab.com, Bitbucket and Codeberg, which ignore capitals, such
  addresses still match. If your own server ignores them too, write the remote the same
  way on both machines. A repository that was already linked to the wrong one stays so
  until you remove it from the sidebar and add its folder on the host again.
