### Fixed

- When a fan-out run ends early, its error always names the earlier agents that may
  be running although their launch failed. Before, `tempest run fan-out` could leave
  them out if the reason for the failure had an unfinished terminal escape sequence in
  it, for example from a folder with an escape character in its name.
