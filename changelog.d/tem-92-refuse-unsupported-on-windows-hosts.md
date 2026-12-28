### Fixed

- **What is not supported on a Windows SSH host no longer partly runs there.**
  Opening files, the Git view, language servers and moving a worktree there are
  not supported on Windows hosts yet, but some of it could still go ahead: a file
  could open in the editor, which could not save it and did not notice when it
  changed on the host, and Git or Python commands could run there. Tempest now
  says that the host runs Windows, and leaves its files alone.
