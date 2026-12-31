//! The colours of an agent's screen and history through the real API with
//! a paired phone (docs/companion-api.md, "Colours"), against a scratch
//! herdr-core and programs that print them. Skipped when `hc` is not
//! installed.
//!
//! `RECORD_FIXTURES=1` also writes `schema/fixtures/agent-screen-colors.json`.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_companion::stream::Limits;
use tempest_hc::{ScratchCore, find_hc, labels};

use common::{Desktop, Rig, wait};

const BEAT: Duration = Duration::from_secs(15);

async fn rig() -> Option<Rig> {
    let rig = Rig::start(Limits::default(), BEAT).await;
    if rig.is_none() {
        eprintln!("skipped: hc is not installed");
    }
    rig
}

/// A script in place of an agent, in a terminal of this size, as Tempest
/// starts one.
fn run(rig: &Rig, id: &str, script: &str, (cols, rows): (u16, u16), on: Option<&str>) -> String {
    let file = rig.scratch.dir.path().join(format!("{id}.sh"));
    std::fs::write(&file, format!("#!/bin/sh\n{script}")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    let there = on.map(|machine| format!("ssh://{machine}/tmp"));
    let mut run = json!({
        "argv": ["/bin/sh", "-lic", format!("exec '{}'", file.display())],
        "cwd": if on.is_some() { "/tmp".to_owned() } else { rig.scratch.repo() },
        "labels": {
            labels::OWNER: "1", labels::TERMINAL: id, labels::KIND: "claude",
            labels::WORKTREE: there.unwrap_or_else(|| rig.scratch.repo()),
        },
        "size": { "cols": cols, "rows": rows },
        "no_parent": true,
    });
    if let Some(machine) = on {
        run["on"] = machine.into();
    }
    let started = rig.scratch.client.call("terminal.run", run).unwrap();
    started["address"].as_str().unwrap().to_owned()
}

/// What the runs of `reply` cover: the line, the words, and the style, as a
/// phone finds them. Everything that must hold of any answer is checked.
#[track_caller]
fn runs(reply: &Value) -> Vec<(usize, String, Value)> {
    let text = reply["text"].as_str().expect("there is a text");
    let colors = &reply["colors"];
    let lines: Vec<Vec<u16>> = text.split('\n').map(|line| line.encode_utf16().collect()).collect();
    let styles = colors["styles"].as_array().expect("there are colours");
    let of = colors["lines"].as_array().unwrap();
    assert_eq!(of.len(), lines.len(), "a list for each line");
    let mut found = Vec::new();
    for (at, (runs, line)) in of.iter().zip(&lines).enumerate() {
        let mut end = 0;
        for run in runs.as_array().unwrap() {
            let [start, length, style] = [0, 1, 2].map(|part| run[part].as_u64().unwrap() as usize);
            assert!(start >= end && length > 0, "in order: {runs}");
            end = start + length;
            let words = String::from_utf16(&line[start..end]).expect("no character is parted");
            found.push((at, words, styles[style].clone()));
        }
    }
    found
}

/// The screen once it has these words, and the program is known to have
/// taken the place of the shell that started it: before, it has no history.
async fn screen_with(rig: &Rig, id: &str, words: &str) -> Value {
    until(rig, id, words, |screen| {
        screen["text"].as_str().is_some_and(|text| text.contains(words))
            && screen["inputRefused"].is_null()
    })
    .await
}

async fn until(rig: &Rig, id: &str, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let screen = rig.screen(id).await;
        if wanted(&screen) {
            return screen;
        }
        assert!(Instant::now() < deadline, "never {what}: {screen:#}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn history(rig: &Rig, id: &str, lines: usize) -> Value {
    let path = format!("/v1/agents/{id}/history?lines={lines}");
    let (status, reply) = rig.daemon.get(&path, Some(&rig.token)).await;
    assert_eq!(status, 200, "{reply}");
    reply
}

const SHEET: &str = r##"
printf '\033[38;2;215;119;87m✻\033[0m \033[1mWelcome\033[0m to \033[36;44mClaude\033[0m\n'
printf '\033[33m日本語\033[0m ok \033[95m📁👩‍👩‍👧\033[0m \033[32mé\033[0m 🇩🇪 \033[31m❤️\033[0m \033[38;5;200mend\033[0m\n'
printf '\033[2mdim\033[0m \033[3mitalic\033[0m \033[4munder\033[0m \033[4:3mcurly\033[0m \033[9mstruck\033[0m \033[7minverse\033[0m\n'
printf '\033[42mto the edge\033[K\033[0m\n'
printf '\nplain'
"##;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn colors_go_with_an_agents_text() {
    let Some(rig) = rig().await else { return };
    let id = "sheet";
    run(&rig, id, &format!("{SHEET}sleep 1000"), (60, 12), None);
    let shown = screen_with(&rig, id, "plain").await;
    assert_eq!(
        shown["text"],
        "✻ Welcome to Claude\n日本語 ok 📁👩‍👩‍👧 é 🇩🇪 ❤️ end\n\
         dim italic under curly struck inverse\nto the edge\n\nplain"
    );
    let palette = |index: u8| json!({ "foreground": { "palette": index } });
    let expected = [
        (0, "✻", json!({ "foreground": { "rgb": "#d77757" } })),
        (0, "Welcome", json!({ "bold": true })),
        (0, "Claude", json!({ "foreground": { "palette": 6 }, "background": { "palette": 4 } })),
        (1, "日本語", palette(3)),
        (1, "📁👩‍👩‍👧", palette(13)),
        (1, "é", palette(2)),
        (1, "❤️", palette(1)),
        (1, "end", palette(200)),
        (2, "dim", json!({ "dim": true })),
        (2, "italic", json!({ "italic": true })),
        (2, "under", json!({ "underline": true })),
        (2, "curly", json!({ "underline": true })),
        (2, "struck", json!({ "strikethrough": true })),
        (2, "inverse", json!({ "inverse": true })),
        (3, "to the edge", json!({ "background": { "palette": 2 } })),
    ];
    let expected = expected.map(|(line, words, style)| (line, words.to_owned(), style)).to_vec();
    assert_eq!(runs(&shown), expected);
    assert_eq!(shown["colors"]["truncated"], false);
    // Counted in UTF-16: an emoji is two, and one joined of three is eight.
    assert_eq!(shown["colors"]["lines"][1][1][0], "日本語 ok ".encode_utf16().count());
    assert_eq!(shown["colors"]["lines"][1][1][1], 10);

    // An answer that says nothing has changed has no colours either.
    let since = shown["version"].as_str().unwrap();
    let path = format!("/v1/agents/{id}/screen?since={since}");
    let (_, same) = rig.daemon.get(&path, Some(&rig.token)).await;
    assert_eq!(same["unchanged"], true);
    assert_eq!((&same["text"], &same["colors"]), (&Value::Null, &Value::Null));

    let above = history(&rig, id, 300).await;
    assert_eq!((&above["text"], runs(&above)), (&shown["text"], expected));
    if std::env::var_os("RECORD_FIXTURES").is_some() {
        record(shown);
    }
}

fn record(mut fixture: Value) {
    fixture["agentId"] = "0b6f1d2e-8c4a-4f3b-9e7d-5a2c1b0e9f84".into();
    fixture["epoch"] = "5e1f0c9a3b7d".into();
    fixture["screen"] =
        "5e1f0c9a3b7d.0.9f2c44d1a07be3586c1f90ab.1.5b0e7a31c2d94f86e7150c3a.77d1f3a2b9c04e58a6d1f2c3"
            .into();
    fixture["version"] = "c41d7e09b2f5a8360d9e1b74".into();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema").join("fixtures");
    let text = serde_json::to_string_pretty(&fixture).unwrap() + "\n";
    std::fs::write(dir.join("agent-screen-colors.json"), text).unwrap();
}

/// A key is refused when the screen is another. In other colours it is not,
/// though a phone that polls hears of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_colors_are_no_other_screen_to_press_a_key_on() {
    let Some(rig) = rig().await else { return };
    let id = rig.launch().await;
    let body = |more: Value| {
        let mut body = more;
        body["epoch"] = rig.hub.epoch().into();
        body
    };
    let hues = body(json!({ "requestId": "request-1", "text": "hues" }));
    let (status, reply) = rig.daemon.say(&format!("/v1/agents/{id}/send"), &rig.token, hues).await;
    assert_eq!(status, 200, "{reply}");
    let in_hue = |hue: u8| {
        move |screen: &Value| {
            screen["status"] == "needsInput"
                && !screen["colors"].is_null()
                && runs(screen).first().is_some_and(|(_, words, style)| {
                    words == "Run this?" && style["foreground"]["palette"] == hue
                })
        }
    };
    let red = until(&rig, &id, "red", in_hue(1)).await;
    let green = until(&rig, &id, "green", in_hue(2)).await;
    assert_eq!(red["text"], green["text"]);
    assert_eq!(red["screen"], green["screen"], "the same screen");
    assert_ne!(red["version"], green["version"], "and another answer");
    // In whichever colour it is by now.
    let key = body(json!({ "requestId": "request-2", "screen": red["screen"], "key": "1" }));
    let (status, reply) = rig.daemon.say(&format!("/v1/agents/{id}/keys"), &rig.token, key).await;
    assert_eq!(status, 200, "{reply}");
    wait("answered", || rig.logged("yes hues") == 1).await;
}

/// Every line here says which colour it is in, so one that is not in it has
/// the colour of another.
const TELLS: &str = r##"
tell() { printf '\033[3%dmrow %d\033[0m\n' $(($1 % 8)) "$1"; }
"##;

/// Every row has its own colour. The last may be read half printed, `row 32`
/// of `row 325`, so which one it is is told from the one above it. Gives
/// whether it was.
#[track_caller]
fn tells_true(reply: &Value) -> bool {
    let mut above: Option<u64> = None;
    let mut half = false;
    for (_, words, style) in runs(reply) {
        let row = match above {
            Some(above) => above + 1,
            None => words.strip_prefix("row ").and_then(|n| n.parse().ok()).expect(&words),
        };
        let whole = format!("row {row}");
        let last = reply["text"].as_str().unwrap().ends_with(&format!("\n{words}"));
        assert!(words == whole || last && whole.starts_with(&words), "{words} for {whole}");
        assert_eq!(style, json!({ "foreground": { "palette": row % 8 } }), "{words} of {whole}");
        above = Some(row);
        half = words != whole;
    }
    half
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn colors_are_never_those_of_another_text() {
    let Some(rig) = rig().await else { return };
    // One that draws about as often as a working agent, and one that never
    // stops.
    run(
        &rig,
        "busy",
        &format!("{TELLS}i=0; while :; do i=$((i+1)); tell $i; sleep 0.05; done"),
        (80, 24),
        None,
    );
    run(
        &rig,
        "flood",
        &format!("{TELLS}i=0; while :; do i=$((i+1)); tell $i; done"),
        (80, 24),
        None,
    );
    // One that is always read with half a row at its end, or just after.
    run(
        &rig,
        "halves",
        r##"i=100; while :; do i=$((i+1))
printf '\033[3%dmrow %d' $((i % 8)) $((i / 10)); sleep 0.02; printf '%d\033[0m\n' $((i % 10)); done"##,
        (80, 24),
        None,
    );
    for id in ["busy", "halves", "flood"] {
        screen_with(&rig, id, "row ").await;
        let (mut colored, mut half) = (0, 0);
        let mut texts = std::collections::HashSet::new();
        for round in 0..150 {
            let reply =
                if round % 5 == 4 { history(&rig, id, 100).await } else { rig.screen(id).await };
            assert!(reply["text"].as_str().is_some_and(|text| text.contains("row ")), "{reply}");
            texts.insert(reply["text"].as_str().unwrap().to_owned());
            if !reply["colors"].is_null() {
                half += usize::from(tells_true(&reply));
                colored += 1;
            }
            if id != "flood" {
                tokio::time::sleep(Duration::from_millis(13)).await;
            }
        }
        eprintln!(
            "{id}: {colored} of 150 answers had colours, {half} with half a row, {} texts",
            texts.len()
        );
        assert!(texts.len() > 20, "{id} went on");
        if id != "flood" {
            assert!(colored >= 145, "{colored} of 150");
        }
        assert!(id != "halves" || half > 20, "{half} of 150");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_wrapped_lines_and_full_screens_have_colors_too() {
    let Some(rig) = rig().await else { return };
    // Lines above the screen, blank ones where the screen begins, and lines
    // longer than the terminal is wide.
    let long = format!("printf '\\033[31m{}\\033[0m tail\\n'", "0123456789".repeat(13));
    run(
        &rig,
        "long",
        &format!(
            "{TELLS}i=0; while [ $i -lt 60 ]; do i=$((i+1)); tell $i; done\n\
             {long}\ni=0; while [ $i -lt 18 ]; do i=$((i+1)); echo; done\n{long}\necho last\nsleep 1000"
        ),
        (50, 20),
        None,
    );
    let screen = screen_with(&rig, "long", "last").await;
    for (reply, most) in [(screen, 0), (history(&rig, "long", 30).await, 30)] {
        let runs = runs(&reply);
        let long = runs.iter().filter(|(_, words, _)| words.len() == 130).count();
        assert_eq!(long, if most == 0 { 1 } else { 2 }, "each wrapped line is one: {runs:?}");
        assert_eq!(runs.len() > 10, most > 0, "{runs:?}");
    }
    // All of it: more than there is.
    let all = history(&rig, "long", 1000).await;
    assert_eq!((runs(&all).len(), &all["colors"]["truncated"]), (62, &json!(false)));
    assert_eq!(runs(&all)[59].1, "row 60");

    // A program with a screen of its own.
    run(
        &rig,
        "full",
        "printf 'before\\n\\033[?1049h\\033[H\\033[35mtop\\033[0m\\033[10;5H\\033[1mlow\\033[0m\\033[H'\nsleep 1000",
        (50, 20),
        None,
    );
    let full = screen_with(&rig, "full", "low").await;
    let expected = vec![
        (0, "top".to_owned(), json!({ "foreground": { "palette": 5 } })),
        (9, "low".to_owned(), json!({ "bold": true })),
    ];
    assert_eq!(runs(&full), expected);

    // One that has ended is read without: herdr-core paints it no more.
    run(&rig, "over", "printf '\\033[31mbye\\033[0m\\n'; sleep 0.3", (50, 20), None);
    let over = until(&rig, "over", "ended", |screen| screen["status"] == "exited").await;
    assert_eq!((&over["text"], &over["colors"]), (&json!("bye"), &Value::Null));
    assert_eq!(history(&rig, "over", 10).await["colors"], Value::Null);
}

/// Every character in a colour of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn colors_have_a_limit_and_keep_to_their_lines() {
    let Some(rig) = rig().await else { return };
    let script = r##"
awk 'BEGIN {
  for (row = 0; row < 150; row++) {
    for (column = 0; column < 100; column++)
      printf "\033[38;2;%d;%d;%dmx", row, column, (row * 7 + column) % 256
    printf "\033[0m%d\n", row
  }
  printf "last"
}'
sleep 1000
"##;
    run(&rig, "gradient", script, (120, 60), None);
    let screen = screen_with(&rig, "gradient", "last").await;
    let history = history(&rig, "gradient", 1000).await;
    for (reply, most) in [(screen, 64 * 1024), (history, 256 * 1024)] {
        let colors = &reply["colors"];
        let size = colors.to_string().len();
        assert!(size <= most && size > most - 6000, "{size} of {most}");
        assert_eq!((&colors["truncated"], &reply["truncated"]), (&json!(true), &json!(false)));
        let runs = runs(&reply);
        let lines: Vec<&str> = reply["text"].as_str().unwrap().split('\n').collect();
        for (at, words, style) in &runs {
            let row: u32 = lines[*at].trim_start_matches('x').parse().unwrap();
            assert_eq!(words, "x");
            assert!(
                style["foreground"]["rgb"].as_str().unwrap().starts_with(&format!("#{row:02x}"))
            );
        }
        // The bottom has them, and every line all of its own or none.
        assert_eq!(runs.last().unwrap().0, lines.len() - 2);
        assert_eq!(runs.len() % 100, 0);
    }
}

/// On another machine, through a second core that a command reaches instead
/// of ssh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_on_hosts_have_colors_too() {
    let Some(rig) = rig().await else { return };
    let hc = find_hc(&std::env::var("PATH").unwrap_or_default()).unwrap();
    let root = tempfile::Builder::new().prefix("tqf").tempdir_in("/tmp").unwrap();
    let name = format!("tqc-{}", std::process::id());
    let far = ScratchCore::watch_far(&hc, &name, root.path(), &rig.scratch._core);
    let link = root.path().join("link.sh");
    std::fs::write(
        &link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            root.path().display(),
            far.socket().display()
        ),
    )
    .unwrap();
    let client = &rig.scratch.client;
    client.add_machine_via(&format!("sh {}", link.display()), "far", Some(&name)).unwrap();
    wait("connected", || {
        client.machines().is_ok_and(|all| all.iter().any(|m| m.name == "far" && m.is_connected()))
    })
    .await;
    run(
        &rig,
        "far-1",
        &format!("{TELLS}i=0; while :; do i=$((i+1)); tell $i; sleep 0.05; done"),
        (80, 24),
        Some("far"),
    );
    screen_with(&rig, "far-1", "row ").await;
    let mut colored = 0;
    for _ in 0..50 {
        let reply = rig.screen("far-1").await;
        if !reply["colors"].is_null() {
            tells_true(&reply);
            colored += 1;
        }
        tokio::time::sleep(Duration::from_millis(13)).await;
    }
    eprintln!("far: {colored} of 50 answers had colours");
    assert!(colored >= 45, "{colored} of 50");
}

/// Looking at an agent leaves its terminal, and whoever has it open, alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn looking_disturbs_nobody() {
    let Some(rig) = rig().await else { return };
    let script = r##"trap 'echo resized' WINCH; printf '\033[31mhere\033[0m\n'; while :; do sleep 0.1; done"##;
    let address = run(&rig, "still", script, (80, 24), None);
    screen_with(&rig, "still", "here").await;
    let desktop = Desktop::attach(&rig.scratch.client, &address, 90, 25);
    screen_with(&rig, "still", "resized").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = (desktop.bytes(), rig.screen("still").await);
    for _ in 0..50 {
        assert!(!rig.screen("still").await["colors"].is_null());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = (desktop.bytes(), rig.screen("still").await);
    assert_eq!(after, before, "the desktop was sent nothing, and nothing was drawn");
    let terminal = rig.scratch.client.get(&address).unwrap();
    assert_eq!((terminal.cols, terminal.rows), (90, 25));
}

/// What a poll costs. `cargo test --release -p tempest-companion --test
/// coloring -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a measurement, not a check"]
async fn how_long_a_screen_takes() {
    let Some(rig) = rig().await else { return };
    // About what Claude shows: a few styles a line, on 120 by 40.
    let page = r##"
page() {
  printf '\033[H'
  i=0; while [ $i -lt 9 ]; do i=$((i+1))
    printf '\033[38;5;174m⏺\033[0m \033[1mBash\033[0m(cargo test --workspace %d)\033[K\r\n' $i
    printf '  ⎿  \033[2mrunning 12 tests in tempest-companion\033[0m\033[K\r\n'
    printf '     \033[38;2;78;186;101m+ let colors = looks_of(text);\033[0m \033[36m// %d\033[0m\033[K\r\n' $1
    printf '\033[K\r\n'
  done
  printf '\033[38;2;215;119;87m✻ Cogitating…\033[0m \033[2m(%ds · esc to interrupt)\033[0m\033[K' $1
}
printf '\033[2J'
"##;
    run(&rig, "idle", &format!("{page}page 1; sleep 1000"), (120, 40), None);
    let busy = format!("{page}n=0; while :; do n=$((n+1)); page $n; sleep 0.08; done");
    run(&rig, "busy", &busy, (120, 40), None);
    // The worst: it changes every time, so every try is spent.
    let flood = format!("{page}n=0; while :; do n=$((n+1)); page $n; echo; done");
    run(&rig, "flood", &flood, (120, 40), None);
    for id in ["idle", "busy", "flood"] {
        let shown = screen_with(&rig, id, "Cogitating").await;
        let since = shown["version"].as_str().unwrap();
        for path in [
            format!("/v1/agents/{id}/screen"),
            format!("/v1/agents/{id}/screen?since={since}"),
            format!("/v1/agents/{id}/history?lines=300"),
        ] {
            let mut took = Vec::new();
            let (mut size, mut without) = (0, 0);
            for _ in 0..300 {
                let started = Instant::now();
                let (_, reply) = rig.daemon.get(&path, Some(&rig.token)).await;
                took.push(started.elapsed());
                size = reply.to_string().len();
                without += usize::from(reply["text"].is_string() && reply["colors"].is_null());
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
            took.sort();
            eprintln!(
                "{}: median {:?}, 95th {:?}, slowest {:?}; {size} bytes; {without} of 300 without colours",
                path.split("since=").next().unwrap(),
                took[150],
                took[285],
                took[299]
            );
        }
    }
}
