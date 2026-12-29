//! Computer use (`docs/computer-use.md`): agents drive the
//! Mac apps the user approved, through a pinned cua-driver that Tempest
//! starts and nobody else talks to. No UI dependency.
//!
//! An agent's tool call reaches [`server`] over `computer.sock` as a
//! [`Request`]. Tempest makes the driver's call from it (`driver_call`), so
//! an agent never chooses one of the driver's tools or arguments itself.

pub mod client;
pub mod control;
mod driver;
mod keys;
#[cfg(target_os = "macos")]
mod macos;
pub mod policy;
pub mod request;
pub mod server;
mod view;

pub use control::{Ask, Driving, Status};
pub use driver::is_included;
pub use macos::{app_at, granted, installed};
pub use policy::{Approved, approvable};
pub use request::Request;
pub use server::Server;

/// The only cua-driver release this is written against. Kept in step with
/// `scripts/fetch-cua-driver.sh`.
pub const DRIVER_VERSION: &str = "0.85.0";

/// A Mac app, as its bundle and its place on disk name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    /// The bundle identifier.
    pub id: String,
    pub name: String,
}

/// What the user has granted Tempest in Privacy & Security.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Granted {
    pub accessibility: bool,
    pub screen_recording: bool,
}

#[cfg(not(target_os = "macos"))]
mod macos {
    pub fn granted(_ask: bool) -> crate::Granted {
        crate::Granted { accessibility: false, screen_recording: false }
    }
    pub fn running(_bundle_id: &str) -> Vec<i32> {
        Vec::new()
    }
    pub fn installed(_bundle_id: &str) -> Option<crate::App> {
        None
    }
    pub fn app_at(_path: &std::path::Path) -> Option<crate::App> {
        None
    }
}
