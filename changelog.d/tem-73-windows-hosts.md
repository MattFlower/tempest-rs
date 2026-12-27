### Added

- **Tickets labelled `windows` can go to an SSH host that runs Windows.**
  Tempest now recognises such a host whether its ssh shell is PowerShell, `cmd`
  or anything else, clones the repository there, makes the ticket's worktree,
  and starts the agent in it. Before, the ticket waited, with a message that no
  Windows host was connected.
  - The host needs Git for Windows and the agent that tickets are given to. If
    one of them is missing, the ticket stays in the tracker and Settings says
    which.
  - A repository's prepare script runs in Git Bash there.
  - Worktrees and agents you start on a Windows host yourself work too, and
    **Add Folder** takes a path such as `C:\Users\me\app`.
  - Agents on Windows run without status or Tempest's tools for now. Opening
    files, the Git view, scripts, moving a worktree there and forwarding your
    ssh-agent are not supported on Windows hosts yet.
