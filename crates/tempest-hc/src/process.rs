//! What a terminal's processes tell: which terminal another process
//! descends from, and whether a program is a shell.

/// A process and those it was started by, itself first, as far up as can
/// be told. Only macOS is asked; elsewhere the process alone.
pub fn ancestry(pid: u32) -> Vec<u32> {
    const MOST: usize = 32;
    let mut line = vec![pid];
    while line.len() < MOST
        && let Some(parent) = line.last().copied().and_then(parent_of)
        && parent > 1
        && !line.contains(&parent)
    {
        line.push(parent);
    }
    line
}

#[cfg(target_os = "macos")]
fn parent_of(pid: u32) -> Option<u32> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: `proc_bsdinfo` is plain data, and `proc_pidinfo` writes at
    // most the size it is given.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let filled = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (filled == size).then_some(info.pbi_ppid)
}

#[cfg(not(target_os = "macos"))]
fn parent_of(_pid: u32) -> Option<u32> {
    None
}

/// Whether a program is a shell, going by its name.
pub fn is_shell_name(name: &str) -> bool {
    let name = name.rsplit('/').next().unwrap_or(name).trim_start_matches('-');
    matches!(name, "zsh" | "bash" | "fish" | "sh" | "dash" | "ksh" | "tcsh" | "csh" | "nu" | "pwsh")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_is_traced_to_those_that_started_it() {
        let line = ancestry(std::process::id());
        assert_eq!(line[..2], [std::process::id(), std::os::unix::process::parent_id()]);
        assert!(!line.contains(&1), "not to launchd, which started everything");
    }

    #[test]
    fn a_shell_is_known_by_its_name() {
        for shell in ["zsh", "-zsh", "/bin/bash", "fish"] {
            assert!(is_shell_name(shell), "{shell}");
        }
        for program in ["vim", "cargo", "zshy", ""] {
            assert!(!is_shell_name(program), "{program}");
        }
    }
}
