### Fixed

- Failed agent launch errors (including errors saved on fan-out contestants and returned by `tempest agent launch` or `tempest worktree create --agent`) now hide sign-ins, queries, tokens and other secrets—and strip terminal escape sequences—from what `herdr-core` reports, both when a launch is refused and when it may have started.
