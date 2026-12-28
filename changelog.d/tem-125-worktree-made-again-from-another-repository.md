### Fixed

- **Tabs stay open when a worktree on an SSH host is made again from another
  repository.** If you deleted a worktree on a host and made one at the same path
  from a different repository, Tempest asked only the first repository about it,
  did not find it, and closed its tabs, which could end an agent already started
  in the new one. Tempest now also asks the host what is at that path, and lists
  the worktree under the repository it belongs to. If that repository was not in
  the sidebar yet, it is added. A worktree of a bare repository stays as a plain
  folder of the host.
