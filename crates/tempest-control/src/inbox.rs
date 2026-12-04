//! Each agent's inbox: the messages other agents sent it, kept on disk so
//! one that scrolled away, or arrived while its terminal was busy, can
//! still be read. One file per agent, one JSON message per line, newest
//! last, bounded.

use std::path::PathBuf;

use tempest_core::config::Paths;

use crate::old_names;
use crate::types::InboxMessage;

/// How many messages an inbox keeps.
pub const MAX_MESSAGES: usize = 50;

fn file(paths: &Paths, agent_id: &str) -> PathBuf {
    // Agent ids are UUIDs; anything else is flattened so it cannot leave
    // the inbox directory.
    let name: String = agent_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    paths.root().join("inbox").join(format!("{name}.jsonl"))
}

/// Immutable identity of a concrete inbox recipient.
///
/// For remote agents, `machine_id`, `instance`, and `created_ms` isolate a
/// replacement host/core reusing the same SSH alias, short address, worktree,
/// and terminal ID so it can never inherit the previous core's saved batches.
#[derive(Clone, Copy, Debug)]
pub struct InboxScope<'a> {
    pub agent_id: &'a str,
    pub worktree: &'a str,
    pub address: &'a str,
    pub machine_id: Option<&'a str>,
    pub instance: Option<&'a str>,
    pub created_ms: u64,
}

/// A filename-safe inbox key scoped to a concrete recipient's immutable
/// identity (`agent_id`, `worktree`, `address`, `machine_id`, `instance`,
/// `created_ms`) so colliding local/remote agents and replacement cores reusing
/// an alias never share an inbox file.
pub fn scoped_key(scope: &InboxScope<'_>) -> String {
    let prefix = if scope.address.contains('/') { "remote" } else { "local" };
    let safe_id: String = scope
        .agent_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let payload = format!(
        "{}\0{}\0{}\0{}\0{}",
        scope.worktree,
        scope.address,
        scope.machine_id.unwrap_or(""),
        scope.instance.unwrap_or(""),
        scope.created_ms,
    );
    let digest = tempest_core::host_helpers::sha256_bytes(payload.as_bytes());
    format!("{prefix}-{safe_id}-{}", &digest[..16])
}

/// The agent's messages, oldest first. Lines that cannot be read are skipped.
pub fn read(paths: &Paths, agent_id: &str) -> Vec<InboxMessage> {
    std::fs::read_to_string(file(paths, agent_id))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|line| serde_json::from_value(old_names::drop(line)).ok())
        .collect()
}

/// Read messages strictly for a concrete scoped recipient.
///
/// Pre-upgrade unscoped `<agent_id>.jsonl` files may contain either local or
/// remote records written before inbox scoping; they are intentionally kept
/// separate (still inspectable via [`read`]) rather than automatically
/// attributed to a local or replacement agent.
pub fn read_scoped(paths: &Paths, scope: &InboxScope<'_>) -> Vec<InboxMessage> {
    read(paths, &scoped_key(scope))
}

/// Tighten directory or file permissions on Unix, returning any error so
/// sensitive contents are never written when protection fails.
fn set_private_mode(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Write bytes atomically with mode `0600` from creation on Unix.
pub(crate) fn write_atomic_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let write = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tmp-{}-{write}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&temporary)?;
    if let Err(err) = file.write_all(contents) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    drop(file);
    if let Err(err) = set_private_mode(std::path::Path::new(&temporary), 0o600) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    Ok(())
}

/// Add a message, dropping the oldest beyond [`MAX_MESSAGES`].
pub fn append(paths: &Paths, agent_id: &str, message: &InboxMessage) -> std::io::Result<()> {
    let path = file(paths, agent_id);
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
        // Protect only Tempest's dedicated `inbox` directory, never a caller-owned
        // parent such as `/tmp` or a custom `TEMPEST_CONFIG_DIR`.
        set_private_mode(folder, 0o700)?;
    }
    // Two senders at once would each write back what they read plus their
    // own message, losing the other's. A lock file beside the inbox is
    // held from the read to the write; it is let go when it is closed.
    let lock_path = path.with_extension("lock");
    let mut lock_opts = std::fs::OpenOptions::new();
    lock_opts.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_opts.mode(0o600);
    }
    let lock = lock_opts.open(&lock_path)?;
    set_private_mode(&lock_path, 0o600)?;
    // Not for ever: a sender stuck with the lock must not stop every
    // other. After two seconds this one gives up on the record (the
    // message itself has been typed into the terminal by then) rather
    // than write without the lock and lose someone else's.
    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while lock.try_lock().is_err() {
        if std::time::Instant::now() >= give_up {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the inbox is in use by another sender",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut messages = read(paths, agent_id);
    messages.push(message.clone());
    let skip = messages.len().saturating_sub(MAX_MESSAGES);
    let text: String = messages[skip..]
        .iter()
        .filter_map(|message| serde_json::to_value(message).ok())
        .filter_map(|message| serde_json::to_string(&old_names::add(message)).ok())
        .map(|line| line + "\n")
        .collect();
    write_atomic_private(&path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Delivery, InboxStatus};

    fn message(text: &str) -> InboxMessage {
        InboxMessage {
            id: text.into(),
            from_agent_id: Some("sender".into()),
            from_kind: None,
            from_worktree_name: None,
            text: text.into(),
            received_at: "2026-01-01T00:00:00.000Z".into(),
            status: InboxStatus::Delivered,
            delivery_method: Delivery::Immediate,
            delivered_at: None,
        }
    }

    #[test]
    fn messages_are_kept_in_order_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        assert!(read(&paths, "a1").is_empty());
        for n in 0..MAX_MESSAGES + 5 {
            append(&paths, "a1", &message(&format!("m{n}"))).unwrap();
        }
        let kept = read(&paths, "a1");
        assert_eq!(kept.len(), MAX_MESSAGES);
        assert_eq!(kept[0].text, "m5");
        assert_eq!(kept.last().unwrap().text, format!("m{}", MAX_MESSAGES + 4));
        assert!(read(&paths, "a2").is_empty(), "inboxes are separate");
    }

    #[test]
    fn messages_sent_at_once_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        std::thread::scope(|scope| {
            for sender in 0..8 {
                let paths = &paths;
                scope.spawn(move || {
                    for n in 0..5 {
                        append(paths, "agent", &message(&format!("{sender}-{n}"))).unwrap();
                    }
                });
            }
        });
        assert_eq!(read(&paths, "agent").len(), 40);
    }

    #[test]
    fn an_odd_id_cannot_escape_the_inbox_folder() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        append(&paths, "../../evil", &message("x")).unwrap();
        assert!(dir.path().join("inbox/______evil.jsonl").is_file());
        assert_eq!(read(&paths, "../../evil").len(), 1);
    }
}
