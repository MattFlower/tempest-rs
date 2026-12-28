### Fixed

- When Claude could not look up a Linear issue, the error could still show a secret that Claude had printed in an unusual way: a `Bearer` token in quotes, one after a `Bearer` with a color code or a short password of yours in the word, or a secret of several lines written as JSON. These are now hidden too.
- When Linear refused a sign-in and repeated what it was sent, the error could show the sign-in's token or code in its encoded form (`%2B` for `+`). That form is now hidden as well.
