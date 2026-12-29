//! The operating systems a ticket can ask for with a label.
//!
//! A ticket labelled `macos`, `linux` or `windows` is only for a machine
//! that runs it. What a machine runs is never configured: this Mac knows,
//! and a host says so when its helpers are checked
//! ([`crate::host_helpers::HostHelpersStatus::os`]).

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostOs {
    MacOs,
    Linux,
    Windows,
}

impl HostOs {
    pub const ALL: [HostOs; 3] = [Self::MacOs, Self::Linux, Self::Windows];

    /// What this machine runs.
    pub fn local() -> Option<Self> {
        Self::from_label(std::env::consts::OS)
    }

    /// Read what `uname -s` printed. Linux in WSL is Linux; the shells that
    /// run on Windows itself name it after themselves (`MINGW64_NT-10.0`).
    pub fn from_uname(name: &str) -> Option<Self> {
        match name.trim() {
            "Darwin" => Some(Self::MacOs),
            "Linux" => Some(Self::Linux),
            "Windows" | "Windows_NT" => Some(Self::Windows),
            other => ["MINGW", "MSYS", "CYGWIN"]
                .iter()
                .any(|shell| other.starts_with(shell))
                .then_some(Self::Windows),
        }
    }

    /// The label that asks for it.
    pub fn label(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }

    /// The system a label asks for, however it is capitalized.
    pub fn from_label(label: &str) -> Option<Self> {
        let label = label.trim();
        Self::ALL.into_iter().find(|os| os.label().eq_ignore_ascii_case(label))
    }

    /// The systems a ticket with these labels may be worked on; none when
    /// it does not matter. With several, any of them will do.
    pub fn asked_for<'a>(labels: impl IntoIterator<Item = &'a str>) -> Vec<Self> {
        let mut asked = Vec::new();
        for os in labels.into_iter().filter_map(Self::from_label) {
            if !asked.contains(&os) {
                asked.push(os);
            }
        }
        asked
    }

    /// `Linux`, or `Linux or Windows`.
    pub fn names(systems: &[Self]) -> String {
        systems.iter().map(|os| os.to_string()).collect::<Vec<_>>().join(" or ")
    }
}

impl fmt::Display for HostOs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MacOs => "macOS",
            Self::Linux => "Linux",
            Self::Windows => "Windows",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_asks_for_a_system_by_its_name_only() {
        assert_eq!(HostOs::from_label(" macOS "), Some(HostOs::MacOs));
        assert_eq!(HostOs::from_label("Linux"), Some(HostOs::Linux));
        assert_eq!(HostOs::from_label("WINDOWS"), Some(HostOs::Windows));
        for other in ["", "Bug", "mac", "linux-only", "windows 11", "darwin"] {
            assert_eq!(HostOs::from_label(other), None, "{other:?}");
        }
        assert_eq!(HostOs::asked_for(["Bug", "agent"]), []);
        let both = HostOs::asked_for(["linux", "Bug", "Windows", "LINUX"]);
        assert_eq!(both, [HostOs::Linux, HostOs::Windows]);
        assert_eq!(HostOs::names(&both), "Linux or Windows");
    }

    #[test]
    fn a_machine_is_known_by_its_uname() {
        assert_eq!(HostOs::from_uname("Darwin\n"), Some(HostOs::MacOs));
        assert_eq!(HostOs::from_uname("Linux"), Some(HostOs::Linux));
        for windows in
            ["Windows", "MINGW64_NT-10.0-22631", "MSYS_NT-10.0", "CYGWIN_NT-10.0", "Windows_NT"]
        {
            assert_eq!(HostOs::from_uname(windows), Some(HostOs::Windows), "{windows}");
        }
        for other in ["", "FreeBSD", "linux-gnu"] {
            assert_eq!(HostOs::from_uname(other), None, "{other:?}");
        }
        #[cfg(target_os = "macos")]
        assert_eq!(HostOs::local(), Some(HostOs::MacOs));
    }
}
