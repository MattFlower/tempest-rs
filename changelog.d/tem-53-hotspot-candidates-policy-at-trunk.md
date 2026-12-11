### Fixed

- The Architecture view's Hotspot Candidates no longer shows the error ".tempest/architecture.toml: No such file or directory" after you write a policy that is not yet on trunk. It now explains that the Gardener works from trunk and asks you to commit `.tempest/` and merge it, or to fetch if it is already merged. `tempest arch garden` says the same instead of the file error.
