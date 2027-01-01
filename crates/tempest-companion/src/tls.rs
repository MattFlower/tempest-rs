//! The daemon's certificate and its TLS configuration
//! (docs/companion-api.md, "TLS").
//!
//! The certificate is self-signed and made once. Phones trust it by its
//! fingerprint, so it is never renewed. Its private key is a file only
//! this user can read; why not the Keychain is in the document.

use std::sync::Arc;

use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tempest_core::companion::Files;
use tempest_core::companion::store::{fingerprint, is_private, write_private};
use tempest_core::companion::tls::SERVER_NAME;

pub struct Identity {
    /// SHA-256 of the certificate, in hex: what phones pin.
    pub fingerprint: String,
    pub config: Arc<ServerConfig>,
}

/// The certificate in the daemon's folder, made now if there is none.
///
/// Refuses, rather than repairs, anything odd: a key that others can
/// read, or a key without its certificate. A new certificate unpairs
/// every phone, so making one must be somebody's decision.
pub fn load_or_make(files: &Files) -> Result<Identity, String> {
    let (key_path, certificate_path) = (files.tls_key(), files.tls_certificate());
    let start_over = format!(
        "Delete {} and {} to make a new certificate; every phone must then pair again.",
        key_path.display(),
        certificate_path.display()
    );
    let (key, certificate) = match (key_path.exists(), certificate_path.exists()) {
        (false, false) => {
            let (key, certificate) = make()?;
            files.ensure_dir().map_err(|error| error.to_string())?;
            let wrote = write_private(&key_path, &key)
                .and_then(|()| write_private(&certificate_path, &certificate));
            if let Err(error) = wrote {
                let _ = std::fs::remove_file(&key_path);
                let _ = std::fs::remove_file(&certificate_path);
                return Err(format!("cannot keep the TLS key: {error}"));
            }
            keep_out_of_backups(&key_path);
            (key, certificate)
        }
        (true, true) => {
            match is_private(&key_path) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(format!(
                        "the TLS key {} can be read by others, so it is no longer trusted. {start_over}",
                        key_path.display()
                    ));
                }
                Err(error) => return Err(format!("cannot look at the TLS key: {error}")),
            }
            let key = std::fs::read(&key_path).map_err(|error| error.to_string())?;
            let certificate =
                std::fs::read(&certificate_path).map_err(|error| error.to_string())?;
            (key, certificate)
        }
        _ => {
            return Err(format!("the TLS key or its certificate is missing. {start_over}"));
        }
    };
    let config = server_config(&key, &certificate).map_err(|error| {
        format!("the TLS key and certificate cannot be used: {error}. {start_over}")
    })?;
    Ok(Identity { fingerprint: fingerprint(&certificate), config })
}

/// A new P-256 key (PKCS#8) and a certificate for it, with a fixed name
/// and nothing about this Mac in it.
fn make() -> Result<(Vec<u8>, Vec<u8>), String> {
    let failed = |error: rcgen::Error| format!("cannot make a certificate: {error}");
    let key = rcgen::KeyPair::generate().map_err(failed)?;
    let mut params = rcgen::CertificateParams::new(vec![SERVER_NAME.to_owned()]).map_err(failed)?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, SERVER_NAME);
    let certificate = params.self_signed(&key).map_err(failed)?;
    Ok((key.serialize_der(), certificate.der().to_vec()))
}

/// TLS 1.3 only, HTTP/1.1 only, with the ring provider named outright so
/// that nothing else in the process can change what is spoken.
fn server_config(key: &[u8], certificate: &[u8]) -> Result<Arc<ServerConfig>, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certificate.to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec())),
        )?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Ask Time Machine to leave the key out. A backup is the likeliest way
/// for the file to leave this Mac. Best effort: the key works either way.
pub(crate) fn keep_out_of_backups(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        // Binary plist encoding `"com.apple.backupd"`, matching what
        // `tmutil addexclusion <path>` sets without spawning `tmutil` (~1s).
        const ATTR: &[u8] = b"com.apple.metadata:com_apple_backup_excludeItem\0";
        const VALUE: &[u8] = &[
            0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30, 0x5f, 0x10, 0x11, 0x63, 0x6f, 0x6d,
            0x2e, 0x61, 0x70, 0x70, 0x6c, 0x65, 0x2e, 0x62, 0x61, 0x63, 0x6b, 0x75, 0x70, 0x64,
            0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x1c,
        ];
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        // SAFETY: `c_path` and `ATTR` are valid NUL-terminated C strings and
        // `VALUE` is a valid buffer of length `VALUE.len()`.
        unsafe {
            let _ = libc::setxattr(
                c_path.as_ptr(),
                ATTR.as_ptr().cast(),
                VALUE.as_ptr().cast(),
                VALUE.len(),
                0,
                0,
            );
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tempest_core::config::Paths;

    use super::*;

    #[test]
    fn the_certificate_is_made_once_and_its_key_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        let first = load_or_make(&files).unwrap();
        assert_eq!(first.fingerprint.len(), 64);
        assert_eq!(files.read_fingerprint().as_deref(), Some(first.fingerprint.as_str()));
        assert!(is_private(&files.tls_key()).unwrap());
        #[cfg(target_os = "macos")]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let c_path = CString::new(files.tls_key().as_os_str().as_bytes()).unwrap();
            let attr = c"com.apple.metadata:com_apple_backup_excludeItem";
            // SAFETY: valid C strings; passing null/0 queries the attribute size.
            let size = unsafe {
                libc::getxattr(c_path.as_ptr(), attr.as_ptr(), std::ptr::null_mut(), 0, 0, 0)
            };
            assert!(size > 0, "expected Time Machine backup exclusion xattr on TLS key");
        }
        // The same one next time: phones have pinned it.
        assert_eq!(load_or_make(&files).unwrap().fingerprint, first.fingerprint);
        // Nothing about this Mac or its user is in it.
        let certificate = std::fs::read(files.tls_certificate()).unwrap();
        let text = String::from_utf8_lossy(&certificate).to_lowercase();
        for word in [
            std::env::var("USER").unwrap_or_default(),
            tempest_core::companion::store::computer_name(),
        ] {
            let word = word.to_lowercase();
            assert!(word.len() < 3 || !text.contains(&word), "{word} is in the certificate");
        }
    }

    #[test]
    fn a_key_others_can_read_or_a_lone_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(&Paths::new(dir.path()));
        load_or_make(&files).unwrap();
        std::fs::set_permissions(files.tls_key(), std::fs::Permissions::from_mode(0o640)).unwrap();
        let error = load_or_make(&files).err().unwrap();
        assert!(error.contains("read by others"), "{error}");
        std::fs::set_permissions(files.tls_key(), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(files.tls_certificate()).unwrap();
        let error = load_or_make(&files).err().unwrap();
        assert!(error.contains("missing"), "{error}");
        // It did not quietly make another: the key is still the old one.
        assert!(!files.tls_certificate().exists());
    }
}
