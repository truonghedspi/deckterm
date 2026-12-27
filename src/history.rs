//! Command history for the Command Center: captures commands typed into the
//! terminal (and prompts sent via voice/transcript), persists them to
//! `history.toml`, and supports fuzzy search, favorites and deletion.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Maximum number of stored entries (favorites are kept when trimming).
pub const MAX_ENTRIES: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub command: String,
    /// Name of the session where the command was entered ("" if unknown).
    #[serde(default)]
    pub session: String,
    /// Unix timestamp in seconds when it was last used.
    pub at: u64,
    /// Pinned favorite (kept on clear, shown first).
    #[serde(default)]
    pub favorite: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HistoryFile {
    #[serde(default)]
    entries: Vec<HistoryEntry>,
}

/// Newest-first list of commands with dedupe and favorites.
#[derive(Debug, Clone, Default)]
pub struct CommandHistory {
    entries: Vec<HistoryEntry>,
}

impl CommandHistory {
    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    pub fn load(path: &Path) -> Self {
        crate::fsutil::read_with_backup(path, |text| {
            toml::from_str::<HistoryFile>(text)
                .map(|f| CommandHistory { entries: f.entries })
                .map_err(|e| e.to_string())
        })
        .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let file = HistoryFile {
            entries: self.entries.clone(),
        };
        let text = toml::to_string_pretty(&file)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        crate::fsutil::write_atomic_backup(path, text.as_bytes())
    }

    /// Record `command`: trims, ignores empty lines, moves an existing equal
    /// command to the top (keeping its favorite flag), and caps the list.
    pub fn record(&mut self, command: &str, session: &str, now: u64) {
        let command = command.trim();
        if command.is_empty() {
            return;
        }
        let favorite = match self.entries.iter().position(|e| e.command == command) {
            Some(idx) => self.entries.remove(idx).favorite,
            None => false,
        };
        self.entries.insert(
            0,
            HistoryEntry {
                command: command.to_string(),
                session: session.to_string(),
                at: now,
                favorite,
            },
        );
        self.trim();
    }

    fn trim(&mut self) {
        while self.entries.len() > MAX_ENTRIES {
            // Drop the oldest non-favorite; favorites survive.
            match self.entries.iter().rposition(|e| !e.favorite) {
                Some(idx) => {
                    self.entries.remove(idx);
                }
                None => break,
            }
        }
    }

    /// Indices into `entries` matching `query` (fuzzy), favorites first,
    /// preserving newest-first order inside each group.
    pub fn search(&self, query: &str) -> Vec<usize> {
        let q = query.trim().to_lowercase();
        let matches = |e: &HistoryEntry| {
            if q.is_empty() {
                return true;
            }
            fuzzy_match(&e.command.to_lowercase(), &q) || fuzzy_match(&e.session.to_lowercase(), &q)
        };
        let mut out: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.favorite && matches(e))
            .map(|(i, _)| i)
            .collect();
        out.extend(
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.favorite && matches(e))
                .map(|(i, _)| i),
        );
        out
    }

    pub fn toggle_favorite_at(&mut self, idx: usize) {
        if let Some(e) = self.entries.get_mut(idx) {
            e.favorite = !e.favorite;
        }
    }

    pub fn remove_at(&mut self, idx: usize) {
        if idx < self.entries.len() {
            self.entries.remove(idx);
        }
    }

    /// Remove every non-favorite entry.
    pub fn clear_non_favorites(&mut self) {
        self.entries.retain(|e| e.favorite);
    }
}

/// Case-insensitive substring or subsequence match (assumes lowercase input).
pub fn fuzzy_match(hay: &str, needle: &str) -> bool {
    hay.contains(needle) || {
        let mut it = hay.chars();
        needle.chars().all(|c| it.by_ref().any(|h| h == c))
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Human-friendly age of a timestamp ("just now", "5m ago", "2h ago", "3d ago").
pub fn relative_time(at: u64, now: u64) -> String {
    let d = now.saturating_sub(at);
    if d < 5 {
        "just now".into()
    } else if d < 60 {
        format!("{d}s ago")
    } else if d < 3600 {
        format!("{}m ago", d / 60)
    } else if d < 86_400 {
        format!("{}h ago", d / 3600)
    } else {
        format!("{}d ago", d / 86_400)
    }
}

/// Tracks keystrokes typed directly into a terminal so ordinary command lines
/// can be captured. Interactive line editing (arrows, Tab completion, Ctrl
/// shortcuts other than Ctrl+C) marks the line untrusted and skips recording.
#[derive(Debug, Default)]
pub struct LineTracker {
    buf: String,
    dirty: bool,
}

impl LineTracker {
    /// Printable text typed at the prompt.
    pub fn type_text(&mut self, text: &str) {
        if text.chars().any(|c| c.is_control()) {
            self.dirty = true;
            return;
        }
        self.buf.push_str(text);
    }

    pub fn backspace(&mut self) {
        self.buf.pop();
    }

    /// The shell may have changed the line (completion, history recall, …).
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Ctrl+C / Escape: discard the current line.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.dirty = false;
    }

    /// Current line only while it was built by plain typing (no arrows, Tab
    /// completion, paste or Ctrl shortcuts). Empty or untrusted → `None`.
    pub fn trusted_prefix(&self) -> Option<&str> {
        (!self.dirty && !self.buf.is_empty()).then_some(self.buf.as_str())
    }

    /// Enter: return the command line if it can be trusted, then reset.
    pub fn commit(&mut self) -> Option<String> {
        let text = self.buf.trim().to_string();
        let trusted = !self.dirty && !text.is_empty();
        self.reset();
        if trusted { Some(text) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_dedupes_and_moves_to_top() {
        let mut h = CommandHistory::default();
        h.record("  ", "ps", 1);
        assert!(h.entries().is_empty());
        h.record("git status", "ps", 10);
        h.record("cargo test", "ps", 20);
        h.record("git status", "ps2", 30);
        let e = h.entries();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].command, "git status");
        assert_eq!(e[0].session, "ps2");
        assert_eq!(e[0].at, 30);
        assert_eq!(e[1].command, "cargo test");
    }

    #[test]
    fn favorites_survive_trim_and_clear() {
        let mut h = CommandHistory::default();
        h.record("keep me", "ps", 1);
        h.toggle_favorite_at(0);
        for i in 0..(MAX_ENTRIES + 5) {
            h.record(&format!("cmd {i}"), "ps", 100 + i as u64);
        }
        assert_eq!(h.entries().len(), MAX_ENTRIES);
        assert!(
            h.entries()
                .iter()
                .any(|e| e.command == "keep me" && e.favorite)
        );
        h.clear_non_favorites();
        assert_eq!(h.entries().len(), 1);
        assert_eq!(h.entries()[0].command, "keep me");
    }

    #[test]
    fn search_pins_favorites_and_matches_fuzzy() {
        let mut h = CommandHistory::default();
        h.record("cargo build --release", "ps", 1);
        h.record("git status", "ps", 2);
        h.record("cargo test", "ps2", 3);
        // Newest-first order is [cargo test, git status, cargo build].
        h.toggle_favorite_at(0); // favorite "cargo test"
        h.record("cargo build --release", "ps", 4); // moves to top
        // Entries are now [cargo build, cargo test (fav), git status].
        let all = h.search("");
        // favorites first, then newest-first
        assert_eq!(all, vec![1, 0, 2]);
        let test = h.search("cargt");
        assert_eq!(test, vec![1]);
        let build = h.search("build");
        assert_eq!(build, vec![0]);
        assert!(h.search("zzz").is_empty());
    }

    #[test]
    fn save_and_load_roundtrip() {
        let path =
            std::env::temp_dir().join(format!("deckterm-history-test-{}.toml", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut h = CommandHistory::default();
        h.record("echo hello", "ps", 42);
        h.toggle_favorite_at(0);
        h.save(&path).unwrap();
        let loaded = CommandHistory::load(&path);
        assert_eq!(loaded.entries().len(), 1);
        assert_eq!(loaded.entries()[0].command, "echo hello");
        assert!(loaded.entries()[0].favorite);
        assert_eq!(loaded.entries()[0].at, 42);
        let _ = fs::remove_file(&path);
        // Missing file -> empty history.
        assert!(CommandHistory::load(&path).entries().is_empty());
    }

    #[test]
    fn line_tracker_captures_clean_lines_and_skips_dirty() {
        let mut t = LineTracker::default();
        t.type_text("echo hi");
        t.backspace();
        t.type_text("i!");
        assert_eq!(t.commit().as_deref(), Some("echo hi!"));
        assert_eq!(t.commit(), None);

        // Tab completion marks the line dirty -> not recorded.
        t.type_text("cargo te");
        t.mark_dirty();
        assert_eq!(t.commit(), None);

        // Ctrl+C / Escape resets.
        t.type_text("partial");
        t.reset();
        t.type_text("ls");
        assert_eq!(t.commit().as_deref(), Some("ls"));
        // Control chars in pasted text make it untrusted.
        t.type_text("a\nb");
        assert_eq!(t.commit(), None);

        // trusted_prefix feeds inline autosuggestions while typing.
        let mut t = LineTracker::default();
        assert_eq!(t.trusted_prefix(), None);
        t.type_text("git");
        assert_eq!(t.trusted_prefix(), Some("git"));
        t.type_text(" xin chào");
        assert_eq!(t.trusted_prefix(), Some("git xin chào"));
        t.backspace();
        assert_eq!(t.trusted_prefix(), Some("git xin chà"));
        t.mark_dirty();
        assert_eq!(t.trusted_prefix(), None);
        t.reset();
        assert_eq!(t.trusted_prefix(), None);
    }

    #[test]
    fn relative_time_labels() {
        assert_eq!(relative_time(100, 100), "just now");
        assert_eq!(relative_time(100, 103), "just now");
        assert_eq!(relative_time(100, 145), "45s ago");
        assert_eq!(relative_time(100, 100 + 600), "10m ago");
        assert_eq!(relative_time(100, 100 + 7200), "2h ago");
        assert_eq!(relative_time(100, 100 + 86_400 * 3), "3d ago");
    }
}
