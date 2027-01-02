### Fixed

- The sidebar's open pull request scan previously checked only `origin`, so branches pushed to a fork did not show open pull requests in that fork or from that fork into `origin` unless a session listed them. Tempest now also checks each repository a worktree's branch is pushed to (once per repository), matches pull requests from that fork into `origin`, hides discovered fork pull requests when switching branches, and pushes to a Git branch's configured push remote when using **Update PR**.
