### Fixed

- Saved SSH host folders and repositories now remember the machine they were saved for (its target and core ID), and worktree sync, Add a Folder, worktree deletion, sidebar refreshes, pull request actions, and automatic placement verify that identity before sending saved paths. If a host name is reassigned to another machine, Tempest no longer sends the old machine's folder or repository paths to it and flags the host in the sidebar until its old folders are removed.
