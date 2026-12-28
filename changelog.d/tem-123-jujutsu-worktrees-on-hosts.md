### Added

- **Jujutsu repositories with a `.git` folder can have worktrees on SSH hosts.**
  New Worktree now offers **Where** for them, and `create_worktree`, fan-out runs
  and automatic pickup can use a host too, as for a Git repository. On the host
  the repository is a plain Git clone with Git worktrees, so `jj` is not needed
  there; worktrees on this Mac are still made with `jj`. A worktree on a host
  starts from what was pushed, not from your local commits, and `jj` commands in
  the prepare script do not work there: New Worktree says so when a host is
  chosen, and agents started there with a prompt are told to use git. A bookmark
  chosen under **Start from bookmark** is where the new branch starts.

### Changed

- New Worktree no longer offers hosts for a repository that has no remote they
  could clone it from, and says why. Choosing one used to end in an error.
