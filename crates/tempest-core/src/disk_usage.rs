//! How much disk a directory takes, for the Worktree Manager.
//!
//! Counted as `du` counts: the blocks each file has on disk, symbolic links
//! not followed, and a file with several hard links counted once. Anything
//! that cannot be read is left out rather than failing the whole count.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// The bytes `path` and everything under it take on disk, leaving out the
/// directories in `skip` (another worktree nested inside this one, say,
/// which is counted on its own). `None` if `stop` was set before the count
/// finished; it is looked at before each directory.
pub fn directory_size(path: &Path, skip: &[PathBuf], stop: &AtomicBool) -> Option<u64> {
    let mut seen = HashSet::new();
    let mut total = 0;
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        total += counted(&meta, &mut seen);
        if !meta.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let child = entry.path();
            if file_type.is_dir() {
                if !skip.contains(&child) {
                    pending.push(child);
                }
            } else if let Ok(meta) = entry.metadata() {
                // `DirEntry::metadata` does not follow a symbolic link.
                total += counted(&meta, &mut seen);
            }
        }
    }
    Some(total)
}

/// What one entry adds: its blocks, or nothing if it is a hard link to a
/// file already counted.
#[cfg(unix)]
fn counted(meta: &fs::Metadata, seen: &mut HashSet<(u64, u64)>) -> u64 {
    use std::os::unix::fs::MetadataExt;
    if meta.nlink() > 1 && !meta.is_dir() && !seen.insert((meta.dev(), meta.ino())) {
        return 0;
    }
    meta.blocks() * 512
}

#[cfg(not(unix))]
fn counted(meta: &fs::Metadata, _seen: &mut HashSet<(u64, u64)>) -> u64 {
    meta.len()
}

/// A size as Finder writes it: decimal units, one decimal place from
/// megabytes up ("812 KB", "1.4 GB").
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    // Kilobytes are whole, so they reach "1000" from 999.5; the others,
    // with one decimal, from 999.95.
    while value >= if unit == 0 { 999.5 } else { 999.95 } && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} KB", value.round() as u64)
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(path: &Path, skip: &[PathBuf]) -> u64 {
        directory_size(path, skip, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn stops_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(directory_size(dir.path(), &[], &AtomicBool::new(true)), None);
    }

    fn write(path: &Path, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn counts_files_in_nested_directories() {
        let dir = tempfile::tempdir().unwrap();
        let empty = size(dir.path(), &[]);
        write(&dir.path().join("a.txt"), 100_000);
        write(&dir.path().join("sub/deeper/b.bin"), 200_000);
        let size = size(dir.path(), &[]) - empty;
        // Blocks round up, and the new directories take some of their own.
        assert!((300_000..400_000).contains(&size), "{size}");
    }

    #[test]
    fn leaves_out_skipped_directories() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("mine.txt"), 50_000);
        write(&dir.path().join("nested/theirs.txt"), 500_000);
        let all = size(dir.path(), &[]);
        let without = size(dir.path(), &[dir.path().join("nested")]);
        assert!(all - without >= 500_000, "{all} {without}");
    }

    #[cfg(unix)]
    #[test]
    fn counts_a_hard_linked_file_once_and_does_not_follow_symbolic_links() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(&dir.path().join("one.bin"), 400_000);
        let once = size(dir.path(), &[]);
        fs::hard_link(dir.path().join("one.bin"), dir.path().join("two.bin")).unwrap();
        write(&outside.path().join("big.bin"), 2_000_000);
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let after = size(dir.path(), &[]);
        assert!(after - once < 100_000, "{once} {after}");
    }

    #[test]
    fn a_missing_directory_is_empty() {
        assert_eq!(size(Path::new("/no/such/directory/here"), &[]), 0);
    }

    #[test]
    fn sizes_read_as_finder_writes_them() {
        assert_eq!(format_size(0), "0 bytes");
        assert_eq!(format_size(999), "999 bytes");
        assert_eq!(format_size(1_000), "1 KB");
        assert_eq!(format_size(812_400), "812 KB");
        assert_eq!(format_size(999_960), "1.0 MB");
        assert_eq!(format_size(999_600), "1.0 MB");
        assert_eq!(format_size(999_400), "999 KB");
        assert_eq!(format_size(1_440_000), "1.4 MB");
        assert_eq!(format_size(23_400_000_000), "23.4 GB");
        assert_eq!(format_size(2_000_000_000_000), "2.0 TB");
    }
}
