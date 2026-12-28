### Fixed

- **Repositories on different Git servers are no longer taken for the same one
  when the servers' addresses are IPv6.** With a remote such as
  `ssh://git@[2001:db8::1]/team/app.git` here and
  `ssh://git@[2001:db8::2]/team/app.git` on an SSH host, Tempest listed the
  host's worktrees under the repository on this Mac. A link it already made
  this way stays until you remove the host's repository from the sidebar and add
  it again.
