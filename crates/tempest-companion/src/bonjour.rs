//! Advertising `_tempest._tcp` on the local network, through macOS's own
//! DNS-SD (`dns_sd.h`): mDNSResponder does the answering, and the daemon
//! opens no socket of its own for it.
//!
//! Nothing that identifies the user or this Mac is added: the service's
//! name is left to macOS (the computer's name), and the TXT record holds
//! only the protocol version. In particular it holds nothing stable like
//! the certificate's fingerprint, which would let this Mac be followed
//! from one network to the next. A phone learns which Mac it found from
//! the pinned certificate, after connecting.

use std::collections::BTreeMap;

/// `v=1`, as one length-prefixed string.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const TXT: &[u8] = b"\x03v=1";

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::{c_char, c_void};

    unsafe extern "C" {
        pub fn DNSServiceRegister(
            service: *mut *mut c_void,
            flags: u32,
            interface_index: u32,
            name: *const c_char,
            regtype: *const c_char,
            domain: *const c_char,
            host: *const c_char,
            port: u16,
            txt_len: u16,
            txt: *const c_void,
            callback: *const c_void,
            context: *mut c_void,
        ) -> i32;
        pub fn DNSServiceRefDeallocate(service: *mut c_void);
    }
}

/// One registration; ended when dropped.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct Registration(*mut std::ffi::c_void);

// SAFETY: a DNSServiceRef may be used from any one thread at a time, and
// this one is only ever deallocated.
unsafe impl Send for Registration {}

impl Drop for Registration {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        // SAFETY: the reference came from DNSServiceRegister and is
        // deallocated once.
        unsafe {
            sys::DNSServiceRefDeallocate(self.0)
        }
    }
}

#[cfg(target_os = "macos")]
fn register(interface_index: u32, port: u16) -> Result<Registration, String> {
    let mut service = std::ptr::null_mut();
    // SAFETY: the strings are NUL-terminated and outlive the call; a null
    // name, domain, host and callback ask for the defaults.
    let status = unsafe {
        sys::DNSServiceRegister(
            &mut service,
            0,
            interface_index,
            std::ptr::null(),
            c"_tempest._tcp".as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            port.to_be(),
            TXT.len() as u16,
            TXT.as_ptr().cast(),
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if status == 0 && !service.is_null() {
        Ok(Registration(service))
    } else {
        Err(format!("DNSServiceRegister failed ({status})"))
    }
}

#[cfg(not(target_os = "macos"))]
fn register(_interface_index: u32, _port: u16) -> Result<Registration, String> {
    Err("Bonjour is only on macOS".into())
}

/// The daemon's Bonjour registrations, one per local-network interface.
#[derive(Default)]
pub struct Advertiser {
    registered: BTreeMap<(u32, u16), Registration>,
}

impl Advertiser {
    /// Advertise on exactly these interfaces (by index) and this port,
    /// ending any other registration. Returns what could not be done.
    pub fn sync(&mut self, interfaces: &[u32], port: u16) -> Vec<String> {
        let wanted: Vec<(u32, u16)> =
            interfaces.iter().filter(|index| **index != 0).map(|index| (*index, port)).collect();
        self.registered.retain(|key, _| wanted.contains(key));
        let mut errors = Vec::new();
        for key in wanted {
            if self.registered.contains_key(&key) {
                continue;
            }
            match register(key.0, key.1) {
                Ok(registration) => drop(self.registered.insert(key, registration)),
                Err(error) => errors.push(error),
            }
        }
        errors
    }

    pub fn count(&self) -> usize {
        self.registered.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_txt_record_says_nothing_about_this_mac() {
        assert_eq!(TXT, b"\x03v=1");
        // Nothing is advertised until an interface is given, and index 0
        // ("every interface") is never passed on.
        let mut advertiser = Advertiser::default();
        assert!(advertiser.sync(&[], 7420).is_empty());
        assert!(advertiser.sync(&[0], 7420).is_empty());
        assert_eq!(advertiser.count(), 0);
    }
}
