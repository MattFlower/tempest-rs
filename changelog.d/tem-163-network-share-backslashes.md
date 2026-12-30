### Fixed

- **Network share paths typed with backslashes now work in Add Folder on a
  Windows host.** Typing or pasting `\\server\share\App` failed as an incomplete
  path, even though `C:\Users\me` and `//server/share/App` were accepted. Folder
  suggestions and Tab completion now work under `\\server\share\` as well,
  stopping at the share root, while paths with backslashes on Linux and macOS
  hosts stay untouched.
