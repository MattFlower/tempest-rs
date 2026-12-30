### Fixed

- Add a Folder on an SSH host now checks that the host's name still leads to the same machine before asking whether a typed Windows drive or network share path matches an already-added folder that differs only in capitals. Before, those saved paths were sent before the machine was checked, so another machine that had taken the host's name could receive them.
