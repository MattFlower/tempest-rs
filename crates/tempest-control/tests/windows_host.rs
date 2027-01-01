//! On a real machine that runs Windows, reached over ssh: all that Tempest
//! does there to have an agent work on a ticket.
//!
//! `TEMPEST_TEST_WINDOWS_HOST` is what the herdr-core at `HC_SOCKET` calls that
//! machine; without it this is skipped. `.github/workflows/windows-host.yml`
//! runs it. It needs Git for Windows and Node.js there, and a share that the
//! account may write to, [`SHARE`]. It leaves files in both and in the account's
//! home folder: use ones made for it.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use tempest_control::host_images::HostImageFolder;
use tempest_control::host_launch::{
    HostAgentLaunchRequest, HostAgentOptions, prepare_host_agent_launch_with, probe_host_helpers,
};
use tempest_control::placement::host_worktrees::{
    self, BranchAt, Cloned, HostRemoval, HostRunner, StartHostWorktree,
};
use tempest_control::placement::{HcRunner, host_load, hosts};
use tempest_control::service::{Caller, Control};
use tempest_control::types::{AgentKind, ControlError, LaunchAgentParams};
use tempest_control::windows_agent;
use tempest_core::agents::AgentCommand;
use tempest_core::config::{AppConfig, Paths};
use tempest_core::host_os::HostOs;
use tempest_core::issue::ImageFolder;
use tempest_hc::windows::NOT_ON_WINDOWS;
use tempest_hc::{HcClient, HcError, RunParams};

const WITHIN: Duration = Duration::from_secs(120);
/// A network share, on the machine itself.
const SHARE: &str = "//localhost/Tempest";

/// A repository with one commit where `git@example.test:team/app.git` leads,
/// and stand-ins for agents, installed as npm installs them: two as Codex and Pi
/// are, one as Claude is, which is only looked for. What the others are started
/// with is written down in the folder they are started in.
const SET_UP: &str = r##"set -eu
cd ~
rm -rf set-up tempest && mkdir set-up && cd set-up
git config --global user.name Test
git config --global user.email test@example.com
git init -q -b main seed
echo one > seed/a.txt
git -C seed add a.txt
git -C seed commit -q -m one
git clone -q --bare seed app.git
git config --global "url.$(pwd)/app.git.insteadOf" git@example.test:team/app.git
mkdir agents && cd agents
cat > package.json <<'END'
{
  "name": "stand-in",
  "version": "1.0.0",
  "bin": { "claude": "cli.js", "codex": "cli.js", "pi": "native.exe" }
}
END
: > native.exe
cat > cli.js <<'END'
#!/usr/bin/env node
const fs = require("fs");
const said = { args: process.argv.slice(2), host: process.env.TEMPEST_WORKTREE_NAME };
fs.writeFileSync(".said.tmp", JSON.stringify(said));
fs.renameSync(".said.tmp", ".said.json");
setTimeout(() => {}, 600000);
END
export npm_config_prefix="$APPDATA\\npm"
mkdir -p "$npm_config_prefix"
rm -f "$npm_config_prefix/vibe.exe" ~/.local/bin/vibe.cmd
npm install --silent --global "./$(npm pack --silent)"
# Another one, written by hand.
printf '%s\r\n' '@echo off' 'rem node "%~dp0old.js" %*' \
  'echo Not: node "%~dp0old.js" %*' 'if exist "%~dp0\node.exe" (' \
  '  "%~dp0\node.exe"  "%~dp0new.js" %*' ') else (' '  @call node "%~dp0new.js" %*' ')' \
  > "$npm_config_prefix/agy.cmd"
: > "$npm_config_prefix/old.js"
: > "$npm_config_prefix/new.js"
# One that is on no `Path`.
cd ~/set-up && mkdir stale
: > stale/vibe.exe
"##;

struct Windows {
    client: HcClient,
    machine: String,
    runner: HcRunner,
}

impl Windows {
    fn sh(&self, script: &str, arguments: &[&str]) -> String {
        let argv = [&["/bin/sh", "-c", script, "_"], arguments].concat();
        let ran = self.runner.run(&argv, None, WITHIN).unwrap();
        assert!(ran.succeeded(), "{script}: {:?} {}{}", ran.code, ran.stdout, ran.stderr);
        ran.stdout
    }

    /// What starts an agent in a worktree, on the machine at `target`.
    fn prepare(
        &self,
        agent: AgentKind,
        folder: &str,
        prompt: &str,
        target: &str,
    ) -> Result<AgentCommand, String> {
        let path = hosts::host_path(&self.machine, folder).unwrap();
        let config = AppConfig::default();
        let request = HostAgentLaunchRequest {
            machine: &self.machine,
            remote_folder: folder,
            remote_cwd: folder,
            worktree_path: &path,
            folder_name: "tem-1",
            terminal_id: "1",
            kind: agent.as_str(),
            resume: false,
            session_id: None,
            require_exact_session: false,
            expected_session_sha256: None,
            prompt: Some(prompt),
            config: &config,
            forward_keys: false,
            secrets: None,
            known_helpers: None,
        };
        let options = HostAgentOptions { approved_target: Some(target), ..Default::default() };
        Ok(prepare_host_agent_launch_with(&self.client, &request, &options)?.command)
    }

    /// Start an agent in a worktree as Tempest does; returns the terminal, and
    /// what it was started with.
    fn launch(&self, agent: AgentKind, folder: &str, prompt: &str) -> (String, Vec<String>) {
        let machines = self.client.machines().unwrap();
        let machine = machines.iter().find(|known| known.name == self.machine).unwrap();
        let command = self.prepare(agent, folder, prompt, &machine.target).unwrap();
        assert!(command.hooks_disabled_reason.unwrap().contains("not available for Windows"));
        self.sh("rm -f -- \"$1/.said.json\"", &[folder]);
        let terminal = self
            .client
            .run(RunParams {
                argv: command.command,
                cwd: Some(folder.to_owned()),
                env: command.env,
                labels: BTreeMap::new(),
                cols: 100,
                rows: 30,
                on: Some(self.machine.clone()),
            })
            .unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        let said = loop {
            let said = self.sh("cat -- \"$1/.said.json\" 2>/dev/null || :", &[folder]);
            if !said.is_empty() {
                break said;
            }
            let screen = self.client.read(&terminal.address, 30);
            assert!(Instant::now() < until, "it never started: {screen:?}");
            std::thread::sleep(Duration::from_millis(200));
        };
        let said: serde_json::Value = serde_json::from_str(&said).unwrap();
        assert_eq!(said["host"], "tem-1", "its environment");
        (terminal.address, serde_json::from_value(said["args"].clone()).unwrap())
    }
}

#[test]
fn a_ticket_is_worked_on_on_a_windows_host() {
    let Ok(machine) = std::env::var("TEMPEST_TEST_WINDOWS_HOST") else {
        eprintln!("skipped: TEMPEST_TEST_WINDOWS_HOST is not set");
        return;
    };
    let client = HcClient::connect_socket(&tempest_hc::socket_path("")).unwrap();
    let runner = HcRunner { client: client.clone(), machine: machine.clone() };
    let windows = Windows { client: client.clone(), machine: machine.clone(), runner };
    let runner = &windows.runner;

    // 1. What it is.
    let status = probe_host_helpers(&client, &machine, "0.0.0").unwrap();
    assert_eq!(status.os(), Some(HostOs::Windows), "{status:?}");
    let home = status.home();
    assert_eq!(host_worktrees::home_dir(runner).unwrap(), home);
    assert!(hosts::is_full_path_there(home) && home.contains(":/"), "{home}");
    let load = host_load(&client, &machine).expect("its load");
    assert!(load.load <= f64::from(load.cores + 1), "{load:?}");
    // Something that is wrong with what was asked is said as it is elsewhere.
    let error = runner.run(&["git", "status"], Some("C:/no/such"), WITHIN).unwrap_err();
    assert!(error.contains("C:/no/such"), "{error}");
    let failed = runner.run(&["/bin/sh", "-c", "echo why >&2; exit 7"], None, WITHIN).unwrap();
    assert_eq!((failed.code, failed.stderr.trim()), (Some(7), "why"));

    // 2. The repository is cloned, and a worktree made in it.
    windows.sh(SET_UP, &[]);
    let origin = Some("git@example.test:team/app.git");
    let (main, cloned) = host_worktrees::ensure_checkout(runner, origin).unwrap();
    assert_eq!((main.clone(), cloned), (format!("{home}/tempest/repos/app"), Cloned::New));
    assert_eq!(host_worktrees::ensure_checkout(runner, origin).unwrap().0, main);
    let start = |name: &str, prepare_script: &str| {
        let start = StartHostWorktree {
            repo: Some(main.clone()),
            accepted: None,
            origin: None,
            name: name.to_owned(),
            branch: Some(format!("me/{name}")),
            use_existing_branch: false,
            start_from: None,
            prepare_script: Some(prepare_script.to_owned()),
            skip_list: false,
        };
        host_worktrees::start_worktree(runner, &start).unwrap()
    };
    let started = start(
        "tem-1",
        "test -f a.txt\nprintf '%s' \"it's $(git branch --show-current)\" > prepared",
    );
    assert_eq!(started.prepare_error, None);
    assert_eq!(started.origin.as_deref(), origin);
    let folder = started.created.path.as_str();
    assert_eq!(folder, format!("{home}/tempest/worktrees/repos-app/tem-1"));
    assert_eq!(windows.sh("cat -- \"$1/prepared\"", &[folder]), "it's me/tem-1");
    let failed = start("tem-2", "echo no such luck; exit 5").prepare_error.unwrap();
    assert!(failed.contains("exit 5") && failed.contains("no such luck"), "{failed}");
    let listed = host_worktrees::list_worktrees(runner, &main).unwrap();
    assert_eq!(listed.worktrees.len(), 3, "{listed:?}");
    // Lines end in `\n` alone there too: a `\r` would be read as part of these.
    let is_first = |listed: &hosts::ListedHostWorktree| {
        listed.path == folder && listed.branch.as_deref() == Some("me/tem-1")
    };
    assert!(listed.worktrees.iter().any(is_first), "{listed:?}");
    let taken = host_worktrees::taken_names(runner, &main).unwrap();
    assert!(taken.branches.contains(&"me/tem-1".to_owned()), "{:?}", taken.branches);
    assert!(taken.worktrees.contains(&"tem-2".to_owned()), "{:?}", taken.worktrees);
    let probe = host_worktrees::probe_repo(runner, folder).unwrap().unwrap();
    assert_eq!((probe.toplevel.as_str(), &probe.main), (folder, &main));
    let times = host_worktrees::worktree_timestamps(runner, &[folder]);
    assert!(matches!(&times[..], [(_, _, Some(_))]), "{times:?}");

    // A folder that is added goes by the capitals it has there, or by those it
    // was added in before.
    let find = |typed: &str, alike: &[&str]| {
        let windows_only = hosts::is_windows_only_path(typed);
        let path = hosts::typed_path_there(typed);
        let alike: Vec<String> = alike.iter().map(|path| path.to_string()).collect();
        let line = hosts::find_folder_line(&path, &alike, windows_only);
        let ran = runner.run(&["/bin/sh", "-c", &line], None, WITHIN).unwrap();
        ran.succeeded().then(|| hosts::found_folder(&path, &ran.stdout))
    };
    let (upper, lower) = (folder.to_uppercase(), folder.to_lowercase());
    assert_ne!(folder, lower);
    for typed in [folder, &upper, &format!("C{}", &lower[1..])] {
        assert_eq!(find(typed, &[]).as_deref(), Some(folder), "{typed}");
    }
    let other = format!("{home}/set-up");
    assert_eq!(find(folder, &[&other, &lower]), Some(lower.clone()));
    assert_eq!(find(&format!("{folder}-gone"), &[]), None);
    assert_eq!(find("C:/", &[]).as_deref(), Some("C:/"));
    // Two that differ in capitals alone, where a folder tells those apart.
    windows.sh(
        "set -e; mkdir ~/set-up/exact; cd ~/set-up/exact
        fsutil.exe file setCaseSensitiveInfo \"$(cygpath -wa .)\" enable
        mkdir App app",
        &[],
    );
    let (one, two) = (format!("{home}/set-up/exact/App"), format!("{home}/set-up/exact/app"));
    assert_eq!(find(&one, &[&two]), Some(one.clone()));
    assert_eq!(find(&two, &[&one]), Some(two.clone()));
    assert_eq!(find(&format!("{home}/set-up/exact/APP"), &[&one, &two]), None);
    // Also where the shell takes them for one, as it does on WSL's share, which
    // the account has none of: what it says of them there is put in its place.
    let confused = |path: &str, alike: &str| {
        let line = hosts::find_folder_line(path, &[alike.to_owned()], false);
        let asked = r#"[ "$kept" -ef "$folder" ]"#;
        assert!(line.contains(asked), "{line}");
        hosts::found_folder(path, &windows.sh(&line.replace(asked, "true"), &[]))
    };
    assert_eq!(confused(&one, &two), one);
    assert_eq!(confused(&two, &one), two);

    // The same on a network share, whose own name and server are left as typed,
    // whether written with forward slashes or backslashes.
    windows.sh("mkdir -p \"$1/Src/My App\" \"$1/Src/Zoë\"", &[SHARE]);
    let app = format!("{SHARE}/Src/My App");
    let share_bs = SHARE.replace('/', "\\");
    for typed in [
        format!("{SHARE}/Src/My App"),
        format!("{SHARE}/src/my app"),
        format!("{SHARE}/SRC//MY APP/"),
        format!("{share_bs}\\Src\\My App"),
        format!("{share_bs}\\src\\my app"),
        format!("{share_bs}\\SRC\\MY APP\\"),
    ] {
        assert_eq!(find(&typed, &[]), Some(app.clone()), "{typed}");
    }
    assert_eq!(find(&format!("{SHARE}/src/ZOË"), &[]), Some(format!("{SHARE}/Src/Zoë")));
    assert_eq!(find(&format!("{SHARE}/src/none"), &[]), None);
    assert_eq!(find(&format!("{SHARE}/"), &[]).as_deref(), Some(SHARE));
    assert_eq!(find(&share_bs, &[]).as_deref(), Some(SHARE));
    assert_eq!(find(&format!("{share_bs}\\"), &[]).as_deref(), Some(SHARE));
    let shouted = app.to_uppercase();
    assert_eq!(find(&shouted, &[]), Some(format!("{}/Src/My App", SHARE.to_uppercase())));
    let other = format!("{SHARE}/Src/Zoë");
    for typed in [&app, &app.to_lowercase(), &app.replace('/', "\\")] {
        assert_eq!(find(typed, &[&other, &shouted]), Some(shouted.clone()), "{typed}");
    }
    // The folder picker lists directories on a share typed with backslashes.
    let typed = hosts::typed_path_there(&format!("{share_bs}\\s"));
    let (dir, fragment) = hosts::folder_query(&typed).expect("share query");
    let glob = hosts::folder_glob(fragment);
    let limit = hosts::FOLDER_LIST_LIMIT.to_string();
    let argv = ["/bin/sh", "-c", hosts::LIST_FOLDERS_SCRIPT, "_", &dir, &glob, &limit, "1"];
    let listed =
        client.exec_argv(Some(&machine), &argv, None, &BTreeMap::new(), None, WITHIN).unwrap();
    assert_eq!(listed.code, Some(0), "{listed:?}");
    let (found_names, more) = hosts::parse_folder_names(&listed.stdout);
    assert_eq!((found_names, more), (vec!["Src".to_owned()], false));

    // 3. The ticket's images are put in it.
    let images = HostImageFolder { client: &client, machine: &machine, worktree: folder };
    let image = images.make().unwrap().join("image-1.png");
    images.write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
    assert!(image.starts_with(folder), "{}", image.display());
    let bytes = windows.sh("od -An -tx1 -- \"$1\"", &[&image.to_string_lossy()]);
    assert_eq!(bytes.trim(), "89 50 4e 47 0d 0a 1a 0a");

    // 4. An agent is started there, and hears all that it is asked.
    let run = |argv: &[String], path: Option<&str>| {
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let env = path.map(|path| ("Path".to_owned(), path.to_owned())).into_iter().collect();
        client.exec_argv(Some(&machine), &argv, None, &env, None, windows_agent::WITHIN).unwrap()
    };
    let look = |agent: AgentKind, path: Option<&str>| {
        let program = hosts::host_agent_program(agent.as_str()).unwrap();
        let ran = run(&windows_agent::find_argv(program), path);
        windows_agent::read_found(&machine, agent, ran.code, &ran.text())
    };
    let find = |agent: AgentKind| look(agent, None).unwrap();
    assert_eq!(find(AgentKind::Vibe), None);
    // Not in a folder that only herdr-core's own `Path` still has.
    let system = r"C:\Windows\System32;C:\Windows\System32\WindowsPowerShell\v1.0";
    let stale = format!("{home}/set-up/stale;{system}").replace('/', "\\");
    assert_eq!(look(AgentKind::Vibe, Some(&stale)), Ok(None));
    // The first folder that has it is the one that counts, whatever is there.
    windows.sh("cp ~/set-up/stale/vibe.exe \"$APPDATA/npm\"", &[]);
    for lines in [
        &[r#"@"C:\elsewhere\vibe.exe" %*"#][..],
        &[r#"node "%~dp0a.js" %* --more"#],
        &[
            "if defined OLD (",
            r#"  node "%~dp0a.js" %*"#,
            ") else (",
            r#"  node "%~dp0b.js" %*"#,
            ")",
        ],
    ] {
        let write = "mkdir -p ~/.local/bin && cd ~/.local/bin && : > a.js && : > b.js
            printf '%s\\r\\n' \"$@\" > vibe.cmd";
        windows.sh(write, lines);
        let unclear = look(AgentKind::Vibe, None).unwrap_err();
        assert!(unclear.contains(r"\.local\bin\vibe.cmd"), "{lines:?}: {unclear}");
    }
    windows.sh("cd ~/.local/bin && rm vibe.cmd a.js b.js", &[]);
    let later = find(AgentKind::Vibe).unwrap();
    assert!(later.len() == 1 && later[0].ends_with(r"\npm\vibe.exe"), "{later:?}");
    let native = find(AgentKind::Pi).unwrap();
    assert!(native.len() == 1 && native[0].ends_with(r"\stand-in\native.exe"), "{native:?}");
    let written = find(AgentKind::Antigravity).unwrap();
    assert!(written.len() == 2 && written[1].ends_with(r"\npm\new.js"), "{written:?}");
    let prompt = "Fix \"it's\" %PATH% ^ & | <b> `x` $HOME \\\"\\\n\n- C:\\a b\\\n- é 😀 *\\";
    for agent in [AgentKind::Claude, AgentKind::Codex] {
        let (terminal, arguments) = windows.launch(agent, folder, prompt);
        assert_eq!(arguments.last().unwrap(), prompt, "{agent}");
        client.kill(&terminal).unwrap();
    }
    // As much as fits on a command line there, or nearly, and then more.
    let long = "y".repeat(31_500);
    let (terminal, arguments) = windows.launch(AgentKind::Codex, folder, &long);
    assert_eq!(arguments.last().unwrap().len(), long.len());
    client.kill(&terminal).unwrap();
    let attached = format!("@\"{}\"", image.display());
    let words = "\"many\" words\n".repeat(3_000);
    let prompt = format!("{prompt}\n- {attached} (image, shown as /1)\n{words}\nThe end");
    // Not on another machine that has its name by now.
    let other = windows.prepare(AgentKind::Claude, folder, &prompt, "elsewhere");
    let why = other.map(drop).unwrap_err();
    assert!(why.contains("is another machine now"), "{why}");
    let saved = windows.sh("[ -e \"$1/.tempest/prompts\" ] || echo none", &[folder]);
    assert_eq!(saved.trim(), "none");
    // Nor does it stay in a folder that is another project's once it is saved.
    let data = tempfile::tempdir().unwrap();
    let caller = Caller {
        agent_id: None,
        worktree_path: None,
        cwd: data.path().display().to_string(),
        hc_terminal: None,
        host: None,
    };
    let mut control = Control::new(client.clone(), Paths::new(data.path().to_owned()), caller);
    let count = "ls -- \"$1/.tempest/prompts\" 2>/dev/null | wc -l";
    let seen = std::cell::RefCell::new(Vec::new());
    let may_start = |_: &str| {
        let mut seen = seen.borrow_mut();
        seen.push(windows.sh(count, &[folder]).trim().to_owned());
        match seen.len() {
            1 => Ok(()),
            _ => Err(ControlError::new(409, "not_the_worktree", "another project")),
        }
    };
    let params = LaunchAgentParams {
        agent: Some(AgentKind::Claude),
        prompt: Some(prompt.clone()),
        no_header: true,
        ..Default::default()
    };
    let path = hosts::host_path(&machine, folder).unwrap();
    let refused = control.launch_in_host_worktree(&path, params, &may_start).unwrap_err();
    assert_eq!(refused.code, "not_the_worktree", "{}", refused.message);
    assert_eq!(seen.into_inner(), ["0", "1"]);
    assert_eq!(windows.sh(count, &[folder]).trim(), "0");
    let (terminal, arguments) = windows.launch(AgentKind::Claude, folder, &prompt);
    let told = arguments.last().unwrap();
    let file = told.split(' ').find(|word| word.starts_with(".tempest/prompts/")).unwrap();
    assert!(told.ends_with(&format!("\n- {attached}")), "{told}");
    let saved = windows.sh("cat -- \"$1/$2\"; echo .", &[folder, file]);
    assert_eq!(saved, format!("{prompt}.\n"));
    client.kill(&terminal).unwrap();

    // 5. What was not written for Windows is refused, as the first thing done
    // there on a connection too, though all of it would run.
    let (there, new) = (format!("{folder}/a.txt"), format!("{folder}/new.txt"));
    assert_eq!(client.file_read(Some(&machine), &there, None).unwrap().text.trim(), "one");
    let on = Some(machine.as_str());
    let run = |client: &HcClient, program: &str| {
        let argv = [program, "--version"];
        client.exec_argv(on, &argv, None, &BTreeMap::new(), None, WITHIN).map(drop)
    };
    type Attempt<'a> = &'a dyn Fn(&HcClient) -> Result<(), HcError>;
    let attempts: [(&str, Attempt); 5] = [
        ("a script", &|client| client.exec(on, ":", None, WITHIN).map(drop)),
        ("git", &|client| run(client, "git")),
        ("node", &|client| run(client, "node")),
        ("reading", &|client| client.file_read(on, &there, None).map(drop)),
        ("writing", &|client| client.file_write(on, &new, None, b"x").map(drop)),
    ];
    for (what, attempt) in attempts {
        let another = HcClient::connect_socket(&tempest_hc::socket_path("")).unwrap();
        for _ in 0..2 {
            let refused = attempt(&another.posix_only()).unwrap_err();
            assert_eq!(refused.kind(), Some(NOT_ON_WINDOWS), "{what}: {refused}");
        }
    }
    assert_eq!(windows.sh("[ -e \"$1\" ] || echo none", &[&new]).trim(), "none");

    // 6. Neither its images nor its prompt are changes to commit.
    let changed = windows.sh("cd -- \"$1\" && git status --porcelain", &[folder]);
    let mut changed: Vec<&str> = changed.lines().collect();
    changed.sort();
    assert_eq!(changed, ["?? .said.json", "?? prepared"]);
    let branch = BranchAt {
        name: "me/tem-1".into(),
        at: host_worktrees::branch_target(runner, &main, "me/tem-1").unwrap().unwrap(),
    };
    host_worktrees::remove_worktree(runner, &main, folder, HostRemoval::Forced, Some(&branch))
        .unwrap();
    assert_eq!(windows.sh("[ -e \"$1\" ] || echo gone", &[folder]).trim(), "gone");
}
