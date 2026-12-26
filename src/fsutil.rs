//! Crash-safe file persistence helpers.
//!
//! Config, history and tool state are written via a temp file in the same
//! directory followed by an atomic rename, so a crash or power loss cannot
//! leave a half-written JSON/TOML file behind. `write_atomic_backup` also
//! keeps the previous version as `<file>.bak` for recovery.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_path(path: &Path) -> PathBuf {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.tmp-{}-{seq}", std::process::id()))
}

fn backup_path(path: &Path) -> PathBuf {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    path.with_file_name(format!("{name}.bak"))
}

/// Write `bytes` to `path` atomically (temp file + rename).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = temp_path(path);
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if path.exists() {
            // On Windows std::fs::rename replaces an existing destination.
            fs::rename(&tmp, path)?;
        } else {
            fs::rename(&tmp, path)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Atomically replace `path`, keeping the previous contents as `<file>.bak`.
/// Backup errors are ignored; the new file is still written.
pub fn write_atomic_backup(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if path.exists() {
        let _ = fs::copy(path, backup_path(path));
    }
    write_atomic(path, bytes)
}

/// Read `path`, or fall back to `<file>.bak` when the main file is missing or
/// corrupt according to `parse`.
pub fn read_with_backup<T>(path: &Path, parse: impl Fn(&str) -> Result<T, String>) -> Option<T> {
    if let Ok(text) = fs::read_to_string(path) {
        if let Ok(value) = parse(&text) {
            return Some(value);
        }
    }
    let bak = backup_path(path);
    let text = fs::read_to_string(&bak).ok()?;
    parse(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_and_backup_roundtrip() {
        let dir = std::env::temp_dir().join(format!("deckterm-fsutil-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("state.toml");
        write_atomic_backup(&path, b"first").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        assert!(!path.with_file_name("state.toml.bak").exists());
        write_atomic_backup(&path, b"second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        assert_eq!(
            fs::read_to_string(path.with_file_name("state.toml.bak")).unwrap(),
            "first"
        );
        // Corrupt main file -> helper falls back to the backup.
        fs::write(&path, b"not valid [[[").unwrap();
        let recovered = read_with_backup(&path, |text| {
            if text == "first" || text == "second" {
                Ok(text.to_string())
            } else {
                Err("bad".into())
            }
        });
        assert_eq!(recovered.as_deref(), Some("first"));
        let _ = fs::remove_dir_all(&dir);
    }
}
