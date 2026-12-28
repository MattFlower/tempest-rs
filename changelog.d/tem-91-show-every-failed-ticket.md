### Fixed

- **Settings → Linear** and **Settings → ptrack** list every ticket that failed in
  the last check, each with its error. They showed only the first.
- When many tickets fail at once, the notice about automatic pickup stays short: it
  shows the first three errors and names the other tickets.
- A notice about a ticket that failed no longer disappears a minute later because an
  older problem, such as an agent that cannot be started yet, is still there.
- When something was left on an SSH host and the ticket could not be given back to
  Linear or ptrack either, both are now shown together, as one ticket's errors.
