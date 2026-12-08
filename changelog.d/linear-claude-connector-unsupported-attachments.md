### Fixed

- Automatic Linear ticket pickup now succeeds when Tempest reaches Linear through the Claude connector without attachment support. Before, claiming a ticket failed with an error about attachments being unsupported even when the ticket itself had no attachments, because Tempest required a claim attachment before moving the ticket to In Progress.
