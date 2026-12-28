### Fixed

- **Switching automatic ticket pickup off also counts while Claude is being
  started.** If you use Linear through Claude, a ticket was still moved to In
  Progress and got an agent when you switched pickup off or paused it just as
  Tempest was getting ready to start Claude for it, or was starting an older
  Claude Code again without an option it does not know. The ticket is now left
  alone. If Claude is already changing it by then, it still gets its agent.
