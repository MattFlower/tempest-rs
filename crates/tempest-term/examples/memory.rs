//! Measures what a terminal costs in memory.
//!
//! `cargo run --release -p tempest-term --example memory -- [COUNT]`
//!
//! Spawns COUNT idle terminals, then COUNT that have each printed 2,000
//! lines, and reports resident memory per terminal for both.

use std::time::Duration;

use tempest_term::{SpawnOptions, TermSize, Terminal};

fn rss_kb() -> f64 {
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0.)
}

fn spawn(count: usize, script: &str) -> Vec<Terminal> {
    (0..count)
        .map(|_| {
            let options = SpawnOptions {
                command: vec!["/bin/sh".into(), "-c".into(), script.into()],
                ..Default::default()
            };
            // Dropping the receiver is fine: events are simply not delivered.
            Terminal::spawn(options, TermSize::new(120, 40))
                .expect("spawn")
                .0
        })
        .collect()
}

fn main() {
    let count: usize = std::env::args()
        .nth(1)
        .and_then(|n| n.parse().ok())
        .unwrap_or(50);
    let base = rss_kb();

    let idle = spawn(count, "sleep 30");
    std::thread::sleep(Duration::from_secs(2));
    let after_idle = rss_kb();
    println!(
        "idle terminal:            {:.0} KB each",
        (after_idle - base) / count as f64
    );

    let busy = spawn(
        count,
        "i=0; while [ $i -lt 2000 ]; do echo \"line $i of some ordinary output, about eighty columns wide in total..\"; i=$((i+1)); done; sleep 30",
    );
    std::thread::sleep(Duration::from_secs(4));
    let after_busy = rss_kb();
    println!(
        "after 2,000 lines output: {:.0} KB each",
        (after_busy - after_idle) / count as f64
    );
    drop((idle, busy));
}
