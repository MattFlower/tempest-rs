//! The shell Tempest runs commands through so that they find what the
//! user's own terminal would: their `PATH`, version managers and the like.

use std::path::Path;
use std::sync::OnceLock;

/// The shell that reads the user's start-up files for a command Tempest
/// runs (`<shell> -lic <command>` for an agent or an editor, `-l` for a
/// script). On macOS zsh, as tempest2 did: the system's own shell, always
/// there. Elsewhere the user's own (`$SHELL`) when it reads POSIX syntax,
/// as every command given to it with `-c` is written; else bash when it is
/// installed; else `/bin/sh`.
pub fn login_shell() -> &'static str {
    static SHELL: OnceLock<String> = OnceLock::new();
    SHELL.get_or_init(|| {
        if cfg!(target_os = "macos") {
            return "/bin/zsh".to_owned();
        }
        choose(std::env::var("SHELL").ok().as_deref(), |path| Path::new(path).is_file())
    })
}

/// Shells that take a POSIX `-c` command line as it is written. Fish,
/// nushell and the like do not.
const POSIX_SHELLS: [&str; 8] = ["bash", "zsh", "ksh", "mksh", "dash", "ash", "yash", "sh"];

fn choose(shell: Option<&str>, exists: impl Fn(&str) -> bool) -> String {
    if let Some(shell) = shell.map(str::trim).filter(|shell| shell.starts_with('/'))
        && let Some(name) = Path::new(shell).file_name().and_then(|name| name.to_str())
        && POSIX_SHELLS.contains(&name)
        && exists(shell)
    {
        return shell.to_owned();
    }
    ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|candidate| exists(candidate))
        .unwrap_or("/bin/sh")
        .to_owned()
}

/// Whether `shell` is zsh, whose `-f` leaves out the user's start-up files.
pub fn is_zsh(shell: &str) -> bool {
    Path::new(shell).file_name().is_some_and(|name| name == "zsh")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_users_shell_when_it_reads_posix_syntax() {
        let all = |_: &str| true;
        assert_eq!(choose(Some("/usr/bin/zsh"), all), "/usr/bin/zsh");
        assert_eq!(choose(Some("/bin/bash"), all), "/bin/bash");
        assert_eq!(choose(Some("/usr/local/bin/dash"), all), "/usr/local/bin/dash");
    }

    #[test]
    fn otherwise_bash_and_then_sh() {
        let bash = |path: &str| path == "/usr/bin/bash";
        assert_eq!(choose(Some("/usr/bin/fish"), bash), "/usr/bin/bash");
        assert_eq!(choose(Some("/opt/nu"), bash), "/usr/bin/bash");
        assert_eq!(choose(None, bash), "/usr/bin/bash");
        assert_eq!(choose(Some("zsh"), bash), "/usr/bin/bash", "not a path");
        // Named, but not installed.
        assert_eq!(choose(Some("/bin/zsh"), bash), "/usr/bin/bash");
        assert_eq!(choose(Some("/usr/bin/fish"), |_| false), "/bin/sh");
    }

    #[test]
    fn zsh_is_known_by_name() {
        assert!(is_zsh("/bin/zsh"));
        assert!(is_zsh("/usr/local/bin/zsh"));
        assert!(!is_zsh("/bin/bash"));
    }
}
