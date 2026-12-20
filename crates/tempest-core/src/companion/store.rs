//! The files the app and the phone daemon meet in
//! (docs/companion-api.md, "What is kept where"), and the few values both
//! must work out the same way: fingerprints, phone ids, check digits and
//! the messages a phone signs.
//!
//! Each file has one writer, except `phones.json`: the daemon adds to it
//! and the app removes from it, both holding a lock.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use super::{Files, default_port};

/// How long a pairing code can be used after it is shown.
pub const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// How many wrong tries cancel a pairing code.
pub const MAX_WRONG_CODES: u32 = 5;
/// The lowest port Settings may choose.
pub const MIN_PORT: u16 = 1024;

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(digest(&SHA256, bytes).as_ref());
    out
}

/// Random bytes from the system. A system without them is not one to
/// make secrets on.
pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    SystemRandom::new().fill(&mut bytes).expect("the system's random numbers");
    bytes
}

/// Equal, in time that depends only on the lengths.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A certificate's fingerprint: SHA-256 of its DER, in lowercase hex.
pub fn fingerprint(certificate_der: &[u8]) -> String {
    hex(&sha256(certificate_der))
}

/// A phone's id: the first 16 bytes of SHA-256 of its public key's bytes.
pub fn phone_id(public_key: &[u8]) -> String {
    hex(&sha256(public_key)[..16])
}

/// The six digits the Mac and the phone both show while a pairing waits
/// to be allowed, from the phone's public key in base64.
pub fn check_digits(public_key_base64: &str) -> String {
    let hash = sha256(format!("tempest-companion check v1\n{public_key_base64}").as_bytes());
    let number = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) % 1_000_000;
    format!("{number:06}")
}

/// What a phone signs to pair.
pub fn pair_message(fingerprint: &str, code: &str, public_key_base64: &str) -> String {
    format!("tempest-companion pair v1\n{fingerprint}\n{code}\n{public_key_base64}")
}

/// What a phone signs to open a session.
pub fn auth_message(fingerprint: &str, phone_id: &str, challenge: &str) -> String {
    format!("tempest-companion auth v1\n{fingerprint}\n{phone_id}\n{challenge}")
}

/// Standard base64 with padding, as phones send keys and signatures.
pub fn base64_encode(bytes: &[u8]) -> String {
    BASE64.encode(bytes)
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    BASE64.decode(text).ok()
}

/// `settings.json`: written by Settings → Phone, read by the daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub port: u16,
    /// Listen on the private addresses of this Mac's network interfaces:
    /// whatever network it is on, now or later.
    pub local_network: bool,
    /// Listen on this Mac's Tailscale address.
    pub tailscale: bool,
    /// "Allow typing into shells": a paired phone may type into any
    /// terminal, which is running any command as the user. Off unless the
    /// user turns it on here; nothing a phone sends can.
    pub shell_input: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { port: default_port(), local_network: false, tailscale: false, shell_input: false }
    }
}

/// `pairing.json`: the open pairing code, by its hash. The app makes it
/// and the daemon deletes it once it is used, cancelled or too old.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    /// Names this code in `state.json`; not a secret.
    pub id: String,
    /// SHA-256 of the code, in hex.
    pub code_hash: String,
    pub created_at: u64,
    pub expires_at: u64,
}

impl Offer {
    /// A new code, good for [`CODE_LIFETIME`]: what goes in the file, and
    /// the code itself, which goes only into the QR code.
    pub fn new(now_ms: u64) -> (Offer, String) {
        let code = hex(&random::<16>());
        let offer = Offer {
            id: hex(&random::<8>()),
            code_hash: hex(&sha256(code.as_bytes())),
            created_at: now_ms,
            expires_at: now_ms + CODE_LIFETIME.as_millis() as u64,
        };
        (offer, code)
    }

    /// When it stops working: never later than [`CODE_LIFETIME`] after it
    /// was made, whatever the file claims.
    pub fn ends_at(&self) -> u64 {
        self.expires_at.min(self.created_at.saturating_add(CODE_LIFETIME.as_millis() as u64))
    }

    /// Whether the file could have been written by [`Offer::new`] at or
    /// before `now_ms`.
    pub fn is_sound(&self, now_ms: u64) -> bool {
        self.code_hash.len() == 64
            && self.code_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !self.id.is_empty()
            && self.id.len() <= 64
            // A minute's grace for a clock that was set back.
            && self.created_at <= now_ms.saturating_add(60_000)
    }
}

/// `pairing-decision.json`: the Mac's user allowing or denying the phone
/// that waits on a code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    /// The code's id.
    pub id: String,
    pub phone_id: String,
    pub allow: bool,
}

/// A paired phone, in `phones.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Phone {
    pub id: String,
    pub name: String,
    /// The P-256 point (65 bytes, uncompressed) in base64.
    pub public_key: String,
    pub paired_at: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct PhoneFile {
    #[serde(default)]
    phones: Vec<Phone>,
}

/// The pairing in progress, as the daemon reports it in `state.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PairingState {
    /// The code's id, from `pairing.json`.
    pub id: String,
    pub wrong_codes: u32,
    /// How many wrong codes cancel it.
    pub limit: u32,
    /// Where the last wrong code came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_wrong_from: Option<String>,
    /// The phone waiting to be allowed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<WaitingPhone>,
    /// How many times another phone gave this same code while one was
    /// waiting: the code is known to more than one device.
    pub other_phones: u32,
    /// How it ended: `paired`, `denied`, `timedOut`, `expired`,
    /// `tooManyWrongCodes` or `cancelled`. Absent while it is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WaitingPhone {
    pub phone_id: String,
    pub name: String,
    /// The six digits the phone shows too.
    pub check: String,
    pub from: String,
    pub since: u64,
}

/// A name a phone gave itself, made safe to show and to keep: no control
/// characters, at most 64 characters, never empty.
pub fn clean_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(64)
        .collect();
    if cleaned.is_empty() { "Phone".to_owned() } else { cleaned }
}

/// The JSON a pairing QR code holds (`PairingCode` in the companion
/// schema).
pub fn pairing_code(
    name: &str,
    addresses: &[String],
    port: u16,
    fingerprint: &str,
    code: &str,
) -> serde_json::Value {
    serde_json::json!({
        "tempest": 1,
        "name": name,
        "addresses": addresses,
        "port": port,
        "fingerprint": fingerprint,
        "code": code,
    })
}

/// This Mac's name as macOS shows it in Sharing, for the phone to list
/// it under. Runs `scutil`: not on the main thread.
pub fn computer_name() -> String {
    let named = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|name| !name.is_empty());
    named.unwrap_or_else(|| "Mac".to_owned())
}

/// Replace `path` in one step with a file only its owner can read.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(format!(".{}.partial", hex(&random::<4>())));
    let partial = PathBuf::from(partial);
    let written = (|| {
        let mut file =
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&partial)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&partial, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

/// Whether a file is its owner's alone: ours, a plain file, and closed to
/// group and others.
pub fn is_private(path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)?;
    // SAFETY: getuid cannot fail.
    let ours = meta.uid() == unsafe { libc::getuid() };
    Ok(ours && meta.is_file() && meta.permissions().mode() & 0o077 == 0)
}

/// What tells one version of a file from the next without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    inode: u64,
    modified_ns: i128,
    len: u64,
}

pub fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(Stamp {
        inode: meta.ino(),
        modified_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
        len: meta.len(),
    })
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let mut text = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    text.push(b'\n');
    write_private(path, &text)
}

impl Files {
    pub fn settings(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    pub fn pairing(&self) -> PathBuf {
        self.dir.join("pairing.json")
    }

    pub fn decision(&self) -> PathBuf {
        self.dir.join("pairing-decision.json")
    }

    pub fn phones(&self) -> PathBuf {
        self.dir.join("phones.json")
    }

    fn phones_lock(&self) -> PathBuf {
        self.dir.join("phones.lock")
    }

    pub fn tls_key(&self) -> PathBuf {
        self.dir.join("tls-key.der")
    }

    pub fn tls_certificate(&self) -> PathBuf {
        self.dir.join("tls-cert.der")
    }

    /// What Settings chose. Anything missing, unreadable or out of range
    /// means the safe value: loopback only, on the channel's port.
    pub fn read_settings(&self) -> Settings {
        let mut settings: Settings = read_json(&self.settings()).ok().flatten().unwrap_or_default();
        if settings.port < MIN_PORT {
            settings.port = default_port();
        }
        settings
    }

    pub fn write_settings(&self, settings: &Settings) -> std::io::Result<()> {
        self.ensure_dir()?;
        write_json(&self.settings(), settings)
    }

    pub fn read_offer(&self) -> Option<Offer> {
        read_json(&self.pairing()).ok().flatten()
    }

    /// Open a pairing code, replacing any other, and forget an answer
    /// meant for an earlier one.
    pub fn write_offer(&self, offer: &Offer) -> std::io::Result<()> {
        self.ensure_dir()?;
        let _ = std::fs::remove_file(self.decision());
        write_json(&self.pairing(), offer)
    }

    pub fn remove_offer(&self) {
        let _ = std::fs::remove_file(self.pairing());
        let _ = std::fs::remove_file(self.decision());
    }

    pub fn read_decision(&self) -> Option<Decision> {
        read_json(&self.decision()).ok().flatten()
    }

    pub fn write_decision(&self, decision: &Decision) -> std::io::Result<()> {
        self.ensure_dir()?;
        write_json(&self.decision(), decision)
    }

    pub fn remove_decision(&self) {
        let _ = std::fs::remove_file(self.decision());
    }

    /// The certificate's fingerprint, once the daemon has made one.
    pub fn read_fingerprint(&self) -> Option<String> {
        std::fs::read(self.tls_certificate()).ok().map(|der| fingerprint(&der))
    }

    /// The paired phones. A file that cannot be read or understood is an
    /// error, which the daemon treats as "no phone is paired".
    pub fn read_phones(&self) -> std::io::Result<Vec<Phone>> {
        Ok(read_json::<PhoneFile>(&self.phones())?.unwrap_or_default().phones)
    }

    /// Change the list of paired phones, alone: the daemon adds to it and
    /// the app removes from it.
    pub fn update_phones<R>(
        &self,
        change: impl FnOnce(&mut Vec<Phone>) -> R,
    ) -> std::io::Result<R> {
        use std::os::fd::AsRawFd;
        self.ensure_dir()?;
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.phones_lock())?;
        // SAFETY: a valid descriptor; the lock ends when `lock` is dropped.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut phones = self.read_phones()?;
        let result = change(&mut phones);
        write_json(&self.phones(), &PhoneFile { phones })?;
        Ok(result)
    }

    /// Unpair a phone. The daemon sees the file change and cuts it off.
    pub fn remove_phone(&self, id: &str) -> std::io::Result<bool> {
        self.update_phones(|phones| {
            let before = phones.len();
            phones.retain(|phone| phone.id != id);
            phones.len() != before
        })
    }
}

/// When each phone was last seen, by id, as `state.json` holds it.
pub type Seen = BTreeMap<String, u64>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Paths;

    fn files() -> (tempfile::TempDir, Files) {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        (dir, files)
    }

    #[test]
    fn settings_default_to_loopback_only() {
        let (_dir, files) = files();
        assert_eq!(files.read_settings(), Settings::default());
        assert!(!Settings::default().local_network && !Settings::default().tailscale);
        // Nonsense, or a port only root may bind, is not followed.
        files.ensure_dir().unwrap();
        std::fs::write(files.settings(), b"{ not json").unwrap();
        assert_eq!(files.read_settings(), Settings::default());
        std::fs::write(files.settings(), br#"{"port": 80, "tailscale": true}"#).unwrap();
        let read = files.read_settings();
        assert_eq!((read.port, read.tailscale, read.local_network), (default_port(), true, false));
        assert!(!read.shell_input, "off unless the file says otherwise");
        let chosen =
            Settings { port: 7555, local_network: true, tailscale: false, shell_input: true };
        files.write_settings(&chosen).unwrap();
        assert_eq!(files.read_settings(), chosen);
    }

    #[test]
    fn files_are_their_owners_alone() {
        let (_dir, files) = files();
        files.write_settings(&Settings::default()).unwrap();
        let (offer, _) = Offer::new(1);
        files.write_offer(&offer).unwrap();
        files.update_phones(|_| ()).unwrap();
        for path in [files.settings(), files.pairing(), files.phones()] {
            assert!(is_private(&path).unwrap(), "{}", path.display());
        }
        let mode = std::fs::metadata(files.dir()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        std::fs::set_permissions(files.settings(), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_private(&files.settings()).unwrap());
    }

    #[test]
    fn an_offer_holds_the_codes_hash_and_never_outlives_five_minutes() {
        let (offer, code) = Offer::new(1_000);
        assert_eq!(code.len(), 32);
        assert_eq!(offer.code_hash, hex(&sha256(code.as_bytes())));
        assert!(!serde_json::to_string(&offer).unwrap().contains(&code));
        assert!(offer.is_sound(1_000));
        assert_eq!(offer.ends_at(), 1_000 + 300_000);
        // A file that claims longer is not believed.
        let greedy = Offer { expires_at: u64::MAX, ..offer.clone() };
        assert_eq!(greedy.ends_at(), 1_000 + 300_000);
        // One dated in the future is not sound.
        assert!(!Offer { created_at: 10_000_000, ..offer.clone() }.is_sound(1_000));
        assert!(!Offer { code_hash: "short".into(), ..offer }.is_sound(1_000));
        let (other, other_code) = Offer::new(1_000);
        assert_ne!(code, other_code);
        assert_ne!(other.id, greedy.id);
    }

    #[test]
    fn phones_are_added_and_removed_under_the_lock() {
        let (_dir, files) = files();
        assert!(files.read_phones().unwrap().is_empty());
        let phone = |id: &str| Phone {
            id: id.into(),
            name: "A phone".into(),
            public_key: "key".into(),
            paired_at: 5,
        };
        files.update_phones(|phones| phones.push(phone("a"))).unwrap();
        files.update_phones(|phones| phones.push(phone("b"))).unwrap();
        let before = stamp(&files.phones());
        assert!(files.remove_phone("a").unwrap());
        assert!(!files.remove_phone("a").unwrap());
        assert_ne!(stamp(&files.phones()), before, "a change is seen without reading the file");
        assert_eq!(files.read_phones().unwrap(), vec![phone("b")]);
        // A file that is not understood is an error, not an empty list.
        std::fs::write(files.phones(), b"nonsense").unwrap();
        assert!(files.read_phones().is_err());
    }

    #[test]
    fn derived_values_are_fixed() {
        // These are part of the contract with the phone: changing one
        // breaks every phone already built.
        assert_eq!(
            fingerprint(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(phone_id(b"abc"), "ba7816bf8f01cfea414140de5dae2223");
        assert_eq!(check_digits("BK3t").len(), 6);
        assert!(check_digits("BK3t").bytes().all(|byte| byte.is_ascii_digit()));
        assert_ne!(check_digits("BK3t"), check_digits("BK3u"));
        assert_eq!(pair_message("ff", "c0de", "KEY"), "tempest-companion pair v1\nff\nc0de\nKEY");
        assert_eq!(auth_message("ff", "id", "NONCE"), "tempest-companion auth v1\nff\nid\nNONCE");
        assert_eq!(clean_name("  Sam's\u{7} iPhone \n"), "Sam's iPhone");
        assert_eq!(clean_name("\n"), "Phone");
        assert_eq!(clean_name(&"x".repeat(200)).chars().count(), 64);
        assert!(constant_time_eq(b"same", b"same") && !constant_time_eq(b"same", b"sama"));
    }
}
