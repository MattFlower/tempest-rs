### Added

- **Choose which SSH hosts Tempest may use for a repository.** A host can be the
  right system and still lack what one repository needs to build, such as Xcode,
  `cargo` or a database. Until now the only way to keep that repository's work
  off it was to untick **Take new worktrees and tickets when this Mac is busy**,
  for every repository. Repository Settings now has **SSH hosts Tempest may
  choose**, once you have a host: **Any host** (as before), **Only selected
  hosts**, or **This Mac only**.
  - It counts wherever Tempest picks the machine: tickets picked up
    automatically, **Automatic** in New Worktree, `tempest worktree create` and
    agents' `create_worktree`, and fan-out runs. A host still has to take new
    worktrees in **Settings → SSH Hosts** as well.
  - When no host is left for it, the work stays on this Mac. A ticket labelled
    for a system this Mac does not run is left in the tracker instead, and
    **Settings → Linear** or **Settings → ptrack** says why.
  - A host you choose yourself is used all the same. New Worktree reminds you
    of the setting when you pick one it leaves out.
  - A selected host that is out of reach or was removed stays in the list, where
    you can untick it.

### Fixed

- A repository you remove and add again keeps to its saved Repository Settings
  at once. Parts of Tempest went by the defaults until the next start.
