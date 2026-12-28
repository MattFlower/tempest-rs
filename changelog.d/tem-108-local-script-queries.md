### Fixed

- **A failed script on this Mac no longer shows tokens in addresses it
  printed.** If a prepare or archive script named an address such as
  `https://example.com/file?access_token=…`, its query was shown to you and
  given to the agent that asked for the worktree. The query is now left out, and
  so is any part of the address that looks like a token. On SSH hosts this was
  so already.
- **A fan-out run that ends early tells you which agents may be running.** If
  the worktree of a later contestant could not be made, the error of
  `tempest run fan-out` and the `fan_out_agents` tool left out that an earlier
  contestant's agent may be running although its launch failed. It now names
  that agent, so that you can look for it before you start the run again.
