### Fixed

- **A ticket that was just picked up no longer disappears from the sidebar for a few
  seconds.** The sidebar reads every 15 seconds which ticket each worktree is for. When
  that began before automatic pickup took a ticket and ended after, the worktree lost its
  ticket until the next time, and the sidebar went from "Auto 1/1" back to "Auto 0/1", as
  **Settings → Linear** and **Settings → ptrack** did with "1/1 active". The same could
  happen to a worktree you had just made from an issue or renamed, and the ticket of one
  you had just archived could come back.
