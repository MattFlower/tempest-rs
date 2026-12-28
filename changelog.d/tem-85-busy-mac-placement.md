### Fixed

- **A worktree that goes to an SSH host because this Mac is busy no longer leads
  tickets into another project.** If another project had been put in the folder
  where that host had the repository's clone, one such worktree made Tempest take
  the folder for the right clone, and later tickets were worked on there too. If
  you changed a clone's remote on purpose, choose the host yourself under
  **Where** in **New Worktree** and make one worktree there. Its clone then gets
  tickets again.
