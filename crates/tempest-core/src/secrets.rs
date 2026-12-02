//! Secrets for agent environment variables. Only the variable names are in
//! `config.json`; the values live in the macOS Keychain as generic passwords,
//! with the variable name as the account.
//!
//! This goes through `/usr/bin/security`, as tempest2 does, rather than the
//! Keychain API: items tempest2 created are owned by that tool, so reading
//! them any other way would prompt for access, again after every rebuild of
//! an unsigned development build.

use std::process::Command;

/// The Keychain service every agent's variables are stored under. The name
/// is historical (Pi was first) and shared with tempest2.
pub const ENV_VAR_SERVICE: &str = "tempest-pi-env";

/// Environment variable overriding [`ENV_VAR_SERVICE`] for tests and smoke runs.
pub const KEYCHAIN_SERVICE_ENV: &str = "TEMPEST_KEYCHAIN_SERVICE";

/// Resolve the Keychain service name from an optional environment value.
/// Unset returns [`ENV_VAR_SERVICE`]; a present but empty, non-UTF-8, or
/// control-character value is rejected rather than silently falling back to
/// the live service.
pub fn env_var_service_from(raw: Option<std::ffi::OsString>) -> Result<String, SecretError> {
    let Some(raw) = raw else {
        return Ok(ENV_VAR_SERVICE.to_owned());
    };
    let bad = |detail: &str| SecretError::Keychain {
        action: "configure",
        name: KEYCHAIN_SERVICE_ENV.to_owned(),
        detail: detail.to_owned(),
    };
    let service = raw.into_string().map_err(|_| bad("not valid UTF-8"))?;
    if service.is_empty() {
        return Err(bad("must not be empty"));
    }
    if service.chars().any(char::is_control) {
        return Err(bad("holds a control character"));
    }
    Ok(service)
}

/// The Keychain service to use for agent environment variables.
/// `TEMPEST_KEYCHAIN_SERVICE` overrides it for tests and smoke runs so they
/// never touch real Keychain items; a present malformed value returns an error
/// instead of falling back to the live service.
pub fn env_var_service() -> Result<String, SecretError> {
    env_var_service_from(std::env::var_os(KEYCHAIN_SERVICE_ENV))
}

/// Explicit valid `TEMPEST_KEYCHAIN_SERVICE` override, if present, so spawned
/// terminals and CLI subprocesses inherit the same scratch service.
pub fn keychain_service_override() -> Option<String> {
    std::env::var_os(KEYCHAIN_SERVICE_ENV).and_then(|raw| env_var_service_from(Some(raw)).ok())
}

/// `security`'s exit status for "item not found".
const NOT_FOUND: i32 = 44;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SecretError {
    #[error("Invalid env var name: {0}")]
    InvalidName(String),
    #[error("Failed to {action} keychain item {name}: {detail}")]
    Keychain { action: &'static str, name: String, detail: String },
    #[error("Keychain-backed env vars are only supported on macOS")]
    Unsupported,
}

/// Whether `name` can be an environment variable name.
pub fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Somewhere to keep secrets by name.
pub trait SecretStore: Send + Sync {
    fn set(&self, name: &str, value: &str) -> Result<(), SecretError>;
    fn get(&self, name: &str) -> Result<Option<String>, SecretError>;
    fn delete(&self, name: &str) -> Result<(), SecretError>;
}

/// The macOS login keychain. These calls run a subprocess, so keep them off
/// the main thread.
#[derive(Clone, Debug)]
pub struct MacKeychain {
    service: String,
}

impl MacKeychain {
    pub fn new(service: impl Into<String>) -> Self {
        Self { service: service.into() }
    }

    /// Construct a Keychain store using [`env_var_service`].
    pub fn from_env() -> Result<Self, SecretError> {
        env_var_service().map(Self::new)
    }

    fn run(
        &self,
        action: &'static str,
        name: &str,
        args: &[&str],
    ) -> Result<(i32, String), SecretError> {
        if !cfg!(target_os = "macos") {
            return Err(SecretError::Unsupported);
        }
        let failed =
            |detail: String| SecretError::Keychain { action, name: name.to_owned(), detail };
        let output = Command::new("/usr/bin/security")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| failed(error.to_string()))?;
        let code = output.status.code().unwrap_or(-1);
        if code != 0 && code != NOT_FOUND {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(failed(if stderr.is_empty() { format!("exit {code}") } else { stderr }));
        }
        Ok((code, String::from_utf8_lossy(&output.stdout).into_owned()))
    }
}

impl SecretStore for MacKeychain {
    fn set(&self, name: &str, value: &str) -> Result<(), SecretError> {
        if !is_valid_env_var_name(name) {
            return Err(SecretError::InvalidName(name.to_owned()));
        }
        let failed = |detail: String| SecretError::Keychain {
            action: "save",
            name: name.to_owned(),
            detail,
        };
        if !cfg!(target_os = "macos") {
            return Err(SecretError::Unsupported);
        }
        // The value is one quoted word of a command line; a line break or
        // other control character in it could start another command.
        if value.chars().any(char::is_control) || self.service.chars().any(char::is_control) {
            return Err(failed("the value holds a control character".to_owned()));
        }
        // Given to `security -i` on its standard input, never as an
        // argument: arguments can be read by any process on the machine.
        // `-U` updates an existing item.
        let quoted =
            |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        let line = format!(
            "add-generic-password -a {} -s {} -U -w {}\n",
            quoted(name),
            quoted(&self.service),
            quoted(value)
        );
        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| failed(error.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            stdin.write_all(line.as_bytes()).map_err(|error| failed(error.to_string()))?;
        }
        let output = child.wait_with_output().map_err(|error| failed(error.to_string()))?;
        // In this mode the tool exits with 0 even when a command fails,
        // and says what went wrong.
        let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if !output.status.success() || !said.is_empty() {
            return Err(failed(if said.is_empty() {
                "the Keychain refused".to_owned()
            } else {
                said
            }));
        }
        Ok(())
    }

    fn get(&self, name: &str) -> Result<Option<String>, SecretError> {
        if !is_valid_env_var_name(name) {
            return Ok(None);
        }
        let args = ["find-generic-password", "-a", name, "-s", &self.service, "-w"];
        let (code, stdout) = self.run("read", name, &args)?;
        if code == NOT_FOUND {
            return Ok(None);
        }
        // `security` prints the password followed by a newline.
        Ok(Some(stdout.strip_suffix('\n').unwrap_or(&stdout).to_owned()))
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        if !is_valid_env_var_name(name) {
            return Ok(());
        }
        let args = ["delete-generic-password", "-a", name, "-s", &self.service];
        self.run("delete", name, &args).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_names() {
        for name in ["OPENAI_API_KEY", "_private", "a1", "X"] {
            assert!(is_valid_env_var_name(name), "{name}");
        }
        for name in ["", "1ABC", "HAS-DASH", "HAS SPACE", "A=B", "ünïcode", "A.B"] {
            assert!(!is_valid_env_var_name(name), "{name}");
        }
    }

    #[test]
    fn env_var_service_validation() {
        use std::ffi::OsString;

        assert_eq!(env_var_service_from(None), Ok(ENV_VAR_SERVICE.to_owned()));
        assert_eq!(
            env_var_service_from(Some(OsString::from("tempest3-smoke"))),
            Ok("tempest3-smoke".to_owned())
        );
        assert!(env_var_service_from(Some(OsString::from(""))).is_err());
        assert!(env_var_service_from(Some(OsString::from("bad\nservice"))).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            assert!(env_var_service_from(Some(OsString::from_vec(vec![0xff]))).is_err());
        }
    }

    #[test]
    fn invalid_names_never_reach_the_keychain() {
        let keychain = MacKeychain::new("tempest3-test-never-written");
        assert_eq!(keychain.set("bad name", "v"), Err(SecretError::InvalidName("bad name".into())));
        assert_eq!(keychain.get("bad name"), Ok(None));
        assert_eq!(keychain.delete("bad name"), Ok(()));
    }

    /// Writes to the real login keychain, so it only runs when asked:
    /// `TEMPEST_TEST_KEYCHAIN=1 cargo test -p tempest-core keychain`.
    #[test]
    fn keychain_round_trip() {
        if std::env::var_os("TEMPEST_TEST_KEYCHAIN").is_none() {
            return;
        }
        let keychain = MacKeychain::new(format!("tempest3-test-{}", std::process::id()));
        let name = "TEMPEST_TEST_SECRET";
        assert_eq!(keychain.get(name), Ok(None));
        keychain.set(name, "first").unwrap();
        keychain.set(name, "second value with spaces").unwrap();
        assert_eq!(keychain.get(name), Ok(Some("second value with spaces".to_owned())));
        // Whatever a key may hold comes back as it went in.
        // (ASCII only: for anything else `security` prints the value
        // back as hexadecimal, which is its doing, and tempest2 has the
        // same limit.)
        let awkward = r#"a "quoted" \ back$lash 'single' #!"#;
        keychain.set(name, awkward).unwrap();
        assert_eq!(keychain.get(name), Ok(Some(awkward.to_owned())));
        assert!(keychain.set(name, "two\nlines").is_err());
        keychain.delete(name).unwrap();
        keychain.delete(name).unwrap();
        assert_eq!(keychain.get(name), Ok(None));
    }
}
