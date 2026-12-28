### Fixed

- **A ticket's text no longer stays in another project on a Windows SSH host.** A
  prompt too long for a Windows command line is saved in a file in the worktree
  for the agent to read. If another project had been put in place of the clone
  while an agent waited to start, Tempest refused to start it there, but had
  already written the ticket's text into that project's folder. It now looks at
  the folder before it writes the file, and takes the file away again if the
  agent is refused after that.
