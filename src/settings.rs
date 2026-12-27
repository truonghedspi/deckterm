//! Application settings stored in `config.toml` under `[settings]`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppTheme {
    Dark,
    Light,
}

impl Default for AppTheme {
    fn default() -> Self {
        Self::Dark
    }
}

/// A key/value environment variable passed to local shells and remote sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVar {
    pub name: String,
    #[serde(default)]
    pub value: String,
}

/// A reusable command template (sent to the active terminal from the palette).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandTemplate {
    pub name: String,
    pub command: String,
}

/// OpenAI-compatible chat completion endpoint configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiConfig {
    #[serde(default = "default_ai_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_ai_model")]
    pub model: String,
    /// Name of the environment variable holding the API key.
    #[serde(default = "default_ai_key_env")]
    pub api_key_env: String,
    /// Optional literal API key (prefer the env var; saved encrypted like passwords).
    #[serde(default)]
    pub api_key: Option<String>,
    /// Allow the AI assistant to call MCP tools without Approval Center
    /// confirmation. Defaults to false; every tool call asks first otherwise.
    #[serde(default)]
    pub auto_approve_tools: bool,
}

fn default_ai_endpoint() -> String {
    "https://api.openai.com/v1/chat/completions".into()
}
fn default_ai_model() -> String {
    "gpt-4o-mini".into()
}
fn default_ai_key_env() -> String {
    "OPENAI_API_KEY".into()
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            endpoint: default_ai_endpoint(),
            model: default_ai_model(),
            api_key_env: default_ai_key_env(),
            api_key: None,
            auto_approve_tools: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default = "default_mcp_transport")]
    pub transport: String,
    /// URL for `http` (Streamable HTTP) or `sse` transports.
    #[serde(default)]
    pub url: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    /// Extra HTTP headers for `http`/`sse` transports (e.g. Authorization).
    #[serde(default)]
    pub headers: Vec<EnvVar>,
}

fn default_mcp_transport() -> String {
    "stdio".into()
}

fn default_monitor_interval() -> u64 {
    5
}
fn default_cpu_alert() -> f64 {
    85.0
}
fn default_mem_alert() -> f64 {
    85.0
}
fn default_disk_alert() -> f64 {
    90.0
}
fn default_font_size() -> f32 {
    15.0
}
fn default_scrollback_lines() -> usize {
    10_000
}
fn default_attention_debounce_ms() -> u64 {
    250
}
fn default_attention_quiet_ms() -> u64 {
    500
}
fn default_true() -> bool {
    true
}

/// Smart background-terminal attention detection settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttentionSettings {
    /// Master switch for output/screen-based detection. Explicit session
    /// errors and closed sessions still surface in the tab strip.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Minimum quiet time before an approval/question prompt is classified.
    #[serde(default = "default_attention_debounce_ms")]
    pub debounce_ms: u64,
    /// Minimum quiet time before a shell prompt is treated as command done.
    #[serde(default = "default_attention_quiet_ms")]
    pub quiet_ms: u64,
    /// Suppress fast OSC-133 completions shorter than this (0 = notify all).
    #[serde(default)]
    pub min_command_ms: u64,
    /// Enable external notifications for needs-input/error sessions.
    #[serde(default = "default_true")]
    pub notify_input: bool,
    /// Enable external notifications when a background command finishes.
    #[serde(default = "default_true")]
    pub notify_finished: bool,
    #[serde(default = "default_true")]
    pub beep_input: bool,
    #[serde(default)]
    pub beep_finished: bool,
    #[serde(default)]
    pub toast_input: bool,
    #[serde(default)]
    pub toast_finished: bool,
    #[serde(default)]
    pub speak_input: bool,
    /// Extra approval/question substrings (case-insensitive).
    #[serde(default)]
    pub custom_input_patterns: Vec<String>,
}

impl Default for AttentionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            debounce_ms: default_attention_debounce_ms(),
            quiet_ms: default_attention_quiet_ms(),
            min_command_ms: 0,
            notify_input: true,
            notify_finished: true,
            beep_input: true,
            beep_finished: false,
            toast_input: false,
            toast_finished: false,
            speak_input: false,
            custom_input_patterns: Vec::new(),
        }
    }
}

impl AttentionSettings {
    pub fn clamped(mut self) -> Self {
        self.debounce_ms = self.debounce_ms.clamp(50, 2_000);
        self.quiet_ms = self.quiet_ms.clamp(100, 5_000);
        self.min_command_ms = self.min_command_ms.min(60_000);
        self.custom_input_patterns = self
            .custom_input_patterns
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty() && p.len() <= 200)
            .collect();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub theme: AppTheme,
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    /// Maximum scrollback lines kept per terminal pane.
    #[serde(default = "default_scrollback_lines")]
    pub scrollback_lines: usize,
    /// Smart background-terminal attention detection.
    #[serde(default)]
    pub attention: AttentionSettings,
    /// Opt-in experimental Voice mode (push-to-talk, TTS, auto-read).
    #[serde(default)]
    pub voice_enabled: bool,
    /// Check GitHub Releases on startup and automatically download/install a
    /// newer portable build (installed + relaunched when the app exits).
    #[serde(default = "default_true")]
    pub auto_update: bool,
    #[serde(default = "default_monitor_interval")]
    pub monitor_interval_secs: u64,
    #[serde(default = "default_cpu_alert")]
    pub cpu_alert_percent: f64,
    #[serde(default = "default_mem_alert")]
    pub mem_alert_percent: f64,
    #[serde(default = "default_disk_alert")]
    pub disk_alert_percent: f64,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    #[serde(default)]
    pub templates: Vec<CommandTemplate>,
    #[serde(default)]
    pub ai: AiConfig,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: AppTheme::Dark,
            font_size: default_font_size(),
            scrollback_lines: default_scrollback_lines(),
            attention: AttentionSettings::default(),
            voice_enabled: false,
            auto_update: true,
            monitor_interval_secs: default_monitor_interval(),
            cpu_alert_percent: default_cpu_alert(),
            mem_alert_percent: default_mem_alert(),
            disk_alert_percent: default_disk_alert(),
            env: Vec::new(),
            templates: Vec::new(),
            ai: AiConfig::default(),
            mcp_servers: Vec::new(),
        }
    }
}

impl AppSettings {
    pub fn clamped_font_size(size: f32) -> f32 {
        size.clamp(9.0, 28.0)
    }

    pub fn clamped_scrollback(lines: usize) -> usize {
        lines.clamp(1_000, 100_000)
    }

    /// Validate a profile environment variable name (POSIX-ish).
    pub fn valid_env_name(name: &str) -> bool {
        let n = name.trim();
        !n.is_empty()
            && n.chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_validation() {
        let s = AppSettings::default();
        assert_eq!(s.theme, AppTheme::Dark);
        assert_eq!(s.font_size, 15.0);
        assert!(s.attention.enabled);
        assert!(!s.voice_enabled);
        assert!(s.auto_update);
        assert_eq!(s.attention.debounce_ms, 250);
        assert_eq!(s.attention.quiet_ms, 500);
        assert!(s.attention.beep_input);
        assert!(!s.attention.speak_input);
        assert_eq!(AppSettings::clamped_font_size(3.0), 9.0);
        assert_eq!(AppSettings::clamped_font_size(99.0), 28.0);
        assert_eq!(AppSettings::clamped_scrollback(10), 1_000);
        assert_eq!(AppSettings::clamped_scrollback(999_999), 100_000);
        assert!(!s.ai.auto_approve_tools);
        assert!(AppSettings::valid_env_name("PATH"));
        assert!(AppSettings::valid_env_name("_MY_VAR2"));
        assert!(!AppSettings::valid_env_name(""));
        assert!(!AppSettings::valid_env_name("1BAD"));
        assert!(!AppSettings::valid_env_name("A-B"));
    }

    #[test]
    fn settings_toml_roundtrip() {
        let mut s = AppSettings::default();
        s.theme = AppTheme::Light;
        s.font_size = 18.0;
        s.attention.custom_input_patterns = vec!["  proceed with deploy?  ".into(), "".into()];
        s.attention = s.attention.clamped();
        assert_eq!(
            s.attention.custom_input_patterns,
            vec!["proceed with deploy?"]
        );
        s.env.push(EnvVar {
            name: "FOO".into(),
            value: "bar".into(),
        });
        s.templates.push(CommandTemplate {
            name: "deploy".into(),
            command: "cargo build --release".into(),
        });
        s.mcp_servers.push(McpServerConfig {
            name: "echo".into(),
            transport: "http".into(),
            url: "http://127.0.0.1:9000/mcp".into(),
            command: "node".into(),
            args: vec!["server.js".into()],
            env: Vec::new(),
            headers: Vec::new(),
        });
        let text = toml::to_string(&s).unwrap();
        let back: AppSettings = toml::from_str(&text).unwrap();
        assert_eq!(s, back);
    }
}
