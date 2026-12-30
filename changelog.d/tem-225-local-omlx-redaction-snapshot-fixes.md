### Fixed

- **Fixed local oMLX Change Review error redaction and credential routing edge cases.**
  - Fixed a bug where local oMLX connection and authentication errors could show the configured API key in Change Review fallback notes or saved review metadata when the key matched part of the server address, appeared inside deeply nested JSON error text, or remained in `changeReviewLocalOmlx.apiKey` or `~/.omlx` settings while another credential was active.
  - Fixed a bug where updating the local oMLX server address and API key in `config.json` right before or during a Change Review could send the new Keychain key to the previous local server address instead of the matching one.
