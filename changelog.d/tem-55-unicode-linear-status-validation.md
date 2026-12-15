### Fixed

- Linear automatic ticket pickup validation now compares **Available status** and **In Progress status** using Unicode case-insensitive matching instead of ASCII-only matching. Non-ASCII case variants such as `Équipe` and `équipe` are now caught when saving Repository Settings, toggling automatic pickup from the sidebar, or polling, matching how Linear workflow states are resolved.
