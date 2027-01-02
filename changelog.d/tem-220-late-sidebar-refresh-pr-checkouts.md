### Fixed

- **A worktree checked out from a pull request no longer briefly loses its pull request
  link when a sidebar refresh finishes late.** The sidebar reloads pull request checkouts
  from disk every 15 seconds. When a refresh began before a pull request was checked out,
  renamed, or archived and finished afterward, it put the older set back until the next
  refresh, which could stop branch pull request discovery from matching a newly
  checked-out worktree or bring back an archived worktree's entry.
