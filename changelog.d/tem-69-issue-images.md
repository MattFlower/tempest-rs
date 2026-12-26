### Fixed

- **Agents now get the images in Linear and ptrack issues.** Before, an agent started on an issue got only its text, with links to images it could not open. Tempest now downloads the images in the issue's description and comments and tells the agent where they are, for tickets picked up automatically, for **New Worktree → From Linear** and **From ptrack**, and for `tempest worktree create --from-issue` with an agent. They are saved in the worktree under `.tempest/issue-images`, which Git ignores. If an image cannot be downloaded, both you and the agent are told.
