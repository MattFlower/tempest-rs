### Fixed

- New Worktree on an SSH host now sends the repository's address only to the machine you were asked about. Before, if the host was removed and added again under the same name while "Send this repository's address to …?" was open, Send and Clone sent the address, with any token in it, to whichever machine then had the name. Now New Worktree stops with an error if the name leads to another machine.
