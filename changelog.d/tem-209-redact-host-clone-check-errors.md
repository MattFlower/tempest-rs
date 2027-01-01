### Fixed

- Errors shown when checking a clone on an SSH host (such as in the New Worktree dialog, the `tempest` command line, or a ticket's waiting reason in Settings) now hide passwords and tokens carried in the clone's folder path or in Git and transport errors, including JSON-escaped or escape-split addresses. Previously, a host timing out while checking whether a clone folder exists showed the folder path as written, and transport errors or escape-split Git output could leave a sign-in visible.
