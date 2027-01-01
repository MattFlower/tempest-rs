### Fixed

- Pull requests for a branch pushed under another remote name (through a `remote.<name>.push` refspec, `push.default = upstream`, or `git push -u <remote> <local>:<remote-name>`) are now looked up and matched by that remote branch name instead of the local branch name. Previously Tempest could match a worktree to somebody else's pull request from a branch sharing the local name, or fail to find its own pull request in the sidebar, Session panel, View PR in Browser, and PR Review. Branches that only track the trunk they were created from continue to match by their own branch name.
