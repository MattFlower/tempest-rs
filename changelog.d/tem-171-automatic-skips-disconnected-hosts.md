### Fixed

- **Automatic** in New Worktree no longer chooses an SSH host that disconnected
  while the dialog was open. It said the host was out of reach, and submitting
  again failed the same way. The worktree now goes to another connected host
  with room, or is made on this Mac, and the dialog says which.
