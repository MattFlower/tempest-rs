### Fixed

- **A file is no longer written on an SSH host after Tempest has given up on
  it.** When the time for reading or writing a file or opening a terminal on a
  host was used up just before the request was sent, Tempest could report that
  the host did not answer in time and still send it. It now checks the time
  right before it sends the request.
