//! Secrets for agent environment variables. Only the variable names are in
//! `config.json`; the values live in the macOS Keychain as generic passwords,
//! with the variable name as the account.
//!
//! This goes through `/usr/bin/security`, as tempest2 does, rather than the
//! Keychain API: items tempest2 created are owned by that tool, so reading
//! them any other way would prompt for access, again after every rebuild of
//! an unsigned development build.
//!
//! On Linux the same items go to the desktop's Secret Service (GNOME
//! Keyring, KWallet) through `secret-tool`, with the service and account as
//! the item's `service` and `account` attributes.

use std::process::Command;

/// The Keychain service every agent's variables are stored under. The name
/// is historical (Pi was first) and shared with tempest2.
pub const ENV_VAR_SERVICE: &str = "tempest-pi-env";

/// What the store of secrets is called where Tempest runs, for the
/// settings: "Keychain" on macOS, "keyring" (the Secret Service) elsewhere.
pub const KEYCHAIN_NAME: &str = if cfg!(target_os = "macos") { "Keychain" } else { "keyring" };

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
#[cfg(target_os = "macos")]
const NOT_FOUND: i32 = 44;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SecretError {
    #[error("Invalid env var name: {0}")]
    InvalidName(String),
    #[error("Failed to {action} keychain item {name}: {detail}")]
    Keychain { action: &'static str, name: String, detail: String },
    #[error("Keychain-backed env vars are not supported here")]
    Unsupported,
    #[error("Saving env vars needs the desktop's Secret Service and secret-tool (libsecret): {0}")]
    NoSecretService(String),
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

    /// Whether `set` durably persists values across processes. Ephemeral
    /// read-only stores (such as SSH `HostKeys`) override this to `false` so
    /// credential migrations never scrub `config.json` after a no-op write.
    fn is_persistent(&self) -> bool {
        true
    }
}

/// Migrate a legacy plaintext `changeReviewLocalOmlx.apiKey` into Keychain
/// under `OMLX_API_KEY` when no Keychain entry already exists. Returns `Ok(true)`
/// if a key was written, `Ok(false)` if none was needed or one already existed.
pub fn migrate_legacy_omlx_api_key(
    store: &dyn SecretStore,
    legacy_key: Option<&str>,
) -> Result<bool, SecretError> {
    let Some(key) =
        legacy_key.map(str::trim).filter(|k| !k.is_empty() && !k.chars().any(char::is_control))
    else {
        return Ok(false);
    };
    if !store.is_persistent() {
        return Err(SecretError::Unsupported);
    }
    if store.get("OMLX_API_KEY")?.is_some() {
        return Ok(false);
    }
    store.set("OMLX_API_KEY", key)?;
    if store.get("OMLX_API_KEY")?.as_deref() != Some(key) {
        return Err(SecretError::Unsupported);
    }
    Ok(true)
}

/// Roll back a freshly written `OMLX_API_KEY` after a compare-and-swap conflict
/// on `config.json` (F3/F7), checking that the Keychain entry still equals
/// `expected_key` before deleting as a best-effort guard so an already-replaced
/// key is not removed (OS Keychain CLI delete tools do not provide an atomic
/// compare-and-delete primitive).
pub fn rollback_legacy_omlx_api_key(store: &dyn SecretStore, expected_key: &str) {
    let key = expected_key.trim();
    if key.is_empty() || !store.is_persistent() {
        return;
    }
    if store.get("OMLX_API_KEY").ok().flatten().as_deref() == Some(key) {
        let _ = store.delete("OMLX_API_KEY");
    }
}

/// The macOS login keychain, or on Linux the Secret Service. These calls
/// run a subprocess, so keep them off the main thread.
#[derive(Clone, Debug)]
pub struct MacKeychain {
    service: String,
    #[cfg(not(target_os = "macos"))]
    secret_tool_bin: std::path::PathBuf,
}

impl MacKeychain {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            #[cfg(not(target_os = "macos"))]
            secret_tool_bin: std::path::PathBuf::from("secret-tool"),
        }
    }

    #[cfg(all(test, not(target_os = "macos")))]
    fn with_secret_tool(
        service: impl Into<String>,
        secret_tool_bin: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self { service: service.into(), secret_tool_bin: secret_tool_bin.into() }
    }

    /// Construct a Keychain store using [`env_var_service`].
    pub fn from_env() -> Result<Self, SecretError> {
        env_var_service().map(Self::new)
    }

    #[cfg(target_os = "macos")]
    fn run(
        &self,
        action: &'static str,
        name: &str,
        args: &[&str],
    ) -> Result<(i32, String), SecretError> {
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

/// The Secret Service, through `secret-tool`: the Linux keychain.
#[cfg(not(target_os = "macos"))]
impl MacKeychain {
    /// Run `secret-tool` with `args`, then the item's attributes, giving it
    /// `input` on its standard input. `Ok(None)` when no item matched: the
    /// tool then fails without a word.
    fn secret_tool(
        &self,
        action: &'static str,
        name: &str,
        args: &[&str],
        input: Option<&str>,
    ) -> Result<Option<String>, SecretError> {
        use std::io::Write;
        use std::process::Stdio;

        let failed =
            |detail: String| SecretError::Keychain { action, name: name.to_owned(), detail };
        let mut child = Command::new(&self.secret_tool_bin)
            .args(args)
            .args(["service", &self.service, "account", name])
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => {
                    SecretError::NoSecretService("secret-tool is not installed".to_owned())
                }
                _ => failed(error.to_string()),
            })?;
        if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
            // The value goes on standard input, never as an argument:
            // arguments can be read by any process on the machine.
            stdin.write_all(input.as_bytes()).map_err(|error| failed(error.to_string()))?;
        }
        let output = child.wait_with_output().map_err(|error| failed(error.to_string()))?;
        let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if output.status.success() {
            return Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
        }
        if said.is_empty() {
            return Ok(None);
        }
        if said.contains("Could not connect") || said.contains("org.freedesktop.secrets") {
            return Err(SecretError::NoSecretService(said));
        }
        Err(failed(said))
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
        // On macOS the value is one quoted word of a command line, where a
        // line break or other control character could start another
        // command; refused everywhere, so a value works on either system.
        if value.chars().any(char::is_control) || self.service.chars().any(char::is_control) {
            return Err(failed("the value holds a control character".to_owned()));
        }
        #[cfg(not(target_os = "macos"))]
        let saved = {
            let label = format!("Tempest: {name}");
            let stored =
                self.secret_tool("save", name, &["store", "--label", &label], Some(value))?;
            stored.map(|_| ()).ok_or_else(|| failed("the Secret Service refused".to_owned()))
        };
        #[cfg(target_os = "macos")]
        let saved = self.set_in_keychain(name, value, failed);
        saved
    }

    fn get(&self, name: &str) -> Result<Option<String>, SecretError> {
        if !is_valid_env_var_name(name) {
            return Ok(None);
        }
        #[cfg(not(target_os = "macos"))]
        let value = self.secret_tool("read", name, &["lookup"], None);
        #[cfg(target_os = "macos")]
        let value = {
            let args = ["find-generic-password", "-a", name, "-s", &self.service, "-w"];
            let (code, stdout) = self.run("read", name, &args)?;
            // `security` prints the password followed by a newline.
            Ok((code != NOT_FOUND).then(|| stdout.strip_suffix('\n').unwrap_or(&stdout).to_owned()))
        };
        value
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        if !is_valid_env_var_name(name) {
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        let deleted = self.secret_tool("delete", name, &["clear"], None).map(|_| ());
        #[cfg(target_os = "macos")]
        let deleted = {
            let args = ["delete-generic-password", "-a", name, "-s", &self.service];
            self.run("delete", name, &args).map(|_| ())
        };
        deleted
    }
}

#[cfg(target_os = "macos")]
impl MacKeychain {
    fn set_in_keychain(
        &self,
        name: &str,
        value: &str,
        failed: impl Fn(String) -> SecretError,
    ) -> Result<(), SecretError> {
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

    #[test]
    fn migrate_legacy_omlx_api_key_stores_once_and_ignores_existing_or_invalid() {
        struct MemoryStore(std::sync::Mutex<std::collections::HashMap<String, String>>);
        impl SecretStore for MemoryStore {
            fn set(&self, name: &str, value: &str) -> Result<(), SecretError> {
                self.0.lock().unwrap().insert(name.to_owned(), value.to_owned());
                Ok(())
            }
            fn get(&self, name: &str) -> Result<Option<String>, SecretError> {
                Ok(self.0.lock().unwrap().get(name).cloned())
            }
            fn delete(&self, name: &str) -> Result<(), SecretError> {
                self.0.lock().unwrap().remove(name);
                Ok(())
            }
        }

        let store = MemoryStore(Default::default());
        assert_eq!(migrate_legacy_omlx_api_key(&store, None), Ok(false));
        assert_eq!(migrate_legacy_omlx_api_key(&store, Some("   ")), Ok(false));
        assert_eq!(migrate_legacy_omlx_api_key(&store, Some("bad\nkey")), Ok(false));
        assert_eq!(store.get("OMLX_API_KEY"), Ok(None));

        assert_eq!(migrate_legacy_omlx_api_key(&store, Some(" legacy-key-1 ")), Ok(true));
        assert_eq!(store.get("OMLX_API_KEY"), Ok(Some("legacy-key-1".to_owned())));

        // Does not overwrite an existing Keychain entry.
        assert_eq!(migrate_legacy_omlx_api_key(&store, Some("legacy-key-2")), Ok(false));
        assert_eq!(store.get("OMLX_API_KEY"), Ok(Some("legacy-key-1".to_owned())));

        // Refuses ephemeral or no-op stores that do not persist writes (F4).
        struct NoOpStore;
        impl SecretStore for NoOpStore {
            fn set(&self, _name: &str, _value: &str) -> Result<(), SecretError> {
                Ok(())
            }
            fn get(&self, _name: &str) -> Result<Option<String>, SecretError> {
                Ok(None)
            }
            fn delete(&self, _name: &str) -> Result<(), SecretError> {
                Ok(())
            }
        }
        assert_eq!(
            migrate_legacy_omlx_api_key(&NoOpStore, Some("legacy-key-3")),
            Err(SecretError::Unsupported)
        );

        // F7: rollback deletes OMLX_API_KEY only when it still matches expected_key.
        rollback_legacy_omlx_api_key(&store, "different-key");
        assert_eq!(store.get("OMLX_API_KEY"), Ok(Some("legacy-key-1".to_owned())));
        rollback_legacy_omlx_api_key(&store, "legacy-key-1");
        assert_eq!(store.get("OMLX_API_KEY"), Ok(None));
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

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn secret_tool_round_trip_passes_value_on_stdin_and_classifies_errors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let args_log = dir.path().join("args.log");

        // Stand-in `secret-tool` backed by files in `store_dir`.
        let fake = dir.path().join("fake-secret-tool");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{args_log}"
cmd="$1"; shift
while [ "$#" -gt 0 ]; do
    case "$1" in
        --label) shift 2 ;;
        service) svc="$2"; shift 2 ;;
        account) acc="$2"; shift 2 ;;
        *) shift ;;
    esac
done
file="{store_dir}/$svc.$acc"
case "$cmd" in
    store) cat > "$file" ;;
    lookup) [ -f "$file" ] && cat "$file" || exit 1 ;;
    clear) rm -f "$file" ;;
    *) echo "unknown command $cmd" >&2; exit 2 ;;
esac
"#,
            args_log = args_log.display(),
            store_dir = store_dir.display(),
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let kc = MacKeychain::with_secret_tool("tempest-test-svc", &fake);
        assert_eq!(kc.get("API_KEY"), Ok(None));
        kc.set("API_KEY", "s3cr3t value!").unwrap();
        assert_eq!(kc.get("API_KEY"), Ok(Some("s3cr3t value!".to_owned())));
        // Value must never appear in argv.
        let logged = std::fs::read_to_string(&args_log).unwrap();
        assert!(!logged.contains("s3cr3t"), "secret leaked into argv: {logged}");
        assert!(kc.set("API_KEY", "bad\nline").is_err());
        kc.delete("API_KEY").unwrap();
        assert_eq!(kc.get("API_KEY"), Ok(None));

        // Missing binary -> NoSecretService.
        let missing = MacKeychain::with_secret_tool("svc", dir.path().join("no-such-tool"));
        assert!(matches!(missing.get("API_KEY"), Err(SecretError::NoSecretService(_))));

        // Unreachable D-Bus secret service -> NoSecretService.
        let fail = dir.path().join("fail-secret-tool");
        std::fs::write(
            &fail,
            "#!/bin/sh\necho 'Cannot autolaunch D-Bus: org.freedesktop.secrets unavailable' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fail, std::fs::Permissions::from_mode(0o755)).unwrap();
        let down = MacKeychain::with_secret_tool("svc", &fail);
        assert!(matches!(down.get("API_KEY"), Err(SecretError::NoSecretService(_))));
    }
}
