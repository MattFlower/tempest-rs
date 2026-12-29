### Fixed

- **Deleting a worktree on an SSH host no longer deletes stashes and commits in its
  submodules without a warning.** When a worktree had uncommitted changes, **Keep this
  one** and the sidebar's Delete asked about those only, and then deleted everything in
  its submodules too. They now also say if a submodule has commits or stashes that are
  on no remote branch. If one turns up after you were asked, the worktree is kept.
- **Keep this one names everything that would be lost in one question.** For a worktree
  on this Mac with uncommitted changes, it asked about a submodule's commits and stashes
  only after you had confirmed the changes and the repository's archive script had run.
