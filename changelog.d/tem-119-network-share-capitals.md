### Fixed

- **A folder on a network share is no longer added twice to a Windows host when
  you type its path with other capitals.** **Add Folder** listed
  `//server/share/App` and `//server/share/app` as two folders, although they are
  usually the same one. It now goes to the one you already have, as it does for
  folders on a drive. Folders added before keep the path they were added with.
