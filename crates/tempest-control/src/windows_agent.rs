//! What starts a coding agent on a host that runs Windows.
//!
//! On other hosts an agent is started through the login shell, for the `PATH`
//! its start-up files set. Windows keeps that with the system, and its shells
//! do not pass every argument on whole, so there herdr-core starts the agent's
//! program itself (`host_launch`).

use std::time::Duration;

use tempest_hc::windows::powershell_argv;

use crate::types::AgentKind;

/// Says how to start the program named in `$name`.
const FIND_SCRIPT: &str = include_str!("find_agent.ps1");
/// What [`FIND_SCRIPT`] ends with when the agent is not there.
const MISSING: i32 = 3;
/// What it ends with when it cannot tell how to start the agent.
const NO_TELLING: i32 = 4;
/// PowerShell can take seconds to start on a busy machine.
pub const WITHIN: Duration = Duration::from_secs(30);

/// Windows takes 32,767 UTF-16 units on a command line. Some are left for
/// what herdr-core puts around it.
const MAX_COMMAND_LINE: usize = 32_000;

/// Makes the folder `$2` for a prompt under `.tempest/prompts` in the folder
/// `$1`, where git does not list it. It is always a new one, and no link leads
/// to it, so what is written in it replaces nothing.
pub(crate) const MAKE_PROMPT_FOLDER_SCRIPT: &str = "\
set -eu
for folder in \"$1/.tempest\" \"$1/.tempest/prompts\"; do
  if [ -L \"$folder\" ] || [ ! -d \"$folder\" ]; then mkdir -- \"$folder\"; fi
done
umask 077
mkdir -- \"$folder/$2\"
printf '*\\n' > \"$folder/$2/.gitignore\"";

/// Argv that asks a host that runs Windows how `program` is started there;
/// [`read_found`] reads the answer.
pub fn find_argv(program: &str) -> Vec<String> {
    powershell_argv(&format!("$name = '{program}'\n{FIND_SCRIPT}"))
}

/// How an agent is started, from the exit code and output of [`find_argv`]: its
/// program, and what comes before its own arguments. `None` if it is not
/// installed on `machine`.
pub fn read_found(
    machine: &str,
    agent: AgentKind,
    code: Option<i32>,
    said: &str,
) -> Result<Option<Vec<String>>, String> {
    let agent = agent.default_label();
    let said = said.trim();
    match code {
        Some(0) if !said.is_empty() => Ok(Some(said.lines().map(str::to_owned).collect())),
        Some(MISSING) => Ok(None),
        Some(NO_TELLING) => Err(format!(
            "{agent} is installed on {machine} as {said}, which Tempest cannot tell how to start"
        )),
        _ => Err(format!("{machine} did not say whether {agent} is installed there")),
    }
}

/// Whether Windows can start a program with this command line: each word is
/// quoted, and what is special in one is escaped.
pub(crate) fn fits(words: &[String]) -> bool {
    let length = |word: &String| {
        word.encode_utf16().count() + word.matches(['"', '\\']).count() + "\"\" ".len()
    };
    words.iter().map(length).sum::<usize>() <= MAX_COMMAND_LINE
}

/// Where in its worktree a prompt is saved whose folder is called `name`.
pub(crate) fn saved_prompt_path(name: &str) -> String {
    format!(".tempest/prompts/{name}/prompt.md")
}

/// What an agent is asked instead of the prompt saved there.
pub(crate) fn read_saved_prompt(name: &str) -> String {
    format!(
        "What you are asked to do is in the file {} in this folder, being too long for a command \
         line on Windows. Read all of that file first, then do what it says.",
        saved_prompt_path(name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_is_measured_as_windows_does() {
        let fits = |word: &str, times: usize| fits(&["a.exe".to_owned(), word.repeat(times)]);
        assert!(fits("x", 31_989) && !fits("x", 31_990));
        // Escapes count, and so do both halves of a surrogate pair.
        for double in ["\"", "\\", "😀"] {
            assert!(fits(double, 15_994) && !fits(double, 15_995), "{double}");
        }
    }

    #[test]
    fn what_a_host_says_of_an_agent_is_read() {
        let read = |code, said: &str| read_found("box", AgentKind::Claude, code, said);
        let npm = "C:\\Program Files\\nodejs\\node.exe\nC:\\Users\\me\\npm\\cli.js\n";
        assert_eq!(
            read(Some(0), npm).unwrap().unwrap(),
            ["C:\\Program Files\\nodejs\\node.exe", "C:\\Users\\me\\npm\\cli.js"]
        );
        assert_eq!(read(Some(MISSING), "").unwrap(), None);
        let unclear = read(Some(NO_TELLING), "C:\\claude.cmd\n").unwrap_err();
        assert!(unclear.starts_with("Claude is installed on box as C:\\claude.cmd,"), "{unclear}");
        for code in [Some(0), Some(1), None] {
            assert!(read(code, "").is_err(), "{code:?}");
        }
    }

    #[test]
    fn a_prompts_folder_is_new_and_hidden_from_git() {
        let folder = tempfile::tempdir().unwrap();
        let make = |folder: &std::path::Path, name: &str| {
            let made = std::process::Command::new("/bin/sh")
                .args(["-c", MAKE_PROMPT_FOLDER_SCRIPT, "_"])
                .arg(folder)
                .arg(name)
                .output()
                .unwrap();
            made.status.success()
        };
        assert!(make(folder.path(), "one") && make(folder.path(), "two"));
        assert!(!make(folder.path(), "two"), "there already");
        let prompts = folder.path().join(".tempest/prompts");
        assert_eq!(std::fs::read_to_string(prompts.join("two/.gitignore")).unwrap(), "*\n");
        assert_eq!(folder.path().join(saved_prompt_path("two")), prompts.join("two/prompt.md"));
        // A link that is part of the repository could lead anywhere.
        let linked = tempfile::tempdir().unwrap();
        std::fs::create_dir(linked.path().join(".tempest")).unwrap();
        std::os::unix::fs::symlink(folder.path(), linked.path().join(".tempest/prompts")).unwrap();
        assert!(!make(linked.path(), "three") && !folder.path().join("three").exists());
    }
}
