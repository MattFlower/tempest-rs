### Added

- **Change Review can now run its verification and harm-ordering stages on a
  local oMLX server.** Under Settings → Agents → Change Review (or via
  `tempest review backend local-omlx`), switch between **Paid frontier
  (default)** and **Local oMLX (Qwen4 hybrid)** at any time without restarting,
  with configurable loopback endpoint (default `http://127.0.0.1:8989`) and
  model ID (default `Qwen4-35B-A3B-8bit`), or override for a single run with
  `tempest review --backend local-omlx`. Discovery, pairing, request-reading
  checks, and the opt-in second-opinion shadow trial remain on paid frontier
  models. If oMLX is unreachable or the configured model is unavailable, Tempest
  falls back cleanly to paid models and adds a note to the report. Saved review
  reports also record which backend and model ran verification and harm
  ordering.
