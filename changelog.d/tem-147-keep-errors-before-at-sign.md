### Fixed

- Error messages and failed prepare or archive script output no longer hide the
  error text between a web address and a later `@` that starts a word, such as a
  scoped package name (`@team/tool` or `@team/tool@1.2.3`). Before, a line like
  `GET https://registry.example/pkg returned 403 while installing @team/tool`
  was shown as `GET https://…@team/tool`, losing the address and the 403.
  Sign-ins, queries, and tokens in the address are still hidden, including
  passwords containing or ending in spaces.
