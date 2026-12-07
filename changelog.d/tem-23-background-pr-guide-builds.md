### Fixed

- Building or updating a reading guide in PR Review (**Build Guide**, **Rebuild Guide**, or **Update for new commits**) now keeps running in the background when you switch to another pull request. Before, clicking away lost the in-progress state and dropped the finished guide if you returned before it finished. Pull requests with a guide build in progress now show a `✦ Building…` badge in the sidebar, keep showing progress if you return to them, notify you when they finish or fail in the background, and let you build guides for multiple pull requests at once.
