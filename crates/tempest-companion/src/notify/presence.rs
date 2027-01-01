//! Whether somebody is at the Mac: when it was last used, and whether its
//! screen is locked (docs/companion-api.md, "Not what is being looked
//! at"). Asks for no permission, and neither is kept or told to anyone.

/// When the keyboard, mouse or trackpad was last used, in ms since 1970.
/// `None` with the screen locked, or with another user at it.
#[cfg(target_os = "macos")]
pub fn used_at() -> Option<u64> {
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFString, CFType};
    use objc2_core_graphics::{
        CGEventSource, CGEventSourceStateID, CGEventType, CGSessionCopyCurrentDictionary,
    };

    // None without a login session at the screen.
    let session = CGSessionCopyCurrentDictionary()?;
    // SAFETY: documented to have strings for keys and property lists for
    // values.
    let session: &CFDictionary<CFString, CFType> = unsafe { session.cast_unchecked() };
    let is = |key: &str| {
        let value = session.get(&CFString::from_str(key));
        value.and_then(|value| value.downcast_ref::<CFBoolean>().map(CFBoolean::as_bool))
    };
    if is("CGSSessionScreenIsLocked") == Some(true) || is("kCGSSessionOnConsoleKey") == Some(false)
    {
        return None;
    }
    // `kCGAnyInputEventType`.
    let any = CGEventType(u32::MAX);
    let seconds =
        CGEventSource::seconds_since_last_event_type(CGEventSourceStateID::HIDSystemState, any);
    let now = tempest_core::time::now_ms();
    (seconds.is_finite() && seconds >= 0.0).then(|| now.saturating_sub((seconds * 1000.0) as u64))
}

#[cfg(not(target_os = "macos"))]
pub fn used_at() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_last_use_of_the_mac_is_not_in_the_future() {
        // `None` on a Mac nobody is logged in to, such as a CI runner.
        let used_at = super::used_at();
        println!("{used_at:?}");
        assert!(used_at.is_none_or(|at| at <= tempest_core::time::now_ms()));
    }
}
