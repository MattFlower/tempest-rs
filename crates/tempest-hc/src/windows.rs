//! Machines that run Windows itself, where there is no `/bin/sh`.
//!
//! herdr-core starts programs there directly, whichever shell ssh gives. But
//! what Tempest runs on hosts is written for a POSIX shell, and Git for
//! Windows, without which no worktree can be made anyway, comes with one. On a
//! machine that has no `/bin/sh` and says it is Windows, that one stands in:
//! see `HcClient::exec_argv`.
//!
//! Paths there are written `C:/Users/me`, as git prints them. herdr-core,
//! Windows' own programs and that shell all take them so. The shell itself
//! would say `/c/Users/me`, which only it understands, so scripts are given a
//! `$HOME` and a `pwd` that say it the other way.

use std::collections::BTreeMap;

use base64::Engine;

use crate::{ExecOutput, HcError};

/// Says whether this is Windows; [`parse_look`] reads the answer.
pub(crate) const LOOK_SCRIPT: &str = include_str!("look_for_windows.ps1");
const MARKER: &str = "TEMPEST_WINDOWS";
/// What a script travels in. As an argument it would be read by two sets of
/// quoting rules on the way, which disagree about `'`, `*` and a leading `@`.
const CARRIER: &str = "TEMPEST_SH";
/// `HcError::kind` when a machine runs Windows and has no Git for Windows.
pub const NO_GIT_FOR_WINDOWS: &str = "no_git_for_windows";
/// `HcError::kind` when a machine runs Windows and what was asked of it is not
/// for Windows (`HcClient::posix_only`): [`not_there`].
pub const NOT_ON_WINDOWS: &str = "not_on_windows";
/// `HcError::kind` when a machine was asked what it runs, and did not get to
/// the end of its answer.
pub const NO_ANSWER: &str = "platform_unknown";

/// Says that a machine needs it.
pub fn needs_git(machine: &str) -> String {
    format!("{machine} runs Windows, where Tempest needs Git for Windows (gitforwindows.org)")
}

/// Refuses what is not for Windows.
pub(crate) fn not_there(machine: &str) -> HcError {
    HcError::Refused {
        kind: NOT_ON_WINDOWS.to_owned(),
        message: format!("{machine} runs Windows, where Tempest cannot do this yet"),
    }
}

/// A machine that runs Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsMachine {
    /// `x86_64` or `arm64`.
    pub arch: String,
    /// The account's home folder: `C:/Users/me`.
    pub home: String,
    /// Where Git for Windows is.
    pub git_root: Option<String>,
}

/// Arguments that have PowerShell run a script, which needs no quoting.
pub fn powershell_argv(script: &str) -> Vec<String> {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    // The one that comes with every Windows. Its execution policy is about
    // script files, and this is none.
    let start = "powershell.exe -NoLogo -NoProfile -NonInteractive";
    start.split(' ').chain(["-EncodedCommand", &encoded]).map(str::to_owned).collect()
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// What [`LOOK_SCRIPT`] found, `None` if it is not Windows.
pub(crate) fn read_look(
    machine: &str,
    looked: &ExecOutput,
) -> Result<Option<WindowsMachine>, HcError> {
    // Half an answer would be one without Git.
    if !looked.succeeded() || looked.truncated {
        return Err(HcError::Refused {
            kind: NO_ANSWER.to_owned(),
            message: format!("{machine} did not say what it runs"),
        });
    }
    Ok(parse_look(&String::from_utf8_lossy(&looked.stdout)))
}

fn parse_look(printed: &str) -> Option<WindowsMachine> {
    let mut lines = printed.lines().map(str::trim_end);
    lines.find(|line| *line == MARKER)?;
    let mut path = || {
        let path = lines.next()?.replace('\\', "/");
        let path = path.trim_end_matches('/');
        // The root of a drive: `D:` alone is not a full path.
        Some(if path.ends_with(':') { format!("{path}/") } else { path.to_owned() })
    };
    let arch = match path()?.as_str() {
        "AMD64" => "x86_64".to_owned(),
        "ARM64" => "arm64".to_owned(),
        other => other.to_owned(),
    };
    let home = path().filter(|home| !home.is_empty())?;
    // An empty line, if there is none; no line, and the answer is not whole.
    let git_root = Some(path()?).filter(|root| !root.is_empty());
    Some(WindowsMachine { arch, home, git_root })
}

/// Whether a program is one that Windows does not have, or may have where
/// herdr-core does not find it.
pub(crate) fn needs_git_for_windows(argv: &[&str]) -> bool {
    matches!(argv.first(), Some(&("/bin/sh" | "sh" | "env" | "mkdir" | "git")))
}

impl WindowsMachine {
    /// What to run instead of `argv` ([`needs_git_for_windows`]), and the
    /// variables it needs. `None` without Git for Windows.
    pub(crate) fn instead_of(
        &self,
        argv: &[&str],
        env: &BTreeMap<String, String>,
    ) -> Option<(Vec<String>, BTreeMap<String, String>)> {
        let root = self.git_root.as_deref()?;
        let mut env = env.clone();
        if let ["git", arguments @ ..] = argv {
            let git = [format!("{root}/cmd/git.exe")];
            let arguments = arguments.iter().map(|argument| (*argument).to_owned());
            return Some((git.into_iter().chain(arguments).collect(), env));
        }
        let (script, arguments) = match argv {
            // After the script comes the name it goes by, which none asks for.
            ["/bin/sh" | "sh", "-c", script, rest @ ..] => {
                (*script, rest.get(1..).unwrap_or_default())
            }
            _ => ("exec \"$@\"", argv),
        };
        let arguments: String =
            arguments.iter().map(|argument| format!(" {}", quoted(argument))).collect();
        let home = quoted(&self.home);
        let carried = format!(
            "unset {CARRIER}\nHOME={home}\npwd() {{ command pwd -W; }}\nset --{arguments}\n{script}"
        );
        env.insert(CARRIER.to_owned(), carried);
        // A login shell stays in the folder it is started in.
        env.insert("CHERE_INVOKING".to_owned(), "1".to_owned());
        let run = [format!("{root}/bin/sh.exe"), "-c".into(), format!("eval \"${CARRIER}\"")];
        Some((run.into(), env))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine() -> WindowsMachine {
        parse_look(
            "TEMPEST_WINDOWS\r\nAMD64\r\nC:\\Users\\Zoë O'Neil\r\nC:\\Program Files\\Git\\\r\n",
        )
        .unwrap()
    }

    #[test]
    fn what_a_windows_machine_says_of_itself_is_read() {
        assert_eq!(
            machine(),
            WindowsMachine {
                arch: "x86_64".into(),
                home: "C:/Users/Zoë O'Neil".into(),
                git_root: Some("C:/Program Files/Git".into()),
            }
        );
        let without_git = parse_look("TEMPEST_WINDOWS\nARM64\nC:\\Users\\me\n\n").unwrap();
        assert_eq!((without_git.arch.as_str(), without_git.git_root), ("arm64", None));
        let root = parse_look("TEMPEST_WINDOWS\nAMD64\nD:\\\n\n").unwrap();
        assert_eq!(root.home, "D:/");
        // Cut off before it says where Git is: not the same as having none.
        assert_eq!(parse_look("TEMPEST_WINDOWS\nAMD64\nC:\\Users\\me\n"), None);
        for other in ["", "TEMPEST_WINDOWS", "TEMPEST_WINDOWS\nAMD64\n\n\n", "AMD64\nC:\\\n"] {
            assert_eq!(parse_look(other), None, "{other:?}");
        }
    }

    #[test]
    fn a_script_and_its_arguments_reach_the_other_shell_whole() {
        // `pwd -W` is only Git for Windows' own.
        let script = "printf '<%s>' \"$HOME\" \"$@\"; printf '%s' \"${TEMPEST_SH-gone}\"";
        let awkward = ["it's", "a\"b", "*", "@x", "c:\\d\\", "", "two\nlines", "é $HOME `x`"];
        let argv = [&["/bin/sh", "-c", script, "_"], &awkward[..]].concat();
        let given = BTreeMap::from([("OWN".to_owned(), "kept".to_owned())]);
        let (run, env) = machine().instead_of(&argv, &given).unwrap();
        assert_eq!(run, ["C:/Program Files/Git/bin/sh.exe", "-c", "eval \"$TEMPEST_SH\""]);
        assert_eq!(env["OWN"], "kept");
        let ran =
            std::process::Command::new("/bin/sh").args(&run[1..]).envs(&env).output().unwrap();
        let expected: String = ["C:/Users/Zoë O'Neil"]
            .iter()
            .chain(&awkward)
            .map(|word| format!("<{word}>"))
            .collect();
        assert_eq!(String::from_utf8(ran.stdout).unwrap(), format!("{expected}gone"));
    }

    #[test]
    fn programs_only_a_posix_system_has_are_run_by_the_other_shell() {
        let none = BTreeMap::new();
        let (run, env) = machine().instead_of(&["env", "A=it's", "git"], &none).unwrap();
        assert_eq!(run[0], "C:/Program Files/Git/bin/sh.exe");
        assert!(env[CARRIER].ends_with("set -- 'env' 'A=it'\\''s' 'git'\nexec \"$@\""), "{env:?}");
        let (run, env) = machine().instead_of(&["git", "status"], &none).unwrap();
        assert_eq!(run, ["C:/Program Files/Git/cmd/git.exe", "status"]);
        assert!(env.is_empty());
        assert!(needs_git_for_windows(&["mkdir", "x"]));
        assert!(!needs_git_for_windows(&["powershell.exe"]) && !needs_git_for_windows(&[]));
        let without_git = WindowsMachine { git_root: None, ..machine() };
        assert_eq!(without_git.instead_of(&["git"], &none), None);
    }
}
