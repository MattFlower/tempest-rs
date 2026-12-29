### Fixed

- **Deleting or archiving a worktree warns about work in repositories that Git ignores.** A
  submodule that a commit had taken out, with its folder in `.gitignore`, was deleted with
  its stashes and unpushed commits, and nothing spoke of it. So was any other repository in
  an ignored folder, such as a clone in `vendor/`. Tempest now looks in ignored folders too
  and asks first, on this Mac and on SSH hosts, also when the worktree has no uncommitted
  changes. Automatic archiving and agents leave such a worktree until you decide.
- **Keep this one** and deleting a worktree on an SSH host can now delete a worktree without
  uncommitted changes whose submodule has stashes or unpushed commits, once you confirm that
  they are lost. Before, Git refused, and the message did not say what was in the way.
- The number of files with uncommitted changes named before a worktree on an SSH host is
  deleted counts each file in a new folder, and files that the Git settings there hide.
