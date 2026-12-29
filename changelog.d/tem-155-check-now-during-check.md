### Fixed

- Choosing **Check Now** (or **Check for Linear Tickets** / **Check for ptrack Tickets**),
  saving **Repository Settings**, or switching automatic pickup off and back on in the
  sidebar while a check is already running now retries any ticket that failed in that check
  once it ends, instead of skipping it for five minutes and leaving its old error in
  **Settings → Linear** or **Settings → ptrack**.
