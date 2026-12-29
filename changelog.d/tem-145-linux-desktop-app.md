### Added

- **Linux desktop support.** Tempest now builds, packages, and ships for Linux (`x86_64` and `aarch64`) alongside macOS:
  - Scheduled Work runs on Linux through `systemd --user` timers and services with Tempest closed.
  - Settings → Phone registers the phone companion daemon as a `systemd --user` service, listens on Linux Ethernet, Wi-Fi, and Tailscale interfaces, and advertises over local networks through Avahi (`avahi-publish-service`).
  - Showing a file in the file manager uses D-Bus (`org.freedesktop.FileManager1`) to highlight it before falling back to `xdg-open`.
  - Released Linux builds check GitHub for newer versions and show an update notice with a link to the release page (without self-updating).
  - The curl installer (`install.sh`) and GitHub releases now include Linux desktop tarballs with `.desktop` launcher entries and application icons.
  - Features that require macOS WebKit views or the macOS Dock are hidden or open externally on Linux: links and agent `show_*` pages open in your default browser, HTML files in PR Review offer **Open in Browser**, browser automation MCP tools and Settings switches are hidden locally (while staying available on Linux SSH hosts connected to a Mac), and the Dock badge toggle is hidden in Settings → Notifications.
