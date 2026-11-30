//! Keeping a provider's session metadata between runs.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Read what was saved, by session key. A missing or damaged file is `None`.
pub(crate) fn load<T: DeserializeOwned>(path: &Path) -> Option<BTreeMap<String, T>> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn save<T: Serialize>(
    path: &Path,
    entries: &BTreeMap<String, T>,
) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(entries).map_err(std::io::Error::other)?;
    tempest_core::config::write_atomic(path, text.as_bytes())
}
