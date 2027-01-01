### Fixed

- Fixed late pull request discovery acting on cached GitHub check and review results when **Merge when ready** is enabled; open and draft pull requests now fetch fresh status before acting.
- Fixed failed `gh pr create` commands in Claude and Codex sessions (such as when a pull request already exists) and MCP `create_pull_request_review` or PR body links from being attributed as newly opened pull requests.
- Fixed resumed agent sessions skipping their post-exit pull request scan if they had previously been scanned while inactive.
