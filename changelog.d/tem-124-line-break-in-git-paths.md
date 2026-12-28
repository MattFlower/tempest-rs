### Fixed

- **Clones and worktrees whose folder name has a line break in it are read
  correctly.** On an SSH host, such a clone was taken for a plain folder, so
  making a worktree in it could stop with "… is already there, and is not a
  clone of …". A worktree could be missing from the sidebar or be listed under
  another path, on hosts and on this Mac. Listing these worktrees needs Git 2.36
  or later on the machine they are on.
