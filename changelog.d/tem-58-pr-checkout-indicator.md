### Fixed

- Worktrees created from a pull request (via **New Worktree → From PR**, **Review Pull Request**, **PR Review → Check Out**, or `tempest worktree create --from-pr`) now show the pull request number indicator in the left sidebar while the pull request is open or draft, including fork pull requests and non-`origin` remotes. Previously, because pull request checkouts sit on synthetic `tempest/pr-…` branches rather than the pull request's own head branch, the sidebar indicator did not appear.
