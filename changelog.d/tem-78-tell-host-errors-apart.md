### Fixed

- **It is clear which SSH host an error about a ticket is from.** An error can
  run to several lines, as when cloning a repository fails, and a further line
  could be taken for another host's error. Further lines are now indented under
  the host they belong to.
- When something else took a ticket's place while a host was at work, and what
  was made on that host could not be removed again, only that was shown. What
  went wrong on the hosts tried before it is now shown too.
