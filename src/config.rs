//! Profile configuration, loaded from a TOML file.

use std::fs;
use std::path::{Path, PathBuf};

use std::collections::HashMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::secrets;
use crate::settings::AppSettings;
use crate::workspace::{SavedLayout, SessionTarget};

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
    /// User-defined environment label used to group the session in the
    /// sidebar (free-form: "SIT", "UAT", "PROD", "Dev", …). `None` means
    /// ungrouped. One session belongs to at most one environment.
    #[serde(default)]
    pub environment: Option<String>,
    /// Directory the session starts in. Local sessions: the shell's working
    /// directory (supports `~`). Remote sessions: the remote directory (POSIX
    /// `cd` or `tmux -c`; Windows paths use `pushd`).
    #[serde(default)]
    pub start_dir: Option<String>,
}

impl Profile {
    /// Trimmed, non-empty environment label.
    pub fn environment_label(&self) -> Option<&str> {
        self.environment
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Trimmed, non-empty start directory.
    pub fn start_directory(&self) -> Option<&str> {
        self.start_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

fn default_user() -> String {
    "ubuntu".to_string()
}

fn default_port() -> u16 {
    22
}

/// A named, ordered launch set of saved profiles and remote tmux sessions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Workspace {
    pub name: String,
    /// Ordered saved-profile or tmux-session targets opened together.
    #[serde(default)]
    pub sessions: Vec<SessionTarget>,
}

/// GUI runtime state saved when the app exits and restored on next launch:
/// open sessions (tabs), focused session, zoom and panel visibility.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UiState {
    #[serde(default)]
    pub sidebar_open: Option<bool>,
    #[serde(default)]
    pub voice_open: Option<bool>,
    /// Every open session target in tab order (includes background tabs not
    /// shown in a pane). Legacy string names deserialize as profile targets.
    #[serde(default)]
    pub tabs: Vec<SessionTarget>,
    /// Focused session target.
    #[serde(default)]
    pub active: Option<SessionTarget>,
    /// Whether the focused pane was zoomed.
    #[serde(default)]
    pub zoomed: bool,
    /// Per-session terminal font sizes (session name → px), set with
    /// Ctrl+= / Ctrl+- and restored on launch.
    #[serde(default)]
    pub font_sizes: HashMap<String, f32>,
    /// Sidebar width in points (drag the sidebar edge to resize).
    #[serde(default)]
    pub sidebar_width: Option<f32>,
    /// Per-profile default folder of the FILES explorer (profile name → remote
    /// path). Takes precedence over the profile's `start_dir`; `"."` is the
    /// remote home directory.
    #[serde(default)]
    pub explorer_roots: HashMap<String, String>,
}

pub const CONFIG_VERSION: u32 = 2;

fn default_config_version() -> u32 {
    CONFIG_VERSION
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    /// Schema version for forward-compatible migrations.
    #[serde(default = "default_config_version")]
    pub version: u32,
    /// Runtime UI state (saved on exit, restored on launch). Kept before the
    /// table-valued fields so the TOML serializer emits it before them.
    #[serde(default)]
    pub ui: UiState,
    #[serde(default)]
    pub profiles: Vec<Profile>,
    /// Saved GUI workspace layout (session targets + splits + ratios).
    #[serde(default)]
    pub layout: Option<SavedLayout>,
    /// Named workspaces containing ordered session targets.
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

/// Derived state file next to the config file (`history.toml`, `ai.json`, …).
/// Keeping this in one place guarantees portable mode keeps every state file
/// beside the executable together with `deckterm.toml`.
pub fn state_path(cfg_path: &Path, suffix: &str) -> PathBuf {
    cfg_path.with_extension(suffix)
}

/// Path of the previous config version kept by [`Config::save`].
pub fn backup_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    path.with_file_name(format!("{name}.bak"))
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
    /// user has something to edit, and returns an empty config. If the file is
    /// corrupt, the last `config.toml.bak` is restored automatically.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => match Self::parse_and_decrypt(path, &text) {
                Ok(cfg) => Ok(cfg),
                Err(primary_err) => {
                    let bak = backup_path_for(path);
                    if let Ok(backup) = fs::read_to_string(&bak) {
                        let mut recovered = Self::parse_and_decrypt(&bak, &backup)
                            .with_context(|| format!("recovering config from {}", bak.display()))?;
                        recovered.version = CONFIG_VERSION;
                        // Put the recovered contents back so the next save does not
                        // overwrite a corrupt primary file.
                        let _ = crate::fsutil::write_atomic(path, backup.as_bytes());
                        return Ok(recovered);
                    }
                    Err(primary_err)
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let starter = include_str!("../config.example.toml");
                if let Some(dir) = path.parent() {
                    let _ = fs::create_dir_all(dir);
                }
                let _ = crate::fsutil::write_atomic(path, starter.as_bytes());
                Ok(Self::default())
            }
            Err(e) => Err(e).with_context(|| format!("reading config {}", path.display())),
        }
    }

    fn parse_and_decrypt(path: &Path, text: &str) -> Result<Self> {
        let mut cfg: Config =
            toml::from_str(text).with_context(|| format!("parsing config {}", path.display()))?;
        cfg.migrate()
            .with_context(|| format!("migrating config {}", path.display()))?;
        cfg.decrypt_secrets()
            .with_context(|| format!("decrypting secrets in {}", path.display()))?;
        Ok(cfg)
    }

    /// Upgrade older config files in memory. Unknown future versions are
    /// rejected instead of silently dropping fields.
    pub fn migrate(&mut self) -> Result<()> {
        if self.version > CONFIG_VERSION {
            anyhow::bail!(
                "config version {} is newer than supported version {}",
                self.version,
                CONFIG_VERSION
            );
        }
        if self.version == 0 {
            self.version = CONFIG_VERSION;
        }
        // Future migrations: match self.version { 1 => { ...; self.version = 2; } ... }
        self.version = CONFIG_VERSION;
        Ok(())
    }

    /// Persist this config back to `path` (used by the session manager UI).
    /// Writes atomically and keeps the previous version as `<file>.bak`.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let mut copy = self.clone();
        copy.version = CONFIG_VERSION;
        copy.encrypt_secrets()
            .context("encrypting stored secrets")?;
        let text = toml::to_string_pretty(&copy).context("serializing config")?;
        crate::fsutil::write_atomic_backup(path, text.as_bytes())
            .with_context(|| format!("writing config {}", path.display()))?;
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
            environment: None,
            start_dir: None,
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
    fn config_version_and_corrupt_backup_recovery() {
        let path = std::env::temp_dir().join(format!(
            "deckterm-config-recover-{}.toml",
            std::process::id()
        ));
        let bak = backup_path_for(&path);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&bak);
        // Old config without a version field migrates to the current version.
        std::fs::write(&path, "[[profiles]]\nname = \"old\"\nhost = \"h\"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.profiles[0].name, "old");
        assert_eq!(cfg.version, CONFIG_VERSION);
        // Two saves leave the previous version in `.bak`.
        cfg.save(&path).unwrap();
        let mut updated = cfg.clone();
        updated.profiles.push(Profile {
            name: "second".into(),
            host: "h2".into(),
            user: "u".into(),
            port: 22,
            key: None,
            password: None,
            command: None,
            shell: None,
            local: false,
            env: HashMap::new(),
            environment: None,
            start_dir: None,
        });
        updated.save(&path).unwrap();
        assert!(bak.exists());
        // Corrupt the primary file -> load restores the backup.
        std::fs::write(&path, "this is not toml [[[").unwrap();
        let recovered = Config::load(&path).unwrap();
        assert_eq!(recovered.profiles.len(), 1);
        assert_eq!(recovered.profiles[0].name, "old");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&bak);
    }

    #[test]
    fn portable_state_paths_stay_next_to_config() {
        let cfg = PathBuf::from("C:/portable/deckterm.toml");
        for suffix in ["history.toml", "ai.json", "approvals.json", "monitor.json"] {
            let state = state_path(&cfg, suffix);
            assert_eq!(state.parent(), cfg.parent());
            assert!(state.to_string_lossy().contains("deckterm"));
        }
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

    #[test]
    fn legacy_workspace_and_ui_strings_load_as_profile_targets() {
        let path = std::env::temp_dir().join(format!(
            "deckterm-config-legacy-targets-{}.toml",
            std::process::id()
        ));
        let backup = backup_path_for(&path);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&backup);
        std::fs::write(
            &path,
            r#"
version = 1
ui = { tabs = ["prod", "prod:api"], active = "prod:api" }
layout = { kind = "leaf", name = "prod:api" }
profiles = [{ name = "prod", host = "127.0.0.1" }]
workspaces = [{ name = "old", sessions = ["prod", "staging"] }]
"#,
        )
        .unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.version, CONFIG_VERSION);
        assert_eq!(
            loaded.workspaces[0].sessions,
            vec![
                SessionTarget::Profile("prod".into()),
                SessionTarget::Profile("staging".into())
            ]
        );
        assert_eq!(
            loaded.ui.tabs,
            vec![
                SessionTarget::Profile("prod".into()),
                SessionTarget::Profile("prod:api".into())
            ]
        );
        assert_eq!(
            loaded.ui.active,
            Some(SessionTarget::Profile("prod:api".into()))
        );
        assert_eq!(
            loaded.layout.as_ref().unwrap().targets(),
            vec![SessionTarget::Profile("prod:api".into())]
        );

        loaded.save(&path).unwrap();
        let roundtrip = Config::load(&path).unwrap();
        assert_eq!(roundtrip.workspaces, loaded.workspaces);
        assert_eq!(roundtrip.ui.tabs, loaded.ui.tabs);
        assert_eq!(roundtrip.ui.active, loaded.ui.active);
        assert_eq!(roundtrip.layout, loaded.layout);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(backup);
    }
    #[test]
    fn profile_environment_and_start_dir_roundtrip_and_legacy_default() {
        let path = std::env::temp_dir().join(format!(
            "deckterm-config-envgroup-{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut cfg = Config::default();
        cfg.profiles.push(Profile {
            name: "web".into(),
            host: "example.com".into(),
            user: "ubuntu".into(),
            port: 22,
            key: None,
            password: None,
            command: None,
            shell: None,
            local: false,
            env: HashMap::new(),
            environment: Some("  SIT  ".into()),
            start_dir: Some(" /srv/app ".into()),
        });
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.profiles[0].environment_label(), Some("SIT"));
        assert_eq!(loaded.profiles[0].start_directory(), Some("/srv/app"));
        // Legacy profiles without the new keys load with None.
        std::fs::write(&path, "[[profiles]]\nname = \"old\"\nhost = \"h\"\n").unwrap();
        let old = Config::load(&path).unwrap();
        assert!(old.profiles[0].environment.is_none());
        assert!(old.profiles[0].start_dir.is_none());
        let _ = std::fs::remove_file(&path);
    }
}
