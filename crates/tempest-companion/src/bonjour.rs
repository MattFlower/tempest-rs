//! Advertising `_tempest._tcp` on the local network:
//! - On macOS: through DNS-SD (`dns_sd.h`), so mDNSResponder does the answering
//!   and the daemon opens no socket of its own for it.
//! - On Linux: through Avahi (`avahi-publish-service` / `avahi-publish -s`),
//!   so `avahi-daemon` does the answering and the daemon opens no mDNS socket
//!   of its own.
//!
//! Nothing that identifies the user or this machine is added beyond its
//! computer name, and the TXT record holds only the protocol version (`v=1`).
//! In particular it holds nothing stable like the certificate's fingerprint,
//! which would let this machine be followed from one network to the next.
//! A phone learns which machine it found from the pinned certificate, after
//! connecting.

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
#[cfg(target_os = "macos")]
struct Registration(*mut std::ffi::c_void);

#[cfg(target_os = "macos")]
// SAFETY: a DNSServiceRef may be used from any one thread at a time, and
// this one is only ever deallocated.
unsafe impl Send for Registration {}

#[cfg(target_os = "macos")]
impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: the reference came from DNSServiceRegister and is
        // deallocated once.
        unsafe { sys::DNSServiceRefDeallocate(self.0) }
    }
}

/// One Avahi publication child process; terminated and reaped when dropped.
#[cfg(target_os = "linux")]
struct Registration {
    child: std::process::Child,
}

#[cfg(target_os = "linux")]
impl Registration {
    /// Returns `Ok(())` if the publisher is still running, or `Err(reason)` if
    /// it has already exited (for example when `avahi-daemon` stops or restarts).
    fn check_alive(&mut self) -> Result<(), String> {
        match self.child.try_wait() {
            Ok(None) => Ok(()),
            Ok(Some(status)) => {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = self.child.stderr.take() {
                    use std::io::Read as _;
                    let _ = pipe.read_to_end(&mut bytes);
                }
                let stderr = String::from_utf8_lossy(&bytes);
                let detail = stderr.trim();
                if detail.is_empty() {
                    Err(format!("avahi-publish-service exited ({status})"))
                } else {
                    Err(format!("avahi-publish-service exited ({status}): {detail}"))
                }
            }
            Err(err) => Err(format!("Could not check avahi-publish-service status: {err}")),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
struct Registration;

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

#[cfg(target_os = "linux")]
fn register(_interface_index: u32, port: u16) -> Result<Registration, String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let name = tempest_core::companion::store::computer_name();
    let port_str = port.to_string();
    let try_spawn = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
    };
    let child =
        match try_spawn("avahi-publish-service", &[&name, "_tempest._tcp", &port_str, "v=1"]) {
            Ok(child) => Ok(child),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                try_spawn("avahi-publish", &["-s", &name, "_tempest._tcp", &port_str, "v=1"])
            }
            Err(err) => Err(err),
        }
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                "Local network discovery requires avahi-utils (avahi-publish-service)".to_owned()
            } else {
                format!("Could not start avahi-publish-service: {err}")
            }
        })?;
    let mut registration = Registration { child };
    // `avahi-publish-service` exits almost immediately when `avahi-daemon` is
    // stopped or unreachable; wait briefly so immediate failures are reported
    // right away rather than silently cached.
    let deadline = Instant::now() + Duration::from_millis(120);
    loop {
        registration.check_alive()?;
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    Ok(registration)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn register(_interface_index: u32, _port: u16) -> Result<Registration, String> {
    Err("Local network discovery is not supported on this platform".into())
}

/// The daemon's Bonjour / mDNS registrations.
#[derive(Default)]
pub struct Advertiser {
    registered: BTreeMap<(u32, u16), Registration>,
}

impl Advertiser {
    /// Advertise on exactly these interfaces (by index) and this port,
    /// ending any other registration. Returns what could not be done.
    pub fn sync(&mut self, interfaces: &[u32], port: u16) -> Vec<String> {
        let wanted: Vec<(u32, u16)> = {
            let active: Vec<u32> = interfaces.iter().copied().filter(|&index| index != 0).collect();
            if cfg!(target_os = "linux") {
                // `avahi-publish-service` advertises through avahi-daemon for the
                // host rather than per interface index, so spawn one publisher per
                // port whenever at least one local-network interface is active.
                if active.is_empty() { Vec::new() } else { vec![(1, port)] }
            } else {
                active.into_iter().map(|index| (index, port)).collect()
            }
        };
        self.registered.retain(|key, _| wanted.contains(key));
        let mut errors = Vec::new();
        #[cfg(target_os = "linux")]
        {
            // Drop any Avahi publisher that exited (e.g. avahi-daemon restarted)
            // so it is reported and retried rather than silently counted as live.
            let mut dead = Vec::new();
            for (key, reg) in &mut self.registered {
                if let Err(err) = reg.check_alive() {
                    errors.push(err);
                    dead.push(*key);
                }
            }
            for key in dead {
                self.registered.remove(&key);
            }
        }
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
