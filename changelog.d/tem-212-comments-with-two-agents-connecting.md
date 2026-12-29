### Fixed

- With **Draft replies to reviews** on, review comments could be held back or lost when a
  second Claude tab connected in a worktree (or its tab was restarted) while the first was
  still being sent the comments that had waited for it. Every connected tab now gets every
  new comment, comments one tab did not get go to another that is connected, and the
  newest comments are no longer the ones dropped when very many wait. Comments that a tab
  was still being sent when **Draft replies to reviews** was turned off no longer come
  back when it is turned on again.
