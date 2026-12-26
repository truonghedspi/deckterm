//! Profile configuration, loaded from a TOML file.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub host: String,
    #[serde(default = "default_user")]
    pub user: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Path to a private key (OpenSSH or PEM). Preferred auth method.
    #[serde(default)]
    pub key: Option<PathBuf>,
    /// Fallback password. Omit and deckterm prompts on stdin if no key is set.
    #[serde(default)]
    pub password: Option<String>,
    /// Optional command to exec instead of a login shell (e.g. "claude", "codex").
    #[serde(default)]
    pub command: Option<String>,
    /// Local shell to run when `local = true`: a command line whose first
    /// word is the program (`"pwsh"`, `"powershell"`, `"wsl -d Ubuntu"`, or a
    /// full path). Defaults to cmd.exe.
    #[serde(default)]
    pub shell: Option<String>,
    /// Run a local PTY (Windows ConPTY) instead of an SSH connection.
    #[serde(default)]
    pub local: bool,
}

fn default_user() -> String {
    "ubuntu".to_string()
}

fn default_port() -> u16 {
    22
}

/// A named project grouping of saved sessions (profiles).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Workspace {
    pub name: String,
    /// Profile names (saved sessions) opened together by this workspace.
    #[serde(default)]
    pub sessions: Vec<String>,
}

/// GUI runtime state saved when the app exits and restored on next launch:
/// open sessions (tabs), focused session, zoom and panel visibility.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UiState {
    #[serde(default)]
    pub sidebar_open: Option<bool>,
    #[serde(default)]
    pub voice_open: Option<bool>,
    /// Every open session name in tab order (includes background tabs not
    /// shown in a pane).
    #[serde(default)]
    pub tabs: Vec<String>,
    /// Focused session name.
    #[serde(default)]
    pub active: Option<String>,
    /// Whether the focused pane was zoomed.
    #[serde(default)]
    pub zoomed: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    /// Runtime UI state (saved on exit, restored on launch). Kept before the
    /// table-valued fields so the TOML serializer emits it before them.
    #[serde(default)]
    pub ui: UiState,
    #[serde(default)]
    pub profiles: Vec<Profile>,
    /// Saved GUI workspace layout (session names + splits + ratios).
    #[serde(default)]
    pub layout: Option<crate::workspace::SavedLayout>,
    /// Named project workspaces (groups of profiles).
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
}

impl Config {
    /// Default config path, platform aware.
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("deckterm")
            .join("config.toml")
    }

    /// Load config from `path`. If missing, writes a starter template so the
    /// user has something to edit, and returns an empty config.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .with_context(|| format!("parsing config {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let starter = include_str!("../config.example.toml");
                if let Some(dir) = path.parent() {
                    let _ = fs::create_dir_all(dir);
                }
                let _ = fs::write(path, starter);
                Ok(Self::default())
            }
            Err(e) => Err(e).with_context(|| format!("reading config {}", path.display())),
        }
    }

    /// Persist this config back to `path` (used by the session manager UI).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let text = toml::to_string_pretty(self).context("serializing config")?;
        fs::write(path, text).with_context(|| format!("writing config {}", path.display()))?;
        Ok(())
    }
}
