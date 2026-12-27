### Added

- **Tickets can ask for an operating system.** Label a Linear or ptrack ticket
  `macos`, `linux` or `windows`, and automatic pickup only works on it where
  that system runs. A `linux` ticket goes to a connected Linux host: Tempest
  makes its worktree there, cloning the repository first if need be, gives the
  agent the ticket and its images, and moves the ticket to In Progress. With
  several of these labels, any of the systems will do.
  - There is nothing to configure about what a host runs: Tempest finds out when
    it connects. A host is only given tickets if its **Take new worktrees when
    this Mac is busy** box in **Settings → SSH Hosts** is ticked, and the box now
    says which label it takes. If you ticked it before, `linux` tickets can now
    go there even when this Mac is not busy.
  - The host also needs the agent that tickets are given to. If it is not
    installed there, the ticket waits, and Settings says so.
  - A ticket that no machine can take is not claimed. It stays in the tracker,
    other tickets are still picked up, and **Settings → Linear** or
    **Settings → ptrack** says what it is waiting for.
  - Deleting a ticket's worktree on a host moves the ticket to Done, as it does
    for one on this Mac, and the sidebar shows the ticket's ID beside it.

### Fixed

- **A token in a repository's remote address is no longer sent to SSH hosts.**
  When a new worktree on a host needed a clone first, an address such as
  `https://token@github.com/me/app.git` was passed on as it was, saved in the
  clone there, and shown if cloning failed. The host now gets the address
  without the sign-in and clones with its own access, so a host that relied on
  that token needs access of its own. Clones made earlier still contain it.

### Changed

- Tickets labelled `linux` or `windows` are no longer picked up on this Mac.
  Tickets without such a label, and those labelled `macos`, are picked up as
  before.
