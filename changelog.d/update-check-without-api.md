### Fixed

- Checking for updates no longer fails with "API rate limit exceeded" when
  something else on your network has used up GitHub's hourly allowance of
  anonymous requests. Tempest now reads a small file published with each
  release, which that limit does not cover.
