//! Saving an issue's images in its worktree on an SSH host, for an agent
//! that works there.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempest_core::issue::{ImageFolder, MAKE_FOLDER_SCRIPT};
use tempest_hc::HcClient;

const TIMEOUT: Duration = Duration::from_secs(60);
/// herdr-core takes 8 MiB of input for a program, encoded; an image can be
/// larger.
const CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// Adds its input to what there is of the file `$1`, for this user only.
const APPEND_SCRIPT: &str = "umask 077; cat >> \"$1.part\"";
/// All of it is there: give it its name.
const FINISH_SCRIPT: &str = "mv \"$1.part\" \"$1\"";
const GIVE_UP_SCRIPT: &str = "rm -f \"$1.part\"";

/// The images' folder in a worktree on `machine`.
pub struct HostImageFolder<'a> {
    pub client: &'a HcClient,
    pub machine: &'a str,
    /// The worktree's absolute path there.
    pub worktree: &'a str,
}

impl HostImageFolder<'_> {
    fn run(&self, script: &str, argument: &str, input: Option<&[u8]>) -> Result<String, String> {
        let argv = ["/bin/sh", "-c", script, "_", argument];
        let out = self
            .client
            .exec_argv(Some(self.machine), &argv, None, &BTreeMap::new(), input, TIMEOUT)
            .map_err(|error| {
                format!(
                    "{}: {}",
                    self.machine,
                    tempest_core::redact::without_secrets_in_output_with_path_headers(
                        &error.to_string()
                    )
                )
            })?;
        if out.timed_out {
            return Err(format!("{} did not answer in time", self.machine));
        }
        if !out.succeeded() {
            let raw = String::from_utf8_lossy(&out.stderr);
            let kept = if out.truncated {
                match raw.rsplit_once('\n') {
                    Some((whole, _)) => whole,
                    None => "",
                }
            } else {
                raw.as_ref()
            };
            let said = tempest_core::redact::without_secrets_in_output_with_path_headers(kept)
                .trim()
                .to_owned();
            return Err(if said.is_empty() { format!("{} refused", self.machine) } else { said });
        }
        String::from_utf8(out.stdout).map_err(|_| "its folder's name is not text".to_owned())
    }
}

impl ImageFolder for HostImageFolder<'_> {
    fn make(&self) -> Result<PathBuf, String> {
        let printed = self.run(MAKE_FOLDER_SCRIPT, self.worktree, None)?;
        Ok(PathBuf::from(printed.strip_suffix('\n').unwrap_or(&printed)))
    }

    /// The folder was just made and is only this user's, so what is written
    /// in it is new. An image whose transfer breaks off never has its name.
    fn write(&self, path: &Path, data: &[u8]) -> Result<(), String> {
        let path = path.to_string_lossy();
        let sent = data
            .chunks(CHUNK_BYTES)
            .try_for_each(|chunk| self.run(APPEND_SCRIPT, &path, Some(chunk)).map(drop))
            .and_then(|()| self.run(FINISH_SCRIPT, &path, None).map(drop));
        if sent.is_err() {
            let _ = self.run(GIVE_UP_SCRIPT, &path, None);
        }
        sent
    }
}
