### Fixed

- A repository on an SSH host is linked to the one on this Mac when their
  remotes write the same IPv6 address in different ways, such as `[2001:db8::1]`
  and `[2001:db8:0:0::1]`.
- A repository on an SSH host that was in the sidebar before you added the same
  one on this Mac is linked to it when their Git server's address is IPv6, also
  if an earlier version of Tempest saved it.
