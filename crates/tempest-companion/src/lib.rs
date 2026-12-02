//! `tempest-companion`: the phone's only way in (docs/companion-exception.md).
//!
//! A separate process, off by default, that serves the companion API
//! (docs/companion-api.md) to phones. It is one more client of herdr-core,
//! like the app, `tempest` and `tempest-hook`, and works out what each
//! agent is doing on this side, so that phones never read labels.

pub mod api;
pub mod hub;
pub mod model;
pub mod schema;
pub mod server;
