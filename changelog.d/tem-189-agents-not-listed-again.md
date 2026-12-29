### Fixed

- **A busy Mac is no longer taken for a free one when herdr-core stops telling of its
  agents.** When this Mac was at its limit of agents and herdr-core could not list them
  a second time, after listing the SSH hosts, `tempest worktree create` made the worktree
  on this Mac without a word, though a host may have had room. The agents now count as
  they were listed the first time, so the worktree goes to a host with room, or the note
  says why it does not. The same goes for the `create_worktree` tool that agents use.
  Fan-out runs, which show no such note, choose their hosts in the same way.
