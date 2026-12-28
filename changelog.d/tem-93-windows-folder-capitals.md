### Fixed

- **A folder on a Windows host is no longer added twice when you type its path
  with other capitals.** Windows usually takes `C:\Users\me\App` and
  `c:\users\me\app` for the same folder, but **Add Folder** listed them as two.
  It now asks the host how the folder's name is really written and goes to the
  one you already have. Folders added before keep the path they were added with.
