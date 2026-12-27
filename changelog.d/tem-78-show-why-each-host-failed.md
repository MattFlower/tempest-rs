### Fixed

- **When a ticket fails on more than one SSH host, Tempest says what went wrong
  on each.** If one host could not provide the repository and the next one
  failed too, only one host's error was shown, so a problem you had to fix, such
  as another folder being where the clone should go, could go unmentioned. The
  notice and **Settings → Linear** or **Settings → ptrack** now list every host
  that was tried, each with its own error.
