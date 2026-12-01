//! Other machines, reached over ssh.
//!
//! herdr-core does the reaching: a machine is one of its `machine`s, added
//! by an ssh target, and a terminal there is `machine/t7`. What is here is
//! Tempest's side: how a folder on another machine is named wherever a
//! workspace path is used, which folders the user has added, the host
//! aliases of `~/.ssh/config` to offer, and the line that starts an agent
//! there.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agents::{
    antigravity_args_override_settings, antigravity_remote_trust_settings, shell_quote,
};
use crate::config::{Paths, write_atomic};

const PREFIX: &str = "ssh://";

fn is_machine_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Whether a workspace path names a folder on another machine.
///
/// Workspace ids, saved tabs and terminal labels are keyed by path. A
/// path of this form keeps machines apart in all of them, and code that
/// mistakes one for a local path fails (no such file) rather than
/// touching a local folder of the same name.
pub fn is_host_path(path: &str) -> bool {
    path.starts_with(PREFIX)
}

/// `ssh://<machine>/<absolute path there>`; none for a name or a path
/// that would not survive the round trip.
pub fn host_path(machine: &str, absolute: &str) -> Option<String> {
    (is_machine_name(machine) && absolute.starts_with('/'))
        .then(|| format!("{PREFIX}{machine}{absolute}"))
}

/// The machine and the path there; none for a local or malformed path.
pub fn parse_host_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix(PREFIX)?;
    let slash = rest.find('/')?;
    let (machine, absolute) = rest.split_at(slash);
    is_machine_name(machine).then_some((machine, absolute))
}

/// The name to give a machine reached by `target` (`me@build.example.com:2222`
/// becomes `build-example-com`), in the letters herdr-core allows a name
/// (a-z, 0-9, `-` and `_`, at most 32) and never shaped like a terminal's
/// address (`t7`), which it would be taken for.
pub fn machine_name_for(target: &str) -> String {
    let host = target.rsplit_once('@').map_or(target, |(_, host)| host);
    let host = host.split_once(':').map_or(host, |(host, _)| host);
    let name: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let name: String = name.trim_matches('-').chars().take(32).collect();
    let name = name.trim_matches('-').to_owned();
    let like_a_terminal = name.strip_prefix('t').is_some_and(|rest| {
        let digits = rest.trim_end_matches(|c: char| c.is_ascii_lowercase());
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    });
    match name.as_str() {
        "" => "host".to_owned(),
        _ if like_a_terminal => format!("host-{name}"),
        _ => name,
    }
}

/// `name`, or `name-2`, `name-3`… if it is among `taken`, kept within
/// the length a name may have.
pub fn free_machine_name(name: &str, taken: &[String]) -> String {
    let mut candidate = name.to_owned();
    let mut number = 2;
    while taken.contains(&candidate) {
        let suffix = format!("-{number}");
        let stem: String = name.chars().take(32 - suffix.len()).collect();
        candidate = format!("{stem}{suffix}");
        number += 1;
    }
    candidate
}

/// A name ssh can be given as a destination and that is safe to pass as
/// an argument: no leading dash (it would be read as an option) and no
/// whitespace or control characters.
pub fn is_valid_ssh_destination(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('-')
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A folder on another machine that the user works in: a workspace whose
/// terminals and agents run there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostFolder {
    /// herdr-core's name for the machine.
    pub machine: String,
    /// Absolute path there.
    pub path: String,
    /// What the sidebar calls it.
    pub name: String,
}

impl HostFolder {
    /// Its workspace path. Stored folders always have one.
    pub fn workspace_path(&self) -> String {
        host_path(&self.machine, &self.path).unwrap_or_default()
    }
}

/// The folders on other machines, kept in `hosts.json` beside the settings.
/// The machines themselves are herdr-core's to remember.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostFolders {
    pub folders: Vec<HostFolder>,
    /// What tells this installation's terminals on a host from those of
    /// another Tempest that logs in to the same account: it names the
    /// herdr-core session used there. Made when the first host is added.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

fn file(paths: &Paths) -> PathBuf {
    paths.root().join("hosts.json")
}

impl HostFolders {
    /// Read the file. Missing or unreadable, there are none.
    pub fn load(paths: &Paths) -> HostFolders {
        let mut folders: HostFolders = std::fs::read(file(paths))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        folders.folders.retain(|folder| host_path(&folder.machine, &folder.path).is_some());
        folders
    }

    /// Write the file. Blocks: keep it off the main thread.
    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        write_atomic(&file(paths), text.as_bytes())
    }

    /// The herdr-core session this installation uses on hosts, making
    /// the id it is named after if there is none yet.
    pub fn remote_session(&mut self) -> String {
        let id = self
            .client_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_owned());
        format!("tempest-{id}")
    }

    /// Add a folder, named after its last part. Returns its workspace
    /// path; none if the machine's name or the path cannot be used. One
    /// already there is not added twice.
    pub fn add(&mut self, machine: &str, path: &str) -> Option<String> {
        let trimmed = if path.len() > 1 { path.trim_end_matches('/') } else { path };
        let workspace = host_path(machine, trimmed)?;
        if !self.folders.iter().any(|folder| folder.workspace_path() == workspace) {
            let name = trimmed.rsplit('/').find(|part| !part.is_empty()).unwrap_or("/").to_owned();
            self.folders.push(HostFolder {
                machine: machine.to_owned(),
                path: trimmed.to_owned(),
                name,
            });
        }
        Some(workspace)
    }

    pub fn remove(&mut self, workspace_path: &str) {
        self.folders.retain(|folder| folder.workspace_path() != workspace_path);
    }

    /// Forget a machine's folders, when the machine itself is forgotten.
    pub fn remove_machine(&mut self, machine: &str) {
        self.folders.retain(|folder| folder.machine != machine);
    }

    pub fn of<'a>(&'a self, machine: &'a str) -> impl Iterator<Item = &'a HostFolder> {
        self.folders.iter().filter(move |folder| folder.machine == machine)
    }

    pub fn find(&self, workspace_path: &str) -> Option<&HostFolder> {
        self.folders.iter().find(|folder| folder.workspace_path() == workspace_path)
    }
}

/// The shell line that starts a program on another machine as the user
/// would start it there: through their login shell, so that its start-up
/// files have set `PATH` and whatever else they set. Programs installed
/// under the home directory (`~/.local/bin`, a version manager) are not
/// on the path a bare remote command gets.
///
/// The login shell may not be a POSIX one (fish reads quotes its own
/// way), so it is given only a fixed line that every shell reads alike;
/// the program and its arguments travel in a variable, and are read by
/// `/bin/sh`, for which they are quoted.
pub fn login_line(program: &str, arguments: &[String]) -> String {
    let command = std::iter::once(program)
        .chain(arguments.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ");
    let carried = shell_quote(&format!("unset TEMPEST_RUN; exec {command}"));
    format!(
        "TEMPEST_RUN={carried}; export TEMPEST_RUN; exec \"${{SHELL:-/bin/sh}}\" -l -c 'exec /bin/sh -c \"$TEMPEST_RUN\"'"
    )
}

/// The program and arguments that start an agent on another machine:
/// `kind` is claude, codex, pi or antigravity; `resume` picks up its last
/// conversation in that folder; `configured` are the arguments the
/// settings give that agent; `folder` is the working directory on that
/// machine (used by Antigravity to trust the folder for this session only,
/// without touching its config). Nothing of this machine's is passed: no
/// hooks, no MCP server and no keys, which are files and secrets here.
pub fn agent_command(
    kind: &str,
    resume: bool,
    configured: &[String],
    folder: Option<&str>,
) -> Option<Vec<String>> {
    let (program, resuming): (&str, &[&str]) = match kind {
        "claude" => ("claude", &["-c"]),
        "codex" => ("codex", &["resume", "--last"]),
        "pi" => ("pi", &["--continue"]),
        "antigravity" => ("agy", &["--continue"]),
        _ => return None,
    };
    let mut arguments: Vec<String> = Vec::new();
    // Codex takes its subcommand first.
    if resume && kind == "codex" {
        arguments.extend(resuming.iter().map(|word| (*word).to_owned()));
    }
    if kind == "antigravity"
        && !antigravity_args_override_settings(configured)
        && let Some(settings) = folder.and_then(antigravity_remote_trust_settings)
    {
        arguments.extend(["--settings".to_owned(), settings]);
    }
    arguments.extend(configured.iter().cloned());
    if resume && kind != "codex" {
        arguments.extend(resuming.iter().map(|word| (*word).to_owned()));
    }
    Some(vec!["/bin/sh".to_owned(), "-c".to_owned(), login_line(program, &arguments)])
}

const MAX_INCLUDE_DEPTH: usize = 8;

/// Split a config line into words, honouring double quotes.
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        let (word, after) = match rest.strip_prefix('"') {
            Some(quoted) => match quoted.find('"') {
                Some(end) => (&quoted[..end], &quoted[end + 1..]),
                None => (quoted, ""),
            },
            None => {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                (&rest[..end], &rest[end..])
            }
        };
        out.push(word.to_owned());
        rest = after.trim_start();
    }
    out
}

/// `*` and `?` as a shell would match them within one name.
fn name_matches(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            name_matches(&pattern[1..], name)
                || (!name.is_empty() && name_matches(pattern, &name[1..]))
        }
        (Some(b'?'), Some(_)) => name_matches(&pattern[1..], &name[1..]),
        (Some(a), Some(b)) if a == b => name_matches(&pattern[1..], &name[1..]),
        _ => false,
    }
}

/// The files an `Include` names. ssh takes glob patterns there; in
/// practice they vary only in the last part (`config.d/*`).
fn included(pattern: &Path) -> Vec<PathBuf> {
    let last =
        pattern.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if !last.contains(['*', '?']) {
        return if pattern.is_file() { vec![pattern.to_owned()] } else { Vec::new() };
    }
    let Some(dir) = pattern.parent() else { return Vec::new() };
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            name_matches(last.as_bytes(), entry.file_name().to_string_lossy().as_bytes())
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

/// The host aliases in the user's ssh configuration, in the order ssh
/// reads them, for the "add a host" list. Only names are read: how a host
/// is reached (user, port, keys, jump hosts) stays ssh's business, which
/// is given the alias. Patterns (`*`, `?`, `!negated`) are not hosts.
pub fn ssh_config_hosts(config: &Path, home: &Path) -> Vec<String> {
    fn visit(
        file: &Path,
        depth: usize,
        home: &Path,
        seen: &mut HashSet<String>,
        hosts: &mut Vec<String>,
    ) {
        let Ok(text) = std::fs::read_to_string(file) else { return };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // `Keyword value` or `Keyword=value`.
            let end = line.find(|c: char| c.is_whitespace() || c == '=').unwrap_or(line.len());
            let keyword = line[..end].to_ascii_lowercase();
            let value = line[end..].trim_start().strip_prefix('=').unwrap_or(&line[end..]);
            let arguments = words(value);
            if keyword == "host" {
                for name in arguments {
                    if name.contains(['*', '?', '!']) || !is_valid_ssh_destination(&name) {
                        continue;
                    }
                    if seen.insert(name.clone()) {
                        hosts.push(name);
                    }
                }
            } else if keyword == "include" && depth < MAX_INCLUDE_DEPTH {
                for argument in arguments {
                    let pattern = match argument.strip_prefix("~/") {
                        Some(rest) => home.join(rest),
                        // Relative includes are relative to ~/.ssh for a user config.
                        None if Path::new(&argument).is_absolute() => PathBuf::from(&argument),
                        None => home.join(".ssh").join(&argument),
                    };
                    for file in included(&pattern) {
                        visit(&file, depth + 1, home, seen, hosts);
                    }
                }
            }
        }
    }
    let mut hosts = Vec::new();
    visit(config, 0, home, &mut HashSet::new(), &mut hosts);
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_path_round_trips_a_machine_and_an_absolute_path() {
        let path = host_path("a1b2c3", "/home/me/code/app").unwrap();
        assert_eq!(path, "ssh://a1b2c3/home/me/code/app");
        assert_eq!(parse_host_path(&path), Some(("a1b2c3", "/home/me/code/app")));
        assert_eq!(
            parse_host_path(&host_path("build.example.com", "/").unwrap()),
            Some(("build.example.com", "/"))
        );
    }

    #[test]
    fn local_paths_are_not_host_paths() {
        assert!(!is_host_path("/Users/me/code"));
        assert_eq!(parse_host_path("/Users/me/code"), None);
    }

    #[test]
    fn malformed_host_paths_are_refused() {
        assert_eq!(parse_host_path("ssh://"), None);
        assert_eq!(parse_host_path("ssh://hostonly"), None);
        assert_eq!(parse_host_path("ssh://bad id/x"), None);
        assert_eq!(parse_host_path("ssh://-o/x"), None);
        assert_eq!(host_path("bad/id", "/x"), None);
        assert_eq!(host_path("h", "relative"), None);
    }

    #[test]
    fn a_machine_is_named_after_where_it_is() {
        assert_eq!(machine_name_for("mini"), "mini");
        assert_eq!(machine_name_for("me@Build.Example.com:2222"), "build-example-com");
        assert_eq!(machine_name_for("me@10.0.0.7"), "10-0-0-7");
        // Never a terminal's address, never longer than a name may be.
        assert_eq!(machine_name_for("t7"), "host-t7");
        assert_eq!(machine_name_for("t12b"), "host-t12b");
        assert_eq!(machine_name_for("tower"), "tower");
        let long = machine_name_for("a-very-long-host-name.of.some.department.example.com");
        assert!(long.len() <= 32 && !long.ends_with('-'), "{long}");
        let taken = vec!["mini".to_owned(), "mini-2".to_owned(), long.clone()];
        assert_eq!(free_machine_name("mini", &taken), "mini-3");
        assert_eq!(free_machine_name("vps", &taken), "vps");
        let second = free_machine_name(&long, &taken);
        assert!(second.len() <= 32 && second.ends_with("-2"), "{second}");
        assert_eq!(machine_name_for("@@"), "host");
        assert!(host_path(&machine_name_for("we ird/host"), "/x").is_some());
    }

    #[test]
    fn folders_are_kept_once_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        assert_eq!(HostFolders::load(&paths), HostFolders::default());
        let mut folders = HostFolders::default();
        assert_eq!(folders.add("mini", "/home/me/app/").as_deref(), Some("ssh://mini/home/me/app"));
        assert_eq!(folders.add("mini", "/home/me/app").as_deref(), Some("ssh://mini/home/me/app"));
        assert_eq!(folders.add("mini", "/").as_deref(), Some("ssh://mini/"));
        assert_eq!(folders.add("mini", "relative"), None);
        assert_eq!(folders.add("vps", "/srv/site").as_deref(), Some("ssh://vps/srv/site"));
        let names: Vec<_> = folders.of("mini").map(|folder| folder.name.as_str()).collect();
        assert_eq!(names, ["app", "/"]);
        folders.save(&paths).unwrap();
        assert_eq!(HostFolders::load(&paths), folders);

        folders.remove("ssh://mini/");
        assert!(folders.find("ssh://mini/").is_none());
        folders.remove_machine("mini");
        assert_eq!(folders.folders.len(), 1);
        assert_eq!(
            folders.find("ssh://vps/srv/site").map(|folder| folder.name.as_str()),
            Some("site")
        );

        // A file someone wrote by hand: what cannot be a workspace is dropped.
        std::fs::write(
            dir.path().join("hosts.json"),
            r#"{"folders":[{"machine":"-o","path":"/x","name":"x"},{"machine":"ok","path":"/y","name":"y"}]}"#,
        )
        .unwrap();
        assert_eq!(HostFolders::load(&paths).folders.len(), 1);
    }

    #[test]
    fn an_agent_is_started_through_the_login_shell() {
        // Run by a real shell, the arguments arrive as they were given.
        let line = login_line(
            "printf",
            &["%s|".into(), "it's".into(), "two words".into(), "$HOME".into()],
        );
        let ran = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&line)
            .env("SHELL", "/bin/sh")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "it's|two words|$HOME|");
        // The variable that carried them is not left for the program.
        let line = login_line("sh", &["-c".into(), "echo \"[${TEMPEST_RUN-unset}]\"".into()]);
        let ran = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&line)
            .env("SHELL", "/bin/sh")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "[unset]");
        // A shell that reads quotes its own way is given nothing to misread:
        // an argument ending in a backslash, which fish would take to
        // escape the quote after it.
        if let Some(fish) = ["/opt/homebrew/bin/fish", "/usr/local/bin/fish", "/usr/bin/fish"]
            .iter()
            .find(|fish| std::path::Path::new(fish).exists())
        {
            let line = login_line("printf", &["%s|".into(), "ends\\".into(), "it's".into()]);
            let ran = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&line)
                .env("SHELL", fish)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&ran.stdout), "ends\\|it's|");
        }
        let folders = &mut HostFolders::default();
        let session = folders.remote_session();
        assert!(session.starts_with("tempest-") && session.len() == 20, "{session}");
        assert_eq!(folders.remote_session(), session);
    }

    #[test]
    fn an_agent_on_another_machine_is_its_plain_program() {
        let line = |kind: &str, resume: bool, configured: &[&str], folder: Option<&str>| {
            let configured: Vec<String> =
                configured.iter().map(|word| (*word).to_owned()).collect();
            agent_command(kind, resume, &configured, folder).map(|command| command[2].clone())
        };
        assert_eq!(
            line("claude", false, &[], Some("/home/me/app")).unwrap(),
            login_line("claude", &[])
        );
        assert_eq!(
            line("claude", true, &["--model", "opus"], Some("/home/me/app")).unwrap(),
            login_line("claude", &["--model".into(), "opus".into(), "-c".into()])
        );
        assert_eq!(
            line("codex", true, &["-m", "gpt"], Some("/home/me/app")).unwrap(),
            login_line("codex", &["resume".into(), "--last".into(), "-m".into(), "gpt".into()])
        );
        assert_eq!(
            line("antigravity", true, &[], None).unwrap(),
            login_line("agy", &["--continue".into()])
        );
        assert_eq!(
            line("antigravity", true, &[], Some("/home/me/app")).unwrap(),
            login_line(
                "agy",
                &[
                    "--settings".into(),
                    r#"{"trustedWorkspaces":["/home/me/app"]}"#.into(),
                    "--continue".into(),
                ]
            )
        );
        assert_eq!(
            line(
                "antigravity",
                false,
                &["--settings", r#"{"effort":"high"}"#],
                Some("/home/me/app")
            )
            .unwrap(),
            login_line("agy", &["--settings".into(), r#"{"effort":"high"}"#.into()])
        );
        assert_eq!(line("shell", false, &[], None), None);
    }

    fn config(home: &Path, files: &[(&str, &str)]) {
        for (name, text) in files {
            let file = home.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
    }

    #[test]
    fn concrete_aliases_are_listed_in_order_and_patterns_skipped() {
        let home = tempfile::tempdir().unwrap();
        config(
            home.path(),
            &[(
                ".ssh/config",
                "# comment\nHost mini mbp\n  HostName 10.0.0.2\nHost *.internal !bastion\n  User me\n\
                 Host=\"quoted name\"\nhost lower\nHost *\n  ServerAliveInterval 30\nHost mini\n",
            )],
        );
        let hosts = ssh_config_hosts(&home.path().join(".ssh/config"), home.path());
        assert_eq!(hosts, ["mini", "mbp", "lower"]);
    }

    #[test]
    fn includes_are_followed_relative_to_the_ssh_directory_with_globs() {
        let home = tempfile::tempdir().unwrap();
        config(
            home.path(),
            &[
                (".ssh/config", "Include config.d/*\nInclude ~/work/ssh\nHost top\n"),
                (".ssh/config.d/a", "Host from-a\n"),
                (".ssh/config.d/b", "Host from-b\n"),
                ("work/ssh", "Host work\n"),
            ],
        );
        let hosts = ssh_config_hosts(&home.path().join(".ssh/config"), home.path());
        assert_eq!(hosts, ["from-a", "from-b", "work", "top"]);
    }

    #[test]
    fn an_include_cycle_ends_and_an_option_is_never_offered_as_a_host() {
        let home = tempfile::tempdir().unwrap();
        config(
            home.path(),
            &[(".ssh/config", "Include config\nHost a\nHost -oProxyCommand=evil ok\n")],
        );
        let hosts = ssh_config_hosts(&home.path().join(".ssh/config"), home.path());
        assert_eq!(hosts, ["a", "ok"]);
        assert!(ssh_config_hosts(&home.path().join("none"), home.path()).is_empty());
    }
}
