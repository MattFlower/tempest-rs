//! Whether what runs in an agent's terminal is still the agent
//! (docs/companion-api.md, "Never a shell"). Input from a phone goes
//! nowhere else.

use tempest_control::types::AgentKind;
use tempest_hc::HcTerminal;

/// Programs that run what is typed into them.
const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ash", "ksh", "mksh", "tcsh", "csh", "nu", "xonsh",
    "elvish", "pwsh", "osh", "ysh",
];
/// Programs that run the script named after them.
const INTERPRETERS: &[&str] = &["node", "bun", "deno"];

/// Whether the terminal runs the agent it is labelled as, and nothing
/// else. Everything that is not recognised counts as not the agent.
pub fn is_the_agent(terminal: &HcTerminal, kind: AgentKind) -> bool {
    let Some(foreground) = terminal.foreground.as_ref() else {
        return false;
    };
    // Tempest starts an agent with `exec`, so it is the very process the
    // terminal started. Anything with the keyboard that is another one (a
    // shell a wrapper started, an editor) is not it.
    if !terminal.is_live() || terminal.pid.is_none() || terminal.pid != Some(foreground.pid) {
        return false;
    }
    let launched = launched_program(&terminal.argv);
    let expected = |name: &str| {
        let name = name.strip_suffix(".js").unwrap_or(name);
        programs(kind).contains(&name) || launched.as_deref() == Some(name)
    };
    // A wrapper named for a shell would pass for the agent once it became
    // that shell.
    candidates(&foreground.argv)
        .iter()
        .any(|name| !SHELLS.contains(&name.as_str()) && expected(name))
}

fn programs(kind: AgentKind) -> &'static [&'static str] {
    match kind {
        AgentKind::Claude => &["claude"],
        AgentKind::Codex => &["codex"],
        AgentKind::Pi => &["pi"],
        AgentKind::Antigravity => &["agy", "antigravity"],
        AgentKind::Vibe => &["vibe"],
    }
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// What a command line may be said to be running. A shell or an
/// interpreter counts only as the script it was given by name.
fn candidates(argv: &[String]) -> Vec<String> {
    let Some(first) = argv.first() else {
        return Vec::new();
    };
    // A login shell is `-zsh`.
    let name = base(first).trim_start_matches('-');
    let lower = name.to_ascii_lowercase();
    if SHELLS.contains(&lower.as_str())
        || INTERPRETERS.contains(&lower.as_str())
        || lower.starts_with("python")
    {
        // The script must come straight after it: with an option in
        // between, such as `-c` or `-i`, it is not known what that is.
        return argv
            .get(1)
            .filter(|script| !script.starts_with('-'))
            .map(|script| base(script).to_owned())
            .into_iter()
            .collect();
    }
    let mut found = vec![name.to_owned()];
    // A program that names itself (`pi - ~/code/app`).
    found.extend(first.split_whitespace().next().map(|word| base(word).to_owned()));
    found
}

/// The program in Tempest's launch line, `<shell> -lic "exec '<program>' …"`.
fn launched_program(argv: &[String]) -> Option<String> {
    match argv {
        [_, option, line] if option == "-lic" => {
            let quoted = line.strip_prefix("exec '")?;
            let (program, _) = quoted.split_once('\'')?;
            Some(base(program).to_owned()).filter(|name| !name.is_empty())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempest_hc::Foreground;

    fn terminal(launch: &[&str], pid: u32, foreground: &[&str]) -> HcTerminal {
        HcTerminal {
            state: "live".into(),
            pid: Some(7),
            argv: launch.iter().map(|a| (*a).to_owned()).collect(),
            foreground: Some(Foreground {
                pid,
                argv: foreground.iter().map(|a| (*a).to_owned()).collect(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    const CLAUDE: &[&str] = &["/bin/zsh", "-lic", "exec '/Users/me/.local/bin/claude' '--x'"];

    #[test]
    fn agents_are_recognised() {
        let yes = |launch: &[&str], kind, argv: &[&str]| {
            assert!(is_the_agent(&terminal(launch, 7, argv), kind), "{argv:?}");
        };
        yes(CLAUDE, AgentKind::Claude, &["/Users/me/.local/bin/claude", "--settings", "s.json"]);
        yes(CLAUDE, AgentKind::Claude, &["claude"]);
        yes(&[], AgentKind::Codex, &["/opt/vendor/aarch64/bin/codex", "-c", "x"]);
        yes(&[], AgentKind::Codex, &["node", "/opt/homebrew/bin/codex"]);
        yes(&[], AgentKind::Codex, &["node", "/x/@openai/codex/bin/codex.js"]);
        yes(&[], AgentKind::Pi, &["pi - ~/code/app"]);
        yes(&[], AgentKind::Antigravity, &["/usr/local/bin/agy"]);
        // A wrapper the user set as the agent's path.
        let wrapper = &["/bin/zsh", "-lic", "exec '/Users/me/bin/my-claude' '--x'"];
        yes(wrapper, AgentKind::Claude, &["/bin/bash", "/Users/me/bin/my-claude", "--x"]);
        yes(wrapper, AgentKind::Claude, &["/Users/me/bin/my-claude"]);
    }

    #[test]
    fn nothing_else_is() {
        let no = |argv: &[&str]| {
            assert!(!is_the_agent(&terminal(CLAUDE, 7, argv), AgentKind::Claude), "{argv:?}");
        };
        // Still starting; a shell it became; another program altogether.
        no(CLAUDE);
        no(&["-zsh"]);
        no(&["/bin/bash", "-i"]);
        no(&["bash", "--rcfile", "claude"]);
        no(&["/bin/sh", "-c", "claude"]);
        no(&["vim", "claude"]);
        no(&["python3"]);
        no(&["node"]);
        no(&["node", "-i", "claude"]);
        no(&["/usr/bin/ssh", "host"]);
        no(&["codex"]);
        no(&[]);
        // The agent's name, but not the program the terminal started.
        assert!(!is_the_agent(&terminal(CLAUDE, 8, &["claude"]), AgentKind::Claude));
        // A "wrapper" that is a shell.
        let shell = &["/bin/zsh", "-lic", "exec '/bin/bash' '-i'"];
        assert!(!is_the_agent(&terminal(shell, 7, &["/bin/bash", "-i"]), AgentKind::Claude));
        assert!(!is_the_agent(&terminal(shell, 7, &["/bin/bash"]), AgentKind::Claude));
        // Ended, or not said what runs there.
        let mut ended = terminal(CLAUDE, 7, &["claude"]);
        ended.state = "finished".into();
        assert!(!is_the_agent(&ended, AgentKind::Claude));
        let mut unsaid = terminal(CLAUDE, 7, &["claude"]);
        unsaid.foreground = None;
        assert!(!is_the_agent(&unsaid, AgentKind::Claude));
    }
}
