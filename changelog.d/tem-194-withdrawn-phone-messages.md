### Fixed

- **A message from your phone can no longer run in a shell after it was
  withdrawn.** With herdr-core older than 0.1.20, a message that waited for
  something half typed on the Mac was still typed after Tempest had withdrawn
  it, even if the agent had become a shell by then and "Allow typing into
  shells" was off. Tempest now refuses messages from a phone to agents on the
  Mac while such an old herdr-core is running, types nothing, and says how
  to update it (`HC_SESSION=tempest hc update` in a terminal on the Mac). Keys, stopping an agent and typing in the live terminal still
  work.
