### Fixed

- **Hardened the local oMLX Change Review backend across re-reviews, partial failures, credentials, and concurrent runs.**
  - Re-review standing checks now route to local oMLX when Local oMLX is enabled (with fallback to paid models and explicit provenance in reports) instead of silently running on a paid model.
  - When some batches in local verification, standing checks, or harm ordering fail, Tempest now retries the failed batches on paid models and adds a report note instead of leaving those findings unchecked or unranked.
  - Local oMLX API keys are no longer stored in plaintext in `config.json`; Tempest reads `OMLX_API_KEY` from Keychain, the environment, or `~/.omlx/{settings,config}.json` only when the endpoint is valid.
  - Running `tempest review backend` while Tempest is open is now serialized with `config.json.lock`, refreshed when Settings opens, and preserved when saving unrelated settings in the app.
  - Simultaneous local oMLX reviews now serialize per endpoint (`concurrency = 1`) across processes, `Stage::Check` always completes its schema-constrained final turn, `Stage::Harm` sets `thinking_budget = 0`, and local snapshot tools exclude untracked, gitignored, and `.gitattributes` clean-filtered files from `head/`.
  - Redacted telemetry exports now pseudonymize custom local oMLX model IDs so filesystem paths never leak.
