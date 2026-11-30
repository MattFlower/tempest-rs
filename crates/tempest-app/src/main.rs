//! Tempest. For now: the Phase 0 terminal spike and its benchmarks.
//!
//! ```text
//! tempest-app                      one login shell
//! tempest-app --bench-echo         keystroke-to-paint latency
//! tempest-app --bench-cat FILE     throughput of `cat FILE`
//! tempest-app --background N       add N background sessions to any of the above
//! ```

mod terminal_view;

use std::time::{Duration, Instant};

use futures::StreamExt;
use gpui_kit::{App, AppContext, Bounds, WindowBounds, WindowOptions, px, size};
use tempest_term::{SpawnOptions, TermSize, Terminal};
use terminal_view::{PaintStats, TerminalView};

enum Mode {
    Shell,
    BenchEcho,
    BenchCat(String),
}

struct Args {
    mode: Mode,
    background: usize,
}

fn parse_args() -> Args {
    let mut args = Args {
        mode: Mode::Shell,
        background: 0,
    };
    let mut raw = std::env::args().skip(1);
    while let Some(arg) = raw.next() {
        match arg.as_str() {
            "--bench-echo" => args.mode = Mode::BenchEcho,
            "--bench-cat" => {
                args.mode = Mode::BenchCat(raw.next().expect("--bench-cat needs a file"))
            }
            "--background" => {
                args.background = raw
                    .next()
                    .and_then(|n| n.parse().ok())
                    .expect("--background needs a count")
            }
            other => panic!("unknown argument {other}"),
        }
    }
    args
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn summarize(label: &str, samples: &[Duration]) {
    let mut sorted = samples.to_vec();
    sorted.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.;
    println!(
        "{label}: n={} p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
        sorted.len(),
        ms(percentile(&sorted, 0.5)),
        ms(percentile(&sorted, 0.95)),
        ms(percentile(&sorted, 0.99)),
        ms(sorted.last().copied().unwrap_or_default()),
    );
}

/// This process's CPU time so far (user + system).
fn cpu_time() -> Duration {
    let output = std::process::Command::new("ps")
        .args(["-o", "time=,rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok();
    let text = output
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    // `time` is [[hh:]mm:]ss.cc
    let time = text.split_whitespace().next().unwrap_or("0");
    let seconds = time
        .split(':')
        .fold(0., |total, part| total * 60. + part.parse().unwrap_or(0.));
    Duration::from_secs_f64(seconds)
}

fn rss_mb() -> f64 {
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok();
    let text = output
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    text.trim().parse::<f64>().unwrap_or(0.) / 1024.
}

fn report(stats: &PaintStats, wall: Duration, cpu: Duration) {
    summarize("echo (key sent -> frame painted)", &stats.echo);
    summarize("frame cost (layout + paint)", &stats.frame_cost);
    println!(
        "frames={} wall={:.2}s cpu={:.2}s ({:.1}% of one core) rss={:.0}MB",
        stats.frames,
        wall.as_secs_f64(),
        cpu.as_secs_f64(),
        100. * cpu.as_secs_f64() / wall.as_secs_f64(),
        rss_mb(),
    );
}

fn main() {
    let args = parse_args();
    gpui_kit::application().run(move |cx: &mut App| {
        gpui_kit::init(cx);

        // Sessions nobody is looking at: each prints a line a few times a second.
        let mut background = Vec::new();
        for _ in 0..args.background {
            let options = SpawnOptions {
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "while :; do printf '\\033[32m%s\\033[0m working on it...\\n' \"$(date)\"; sleep 0.2; done".into(),
                ],
                ..Default::default()
            };
            let (terminal, mut events) =
                Terminal::spawn(options, TermSize::new(120, 40)).expect("spawn background");
            cx.spawn(async move |_| while events.next().await.is_some() {}).detach();
            background.push(terminal);
        }

        let command = match &args.mode {
            Mode::Shell => vec![],
            Mode::BenchEcho => vec!["/bin/cat".into()],
            Mode::BenchCat(file) => vec!["/bin/cat".into(), file.clone()],
        };
        let (terminal, events) =
            Terminal::spawn(SpawnOptions { command, ..Default::default() }, TermSize::new(120, 40))
                .expect("spawn terminal");

        let bounds = Bounds::centered(None, size(px(1100.), px(720.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        let (_, view) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| TerminalView::new(terminal, events, window, cx))
        })
        .expect("open window");
        cx.activate(true);

        let started = Instant::now();
        let cpu_started = cpu_time();
        match args.mode {
            Mode::Shell => {}
            Mode::BenchEcho => {
                cx.spawn(async move |cx| {
                    let timer = |ms| cx.background_executor().timer(Duration::from_millis(ms));
                    timer(500).await;
                    for i in 0..400u32 {
                        let terminal = view.read_with(cx, |view, _| view.terminal().clone());
                        terminal.write(if i % 80 == 79 { b"\r" } else { b"x" });
                        timer(25).await;
                    }
                    cx.update(|cx| {
                        report(&view.read(cx).stats().borrow(), started.elapsed(), cpu_time() - cpu_started);
                        drop(background);
                        cx.quit();
                    });
                })
                .detach();
            }
            Mode::BenchCat(_) => {
                cx.spawn(async move |cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_millis(5)).await;
                        if view.read_with(cx, |view, _| view.exit_code().is_some()) {
                            break;
                        }
                    }
                    let wall = started.elapsed();
                    cx.update(|cx| {
                        let view = view.read(cx);
                        let bytes = view.terminal().bytes_read() as f64 / (1024. * 1024.);
                        println!("throughput: {bytes:.1}MB in {:.2}s = {:.0}MB/s", wall.as_secs_f64(), bytes / wall.as_secs_f64());
                        report(&view.stats().borrow(), wall, cpu_time() - cpu_started);
                        drop(background);
                        cx.quit();
                    });
                })
                .detach();
            }
        }
    });
}
