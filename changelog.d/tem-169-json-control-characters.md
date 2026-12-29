### Fixed

- `tempest` commands with `--json` no longer print the control characters U+007F to
  U+009F as they are when a script's output or a file name has them in it. In some
  terminals these could change colors or move the cursor. They are now written as
  escapes such as `\u009b`, and a program that reads the JSON gets the same text as
  before.
