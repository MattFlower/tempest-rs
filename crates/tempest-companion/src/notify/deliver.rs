//! How a sealed notification gets to the phones: one small interface, so
//! that a relay could stand beside CloudKit (docs/companion-api.md,
//! "Delivery"), and tests need neither.

use std::time::Duration;

use crate::api::NotificationsUnavailable;

/// The longest one call may take.
pub const CALL_WITHIN: Duration = Duration::from_secs(20);

/// A notification as it leaves the Mac.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parcel {
    /// Names the record. Sending the same one again changes nothing.
    pub id: String,
    /// Which notification on the phone this one replaces.
    pub thread: String,
    pub sealed: String,
}

/// Why a call came to nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trouble {
    pub why: NotificationsUnavailable,
    /// For people.
    pub message: String,
    /// How long the other side asks to be left alone.
    pub again_in: Option<Duration>,
}

impl Trouble {
    pub fn new(why: NotificationsUnavailable, message: impl Into<String>) -> Trouble {
        Trouble { why, message: message.into(), again_in: None }
    }

    /// Whether trying the same again is useless.
    pub fn is_final(&self) -> bool {
        self.why == NotificationsUnavailable::Refused
    }
}

/// Each call may block, for [`CALL_WITHIN`] at most, and is made from one
/// thread at a time.
pub trait Deliver: Send + Sync {
    /// Whether it can work on this Mac now.
    fn check(&self) -> Result<(), Trouble>;
    /// Make what sending needs, and the `marker` a phone looks for to see
    /// whether it is on the same account.
    fn prepare(&self, marker: &str) -> Result<(), Trouble>;
    fn send(&self, parcel: &Parcel) -> Result<(), Trouble>;
    /// Take one back. That it is not there is a success.
    fn withdraw(&self, id: &str) -> Result<(), Trouble>;
}
