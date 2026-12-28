### Fixed

- New Worktree no longer fails with "… is out of reach" when the host that **Automatic**
  chose disconnects while Tempest is still deciding where the worktree goes. Tempest
  decides again by itself, and makes it on another connected host with room or on this
  Mac. A host you choose by name still has to be connected.
