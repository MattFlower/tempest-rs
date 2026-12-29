### Fixed

- Notices and errors that name a folder on an SSH host no longer show a sign-in, query or token when an address in the folder's path has a single slash (such as `https:/…` after POSIX path normalisation), sits inside an `ssh://` path, or contains spaces, quotes or line breaks. Before, those paths were not recognised as addresses and were shown in full.
