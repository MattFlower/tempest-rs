//! How much memory each running language server holds (its resident set),
//! asked of `ps` because macOS has no `/proc`.
//!
//! Ported from Tempest 2's `src/bun/lsp/memory-sampler.ts`. Taking a
//! sample starts a process and waits for it, so do it off the main thread;
//! the app takes one every [`SAMPLE_INTERVAL`] while a server is running.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::registry::Registry;

/// How often the app asks, as in Tempest 2.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

/// One server's resident memory, `None` when its process has gone (so
/// the place it is shown says "—" rather than keeping an old figure).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    pub server_id: String,
    pub rss_bytes: Option<u64>,
}

/// The resident memory of each running server of `registry`, from one run
/// of `ps`. Empty when none is running (and then `ps` is not run).
pub fn sample(registry: &Registry) -> Vec<Sample> {
    sample_pids(&registry.live_pids())
}

/// The resident memory of each of these processes, by server id.
pub fn sample_pids(live: &[(String, u32)]) -> Vec<Sample> {
    if live.is_empty() {
        return Vec::new();
    }
    let pids: Vec<String> = live.iter().map(|(_, pid)| pid.to_string()).collect();
    // `ps` exits non-zero when one of the processes has gone, but still
    // lists the rest; and if it fails outright, everyone is "—" until the
    // next sample, which is not worth reporting.
    let rss = Command::new("ps")
        .args(["-o", "pid=,rss=", "-p", &pids.join(",")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|output| parse_ps(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or_default();
    live.iter()
        .map(|(server_id, pid)| Sample {
            server_id: server_id.clone(),
            rss_bytes: rss.get(pid).copied(),
        })
        .collect()
}

/// What `ps -o pid=,rss=` printed, as bytes by process id (`ps` gives
/// kilobytes). Lines it cannot read are left out.
pub fn parse_ps(text: &str) -> HashMap<u32, u64> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let kilobytes: u64 = fields.next()?.parse().ok()?;
            Some((pid, kilobytes * 1024))
        })
        .collect()
}

/// A resident size as Tempest 2 writes it: "—" when unknown, whole
/// kilobytes and megabytes, gigabytes to two places (binary units).
pub fn format_rss(bytes: Option<u64>) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    match bytes {
        None => "—".to_owned(),
        Some(bytes) if bytes < MB => format!("{:.0} KB", bytes as f64 / KB as f64),
        Some(bytes) if bytes < GB => format!("{:.0} MB", bytes as f64 / MB as f64),
        Some(bytes) => format!("{:.2} GB", bytes as f64 / GB as f64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_output_is_read_as_bytes_by_pid() {
        let text = "  123  4567\n 99 1\n\n garbage line\n42\n7 x\n";
        let rss = parse_ps(text);
        assert_eq!(rss.len(), 2);
        assert_eq!(rss[&123], 4567 * 1024);
        assert_eq!(rss[&99], 1024);
    }

    #[test]
    fn nothing_running_means_no_samples() {
        assert!(sample_pids(&[]).is_empty());
    }

    #[test]
    fn a_live_process_has_a_size_and_a_gone_one_has_none() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_pid = gone.id();
        gone.wait().unwrap();
        let samples = sample_pids(&[
            ("live".to_owned(), child.id()),
            ("gone".to_owned(), gone_pid),
            ("me".to_owned(), std::process::id()),
        ]);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].server_id, "live");
        assert!(samples[0].rss_bytes.is_some_and(|bytes| bytes > 0));
        assert_eq!(samples[1], Sample { server_id: "gone".to_owned(), rss_bytes: None });
        assert!(samples[2].rss_bytes.is_some_and(|bytes| bytes > 1024 * 1024));
    }

    #[test]
    fn sizes_read_as_in_tempest2() {
        assert_eq!(format_rss(None), "—");
        assert_eq!(format_rss(Some(512 * 1024)), "512 KB");
        assert_eq!(format_rss(Some(300 * 1024 * 1024)), "300 MB");
        assert_eq!(format_rss(Some(3 * 1024 * 1024 * 1024 / 2)), "1.50 GB");
    }
}
