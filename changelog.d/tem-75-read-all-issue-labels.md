### Fixed

- **All the labels of a Linear or ptrack ticket now count.** Tempest only read
  the first 50 labels of a ticket. On a ticket with more, it did not know about
  the rest, so searching for one of those labels in **New Worktree** did not
  find the ticket.
