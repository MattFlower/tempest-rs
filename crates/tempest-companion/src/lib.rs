//! `tempest-companion`: the phone's only way in (docs/companion-exception.md).
//!
//! A separate process, off by default, that serves the companion API
//! (docs/companion-api.md) to phones. It is one more client of herdr-core,
//! like the app, `tempest` and `tempest-hook`, and works out what each
//! agent is doing on this side, so that phones never read labels.

pub mod agents;
pub mod api;
pub mod auth;
pub mod bonjour;
pub mod checks;
pub mod colors;
pub mod hub;
pub mod listen;
pub mod model;
pub mod net;
pub mod notify;
pub mod once;
pub mod options;
pub mod program;
pub mod schema;
pub mod screen;
pub mod server;
pub mod start;
pub mod stream;
pub mod tls;
pub mod typing;
