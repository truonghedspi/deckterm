//! Profile configuration, loaded from a TOML file.

use std::fs;
use std::path::{Path, PathBuf};

use std::collections::HashMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::secrets;
use crate::settings::AppSettings;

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
    /// Extra environment variables for this session (local PTY env, or
    /// exported at the start of an SSH session's command).
    #[serde(default)]
    pub env: HashMap<String, String>,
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
    /// Per-session terminal font sizes (session name → px), set with
    /// Ctrl+= / Ctrl+- and restored on launch.
    #[serde(default)]
    pub font_sizes: HashMap<String, f32>,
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
    /// Application settings (theme, font size, env, templates, AI, MCP).
    #[serde(default)]
    pub settings: AppSettings,
    /// Saved SSH port-forwarding rules.
    #[serde(default)]
    pub tunnels: Vec<crate::tunnel::TunnelConfig>,
}

/// Portable mode: if `portable.txt` or `deckterm.toml` sits next to the
/// executable, config lives there instead of the per-user config directory.
fn portable_path_in(dir: &Path) -> Option<PathBuf> {
    (dir.join("portable.txt").exists() || dir.join("deckterm.toml").exists())
        .then(|| dir.join("deckterm.toml"))
}

impl Config {
    /// Default config path, platform aware. Portable builds keep `deckterm.toml`
    /// beside the executable; `DECKTERM_CONFIG` and `--config` override it.
    pub fn default_path() -> PathBuf {
        if let Ok(p) = std::env::var("DECKTERM_CONFIG") {
            if !p.trim().is_empty() {
                return PathBuf::from(p);
            }
        }
        if let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            if let Some(p) = portable_path_in(&dir) {
                return p;
            }
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("deckterm")
            .join("config.toml")
    }

    /// Load config from `path`. If missing, writes a starter template so the
    /// user has something to edit, and returns an empty config.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let mut cfg: Config = toml::from_str(&text)
                    .with_context(|| format!("parsing config {}", path.display()))?;
                cfg.decrypt_secrets()
                    .with_context(|| format!("decrypting secrets in {}", path.display()))?;
                Ok(cfg)
            }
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
        let mut copy = self.clone();
        copy.encrypt_secrets()
            .context("encrypting stored secrets")?;
        let text = toml::to_string_pretty(&copy).context("serializing config")?;
        fs::write(path, text).with_context(|| format!("writing config {}", path.display()))?;
        Ok(())
    }

    /// Decrypt DPAPI-protected passwords/API keys after loading.
    pub fn decrypt_secrets(&mut self) -> Result<()> {
        for p in &mut self.profiles {
            if let Some(stored) = p.password.clone() {
                p.password = secrets::decrypt_opt(Some(&stored))?;
            }
        }
        if let Some(stored) = self.settings.ai.api_key.clone() {
            self.settings.ai.api_key = secrets::decrypt_opt(Some(&stored))?;
        }
        Ok(())
    }

    /// Encrypt secrets before writing. Legacy plaintext is protected too.
    pub fn encrypt_secrets(&mut self) -> Result<()> {
        for p in &mut self.profiles {
            p.password = secrets::encrypt_opt(p.password.as_deref())?;
        }
        self.settings.ai.api_key = secrets::encrypt_opt(self.settings.ai.api_key.as_deref())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::AppSettings;

    fn sample(path: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.settings = AppSettings::default();
        cfg.profiles.push(Profile {
            name: "prod".into(),
            host: "example.com".into(),
            user: "ubuntu".into(),
            port: 22,
            key: None,
            password: Some("p@ssw0rd!".into()),
            command: None,
            shell: None,
            local: false,
            env: HashMap::from([("FOO".to_string(), "bar".to_string())]),
        });
        cfg.settings.ai.api_key = Some("sk-test-secret".into());
        cfg.save(path).unwrap();
        cfg
    }

    #[test]
    fn save_encrypts_secrets_and_load_decrypts() {
        let path = std::env::temp_dir().join(format!(
            "deckterm-config-secret-{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let cfg = sample(&path);
        let raw = std::fs::read_to_string(&path).unwrap();
        #[cfg(windows)]
        {
            assert!(!raw.contains("p@ssw0rd!"));
            assert!(!raw.contains("sk-test-secret"));
            assert!(raw.contains("dpapi:"));
        }
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.profiles[0].password.as_deref(), Some("p@ssw0rd!"));
        assert_eq!(
            loaded.profiles[0].env.get("FOO").map(String::as_str),
            Some("bar")
        );
        assert_eq!(
            loaded.settings.ai.api_key.as_deref(),
            Some("sk-test-secret")
        );
        assert_eq!(loaded.profiles[0].name, "prod");
        let _ = cfg;
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn portable_path_detects_marker_or_config_next_to_binary() {
        let dir = std::env::temp_dir().join(format!("deckterm-portable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(portable_path_in(&dir).is_none());
        std::fs::write(dir.join("portable.txt"), "").unwrap();
        assert_eq!(portable_path_in(&dir), Some(dir.join("deckterm.toml")));
        std::fs::remove_file(dir.join("portable.txt")).unwrap();
        std::fs::write(dir.join("deckterm.toml"), "").unwrap();
        assert_eq!(portable_path_in(&dir), Some(dir.join("deckterm.toml")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plaintext_password_still_loads() {
        let path = std::env::temp_dir().join(format!(
            "deckterm-config-legacy-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "[[profiles]]\nname = \"a\"\nhost = \"h\"\npassword = \"plain\"\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.profiles[0].password.as_deref(), Some("plain"));
        let _ = std::fs::remove_file(&path);
    }
}
