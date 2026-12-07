//! Language servers: starting them, speaking their protocol, and keeping
//! them told about the files open in the editor. No UI dependency.
//!
//! Ported from Tempest 2's `src/bun/lsp/`.

pub mod documents;
pub mod edits;
pub mod features;
pub mod install;
pub mod jsonrpc;
pub mod memory;
pub mod recipes;
pub mod registry;
pub mod remote;
pub mod server;
pub mod watched;

/// Parse an SSH host path (`ssh://<machine>/<absolute path>`), matching
/// `tempest_core::hosts::parse_host_path`.
pub fn parse_host_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("ssh://")?;
    let slash = rest.find('/')?;
    let machine = &rest[..slash];
    let remote = &rest[slash..];
    if machine.is_empty() || !remote.starts_with('/') {
        return None;
    }
    Some((machine, remote))
}

/// The `file://` URI a language server expects for `path`.
/// For a local path this is `file_uri(path)`; for a host path
/// (`ssh://<machine>/<remote_abs_path>`) this is `file_uri(remote_abs_path)`,
/// because the language server runs on that host and speaks its filesystem paths.
pub fn document_uri(path: &str) -> String {
    match parse_host_path(path) {
        Some((_, remote)) => file_uri(remote),
        None => file_uri(path),
    }
}

/// A path as a `file://` URI, with whatever a URI cannot hold as it is
/// (a space, `#`, `%`, anything not ASCII) percent-encoded.
pub fn file_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                uri.push(byte as char)
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri
}

/// The path a `file://` URI names, if it is one.
pub fn uri_path(uri: &str) -> Option<String> {
    let encoded = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut rest = encoded.as_bytes();
    while let [first, tail @ ..] = rest {
        if *first == b'%'
            && let Some(hex) = tail.get(..2).and_then(|hex| std::str::from_utf8(hex).ok())
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            bytes.push(byte);
            rest = &tail[2..];
        } else {
            bytes.push(*first);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

/// Start `command` with no descriptors but its standard input, output and
/// error, whatever else this process has open when it starts. The same as
/// `tempest_core::process::keep_only_standard_descriptors`, which this crate
/// does not depend on.
///
/// For a program that runs long (a language server, its installer, an SSH
/// port forward). On macOS the standard library makes a pipe and only then
/// marks it close-on-exec, so a pipe that another thread is making for a
/// short command, `git` say, can be inherited by a program started at that
/// moment; whoever reads that command's output then waits for an end of file
/// that comes only when the long-running program exits.
///
/// Everything above standard error is marked close-on-exec in the child just
/// before it execs, which leaves the standard library's own pipe for
/// reporting a failed exec working.
#[cfg(unix)]
pub fn keep_only_standard_descriptors(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: the hook runs between fork and exec, and makes only
    // async-signal-safe system calls, on memory of its own stack.
    unsafe {
        command.pre_exec(|| {
            close_on_exec_above_stderr();
            Ok(())
        });
    }
}

#[cfg(unix)]
fn close_on_exec_above_stderr() {
    fn mark(fd: libc::c_int) {
        // SAFETY: `fcntl` on a descriptor that may not be open only fails.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
    // The open descriptors, when they fit; otherwise every possible one.
    #[cfg(target_os = "macos")]
    {
        const MOST: usize = 2048;
        const ONE: usize = std::mem::size_of::<libc::proc_fdinfo>();
        // SAFETY: `proc_fdinfo` is plain data, and `proc_pidinfo` writes
        // at most the size it is given.
        let mut open: [libc::proc_fdinfo; MOST] = unsafe { std::mem::zeroed() };
        let size = (MOST * ONE) as libc::c_int;
        let filled = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                open.as_mut_ptr().cast(),
                size,
            )
        };
        if filled > 0 && filled < size {
            for info in &open[..filled as usize / ONE] {
                if info.proc_fd > 2 {
                    mark(info.proc_fd);
                }
            }
            return;
        }
    }
    // SAFETY: a plain system call.
    let most = unsafe { libc::getdtablesize() };
    for fd in 3..most {
        mark(fd);
    }
}

#[cfg(all(test, unix))]
mod descriptor_tests {
    use super::keep_only_standard_descriptors;
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    #[test]
    fn a_long_running_child_keeps_no_inherited_pipe() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;
        let (mut reader, writer) = std::io::pipe().unwrap();
        let held = writer.as_raw_fd();
        let mut command = Command::new("sleep");
        command.arg("10").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // In this child only, the pipe is not close-on-exec, as a pipe being
        // made on another thread is for a moment on macOS. Only here, so
        // that no other test's child can take it.
        // SAFETY: one `fcntl` between fork and exec.
        unsafe {
            command.pre_exec(move || {
                libc::fcntl(held, libc::F_SETFD, 0);
                Ok(())
            });
        }
        keep_only_standard_descriptors(&mut command);
        let mut child = command.spawn().unwrap();
        drop(writer);
        let (sender, read) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(reader.read(&mut [0u8; 1]).ok());
        });
        let ended = read.recv_timeout(Duration::from_secs(5));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(ended, Ok(Some(0)), "the child held the pipe open");
    }

    #[test]
    fn a_program_that_cannot_be_started_still_fails_to_spawn() {
        let mut command = Command::new("/nonexistent/tempest-no-such-program");
        keep_only_standard_descriptors(&mut command);
        assert!(command.spawn().is_err());
    }
}
