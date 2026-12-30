//! Native GUI frontend (eframe/egui): a real application window with a
//! saved-sessions sidebar beside the terminal — MobaXterm-style — instead of
//! drawing the UI inside a host terminal.
//!
//! The session backend (PTY / SSH / vt100 parser) is the same one the TUI
//! uses; this module only replaces the presentation + input layer.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Stroke, Vec2};
use tokio::sync::mpsc;

use crate::agent::{self, AgentKind};
use crate::ai::{self, ChatMessage};
use crate::app::{SessionKind, SessionMsg, SessionSpec};
use crate::attention::{self, AttentionDetector, AttentionKind, AttentionSignal, AttentionSource};
use crate::aws_sso;
use crate::computer_use;
use crate::config::{self, Config, Profile, UiState, Workspace};
use crate::ec2;
use crate::history::{self, CommandHistory, LineTracker};
use crate::icons::{self, Icon};
use crate::mcp::{self, McpTool};
use crate::monitor::{self, Metrics};
use crate::rag;
use crate::search;
use crate::settings::{AppSettings, AppTheme, CommandTemplate, EnvVar, McpServerConfig};
use crate::shell_integration::{OscScanner, ShellState};
use crate::tmux;
use crate::transfer::{self, RemoteEntry};
use crate::tunnel::{self, TunnelConfig, TunnelKind};
use crate::update;
use crate::voice::{self, ReadingMode, SttEvent, SttSession, TtsService};
use crate::workspace::{self, PaneLayout, SavedLayout, SessionTarget, SplitDir};
use crate::{mux, pty, ssh, term};

/// Best-effort desktop cue (short system beep) without stealing focus.
fn system_beep(freq_hz: u32, ms: u32) {
    #[cfg(windows)]
    {
        let _ = crate::process::hidden_command("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("[console]::beep({freq_hz},{ms})"),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = (freq_hz, ms);
    }
}

/// Best-effort Windows toast notification (falls back to nothing if WinRT
/// notifications are disabled); never blocks or steals focus.
fn system_toast(title: &str, body: &str) {
    #[cfg(windows)]
    {
        let xml = format!(
            "<toast><visual><binding template='ToastText02'><text id='1'>{}</text><text id='2'>{}</text></binding></visual></toast>",
            xml_escape(title),
            xml_escape(body)
        );
        let script = format!(
            "$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime];              $doc = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]::new();              $doc.LoadXml('{}');              $toast = [Windows.UI.Notifications.ToastNotification]::new($doc);              try {{ [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('deckterm').Show($toast) }} catch {{}}",
            xml.replace('\'', "''")
        );
        let _ = crate::process::hidden_command("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = (title, body);
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

thread_local! {
    /// Current theme flag for custom-painted surfaces (per UI/test thread).
    static LIGHT_THEME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn is_light_theme() -> bool {
    LIGHT_THEME.with(|c| c.get())
}

fn pick(dark: Color32, light: Color32) -> Color32 {
    if is_light_theme() { light } else { dark }
}

/// Terminal foreground / background.
fn fg_color() -> Color32 {
    pick(
        Color32::from_rgb(0xe6, 0xed, 0xf3),
        Color32::from_rgb(0x1c, 0x24, 0x30),
    )
}
fn bg_color() -> Color32 {
    pick(
        Color32::from_rgb(0x10, 0x17, 0x22),
        Color32::from_rgb(0xed, 0xf1, 0xf5),
    )
}
fn accent_color() -> Color32 {
    pick(
        Color32::from_rgb(0x39, 0x78, 0xdf),
        Color32::from_rgb(0x25, 0x63, 0xc9),
    )
}
fn app_bg() -> Color32 {
    pick(
        Color32::from_rgb(0x0d, 0x11, 0x17),
        Color32::from_rgb(0xe6, 0xeb, 0xf2),
    )
}
fn panel_bg() -> Color32 {
    pick(
        Color32::from_rgb(0x13, 0x1a, 0x24),
        Color32::from_rgb(0xf4, 0xf6, 0xf9),
    )
}
fn card_bg() -> Color32 {
    pick(
        Color32::from_rgb(0x15, 0x1e, 0x2b),
        Color32::from_rgb(0xe9, 0xee, 0xf5),
    )
}
fn border_color() -> Color32 {
    pick(
        Color32::from_rgb(0x1f, 0x29, 0x37),
        Color32::from_rgb(0xb8, 0xc4, 0xd4),
    )
}
fn row_hover() -> Color32 {
    pick(
        Color32::from_rgb(0x1a, 0x24, 0x32),
        Color32::from_rgb(0xe2, 0xe8, 0xf0),
    )
}
fn row_active() -> Color32 {
    pick(
        Color32::from_rgb(0x1c, 0x2c, 0x45),
        Color32::from_rgb(0xd0, 0xdd, 0xf0),
    )
}
fn text_color() -> Color32 {
    pick(
        Color32::from_rgb(0xe6, 0xed, 0xf3),
        Color32::from_rgb(0x17, 0x20, 0x2b),
    )
}
fn text_dim() -> Color32 {
    pick(
        Color32::from_rgb(0x8b, 0x98, 0xaa),
        Color32::from_rgb(0x47, 0x55, 0x69),
    )
}
fn text_faint() -> Color32 {
    pick(
        Color32::from_rgb(0x5b, 0x67, 0x78),
        Color32::from_rgb(0x64, 0x74, 0x8b),
    )
}
fn green_color() -> Color32 {
    pick(
        Color32::from_rgb(0x34, 0xd3, 0x99),
        Color32::from_rgb(0x15, 0x80, 0x3d),
    )
}
fn orange_color() -> Color32 {
    pick(
        Color32::from_rgb(0xfb, 0xbf, 0x24),
        Color32::from_rgb(0xb4, 0x53, 0x09),
    )
}
/// Text color on an orange "Action needed" badge (dark text in dark theme,
/// white text against the darker amber used by the light theme).
fn attention_fg() -> Color32 {
    if is_light_theme() {
        Color32::WHITE
    } else {
        Color32::from_rgb(0x1b, 0x14, 0x03)
    }
}
fn attention_color(kind: AttentionKind) -> Color32 {
    match kind {
        AttentionKind::InputNeeded => orange_color(),
        AttentionKind::Error => red_color(),
        AttentionKind::Finished => green_color(),
        AttentionKind::None => text_dim(),
    }
}
fn attention_fg_for(kind: AttentionKind) -> Color32 {
    if kind == AttentionKind::Error && !is_light_theme() {
        Color32::from_rgb(0x1b, 0x0b, 0x0b)
    } else {
        attention_fg()
    }
}
fn attention_mark(kind: AttentionKind) -> &'static str {
    match kind {
        AttentionKind::Finished => "✓",
        AttentionKind::InputNeeded | AttentionKind::Error => "!",
        AttentionKind::None => "",
    }
}
fn red_color() -> Color32 {
    pick(
        Color32::from_rgb(0xf8, 0x71, 0x71),
        Color32::from_rgb(0xb9, 0x1c, 0x1c),
    )
}

/// Windows Terminal (Campbell) ANSI 16 palette.
const ANSI16: [(u8, u8, u8); 16] = [
    (12, 12, 12),
    (197, 15, 31),
    (19, 161, 14),
    (193, 156, 0),
    (0, 55, 218),
    (136, 23, 152),
    (58, 150, 221),
    (204, 204, 204),
    (118, 118, 118),
    (231, 72, 86),
    (22, 198, 12),
    (249, 241, 165),
    (59, 120, 255),
    (180, 0, 158),
    (97, 214, 214),
    (242, 242, 242),
];

/// High-contrast ANSI 16 palette for the light theme (slate/indigo/teal).
const ANSI16_LIGHT: [(u8, u8, u8); 16] = [
    (28, 36, 48),
    (185, 28, 28),
    (21, 128, 61),
    (161, 98, 7),
    (29, 78, 216),
    (126, 34, 206),
    (14, 116, 144),
    (71, 85, 105),
    (100, 116, 139),
    (220, 38, 38),
    (22, 163, 74),
    (202, 138, 4),
    (37, 99, 235),
    (147, 51, 234),
    (8, 145, 178),
    (51, 65, 85),
];

fn idx_to_color(i: u8) -> Color32 {
    if (i as usize) < 16 {
        let (r, g, b) = if is_light_theme() {
            ANSI16_LIGHT[i as usize]
        } else {
            ANSI16[i as usize]
        };
        Color32::from_rgb(r, g, b)
    } else if i < 232 {
        let n = (i - 16) as usize;
        let steps = [0u8, 95, 135, 175, 215, 255];
        Color32::from_rgb(steps[n / 36], steps[(n / 6) % 6], steps[n % 6])
    } else {
        let v = 8 + 10 * (i - 232);
        Color32::from_rgb(v, v, v)
    }
}

fn resolve_color(c: vt100::Color, default: Color32) -> Color32 {
    match c {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => idx_to_color(i),
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

fn srgb_luminance(c: Color32) -> f32 {
    // Per-cell contrast checks (light terminal palette adaptation) happen for
    // every visible cell on every repaint. Precompute the expensive powf()
    // sRGB transfer curve once and make each check three table lookups.
    static LINEAR: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    let linear = LINEAR.get_or_init(|| {
        std::array::from_fn(|i| {
            let s = i as f32 / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        })
    });
    0.2126 * linear[c.r() as usize]
        + 0.7152 * linear[c.g() as usize]
        + 0.0722 * linear[c.b() as usize]
}

fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let la = srgb_luminance(a);
    let lb = srgb_luminance(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

fn blend_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// Light-theme terminals still receive dark-palette output from CLI tools
/// (truecolor white, 256-color light grays, bright backgrounds). Keep those
/// readable: soften near-white backgrounds and darken low-contrast glyphs.
fn adapt_light_terminal_colors(fg: Color32, bg: Color32) -> (Color32, Color32) {
    const MIN_CONTRAST: f32 = 4.5;
    const DARK_TEXT: Color32 = Color32::from_rgb(0x17, 0x20, 0x2b);
    const LIGHT_TEXT: Color32 = Color32::from_rgb(0xe6, 0xed, 0xf3);

    let default_bg = bg_color();
    let mut bg = bg;
    if bg != default_bg && srgb_luminance(bg) > 0.82 {
        bg = blend_color(bg, Color32::from_rgb(0xd7, 0xde, 0xe6), 0.75);
    }
    if contrast_ratio(fg, bg) >= MIN_CONTRAST {
        return (fg, bg);
    }
    let target = if srgb_luminance(bg) > 0.35 {
        DARK_TEXT
    } else {
        LIGHT_TEXT
    };
    for step in 1..=10 {
        let candidate = blend_color(fg, target, step as f32 / 10.0);
        if contrast_ratio(candidate, bg) >= MIN_CONTRAST {
            return (candidate, bg);
        }
    }
    (target, bg)
}

fn cell_colors(cell: &vt100::Cell) -> (Color32, Color32) {
    let mut fg = resolve_color(cell.fgcolor(), fg_color());
    let mut bg = resolve_color(cell.bgcolor(), bg_color());
    if cell.inverse() {
        std::mem::swap(&mut fg, &mut bg);
    }
    if is_light_theme() {
        return adapt_light_terminal_colors(fg, bg);
    }
    (fg, bg)
}

/// Keep a burst of session output from monopolizing one immediate-mode UI frame.
const MAX_OUTPUT_MESSAGES_PER_FRAME: usize = 16;
const OUTPUT_DRAIN_BUDGET: Duration = Duration::from_millis(4);

struct GuiSession {
    id: usize,
    name: String,
    target: SessionTarget,
    status: String,
    /// Shell/connection description for headers ("PowerShell 7", "SSH · u@h").
    detail: String,
    parser: vt100::Parser<term::QueryResponder>,
    in_tx: mpsc::UnboundedSender<Vec<u8>>,
    resize_tx: mpsc::UnboundedSender<(u32, u32)>,
    close_tx: mpsc::UnboundedSender<()>,
    closed: bool,
    /// Scrollback offset: 0 = live view, N = N lines scrolled up.
    scroll: usize,
    /// Saved profile this session was opened from, if any.
    profile_idx: Option<usize>,
    /// Last time terminal output arrived (speech quiescence detection).
    last_output: Instant,
    /// Hashes of terminal lines already considered for speech.
    spoken_seen: HashSet<u64>,
    /// Whether the initial screen has been primed for speech.
    voice_primed: bool,
    /// ANSI-stripped output retained for Ctrl+Shift+F search.
    output_text: String,
    /// Increments whenever retained output changes (search cache key).
    output_version: u64,
    /// Last output timestamp scanned by voice auto-read.
    voice_output_at: Option<Instant>,
    /// Shell-integration marker scanner + state (cwd, phase, exit code).
    osc: OscScanner,
    shell_state: ShellState,
    /// Terminal font size for this pane (Ctrl+= / Ctrl+- override default).
    font_size: f32,
    /// DECPAM/DECKPNM application keypad mode (ESC = / ESC > scan).
    keypad_app: bool,
    /// Last byte was ESC while scanning for keypad mode (chunk boundary).
    keypad_pending_esc: bool,
    /// Smart background-attention state machine (see `attention` module).
    attention: AttentionDetector,
    /// Last `output_version` evaluated by the screen scanner.
    attention_scanned_version: u64,
    /// When to re-evaluate the same output version after its quiet window.
    attention_recheck_at: Option<Instant>,
}

impl GuiSession {
    #[cfg(test)]
    fn needs_attention(&self) -> bool {
        self.attention.has_attention()
    }

    #[cfg(test)]
    fn attention_kind(&self) -> AttentionKind {
        self.attention.kind()
    }
}

/// Voice mode UI + engines: local TTS queue, dictation session, response
/// reader settings, transcript and destructive-command confirmation.
struct VoiceUi {
    open: bool,
    auto_read: bool,
    mode: ReadingMode,
    transcript: String,
    auto_send: bool,
    noise_suppression: bool,
    listening: bool,
    stt: Option<SttSession>,
    stt_error: Option<String>,
    tts: TtsService,
    voices: Vec<String>,
    voices_rx: Option<std::sync::mpsc::Receiver<Vec<String>>>,
    selected_voice: String,
    rate: i32,
    muted: bool,
    confirm_send: Option<String>,
    last_spoken: Option<String>,
    last_active: Option<usize>,
    ptt_started: bool,
    ptt_release_at: Option<Instant>,
}

/// Command Center overlay state (Ctrl+Shift+H).
struct HistoryUi {
    open: bool,
    query: String,
    selected: usize,
    focus_requested: bool,
}

impl HistoryUi {
    fn new() -> Self {
        Self {
            open: false,
            query: String::new(),
            selected: 0,
            focus_requested: false,
        }
    }

    fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        self.focus_requested = true;
    }
}

/// Working copy of a workspace preset in the editor dialog.
struct WorkspaceEditor {
    idx: Option<usize>,
    name: String,
    /// Ordered profile and tmux targets (also determines pane order).
    members: Vec<SessionTarget>,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum WorkspaceMemberEdit {
    MoveUp(usize),
    MoveDown(usize),
    Remove(usize),
}

fn append_workspace_targets(
    members: &mut Vec<SessionTarget>,
    targets: impl IntoIterator<Item = SessionTarget>,
) {
    for target in targets {
        if !members.contains(&target) {
            members.push(target);
        }
    }
}

fn workspace_target_label(target: &SessionTarget, profiles: &[Profile]) -> (String, bool) {
    match target {
        SessionTarget::Profile(name) => match profiles.iter().find(|p| p.name == *name) {
            Some(p) => (
                format!(
                    "{} · {} · {}",
                    p.name,
                    p.environment_label().unwrap_or("no environment"),
                    shell_label(p)
                ),
                true,
            ),
            None => (format!("{name} · missing saved profile"), false),
        },
        SessionTarget::Tmux(tmux_target) => {
            let profile_exists = profiles
                .iter()
                .any(|p| p.name == tmux_target.ssh_profile && !p.local);
            let valid_name = tmux::sanitize_name(&tmux_target.session_name).is_some();
            let label = if !profile_exists {
                format!(
                    "{} · tmux · {} · missing SSH profile",
                    tmux_target.ssh_profile, tmux_target.session_name
                )
            } else if !valid_name {
                format!(
                    "{} · tmux · {} · unsupported session name",
                    tmux_target.ssh_profile, tmux_target.session_name
                )
            } else {
                format!(
                    "{} · tmux · {}",
                    tmux_target.ssh_profile, tmux_target.session_name
                )
            };
            (label, profile_exists && valid_name)
        }
    }
}
impl WorkspaceEditor {
    fn new() -> Self {
        Self {
            idx: None,
            name: String::new(),
            members: Vec::new(),
            error: None,
        }
    }

    fn from_workspace(idx: usize, ws: &Workspace) -> Self {
        Self {
            idx: Some(idx),
            name: ws.name.clone(),
            members: ws.sessions.clone(),
            error: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TmuxUiMode {
    Manage,
    WorkspacePicker,
}

/// Remote tmux manager and workspace target picker state.
struct TmuxUi {
    open: bool,
    mode: TmuxUiMode,
    selected_targets: Vec<SessionTarget>,
    profile_idx: Option<usize>,
    sessions: Vec<tmux::TmuxSession>,
    loading: bool,
    error: Option<String>,
    new_name: String,
    confirm_kill: Option<String>,
    rx: Option<std::sync::mpsc::Receiver<Result<Vec<tmux::TmuxSession>, String>>>,
}

impl TmuxUi {
    fn new() -> Self {
        Self {
            open: false,
            mode: TmuxUiMode::Manage,
            selected_targets: Vec::new(),
            profile_idx: None,
            sessions: Vec::new(),
            loading: false,
            error: None,
            new_name: String::new(),
            confirm_kill: None,
            rx: None,
        }
    }
}

impl VoiceUi {
    fn new(enabled: bool) -> Self {
        let voices_rx = if enabled {
            Self::spawn_voice_list()
        } else {
            None
        };
        Self {
            open: enabled,
            auto_read: true,
            mode: ReadingMode::Summary,
            transcript: String::new(),
            auto_send: true,
            noise_suppression: true,
            listening: false,
            stt: None,
            stt_error: None,
            tts: TtsService::start(),
            voices: Vec::new(),
            voices_rx,
            selected_voice: String::new(),
            rate: 0,
            muted: false,
            confirm_send: None,
            last_spoken: None,
            last_active: None,
            ptt_started: false,
            ptt_release_at: None,
        }
    }

    /// Spawn the background SAPI voice-list probe (used only when voice is
    /// enabled, so a default-off install never starts PowerShell).
    fn spawn_voice_list() -> Option<std::sync::mpsc::Receiver<Vec<String>>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(voice::list_voices());
        });
        Some(rx)
    }

    /// React to the Settings `voice_enabled` toggle: enabling fetches the
    /// voice list and opens the panel; disabling closes it and cuts off any
    /// active dictation or speech.
    fn set_enabled(&mut self, enabled: bool) {
        if enabled {
            if self.voices.is_empty() && self.voices_rx.is_none() {
                self.voices_rx = Self::spawn_voice_list();
            }
            self.open = true;
        } else {
            self.open = false;
            self.listening = false;
            self.stt = None;
            self.stt_error = None;
            self.ptt_started = false;
            self.ptt_release_at = None;
            self.confirm_send = None;
            self.tts.stop();
        }
    }
}

/// Working copy of a saved-session profile in the editor dialog.
struct EditorState {
    idx: Option<usize>,
    name: String,
    host: String,
    user: String,
    port: String,
    key: String,
    password: String,
    command: String,
    shell: String,
    /// Selected terminal preset for local shells: cmd / powershell / pwsh /
    /// bash / wsl / custom.
    shell_preset: String,
    local: bool,
    env: Vec<EnvVar>,
    /// Free-form environment label for grouping (e.g. SIT, UAT, PROD).
    environment: String,
    /// Directory the session starts in (empty = default).
    start_dir: String,
    error: Option<String>,
}

fn next_duplicate_profile_name(name: &str, profiles: &[Profile]) -> String {
    let candidate = format!("{name} (copy)");
    if !profiles.iter().any(|p| p.name == candidate) {
        return candidate;
    }

    let mut suffix = 2;
    loop {
        let candidate = format!("{name} (copy {suffix})");
        if !profiles.iter().any(|p| p.name == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

impl EditorState {
    fn new() -> Self {
        Self {
            idx: None,
            name: String::new(),
            host: String::new(),
            user: String::new(),
            port: "22".into(),
            key: String::new(),
            password: String::new(),
            command: String::new(),
            shell: String::new(),
            shell_preset: "cmd".into(),
            local: false,
            env: Vec::new(),
            environment: String::new(),
            start_dir: String::new(),
            error: None,
        }
    }

    fn from_profile(idx: usize, p: &Profile) -> Self {
        Self {
            idx: Some(idx),
            name: p.name.clone(),
            host: p.host.clone(),
            user: p.user.clone(),
            port: p.port.to_string(),
            key: p
                .key
                .as_ref()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_default(),
            password: p.password.clone().unwrap_or_default(),
            command: p.command.clone().unwrap_or_default(),
            shell: p.shell.clone().unwrap_or_default(),
            shell_preset: shell_preset_key(p.shell.as_deref().unwrap_or("")).into(),
            local: p.local,
            env: p
                .env
                .iter()
                .map(|(k, v)| EnvVar {
                    name: k.clone(),
                    value: v.clone(),
                })
                .collect(),
            environment: p.environment_label().unwrap_or("").to_string(),
            start_dir: p.start_directory().unwrap_or("").to_string(),
            error: None,
        }
    }

    fn duplicate_from_profile(p: &Profile, profiles: &[Profile]) -> Self {
        let mut editor = Self::from_profile(0, p);
        editor.idx = None;
        editor.name = next_duplicate_profile_name(&p.name, profiles);
        editor
    }

    fn to_profile(&self) -> Result<Profile, String> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err("name is required".into());
        }
        let port = match self.port.trim() {
            "" => 22,
            s => s
                .parse::<u16>()
                .map_err(|_| "port must be 1-65535".to_string())?,
        };
        let opt = |s: &String| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        let host = if self.local && self.host.trim().is_empty() {
            "local".to_string()
        } else {
            self.host.trim().to_string()
        };
        if !self.local && host.is_empty() {
            return Err("host is required".into());
        }
        let user = if self.user.trim().is_empty() {
            "ubuntu".to_string()
        } else {
            self.user.trim().to_string()
        };
        let shell = if self.local {
            if self.shell_preset == "custom" {
                opt(&self.shell)
            } else {
                Some(self.shell_preset.clone())
            }
        } else {
            opt(&self.shell)
        };
        Ok(Profile {
            name,
            host,
            user,
            port,
            key: opt(&self.key).map(PathBuf::from),
            password: opt(&self.password),
            command: opt(&self.command),
            shell,
            local: self.local,
            env: self
                .env
                .iter()
                .filter(|e| AppSettings::valid_env_name(&e.name))
                .map(|e| (e.name.trim().to_string(), e.value.clone()))
                .collect(),
            environment: opt(&self.environment),
            start_dir: opt(&self.start_dir),
        })
    }
}

/// Operations queued from the SFTP dialog (run after the UI closure).
enum FileCmd {
    List(String),
    Read(String),
    SaveAndClose(String, String),
    Remove(String, bool),
    Mkdir(String),
    Upload(String, String),
    Download(String, String),
    UploadDir(String, String),
    DownloadDir(String, String),
    Rename(String, String),
    Chmod(String, u32),
}

/// Common developer terminal layouts offered from the Layouts menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutPreset {
    Single,
    Columns2,
    Rows2,
    MainSidebar,
    IdeBottom,
    Panes3,
    Columns3,
    Grid4,
}

impl LayoutPreset {
    const ALL: [LayoutPreset; 8] = [
        LayoutPreset::Single,
        LayoutPreset::Columns2,
        LayoutPreset::Rows2,
        LayoutPreset::MainSidebar,
        LayoutPreset::IdeBottom,
        LayoutPreset::Panes3,
        LayoutPreset::Columns3,
        LayoutPreset::Grid4,
    ];

    fn label(self) -> &'static str {
        match self {
            LayoutPreset::Single => "Single pane",
            LayoutPreset::Columns2 => "2 columns · 50/50",
            LayoutPreset::Rows2 => "2 rows · 50/50",
            LayoutPreset::MainSidebar => "Main + right sidebar · 70/30",
            LayoutPreset::IdeBottom => "IDE · main top 65% + terminal bottom 35%",
            LayoutPreset::Panes3 => "3 panes · main left + 2 stacked right",
            LayoutPreset::Columns3 => "3 columns · equal",
            LayoutPreset::Grid4 => "4 panes · 2×2 grid",
        }
    }

    fn panes(self) -> usize {
        match self {
            LayoutPreset::Single => 1,
            LayoutPreset::Columns2
            | LayoutPreset::Rows2
            | LayoutPreset::MainSidebar
            | LayoutPreset::IdeBottom => 2,
            LayoutPreset::Panes3 | LayoutPreset::Columns3 => 3,
            LayoutPreset::Grid4 => 4,
        }
    }

    fn build(self, ids: &[usize]) -> PaneLayout {
        let leaf = |n: usize| PaneLayout::leaf(ids[n]);
        match self {
            LayoutPreset::Single => leaf(0),
            LayoutPreset::Columns2 => PaneLayout::Split {
                dir: SplitDir::Vertical,
                ratio: 0.5,
                a: Box::new(leaf(0)),
                b: Box::new(leaf(1)),
            },
            LayoutPreset::Rows2 => PaneLayout::Split {
                dir: SplitDir::Horizontal,
                ratio: 0.5,
                a: Box::new(leaf(0)),
                b: Box::new(leaf(1)),
            },
            LayoutPreset::MainSidebar => PaneLayout::Split {
                dir: SplitDir::Vertical,
                ratio: 0.7,
                a: Box::new(leaf(0)),
                b: Box::new(leaf(1)),
            },
            LayoutPreset::IdeBottom => PaneLayout::Split {
                dir: SplitDir::Horizontal,
                ratio: 0.65,
                a: Box::new(leaf(0)),
                b: Box::new(leaf(1)),
            },
            LayoutPreset::Panes3 => PaneLayout::Split {
                dir: SplitDir::Vertical,
                ratio: 0.55,
                a: Box::new(leaf(0)),
                b: Box::new(PaneLayout::Split {
                    dir: SplitDir::Horizontal,
                    ratio: 0.5,
                    a: Box::new(leaf(1)),
                    b: Box::new(leaf(2)),
                }),
            },
            LayoutPreset::Columns3 => PaneLayout::Split {
                dir: SplitDir::Vertical,
                ratio: 0.333,
                a: Box::new(leaf(0)),
                b: Box::new(PaneLayout::Split {
                    dir: SplitDir::Vertical,
                    ratio: 0.5,
                    a: Box::new(leaf(1)),
                    b: Box::new(leaf(2)),
                }),
            },
            LayoutPreset::Grid4 => PaneLayout::Split {
                dir: SplitDir::Vertical,
                ratio: 0.5,
                a: Box::new(PaneLayout::Split {
                    dir: SplitDir::Horizontal,
                    ratio: 0.5,
                    a: Box::new(leaf(0)),
                    b: Box::new(leaf(1)),
                }),
                b: Box::new(PaneLayout::Split {
                    dir: SplitDir::Horizontal,
                    ratio: 0.5,
                    a: Box::new(leaf(2)),
                    b: Box::new(leaf(3)),
                }),
            },
        }
    }
}

fn layout_icon(preset: LayoutPreset) -> Icon {
    match preset {
        LayoutPreset::Single => Icon::Monitor,
        LayoutPreset::Columns2 => Icon::SplitVertical,
        LayoutPreset::Rows2 => Icon::SplitHorizontal,
        LayoutPreset::MainSidebar => Icon::Sidebar,
        LayoutPreset::IdeBottom => Icon::Layout,
        LayoutPreset::Panes3 | LayoutPreset::Columns3 => Icon::Layout,
        LayoutPreset::Grid4 => Icon::Grid,
    }
}

fn action_icon(action: UiAction) -> Icon {
    match action {
        UiAction::OpenProfile(_) => Icon::Terminal,
        UiAction::DuplicateProfile(_) => Icon::Copy,
        UiAction::ToggleEnv(_) => Icon::ChevronDown,
        UiAction::EditProfile(_) | UiAction::EditWorkspace(_) => Icon::Edit,
        UiAction::DeleteProfile(_) | UiAction::DeleteWorkspace(_) => Icon::Trash,
        UiAction::NewProfile | UiAction::NewTab => Icon::Plus,
        UiAction::FocusTab(_) => Icon::Terminal,
        UiAction::CloseTab(_) => Icon::Close,
        UiAction::ClearAttention(_) => Icon::Bell,
        UiAction::SnoozeAttention(_) => Icon::Clock,
        UiAction::ToggleSidebar => Icon::Sidebar,
        UiAction::OpenPalette | UiAction::OpenSearch => Icon::Search,
        UiAction::ToggleVoice => Icon::Mic,
        UiAction::StopSpeaking => Icon::Stop,
        UiAction::FocusPane(_) => Icon::Layout,
        UiAction::Split(dir) | UiAction::SplitPane(_, dir) => match dir {
            SplitDir::Vertical => Icon::SplitVertical,
            SplitDir::Horizontal => Icon::SplitHorizontal,
        },
        UiAction::ToggleZoom | UiAction::ZoomPane(_) => Icon::Maximize,
        UiAction::RestoreWorkspace => Icon::Refresh,
        UiAction::OpenHistory => Icon::History,
        UiAction::OpenWorkspace(_) => Icon::Folder,
        UiAction::NewWorkspace => Icon::FolderPlus,
        UiAction::OpenTmux => Icon::Server,
        UiAction::ToggleShortcuts => Icon::Keyboard,
        UiAction::OpenSettings => Icon::Settings,
        UiAction::OpenFiles => Icon::Folder,
        UiAction::ToggleExplorer => Icon::Folder,
        UiAction::OpenTunnels | UiAction::OpenTunnel(_) => Icon::Link,
        UiAction::OpenMonitor => Icon::Activity,
        UiAction::OpenKnownHosts => Icon::Shield,
        UiAction::OpenAgents => Icon::Bot,
        UiAction::OpenApprovals => Icon::CheckCircle,
        UiAction::OpenAi => Icon::Sparkles,
        UiAction::OpenMcp => Icon::Tools,
        UiAction::OpenEc2 => Icon::Cloud,
        UiAction::FontBigger | UiAction::FontSmaller => Icon::Settings,
        UiAction::RunTemplate(_) => Icon::Play,
        UiAction::ImportSshConfig => Icon::Download,
        UiAction::ExportSessionLog => Icon::Upload,
        UiAction::ReorderTab { .. } | UiAction::LayoutPreset(_) => Icon::Layout,
        UiAction::ReconnectSession(_) => Icon::Refresh,
    }
}

fn btn_primary(ui: &mut egui::Ui, icon: Icon, label: &str) -> egui::Response {
    icons::label_button(
        ui,
        icons::LabelButton::new(icon, label, Color32::WHITE)
            .fill(accent_color())
            .height(28.0)
            .icon_size(13.0)
            .text_size(11.5)
            .strong()
            .rounding(6.0),
    )
}

fn btn_secondary(ui: &mut egui::Ui, icon: Icon, label: &str) -> egui::Response {
    icons::label_button(
        ui,
        icons::LabelButton::new(icon, label, text_color())
            .fill(card_bg())
            .height(28.0)
            .icon_size(13.0)
            .text_size(11.5)
            .rounding(6.0),
    )
}

fn btn_danger(ui: &mut egui::Ui, icon: Icon, label: &str) -> egui::Response {
    icons::label_button(
        ui,
        icons::LabelButton::new(icon, label, Color32::WHITE)
            .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
            .height(28.0)
            .icon_size(13.0)
            .text_size(11.5)
            .strong()
            .rounding(6.0),
    )
}

#[derive(Clone, Copy)]
enum UiAction {
    OpenProfile(usize),
    EditProfile(usize),
    DuplicateProfile(usize),
    DeleteProfile(usize),
    NewProfile,
    NewTab,
    /// Expand/collapse a sidebar environment group (`env_key(label)`).
    ToggleEnv(u64),
    FocusTab(usize),
    ClearAttention(usize),
    SnoozeAttention(usize),
    CloseTab(usize),
    ToggleSidebar,
    OpenPalette,
    ToggleVoice,
    StopSpeaking,
    FocusPane(usize),
    Split(SplitDir),
    SplitPane(usize, SplitDir),
    ToggleZoom,
    ZoomPane(usize),
    RestoreWorkspace,
    OpenHistory,
    OpenWorkspace(usize),
    NewWorkspace,
    EditWorkspace(usize),
    DeleteWorkspace(usize),
    OpenTmux,
    ToggleShortcuts,
    OpenSettings,
    OpenSearch,
    OpenFiles,
    /// Show/hide the remote file explorer + editor panels.
    ToggleExplorer,
    OpenTunnels,
    OpenMonitor,
    OpenKnownHosts,
    OpenAgents,
    OpenApprovals,
    OpenAi,
    OpenMcp,
    OpenEc2,
    FontBigger,
    FontSmaller,
    RunTemplate(usize),
    OpenTunnel(usize),
    ImportSshConfig,
    ExportSessionLog,
    ReorderTab {
        id: usize,
        delta: isize,
    },
    ReconnectSession(usize),
    LayoutPreset(LayoutPreset),
}

fn status_color(status: &str, error: bool) -> Color32 {
    if error {
        red_color()
    } else if status == "running" {
        green_color()
    } else if status == "closed" {
        text_dim()
    } else {
        orange_color()
    }
}

/// Map a session status to the TermFlow lifecycle badge (text + color, so
/// state is never conveyed by color alone).
fn status_badge(status: &str, closed: bool) -> (String, Color32) {
    if closed || status == "closed" {
        ("Exited".to_string(), text_dim())
    } else if status.starts_with("error") {
        ("Error".to_string(), red_color())
    } else if status.starts_with("disconnected") {
        ("Disconnected".to_string(), orange_color())
    } else if status == "running" {
        ("Running".to_string(), green_color())
    } else {
        ("Starting".to_string(), orange_color())
    }
}

/// Command palette state (Ctrl+K).
struct PaletteState {
    query: String,
    selected: usize,
    focus_requested: bool,
}

impl PaletteState {
    fn open() -> Self {
        Self {
            query: String::new(),
            selected: 0,
            focus_requested: true,
        }
    }
}

/// One entry in the command palette.
struct PaletteItem {
    label: String,
    hint: String,
    action: UiAction,
}

/// A pending confirmation from voice/agent output, listed in the Approval
/// Center until approved or denied.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ApprovalRequest {
    id: usize,
    source: String,
    description: String,
    command: Option<String>,
}

/// One resolved approval (kept in the Approval Center history + persisted).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ApprovalDecision {
    id: usize,
    source: String,
    description: String,
    approved: bool,
    at: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct ApprovalStore {
    #[serde(default)]
    next_id: usize,
    #[serde(default)]
    pending: Vec<ApprovalRequest>,
    #[serde(default)]
    history: Vec<ApprovalDecision>,
}

/// Result payload from a background SFTP operation.
enum FileResult {
    List(Vec<RemoteEntry>),
    Content { path: String, text: String },
    Done(String),
}

/// Background result for MCP dialogs (list tools vs call result).
enum McpActionResult {
    Tools(Vec<McpTool>),
    Output(String),
}

enum SsoResult {
    Started(aws_sso::DeviceAuth),
    Polled(Option<aws_sso::SsoToken>),
    Stored(String),
}

/// Fetch agent sessions, captures and (when a repo is set) git worktrees.
async fn load_agent_state(profile: &Profile, repo: &str) -> Result<AgentLoad, String> {
    let sessions = agent::list_sessions(profile).await?;
    let mut captures = HashMap::new();
    for s in &sessions {
        if let Ok(text) = agent::capture(profile, &s.name).await {
            captures.insert(s.name.clone(), text);
        }
    }
    let worktrees = if repo.trim().is_empty() {
        Vec::new()
    } else {
        agent::list_worktrees(profile, repo)
            .await
            .unwrap_or_default()
    };
    let mut log_usage = HashMap::new();
    let mut log_attention = HashMap::new();
    for kind in [agent::AgentKind::Claude, agent::AgentKind::Codex] {
        if let Ok((usage, attention)) = agent::log_state(profile, kind).await {
            if let Some(u) = usage {
                log_usage.insert(kind.key().to_string(), u);
            }
            if let Some(a) = attention {
                log_attention.insert(kind.key().to_string(), a);
            }
        }
    }
    Ok(AgentLoad {
        sessions,
        captures,
        worktrees,
        log_usage,
        log_attention,
    })
}

/// Background result for the Agents dialog (sessions + captured output).
struct AgentLoad {
    sessions: Vec<tmux::TmuxSession>,
    captures: HashMap<String, String>,
    worktrees: Vec<agent::Worktree>,
    log_usage: HashMap<String, agent::AgentUsage>,
    log_attention: HashMap<String, AttentionSignal>,
}

/// Working copy of a port-forwarding rule in the tunnel editor.
struct TunnelEditor {
    idx: Option<usize>,
    name: String,
    profile: String,
    listen_host: String,
    listen_port: String,
    kind_local: bool,
    kind_remote: bool,
    remote_host: String,
    remote_port: String,
    error: Option<String>,
}

/// Dialogs + async state for the Tools menu (settings, SFTP, tunnels,
/// monitoring, EC2, agents, approvals, AI, MCP).
/// Async continuation for a tool call waiting on Approval Center.
enum PendingToolAction {
    AiTool(std::sync::mpsc::Sender<bool>),
    McpCall {
        server: McpServerConfig,
        tool: String,
        args: serde_json::Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    Appearance,
    Terminal,
    Attention,
    Monitoring,
    Templates,
    Ai,
    Mcp,
    Voice,
    Updates,
}

impl SettingsTab {
    const ALL: [SettingsTab; 9] = [
        SettingsTab::Appearance,
        SettingsTab::Terminal,
        SettingsTab::Attention,
        SettingsTab::Monitoring,
        SettingsTab::Templates,
        SettingsTab::Ai,
        SettingsTab::Mcp,
        SettingsTab::Voice,
        SettingsTab::Updates,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsTab::Appearance => "Appearance",
            SettingsTab::Terminal => "Terminal",
            SettingsTab::Attention => "Attention",
            SettingsTab::Monitoring => "Monitoring",
            SettingsTab::Templates => "Templates",
            SettingsTab::Ai => "AI assistant",
            SettingsTab::Mcp => "MCP servers",
            SettingsTab::Voice => "Voice (experimental)",
            SettingsTab::Updates => "Updates",
        }
    }
}

/// Validate user-editable settings before writing `config.toml`. Returns the
/// tab that owns the first invalid field so the dialog can jump straight there.
fn validate_settings(s: &AppSettings) -> Option<(SettingsTab, String)> {
    for e in &s.env {
        let name = e.name.trim();
        if !name.is_empty() && !AppSettings::valid_env_name(name) {
            return Some((
                SettingsTab::Terminal,
                format!("Invalid environment variable name '{name}'"),
            ));
        }
    }
    let mut seen_mcp = std::collections::HashSet::new();
    for (i, m) in s.mcp_servers.iter().enumerate() {
        let name = m.name.trim();
        let label = if name.is_empty() {
            format!("MCP server #{}", i + 1)
        } else {
            format!("MCP server '{name}'")
        };
        if name.is_empty() {
            return Some((SettingsTab::Mcp, format!("{label}: name is required")));
        }
        if !seen_mcp.insert(name.to_ascii_lowercase()) {
            return Some((SettingsTab::Mcp, format!("{label}: duplicate name")));
        }
        let transport = if m.transport.trim().is_empty() {
            "stdio"
        } else {
            m.transport.trim()
        };
        match transport {
            "stdio" => {
                if m.command.trim().is_empty() {
                    return Some((SettingsTab::Mcp, format!("{label}: command is required")));
                }
            }
            "http" | "sse" => {
                let url = m.url.trim();
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Some((
                        SettingsTab::Mcp,
                        format!("{label}: URL must start with http:// or https://"),
                    ));
                }
            }
            other => {
                return Some((
                    SettingsTab::Mcp,
                    format!("{label}: unsupported transport '{other}'"),
                ));
            }
        }
    }
    None
}

/// How an editor tab renders its content.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TabView {
    /// Editable UTF-8 text: syntax highlighting, line numbers, find bar.
    Edit,
    /// Read-only paged text for files above the 10 MB edit limit.
    LargeText,
    /// Read-only hex dump for binary / non-UTF-8 files.
    Hex,
}

/// One match from the in-file find bar (character and byte offsets).
#[derive(Clone, Copy, Debug)]
struct FindMatch {
    start_char: usize,
    end_char: usize,
    start_byte: usize,
    end_byte: usize,
}

/// In-file find bar state (Ctrl+F).
#[derive(Default)]
struct FindState {
    open: bool,
    query: String,
    case_sensitive: bool,
    matches: Vec<FindMatch>,
    current: usize,
    /// Query or case mode changed: recompute matches once.
    dirty: bool,
    /// Focus the query box on the next frame (when the bar just opened).
    focus_query: bool,
    /// Move the text cursor to `current` and scroll it into view.
    jump_pending: bool,
}

/// One open remote file in the explorer editor.
struct EditorTab {
    path: String,
    name: String,
    text: String,
    saved_text: String,
    loading: bool,
    error: Option<String>,
    view: TabView,
    /// Total file size on the remote (bytes) for the read-only viewers.
    total_size: u64,
    /// Byte offset of the loaded page (read-only viewers).
    page_offset: u64,
    /// Raw bytes of the loaded page (hex viewer / large text).
    page_bytes: Vec<u8>,
    find: FindState,
    /// Cached highlighted layout job: (hash, job).
    hl_cache: Option<(u64, egui::text::LayoutJob)>,
}

impl EditorTab {
    #[cfg(test)]
    fn editing(path: String, name: String, text: String) -> Self {
        Self {
            path,
            name,
            saved_text: text.clone(),
            text,
            loading: false,
            error: None,
            view: TabView::Edit,
            total_size: 0,
            page_offset: 0,
            page_bytes: Vec::new(),
            find: FindState::default(),
            hl_cache: None,
        }
    }

    fn pending(path: String, name: String, view: TabView, total_size: u64) -> Self {
        Self {
            path,
            name,
            text: String::new(),
            saved_text: String::new(),
            loading: true,
            error: None,
            view,
            total_size,
            page_offset: 0,
            page_bytes: Vec::new(),
            find: FindState::default(),
            hl_cache: None,
        }
    }

    fn is_dirty(&self) -> bool {
        self.view == TabView::Edit
            && !self.loading
            && self.error.is_none()
            && self.text != self.saved_text
    }

    fn line_count(&self) -> usize {
        self.text.split('\n').count().max(1)
    }
}

/// Background result from an explorer task (persistent SFTP pool).
enum ExplorerMsg {
    Listed {
        path: String,
        entries: Vec<RemoteEntry>,
        cache_hit: bool,
        ms: u64,
    },
    Opened {
        path: String,
        text: String,
        ms: u64,
    },
    Saved {
        path: String,
        text: String,
        ms: u64,
    },
    /// A small file turned out to be binary / not UTF-8: show it as hex.
    OpenedBinary {
        path: String,
        total: u64,
        data: Vec<u8>,
    },
    /// A page of a read-only viewer (large text or hex dump).
    PageLoaded {
        path: String,
        offset: u64,
        total: u64,
        data: Vec<u8>,
    },
    Done {
        message: String,
        refresh: Vec<String>,
    },
    Failed {
        path: String,
        what: String,
        error: String,
    },
    Rtt(u64),
}

/// Pending confirmation/input modal of the explorer panel.
enum ExplorerModal {
    Rename {
        path: String,
        name: String,
    },
    Create {
        dir: String,
        name: String,
        is_dir: bool,
    },
    Delete {
        path: String,
        is_dir: bool,
    },
    CloseTab {
        idx: usize,
    },
}

/// Remote file explorer + editor state, backed by the persistent SFTP pool in
/// [`crate::transfer`]. Listings and file contents arrive through one shared
/// channel polled in [`GuiApp::poll_explorer`].
struct ExplorerUi {
    open: bool,
    profile: Option<usize>,
    root: String,
    /// Editable root path shown in the FILES panel (synced with `root`).
    root_input: String,
    /// Configured default root per profile name (persisted in `[ui]`).
    roots: HashMap<String, String>,
    expanded: HashSet<String>,
    dirs: HashMap<String, Vec<RemoteEntry>>,
    loading: HashSet<String>,
    errors: HashMap<String, String>,
    selected: Option<String>,
    filter: String,
    tabs: Vec<EditorTab>,
    active: Option<usize>,
    tx: std::sync::mpsc::Sender<ExplorerMsg>,
    rx: std::sync::mpsc::Receiver<ExplorerMsg>,
    notice: Option<(String, Instant)>,
    rtt_ms: Option<u64>,
    modal: Option<ExplorerModal>,
}

impl ExplorerUi {
    fn new(roots: HashMap<String, String>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            open: false,
            profile: None,
            root: String::new(),
            root_input: String::new(),
            roots,
            expanded: HashSet::new(),
            dirs: HashMap::new(),
            loading: HashSet::new(),
            errors: HashMap::new(),
            selected: None,
            filter: String::new(),
            tabs: Vec::new(),
            active: None,
            tx,
            rx,
            notice: None,
            rtt_ms: None,
            modal: None,
        }
    }
}

/// UI intent collected while drawing the explorer/editor panels.
enum ExplorerAct {
    ToggleDir(String),
    ListDir(String),
    OpenFile(String),
    ReloadTab(usize),
    /// Page the active read-only viewer backwards / forwards.
    Page {
        prev: bool,
    },
    Refresh,
    ProbeRtt,
    Save,
    SelectTab(usize),
    CloseTab(usize),
    SetProfile(usize),
    /// Change the explorer root folder (persisted per profile).
    SetRoot(String),
    SetModal(ExplorerModal),
    ConfirmModal,
    CancelModal,
    Download(String, String, bool),
    ClosePanel,
}

fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Normalize a user-typed explorer root: `~` / empty → remote home (`"."`),
/// `~/x` → `x`, absolute/relative paths collapsed. `"."` never escapes above
/// the home directory.
fn normalize_remote_root(input: &str) -> String {
    let t = input.trim();
    if t.is_empty() || t == "~" || t == "~/" {
        return ".".into();
    }
    if let Some(rest) = t.strip_prefix("~/") {
        let norm = transfer::normalize_path(rest);
        return if norm.is_empty() { ".".into() } else { norm };
    }
    let norm = transfer::normalize_path(t);
    if norm.is_empty() { ".".into() } else { norm }
}

/// True when the first bytes look like binary data (NUL byte).
fn looks_binary(data: &[u8]) -> bool {
    data.iter().take(4096).any(|&b| b == 0)
}

/// Find every occurrence of `query` in `text` (case-insensitive unless
/// `case_sensitive`). Matches carry both char and byte offsets so the find bar
/// can drive the text cursor and the highlighter can paint backgrounds.
fn compute_matches(text: &str, query: &str, case_sensitive: bool) -> Vec<FindMatch> {
    const MAX_MATCHES: usize = 2000;
    let needle: Vec<char> = query.chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let hay: Vec<char> = if case_sensitive {
        chars.clone()
    } else {
        chars.iter().map(|&c| lower(c)).collect()
    };
    let pat: Vec<char> = if case_sensitive {
        needle.clone()
    } else {
        needle.iter().map(|&c| lower(c)).collect()
    };
    if pat.len() > hay.len() {
        return Vec::new();
    }
    let mut byte_of = Vec::with_capacity(chars.len() + 1);
    byte_of.push(0usize);
    for c in &chars {
        let last = *byte_of.last().unwrap_or(&0);
        byte_of.push(last + c.len_utf8());
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i + pat.len() <= hay.len() {
        if hay[i..i + pat.len()] == pat[..] {
            out.push(FindMatch {
                start_char: i,
                end_char: i + pat.len(),
                start_byte: byte_of[i],
                end_byte: byte_of[i + pat.len()],
            });
            if out.len() >= MAX_MATCHES {
                break;
            }
            i += pat.len().max(1);
        } else {
            i += 1;
        }
    }
    out
}

/// Advance the find bar to the next / previous match and request a jump.
fn advance_match(tab: &mut EditorTab, forward: bool) {
    let n = tab.find.matches.len();
    if n == 0 {
        return;
    }
    tab.find.current = if forward {
        (tab.find.current + 1) % n
    } else {
        (tab.find.current + n - 1) % n
    };
    tab.find.jump_pending = true;
}

/// Classic hex dump: `offset  16 bytes hex  ascii`, starting at `base_offset`.
fn hex_dump(bytes: &[u8], base_offset: u64) -> String {
    let mut out = String::with_capacity(bytes.len() * 4);
    for (row, chunk) in bytes.chunks(16).enumerate() {
        let addr = base_offset + (row * 16) as u64;
        let mut hex = String::with_capacity(48);
        for i in 0..16 {
            match chunk.get(i) {
                Some(b) => {
                    hex.push_str(&format!("{b:02x} "));
                }
                None => hex.push_str("   "),
            }
        }
        let ascii: String = chunk
            .iter()
            .map(|&b| {
                if (0x20..0x7f).contains(&b) {
                    b as char
                } else {
                    '.'
                }
            })
            .collect();
        out.push_str(&format!("{addr:08x}  {hex} {ascii}\n"));
    }
    out
}

/// Lazily loaded syntect syntax + theme sets (shared by every editor tab).
fn syntax_sets() -> &'static (syntect::parsing::SyntaxSet, syntect::highlighting::ThemeSet) {
    static SETS: std::sync::OnceLock<(
        syntect::parsing::SyntaxSet,
        syntect::highlighting::ThemeSet,
    )> = std::sync::OnceLock::new();
    SETS.get_or_init(|| {
        (
            syntect::parsing::SyntaxSet::load_defaults_newlines(),
            syntect::highlighting::ThemeSet::load_defaults(),
        )
    })
}

/// Files above this size skip syntect (plain monospace) to keep typing cheap.
const HIGHLIGHT_LIMIT: usize = 256 * 1024;

/// Hash of everything that affects the highlighted layout job.
fn layout_job_hash(
    text: &str,
    path: &str,
    font_size: f32,
    matches: &[FindMatch],
    current: Option<usize>,
    light: bool,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    path.hash(&mut h);
    font_size.to_bits().hash(&mut h);
    light.hash(&mut h);
    current.hash(&mut h);
    for m in matches {
        m.start_byte.hash(&mut h);
        m.end_byte.hash(&mut h);
    }
    h.finish()
}

/// Build a syntect-highlighted `LayoutJob` (no wrapping) with find matches
/// painted as backgrounds. Returns `None` for files above [`HIGHLIGHT_LIMIT`]
/// or when the syntax is plain text (caller falls back to a plain job).
fn build_layout_job(
    text: &str,
    path: &str,
    font: &egui::FontId,
    matches: &[FindMatch],
    current: Option<usize>,
) -> Option<egui::text::LayoutJob> {
    use syntect::easy::HighlightLines;
    use syntect::highlighting::FontStyle;
    use syntect::util::LinesWithEndings;
    if text.is_empty() || text.len() > HIGHLIGHT_LIMIT {
        return None;
    }
    let (ss, ts) = syntax_sets();
    let first_line = text.lines().next().unwrap_or("");
    let syntax = crate::view::detect_syntax(ss, path, first_line);
    if syntax.name.eq_ignore_ascii_case("Plain Text") {
        return None;
    }
    let theme_name = if is_light_theme() {
        "base16-ocean.light"
    } else {
        "base16-ocean.dark"
    };
    let theme = ts
        .themes
        .get(theme_name)
        .or_else(|| ts.themes.get("base16-ocean.dark"))?;
    let mut hl = HighlightLines::new(syntax, theme);
    // (start_byte, end_byte, color, italics, underline)
    let mut spans: Vec<(usize, usize, Color32, bool, bool)> = Vec::new();
    let mut offset = 0usize;
    for line in LinesWithEndings::from(text) {
        let regions = hl.highlight_line(line, ss).unwrap_or_default();
        for (style, piece) in regions {
            if piece.is_empty() {
                continue;
            }
            let start = offset;
            let end = offset + piece.len();
            offset = end;
            spans.push((
                start,
                end,
                Color32::from_rgb(style.foreground.r, style.foreground.g, style.foreground.b),
                style.font_style.contains(FontStyle::ITALIC),
                style.font_style.contains(FontStyle::UNDERLINE),
            ));
        }
    }
    if spans.is_empty() {
        return None;
    }
    let match_bg = Color32::from_rgba_unmultiplied(0x39, 0x78, 0xDF, 96);
    let current_bg = Color32::from_rgba_unmultiplied(0x39, 0x78, 0xDF, 190);
    let mut sections: Vec<egui::text::LayoutSection> = Vec::new();
    for (s, e, color, italics, underline) in spans {
        // Cut points inside this span: span bounds + overlapping match bounds.
        let mut cuts: Vec<usize> = vec![s, e];
        for m in matches {
            if m.end_byte <= s || m.start_byte >= e {
                continue;
            }
            cuts.push(m.start_byte.max(s));
            cuts.push(m.end_byte.min(e));
        }
        cuts.sort_unstable();
        cuts.dedup();
        for pair in cuts.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            if end <= start {
                continue;
            }
            let bg = matches
                .iter()
                .enumerate()
                .find(|(_, m)| m.start_byte <= start && start < m.end_byte)
                .map(|(i, _)| {
                    if Some(i) == current {
                        current_bg
                    } else {
                        match_bg
                    }
                })
                .unwrap_or(Color32::TRANSPARENT);
            sections.push(egui::text::LayoutSection {
                leading_space: 0.0,
                byte_range: start..end,
                format: egui::text::TextFormat {
                    font_id: font.clone(),
                    color,
                    background: bg,
                    italics,
                    underline: if underline {
                        Stroke::new(1.0_f32, color)
                    } else {
                        Stroke::NONE
                    },
                    ..Default::default()
                },
            });
        }
    }
    let mut job = egui::text::LayoutJob {
        text: text.to_string(),
        sections,
        wrap: egui::text::TextWrapping {
            max_width: f32::INFINITY,
            ..Default::default()
        },
        ..Default::default()
    };
    job.wrap.max_width = f32::INFINITY;
    Some(job)
}

/// Recursively draw one directory level of the explorer tree. Entries are
/// temporarily taken out of the cache map so the recursion can borrow it.
fn draw_explorer_dir(
    ui: &mut egui::Ui,
    ex: &mut ExplorerUi,
    path: &str,
    depth: usize,
    filter: &str,
    acts: &mut Vec<ExplorerAct>,
) {
    if depth > 0 && !ex.expanded.contains(path) {
        return;
    }
    let entries = ex.dirs.remove(path);
    let loading = ex.loading.contains(path);
    let error = ex.errors.get(path).cloned();
    if let Some(err) = &error {
        ui.horizontal(|ui| {
            ui.add_space(depth as f32 * 12.0);
            ui.label(
                RichText::new(format!("⚠ {err}"))
                    .size(11.0)
                    .color(red_color()),
            );
            if ui.small_button("Retry").clicked() {
                acts.push(ExplorerAct::ListDir(path.to_string()));
            }
        });
    }
    if entries.is_none() && !loading && error.is_none() && ex.expanded.contains(path) {
        acts.push(ExplorerAct::ListDir(path.to_string()));
    }
    if loading {
        ui.horizontal(|ui| {
            ui.add_space(depth as f32 * 12.0 + 4.0);
            ui.spinner();
            ui.label(RichText::new("Listing…").size(11.0).color(text_faint()));
        });
    }
    if let Some(entries) = entries {
        for entry in &entries {
            let is_dir = entry.is_dir;
            let expanded = is_dir && ex.expanded.contains(&entry.path);
            if !filter.is_empty() && !is_dir && !entry.name.to_lowercase().contains(filter) {
                continue;
            }
            let icon = if is_dir {
                if expanded {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                }
            } else {
                Icon::File
            };
            let mut row_act: Option<ExplorerAct> = None;
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * 12.0);
                let selected = ex.selected.as_deref() == Some(entry.path.as_str());
                let label = if is_dir {
                    entry.name.clone()
                } else {
                    format!("{}  {}", entry.name, human_size(entry.size))
                };
                let resp = ui
                    .horizontal(|ui| {
                        icons::icon(ui, icon, 12.0, text_faint());
                        ui.selectable_label(
                            selected,
                            RichText::new(label).size(12.0).color(text_color()),
                        )
                    })
                    .inner;
                if resp.clicked() {
                    ex.selected = Some(entry.path.clone());
                }
                if resp.double_clicked() {
                    if is_dir {
                        row_act = Some(ExplorerAct::ToggleDir(entry.path.clone()));
                    } else {
                        row_act = Some(ExplorerAct::OpenFile(entry.path.clone()));
                    }
                }
                let target_dir = if is_dir {
                    entry.path.clone()
                } else {
                    transfer::parent_path(&entry.path)
                };
                resp.context_menu(|ui| {
                    if is_dir {
                        if ui
                            .button(if expanded { "Collapse" } else { "Expand" })
                            .clicked()
                        {
                            row_act = Some(ExplorerAct::ToggleDir(entry.path.clone()));
                            ui.close_menu();
                        }
                        if ui
                            .button("Open as root")
                            .on_hover_text(
                                "Open this folder as the explorer root (saved for this profile)",
                            )
                            .clicked()
                        {
                            row_act = Some(ExplorerAct::SetRoot(entry.path.clone()));
                            ui.close_menu();
                        }
                    } else if ui.button("Open in editor").clicked() {
                        row_act = Some(ExplorerAct::OpenFile(entry.path.clone()));
                        ui.close_menu();
                    }
                    if ui.button("New file here…").clicked() {
                        row_act = Some(ExplorerAct::SetModal(ExplorerModal::Create {
                            dir: target_dir.clone(),
                            name: String::new(),
                            is_dir: false,
                        }));
                        ui.close_menu();
                    }
                    if ui.button("New folder here…").clicked() {
                        row_act = Some(ExplorerAct::SetModal(ExplorerModal::Create {
                            dir: target_dir.clone(),
                            name: String::new(),
                            is_dir: true,
                        }));
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Rename…").clicked() {
                        row_act = Some(ExplorerAct::SetModal(ExplorerModal::Rename {
                            path: entry.path.clone(),
                            name: entry.name.clone(),
                        }));
                        ui.close_menu();
                    }
                    if ui.button("Delete…").clicked() {
                        row_act = Some(ExplorerAct::SetModal(ExplorerModal::Delete {
                            path: entry.path.clone(),
                            is_dir,
                        }));
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui
                        .button(if is_dir {
                            "Download folder to local…"
                        } else {
                            "Download to local…"
                        })
                        .clicked()
                    {
                        row_act = Some(ExplorerAct::Download(
                            entry.path.clone(),
                            entry.name.clone(),
                            is_dir,
                        ));
                        ui.close_menu();
                    }
                });
            });
            if let Some(act) = row_act {
                acts.push(act);
            }
            if is_dir && expanded {
                draw_explorer_dir(ui, ex, &entry.path, depth + 1, filter, acts);
            }
        }
        ex.dirs.insert(path.to_string(), entries);
    }
}

/// Small centred modal windows for rename / create / delete / close-dirty-tab.
fn draw_explorer_modal(ctx: &egui::Context, ex: &mut ExplorerUi, acts: &mut Vec<ExplorerAct>) {
    let Some(modal) = ex.modal.as_mut() else {
        return;
    };
    let mut confirm = false;
    let mut cancel = false;
    match modal {
        ExplorerModal::Rename { path, name } => {
            egui::Window::new("Rename remote item")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(RichText::new(path.as_str()).size(11.0).color(text_dim()));
                    let resp = ui.add(egui::TextEdit::singleline(name).desired_width(280.0));
                    if !resp.has_focus() {
                        resp.request_focus();
                    }
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        confirm = true;
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if btn_primary(ui, Icon::Check, "Rename").clicked() {
                            confirm = true;
                        }
                        if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
        }
        ExplorerModal::Create { dir, name, is_dir } => {
            egui::Window::new(if *is_dir {
                "New remote folder"
            } else {
                "New remote file"
            })
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!("in {dir}"))
                        .size(11.0)
                        .color(text_dim()),
                );
                let resp = ui.add(
                    egui::TextEdit::singleline(name)
                        .hint_text("name")
                        .desired_width(280.0),
                );
                if !resp.has_focus() {
                    resp.request_focus();
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    confirm = true;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if btn_primary(ui, Icon::Check, "Create").clicked() {
                        confirm = true;
                    }
                    if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        }
        ExplorerModal::Delete { path, is_dir } => {
            egui::Window::new("Delete remote item")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(if *is_dir {
                            format!("Delete folder {path} and everything inside?")
                        } else {
                            format!("Delete file {path}?")
                        })
                        .size(12.0)
                        .color(text_color()),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if btn_primary(ui, Icon::Trash, "Delete").clicked() {
                            confirm = true;
                        }
                        if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
        }
        ExplorerModal::CloseTab { .. } => {
            egui::Window::new("Unsaved changes")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new("This file has unsaved changes. Close and discard them?")
                            .size(12.0)
                            .color(text_color()),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if btn_primary(ui, Icon::Close, "Discard").clicked() {
                            confirm = true;
                        }
                        if btn_secondary(ui, Icon::Save, "Keep editing").clicked() {
                            cancel = true;
                        }
                    });
                });
        }
    }
    if confirm {
        acts.push(ExplorerAct::ConfirmModal);
    }
    if cancel {
        acts.push(ExplorerAct::CancelModal);
    }
}

struct ToolsUi {
    settings_open: bool,
    settings_draft: AppSettings,
    settings_error: Option<String>,
    settings_tab: SettingsTab,
    search_open: bool,
    search_query: String,
    search_selected: usize,
    search_cache_session: Option<usize>,
    search_cache_query: String,
    search_cache_version: u64,
    search_cache_hits: Vec<search::SearchHit>,
    files_open: bool,
    files_profile: Option<usize>,
    files_path: String,
    files_entries: Vec<RemoteEntry>,
    files_selected: Option<String>,
    files_loading: bool,
    files_error: Option<String>,
    files_message: Option<String>,
    files_rx: Option<std::sync::mpsc::Receiver<Result<FileResult, String>>>,
    files_editor: Option<(String, String)>,
    files_local_path: String,
    files_new_path: String,
    files_rename_to: String,
    files_mode: String,
    files_progress: std::sync::Arc<std::sync::Mutex<Option<(String, u64, u64)>>>,
    tunnels_open: bool,
    tunnel_editor: Option<TunnelEditor>,
    tunnels_error: Option<String>,
    monitor_open: bool,
    monitor_profile: Option<usize>,
    monitor_metrics: Option<Metrics>,
    monitor_history: Vec<Metrics>,
    monitor_histories: HashMap<String, Vec<Metrics>>,
    monitor_last_alerts: Vec<String>,
    monitor_loading: bool,
    monitor_error: Option<String>,
    monitor_last: Option<Instant>,
    monitor_rx: Option<std::sync::mpsc::Receiver<Result<Metrics, String>>>,
    ec2_open: bool,
    ec2_region: String,
    ec2_aws_profile: String,
    ec2_instances: Vec<ec2::Ec2Instance>,
    ec2_loading: bool,
    ec2_error: Option<String>,
    ec2_rx: Option<std::sync::mpsc::Receiver<Result<Vec<ec2::Ec2Instance>, String>>>,
    sso_open: bool,
    sso_start_url: String,
    sso_region: String,
    sso_device: Option<aws_sso::DeviceAuth>,
    sso_message: Option<String>,
    sso_error: Option<String>,
    sso_loading: bool,
    sso_rx: Option<std::sync::mpsc::Receiver<Result<SsoResult, String>>>,
    agents_open: bool,
    agent_profile: Option<usize>,
    agent_kind: AgentKind,
    agent_label: String,
    agent_repo: String,
    agent_branch: String,
    agent_sessions: Vec<tmux::TmuxSession>,
    agent_captures: HashMap<String, String>,
    agent_worktrees: Vec<agent::Worktree>,
    agent_log_usage: HashMap<String, agent::AgentUsage>,
    agent_loading: bool,
    agent_error: Option<String>,
    agent_rx: Option<std::sync::mpsc::Receiver<Result<AgentLoad, String>>>,
    approvals_open: bool,
    approvals: Vec<ApprovalRequest>,
    approvals_history: Vec<ApprovalDecision>,
    next_approval_id: usize,
    /// Tool calls awaiting a decision in Approval Center.
    pending_tool_actions: HashMap<usize, PendingToolAction>,
    /// Channel from the AI worker thread requesting tool approval.
    tool_approval_rx:
        Option<std::sync::mpsc::Receiver<(String, String, std::sync::mpsc::Sender<bool>)>>,
    /// Known-hosts viewer/manager dialog.
    known_hosts_open: bool,
    known_hosts: Vec<ssh::KnownHostEntry>,
    known_hosts_path: String,
    known_hosts_error: Option<String>,
    ai_open: bool,
    ai_prompt: String,
    ai_include_context: bool,
    ai_include_project: bool,
    ai_project_root: String,
    ai_answer: Option<String>,
    ai_loading: bool,
    ai_error: Option<String>,
    ai_rx: Option<std::sync::mpsc::Receiver<Result<ai::AiReply, String>>>,
    ai_delta_rx: Option<std::sync::mpsc::Receiver<String>>,
    ai_usage: Option<ai::Usage>,
    ai_history: Vec<ChatMessage>,
    mcp_open: bool,
    mcp_server_idx: Option<usize>,
    mcp_tools: Vec<McpTool>,
    mcp_tool: Option<usize>,
    mcp_args: String,
    mcp_output: String,
    mcp_loading: bool,
    mcp_error: Option<String>,
    mcp_rx: Option<std::sync::mpsc::Receiver<Result<McpActionResult, String>>>,
}

impl Default for ToolsUi {
    fn default() -> Self {
        Self {
            settings_open: false,
            settings_draft: AppSettings::default(),
            settings_error: None,
            settings_tab: SettingsTab::Appearance,
            search_open: false,
            search_query: String::new(),
            search_selected: 0,
            search_cache_session: None,
            search_cache_query: String::new(),
            search_cache_version: u64::MAX,
            search_cache_hits: Vec::new(),
            files_open: false,
            files_profile: None,
            files_path: "/".into(),
            files_entries: Vec::new(),
            files_selected: None,
            files_loading: false,
            files_error: None,
            files_message: None,
            files_rx: None,
            files_editor: None,
            files_local_path: String::new(),
            files_new_path: String::new(),
            files_rename_to: String::new(),
            files_mode: "755".into(),
            files_progress: std::sync::Arc::new(std::sync::Mutex::new(None)),
            tunnels_open: false,
            tunnel_editor: None,
            tunnels_error: None,
            monitor_open: false,
            monitor_profile: None,
            monitor_metrics: None,
            monitor_history: Vec::new(),
            monitor_histories: HashMap::new(),
            monitor_last_alerts: Vec::new(),
            monitor_loading: false,
            monitor_error: None,
            monitor_last: None,
            monitor_rx: None,
            ec2_open: false,
            ec2_region: String::new(),
            ec2_aws_profile: String::new(),
            ec2_instances: Vec::new(),
            ec2_loading: false,
            ec2_error: None,
            ec2_rx: None,
            sso_open: false,
            sso_start_url: String::new(),
            sso_region: "ap-southeast-1".into(),
            sso_device: None,
            sso_message: None,
            sso_error: None,
            sso_loading: false,
            sso_rx: None,
            agents_open: false,
            agent_profile: None,
            agent_kind: AgentKind::Claude,
            agent_label: "agent1".into(),
            agent_repo: String::new(),
            agent_branch: String::new(),
            agent_sessions: Vec::new(),
            agent_captures: HashMap::new(),
            agent_worktrees: Vec::new(),
            agent_log_usage: HashMap::new(),
            agent_loading: false,
            agent_error: None,
            agent_rx: None,
            approvals_open: false,
            approvals: Vec::new(),
            approvals_history: Vec::new(),
            next_approval_id: 1,
            pending_tool_actions: HashMap::new(),
            tool_approval_rx: None,
            known_hosts_open: false,
            known_hosts: Vec::new(),
            known_hosts_path: String::new(),
            known_hosts_error: None,
            ai_open: false,
            ai_prompt: String::new(),
            ai_include_context: true,
            ai_include_project: true,
            ai_project_root: std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ai_answer: None,
            ai_loading: false,
            ai_error: None,
            ai_rx: None,
            ai_delta_rx: None,
            ai_usage: None,
            ai_history: Vec::new(),
            mcp_open: false,
            mcp_server_idx: None,
            mcp_tools: Vec::new(),
            mcp_tool: None,
            mcp_args: "{}".into(),
            mcp_output: String::new(),
            mcp_loading: false,
            mcp_error: None,
            mcp_rx: None,
        }
    }
}

impl ToolsUi {
    fn any_dialog_open(&self) -> bool {
        self.settings_open
            || self.search_open
            || self.files_open
            || self.tunnels_open
            || self.tunnel_editor.is_some()
            || self.monitor_open
            || self.ec2_open
            || self.sso_open
            || self.agents_open
            || self.approvals_open
            || self.ai_open
            || self.mcp_open
    }
}

/// Terminal presets offered in the session editor's "Terminal" dropdown.
const SHELL_PRESETS: [(&str, &str); 6] = [
    ("cmd", "Command Prompt (cmd)"),
    ("powershell", "PowerShell 5.1"),
    ("pwsh", "PowerShell 7"),
    ("bash", "Git Bash (bash)"),
    ("wsl", "WSL (Linux)"),
    ("custom", "Custom command…"),
];

/// Map a saved shell string to the matching editor preset key.
fn shell_preset_key(shell: &str) -> &'static str {
    let low = shell.trim().to_ascii_lowercase();
    match low.as_str() {
        "" | "cmd" => "cmd",
        "powershell" => "powershell",
        "pwsh" => "pwsh",
        "bash" => "bash",
        "wsl" => "wsl",
        _ if low.starts_with("wsl ") => "wsl",
        _ => "custom",
    }
}

/// Friendly shell/connection label for a profile.
fn shell_label(p: &Profile) -> String {
    if !p.local {
        return format!("SSH · {}@{}", p.user, p.host);
    }
    let Some(sh) = p.shell.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return "Command Prompt".into();
    };
    let low = sh.to_lowercase();
    if low.starts_with("powershell") {
        "PowerShell".into()
    } else if low.starts_with("pwsh") {
        "PowerShell 7".into()
    } else if low.starts_with("cmd") {
        "Command Prompt".into()
    } else if low.starts_with("wsl") {
        let rest = sh.get(3..).unwrap_or("").trim();
        let distro = rest.trim_start_matches("-d").trim();
        if distro.is_empty() {
            "WSL".into()
        } else {
            format!("WSL · {distro}")
        }
    } else if low.contains("bash") {
        "Git Bash".into()
    } else {
        sh.to_string()
    }
}

/// Case-insensitive substring or subsequence match.
fn fuzzy_match(hay: &str, needle: &str) -> bool {
    hay.contains(needle) || {
        let mut it = hay.chars();
        needle.chars().all(|c| it.by_ref().any(|h| h == c))
    }
}

enum EditorAction {
    Save,
    SaveOpen,
    Delete,
    Cancel,
}

/// Design-system fonts: Inter for UI, JetBrains Mono for the terminal,
/// with a system CJK fallback so full-width text renders.
fn install_fonts(ctx: &egui::Context) {
    ctx.set_fonts(app_font_definitions());
}

/// The app's font stack: bundled Inter (UI) and JetBrains Mono (terminal),
/// plus CJK fallbacks from the system on Windows.
fn app_font_definitions() -> egui::FontDefinitions {
    use egui::FontFamily::{Monospace, Proportional};
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "inter".into(),
        egui::FontData::from_static(include_bytes!("../assets/fonts/Inter.ttf")),
    );
    fonts.font_data.insert(
        "jetbrains".into(),
        egui::FontData::from_static(include_bytes!("../assets/fonts/JetBrainsMono.ttf")),
    );
    fonts
        .families
        .entry(Proportional)
        .or_default()
        .insert(0, "inter".into());
    fonts
        .families
        .entry(Monospace)
        .or_default()
        .insert(0, "jetbrains".into());
    for candidate in ["C:/Windows/Fonts/msyh.ttc", "C:/Windows/Fonts/simsun.ttc"] {
        if let Ok(bytes) = std::fs::read(candidate) {
            fonts
                .font_data
                .insert("cjk".into(), egui::FontData::from_owned(bytes));
            fonts
                .families
                .entry(Monospace)
                .or_default()
                .push("cjk".into());
            fonts
                .families
                .entry(Proportional)
                .or_default()
                .push("cjk".into());
            break;
        }
    }
    fonts
}

/// Grouped keyboard-shortcut reference rows for the F1 overlay. Voice rows
/// are only listed when Voice mode is enabled in Settings.
fn shortcut_sections(
    voice_enabled: bool,
) -> Vec<(&'static str, Vec<(&'static str, &'static str)>)> {
    let mut help = Vec::new();
    if voice_enabled {
        help.push(("F9 (hold)", "Push-to-talk dictation → active terminal"));
        help.push((
            "Ctrl+Shift+U",
            "Toggle Voice panel (experimental · auto-read, reading mode)",
        ));
    }
    help.push((
        "Enter in sidebar search",
        "Open the first matching saved session",
    ));
    help.push(("F1", "Toggle this shortcuts panel"));
    help.push(("Esc", "Close this panel or cancel the open dialog"));
    let help_title = if voice_enabled {
        "Voice & help"
    } else {
        "Help"
    };
    vec![
        (
            "Sessions & workspaces",
            vec![
                (
                    "Ctrl+Shift+N / Ctrl+Shift+T",
                    "New local shell session (tab)",
                ),
                ("Ctrl+Shift+W", "Close focused session"),
                ("Middle-click tab", "Close that session"),
                ("Ctrl+Tab / Ctrl+Shift+Tab", "Next / previous session"),
                ("Ctrl+1 … Ctrl+9", "Jump to session position"),
                ("Ctrl+B", "Show / hide sidebar"),
                ("Ctrl+Shift+H", "Command history (Command Center)"),
                ("Ctrl+Shift+R", "Restore saved layout & sessions"),
                ("Ctrl+K", "Command palette"),
            ],
        ),
        (
            "Remote files & editor",
            vec![
                ("Ctrl+Shift+O", "Show / hide remote file explorer"),
                ("Double-click", "Open file in the editor / expand folder"),
                (
                    "Ctrl+S in editor",
                    "Save file (atomic rename, permissions kept)",
                ),
                ("F5 in explorer", "Refresh listings (invalidate cache)"),
                (
                    "Right-click row",
                    "Rename · Delete · Download · New file/folder",
                ),
            ],
        ),
        (
            "Panes",
            vec![
                ("Ctrl+Shift+D", "Split focused pane side-by-side"),
                ("Ctrl+Shift+E", "Split focused pane stacked"),
                ("Alt+Enter", "Zoom / unzoom focused pane"),
                (
                    "Click pane / V H Z ×",
                    "Focus pane / pane toolbar (split, zoom, close)",
                ),
                ("Drag divider", "Resize panes (layout saved automatically)"),
            ],
        ),
        (
            "Terminal & clipboard",
            vec![
                (
                    "Drag / double / triple-click",
                    "Select text / word / line — copies on release",
                ),
                (
                    "Ctrl+C / Ctrl+Shift+C / Ctrl+Insert",
                    "Copy selection; with no selection sends SIGINT (^C)",
                ),
                (
                    "Ctrl+V / Ctrl+Shift+V / Shift+Insert",
                    "Paste clipboard into the active terminal",
                ),
                ("Ctrl+X", "Copy selection; with no selection sends ^X"),
                ("Mouse wheel", "Scroll back; typing returns to live view"),
                (
                    "Tab",
                    "Fill inline history suggestion (ghost text); otherwise shell completion",
                ),
            ],
        ),
        (help_title, help),
        (
            "Tools & AI",
            vec![
                ("Ctrl+,", "Settings (theme, fonts, env, templates, AI/MCP)"),
                ("Ctrl+Shift+F", "Search terminal output"),
                ("Ctrl+Shift+A", "AI assistant (explain error, ask)"),
                ("Ctrl+Shift+Y", "Approval Center"),
                ("Ctrl+= / Ctrl+-", "Per-pane terminal font size"),
                (
                    "Tools ▾ menu",
                    "SFTP files, tunnels, monitoring, agents, EC2/SSM, MCP",
                ),
            ],
        ),
    ]
}

/// Theme that should be painted this frame. While Settings is open the draft
/// theme is used so Dark/Light previews immediately; otherwise the saved theme.
fn effective_ui_theme(saved: AppTheme, settings_open: bool, draft: AppTheme) -> AppTheme {
    if settings_open { draft } else { saved }
}

/// Font size painted for a pane. While Settings is open the draft default
/// previews across panes; closing/cancelling falls back to per-pane sizes.
fn effective_pane_font_size(session_font: f32, settings_open: bool, draft_font: f32) -> f32 {
    if settings_open {
        AppSettings::clamped_font_size(draft_font)
    } else {
        session_font
    }
}

/// Apply the selected TermFlow theme (dark default, or light) + compact spacing.
fn configure_style(ctx: &egui::Context, theme: AppTheme) {
    let light = theme == AppTheme::Light;
    LIGHT_THEME.with(|c| c.set(light));
    ctx.set_theme(if light {
        egui::ThemePreference::Light
    } else {
        egui::ThemePreference::Dark
    });
    let mut visuals = if light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    if light {
        visuals.panel_fill = app_bg();
        visuals.window_fill = panel_bg();
        visuals.extreme_bg_color = bg_color();
        visuals.faint_bg_color = row_hover();
        visuals.window_stroke = Stroke::new(1.0_f32, border_color());
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, border_color());
        visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(0xdd, 0xe4, 0xee);
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0xd2, 0xdc, 0xe8);
        visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0xc4, 0xd2, 0xe4);
        visuals.override_text_color = Some(text_color());
    } else {
        visuals.panel_fill = app_bg();
        visuals.window_fill = card_bg();
        visuals.extreme_bg_color = app_bg();
        visuals.faint_bg_color = row_hover();
        visuals.window_stroke = Stroke::new(1.0_f32, border_color());
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, border_color());
        visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x1a, 0x24, 0x32);
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x22, 0x2d, 0x3e);
        visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x2a, 0x37, 0x4b);
    }
    visuals.selection.bg_fill = accent_color();
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::from_rgb(0xf0, 0xf6, 0xff));
    visuals.widgets.inactive.rounding = egui::Rounding::same(8.0);
    visuals.widgets.hovered.rounding = egui::Rounding::same(8.0);
    visuals.widgets.active.rounding = egui::Rounding::same(8.0);
    visuals.widgets.open.rounding = egui::Rounding::same(8.0);
    ctx.set_visuals(visuals);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 6.0);
        s.spacing.button_padding = Vec2::new(10.0, 5.0);
        s.spacing.window_margin = egui::Margin::same(14.0);
    });
    // A theme change may happen mid-frame from the Settings preview; make
    // sure egui paints another frame with the new palette immediately.
    ctx.request_repaint();
}

/// A cell coordinate inside a terminal viewport (0-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CellPoint {
    row: u16,
    col: u16,
}

/// Mouse text selection inside one terminal pane (anchor = where the drag
/// started, head = current drag end; both inclusive cells).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Selection {
    session: usize,
    anchor: CellPoint,
    head: CellPoint,
}

/// Last rendered geometry of a terminal text area (used to map mouse drags to
/// cells without borrowing the pane while handling the pointer).
#[derive(Debug, Clone, Copy)]
struct PaneGeom {
    rect: Rect,
    cell_w: f32,
    cell_h: f32,
    cols: u16,
    rows: u16,
}

impl PaneGeom {
    fn cell_at(&self, pos: Pos2) -> CellPoint {
        let col = ((pos.x - self.rect.left()) / self.cell_w)
            .floor()
            .clamp(0.0, (self.cols as f32 - 1.0).max(0.0)) as u16;
        let row = ((pos.y - self.rect.top()) / self.cell_h)
            .floor()
            .clamp(0.0, (self.rows as f32 - 1.0).max(0.0)) as u16;
        CellPoint { row, col }
    }
}

#[derive(Clone, Copy)]
struct ComputerUseCaptureFrame {
    pane: PaneGeom,
    pixels_per_point: f32,
    scroll: usize,
    output_version: u64,
}

#[derive(Clone, Copy)]
struct ComputerUseCapture {
    width: u32,
    height: u32,
    rows: u16,
    cols: u16,
    scroll: usize,
    output_version: u64,
}

struct PendingComputerUseCapture {
    session_id: usize,
    token: String,
    reply: std::sync::mpsc::Sender<Result<computer_use::Response, String>>,
    started_at: Instant,
    frame: Option<ComputerUseCaptureFrame>,
}

#[derive(Debug, Clone, Copy)]
struct GuiMouseCapture {
    session: usize,
    button: crossterm::event::MouseButton,
    mode: vt100::MouseProtocolMode,
    last_cell: CellPoint,
}

/// Forward wheel input when the remote program requested SGR mouse reporting;
/// otherwise scroll the local terminal history.
fn handle_mouse_wheel(session: &mut GuiSession, wheel: f32, cell: CellPoint) {
    if wheel == 0.0 {
        return;
    }
    let reports_mouse = {
        let screen = session.parser.screen();
        screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None
            && screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr
    };
    if reports_mouse {
        let kind = if wheel > 0.0 {
            crossterm::event::MouseEventKind::ScrollUp
        } else {
            crossterm::event::MouseEventKind::ScrollDown
        };
        let event = crossterm::event::MouseEvent {
            kind,
            column: cell.col,
            row: cell.row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        if let Some(bytes) = crate::key::encode_mouse_sgr(&event) {
            let _ = session.in_tx.send(bytes);
        }
        return;
    }

    let max = session.parser.screen().scrollback_len();
    if wheel > 0.0 {
        session.scroll = (session.scroll + 3).min(max);
    } else {
        session.scroll = session.scroll.saturating_sub(3);
    }
}

/// Newly raised attention transition waiting to be delivered to sound/toast/
/// speech channels by the update loop (kept separate so detector unit tests
/// never spawn OS helpers).
#[derive(Debug, Clone)]
struct AttentionNotice {
    name: String,
    kind: AttentionKind,
    reason: String,
}

#[derive(Debug, Clone)]
enum UpdateState {
    Idle,
    Checking,
    UpToDate(String),
    Downloading {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    Ready(String),
    Failed(String),
}

struct UpdaterUi {
    state: UpdateState,
    rx: Option<std::sync::mpsc::Receiver<update::UpdateEvent>>,
    staged: Option<update::StagedUpdate>,
}

impl Default for UpdaterUi {
    fn default() -> Self {
        Self {
            state: UpdateState::Idle,
            rx: None,
            staged: None,
        }
    }
}

pub struct GuiApp {
    rt: tokio::runtime::Runtime,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
    out_rx: mpsc::UnboundedReceiver<(usize, SessionMsg)>,
    /// Terminal Tab events removed before egui's focus manager processes them.
    pending_terminal_tab_events: Vec<(usize, egui::Event)>,
    sessions: Vec<GuiSession>,
    /// Session id → index in `sessions` for O(1) lookup in message/render hot paths.
    session_index: HashMap<usize, usize>,
    active: Option<usize>,
    next_id: usize,
    profiles: Vec<Profile>,
    cfg_path: PathBuf,
    default_shell: Option<String>,
    mux_addr: Option<String>,
    editor: Option<EditorState>,
    /// Sidebar filter text.
    filter: String,
    /// Is the left sidebar visible?
    sidebar_open: bool,
    /// Command palette state (Ctrl+K).
    palette: Option<PaletteState>,
    /// Last rendered terminal grid size (shown in the status bar).
    last_cols: u16,
    last_rows: u16,
    /// Profile index awaiting delete confirmation.
    confirm_delete: Option<usize>,
    /// Voice mode (TTS/STT) state.
    voice: VoiceUi,
    /// Visible pane layout over session ids.
    layout: Option<PaneLayout>,
    /// Focused pane zoomed to fill the workspace (Alt+Enter).
    zoomed: bool,
    /// Command history store (persisted next to config.toml).
    history: CommandHistory,
    history_path: PathBuf,
    history_ui: HistoryUi,
    /// Keystroke tracker for capturing typed command lines.
    typing: LineTracker,
    /// Project workspaces grouping saved sessions.
    workspaces: Vec<Workspace>,
    workspace_editor: Option<WorkspaceEditor>,
    /// Collapsed environment groups in the sidebar (keyed by [`env_key`]).
    collapsed_envs: HashSet<u64>,
    /// Remote tmux session manager dialog.
    tmux_ui: TmuxUi,
    /// Terminal mouse text selection (drag to select, auto-copy on release).
    selection: Option<Selection>,
    mouse_capture: Option<GuiMouseCapture>,
    /// Last drawn geometry per pane for hit testing text selection.
    pane_geoms: HashMap<usize, PaneGeom>,
    /// Ephemeral computer-use grant state and local MCP bridge.
    computer_use_broker: computer_use::Broker,
    computer_use_rx: std::sync::mpsc::Receiver<computer_use::GuiRequest>,
    computer_use_grants: computer_use::Grants,
    computer_use_bridge: Option<computer_use::BridgeHandle>,
    computer_use_captures: HashMap<usize, ComputerUseCapture>,
    pending_computer_use_capture: Option<PendingComputerUseCapture>,
    suppress_ai_dialog_for_capture_frame: bool,
    /// Keyboard shortcuts help overlay (F1).
    shortcuts_open: bool,
    /// Application settings (theme, font size, env, templates, AI, MCP).
    settings: AppSettings,
    /// Background self-updater state (check, download, stage for exit).
    updater: UpdaterUi,
    /// Theme currently installed into the egui context (avoid re-styling and
    /// forcing an immediate repaint on every frame).
    applied_theme: AppTheme,
    /// Saved port-forwarding tunnels.
    tunnels: Vec<TunnelConfig>,
    /// Running tunnel stop senders keyed by tunnel name.
    tunnel_stops: HashMap<String, tokio::sync::oneshot::Sender<()>>,
    /// Per-session font sizes persisted across restarts.
    font_sizes: HashMap<String, f32>,
    /// Tools dialogs and background state.
    tools: ToolsUi,
    /// Remote file explorer + editor (persistent SFTP pool).
    explorer: ExplorerUi,
    /// Transient status-bar notice (import result, log export path).
    notice: Option<(String, Instant)>,
    /// Last active session scrolled into view in the tab strip.
    last_tab_scroll_active: Option<usize>,
    /// Last visible input/output activity; drives the adaptive poll cadence.
    last_activity: Instant,
    /// Sidebar width in points (persisted).
    sidebar_width: f32,
    /// Error log written beside the config file.
    log_path: PathBuf,
    /// Attention transitions awaiting notification delivery.
    pending_attention_notices: Vec<AttentionNotice>,
    /// OSC 52 clipboard writes from remote apps (tmux copy-mode, neovim…):
    /// session callbacks send here, the UI copies to the OS clipboard.
    clipboard_tx: mpsc::UnboundedSender<String>,
    clipboard_rx: mpsc::UnboundedReceiver<String>,
}

impl GuiApp {
    fn new(
        rt: tokio::runtime::Runtime,
        specs: Vec<SessionSpec>,
        mux_addr: Option<String>,
        default_shell: Option<String>,
        profiles: Vec<Profile>,
        cfg_path: PathBuf,
        saved_layout: Option<SavedLayout>,
        workspaces: Vec<Workspace>,
        ui_state: UiState,
    ) -> Self {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (clipboard_tx, clipboard_rx) = mpsc::unbounded_channel();
        let (computer_use_broker, computer_use_rx) = computer_use::channel();
        let log_path = config::state_path(&cfg_path, "log");
        let history_path = config::state_path(&cfg_path, "history.toml");
        let history = CommandHistory::load(&history_path);
        let stored = Config::load(&cfg_path).unwrap_or_default();
        let initial_theme = stored.settings.theme;
        let voice_enabled = stored.settings.voice_enabled;
        let font_sizes = ui_state.font_sizes.clone();
        let mut app = Self {
            rt,
            out_tx,
            out_rx,
            pending_terminal_tab_events: Vec::new(),
            sessions: Vec::new(),
            session_index: HashMap::new(),
            active: None,
            next_id: 0,
            profiles,
            cfg_path,
            default_shell,
            mux_addr,
            editor: None,
            filter: String::new(),
            sidebar_open: ui_state.sidebar_open.unwrap_or(true),
            palette: None,
            last_cols: 80,
            last_rows: 24,
            confirm_delete: None,
            voice: VoiceUi::new(voice_enabled),
            layout: None,
            zoomed: false,
            history,
            history_path,
            history_ui: HistoryUi::new(),
            typing: LineTracker::default(),
            workspaces,
            workspace_editor: None,
            collapsed_envs: HashSet::new(),
            tmux_ui: TmuxUi::new(),
            selection: None,
            mouse_capture: None,
            pane_geoms: HashMap::new(),
            computer_use_broker,
            computer_use_rx,
            computer_use_grants: computer_use::Grants::default(),
            computer_use_bridge: None,
            computer_use_captures: HashMap::new(),
            pending_computer_use_capture: None,
            suppress_ai_dialog_for_capture_frame: false,
            shortcuts_open: false,
            settings: stored.settings,
            updater: UpdaterUi::default(),
            applied_theme: initial_theme,
            tunnels: stored.tunnels,
            tunnel_stops: HashMap::new(),
            font_sizes,
            tools: ToolsUi::default(),
            explorer: ExplorerUi::new(ui_state.explorer_roots.clone()),
            notice: None,
            last_tab_scroll_active: None,
            last_activity: Instant::now(),
            sidebar_width: ui_state.sidebar_width.unwrap_or(252.0).clamp(200.0, 460.0),
            log_path,
            pending_attention_notices: Vec::new(),
            clipboard_tx,
            clipboard_rx,
        };
        app.voice.open = app.settings.voice_enabled && ui_state.voice_open.unwrap_or(false);
        app.tools.ai_history = ai::load_history(&config::state_path(&app.cfg_path, "ai.json"));
        app.tools.monitor_histories =
            monitor::load_histories(&config::state_path(&app.cfg_path, "monitor.json"));
        let approvals_path = config::state_path(&app.cfg_path, "approvals.json");
        if let Some(store) = crate::fsutil::read_with_backup(&approvals_path, |text| {
            serde_json::from_str::<ApprovalStore>(text).map_err(|e| e.to_string())
        }) {
            app.tools.next_approval_id = store.next_id.max(1);
            app.tools.approvals = store.pending;
            app.tools.approvals_history = store.history;
        }
        for spec in specs {
            let SessionSpec { id, name, kind } = spec;
            let profile_idx = match &kind {
                SessionKind::Direct(p) => app.profiles.iter().position(|x| x.name == p.name),
                SessionKind::Mux => None,
            };
            app.push_session(id, name, kind, profile_idx);
            if app.active.is_none() {
                app.active = Some(id);
            }
        }
        app.layout = app.active.map(PaneLayout::leaf);
        // No CLI sessions: restore the runtime state saved on exit (all open
        // tabs, split layout, focused session, zoom).
        if app.sessions.is_empty() {
            app.restore_state(
                saved_layout.as_ref(),
                &ui_state.tabs,
                ui_state.active.as_ref(),
                ui_state.zoomed,
            );
        }
        app
    }

    /// Focus a session: if it is already displayed in a pane, focus that pane;
    /// otherwise show it in the focused pane (replacing the session there while
    /// keeping the replaced session alive as a background tab).
    fn focus_session(&mut self, id: usize) {
        let Some(idx) = self.session_pos(id) else {
            return;
        };
        self.sessions[idx].attention.on_focus();
        self.last_activity = Instant::now();
        let mut changed = false;
        if let Some(layout) = self.layout.clone() {
            if layout.contains(id) {
                if self.active != Some(id) {
                    self.active = Some(id);
                    changed = true;
                }
            } else {
                let target = self
                    .active
                    .filter(|a| layout.contains(*a))
                    .or_else(|| layout.ids().first().copied());
                self.layout = Some(match target {
                    Some(t) => layout.replace_leaf(t, id),
                    None => PaneLayout::leaf(id),
                });
                self.active = Some(id);
                changed = true;
            }
        } else {
            self.layout = Some(PaneLayout::leaf(id));
            self.active = Some(id);
            changed = true;
        }
        if changed {
            self.persist_quiet();
        }
    }

    fn clear_attention(&mut self, id: usize) {
        if let Some(idx) = self.session_pos(id) {
            self.sessions[idx].attention.acknowledge();
        }
    }

    /// Mute notifications for this session until the user submits new input.
    fn snooze_attention(&mut self, id: usize) {
        if let Some(idx) = self.session_pos(id) {
            self.sessions[idx].attention.snooze();
        }
    }

    /// Deliver queued attention transitions to optional OS cues (beep, toast,
    /// spoken summary). The badge itself is already visible in the UI.
    fn flush_attention_notices(&mut self) {
        let notices = std::mem::take(&mut self.pending_attention_notices);
        if notices.is_empty() {
            return;
        }
        let cfg = self.settings.attention.clone();
        for n in notices {
            if n.kind.is_urgent() {
                if !cfg.notify_input {
                    continue;
                }
                if cfg.beep_input {
                    system_beep(880, 140);
                }
                if cfg.toast_input {
                    system_toast(
                        &format!("deckterm — {}", n.name),
                        &format!("{}: {}", n.kind.label(), n.reason),
                    );
                }
                if cfg.speak_input && self.settings.voice_enabled {
                    let voice = self.voice.selected_voice.clone();
                    self.voice.tts.speak(
                        format!("{}: {}. {}", n.kind.label(), n.name, n.reason),
                        true,
                        &voice,
                        self.voice.rate,
                    );
                }
            } else if n.kind == AttentionKind::Finished && cfg.notify_finished {
                if cfg.beep_finished {
                    system_beep(660, 110);
                }
                if cfg.toast_finished {
                    system_toast(
                        &format!("deckterm — {}", n.name),
                        &format!("Finished: {}", n.reason),
                    );
                }
            }
        }
    }

    /// Evaluate smart, evidence-based attention for background sessions.
    /// Strong signals (OSC 133 exit, notifications, bell) are processed when
    /// output arrives; this pass evaluates the screen only after a quiet
    /// debounce and only when a new output version has arrived. Focused
    /// sessions are never badged.
    fn update_attention(&mut self) -> bool {
        let now = Instant::now();
        let active = self.active;
        let cfg = &self.settings.attention;
        let mut changed = false;
        let mut notices: Vec<AttentionNotice> = Vec::new();
        for s in &mut self.sessions {
            if Some(s.id) == active {
                if s.attention.has_attention() {
                    s.attention.on_focus();
                    changed = true;
                }
                continue;
            }
            if s.closed || s.attention.snoozed() || !cfg.enabled {
                continue;
            }
            let Some(last) = s.attention.last_output() else {
                continue;
            };
            if s.attention_scanned_version == s.output_version {
                continue;
            }
            if s.attention_recheck_at.is_some_and(|at| now < at) {
                continue;
            }
            let quiet = now.saturating_duration_since(last);
            let scan_delay = Duration::from_millis(cfg.debounce_ms.min(cfg.quiet_ms).max(50));
            if quiet < scan_delay {
                continue;
            }
            let snap = attention::snapshot_screen(s.parser.screen_mut());
            let outcome = s.attention.on_screen(now, cfg, &snap);
            if let Some(sig) = outcome.fired {
                notices.push(AttentionNotice {
                    name: s.name.clone(),
                    kind: sig.kind,
                    reason: sig.reason,
                });
                changed = true;
            }
            if outcome.pending {
                let quiet_window = Duration::from_millis(cfg.quiet_ms.max(100));
                let wait = if quiet < quiet_window {
                    quiet_window - quiet + Duration::from_millis(5)
                } else {
                    Duration::from_millis(50)
                };
                s.attention_recheck_at = Some(now + wait);
            } else {
                s.attention_scanned_version = s.output_version;
                s.attention_recheck_at = None;
            }
        }
        if !notices.is_empty() {
            self.pending_attention_notices.extend(notices);
        }
        changed
    }

    /// Split the focused pane and open a new local shell in the new half.
    fn split_focused(&mut self, dir: SplitDir) {
        let Some(layout) = self.layout.clone() else {
            return;
        };
        let focused = self
            .active
            .filter(|a| layout.contains(*a))
            .or_else(|| layout.ids().first().copied());
        let Some(target) = focused else {
            return;
        };
        let id = self.next_id;
        let name = format!("local{id}");
        let profile = self.local_profile(name.clone());
        let kind = if self.mux_addr.is_some() {
            SessionKind::Mux
        } else {
            SessionKind::Direct(profile)
        };
        self.push_session(id, name, kind, None);
        self.layout = Some(layout.split_leaf(target, id, dir));
        self.active = Some(id);
        self.zoomed = false;
        self.persist_quiet();
    }

    /// Resolve a saved session name to something spawnable: a profile, a
    /// tmux-attached SSH session (`"<profile>:<tmux name>"`), or a local shell
    /// (`"local"` / `"local<N>"`).
    fn resolve_saved_session(
        &mut self,
        target: &SessionTarget,
    ) -> Result<(SessionTarget, SessionKind, Option<usize>), String> {
        match target {
            SessionTarget::Tmux(tmux_target) => {
                let idx = self
                    .profiles
                    .iter()
                    .position(|p| p.name == tmux_target.ssh_profile && !p.local)
                    .ok_or_else(|| {
                        format!("SSH profile '{}' not found", tmux_target.ssh_profile)
                    })?;
                let profile = self.profiles[idx].clone();
                let attached = tmux::attach_profile(&profile, &tmux_target.session_name)?;
                Ok((target.clone(), SessionKind::Direct(attached), Some(idx)))
            }
            SessionTarget::Profile(name) => {
                if let Some(idx) = self.profiles.iter().position(|p| p.name == *name) {
                    let profile = self.profiles[idx].clone();
                    return Ok((
                        SessionTarget::Profile(profile.name.clone()),
                        SessionKind::Direct(profile),
                        Some(idx),
                    ));
                }
                // Older saved tabs encoded tmux targets as "profile:session".
                // Parse from the final separator so profile names may contain colons.
                if let Some((profile_name, tmux_name)) = name.rsplit_once(':') {
                    if let Some(idx) = self
                        .profiles
                        .iter()
                        .position(|p| p.name == profile_name && !p.local)
                    {
                        let profile = self.profiles[idx].clone();
                        let attached = tmux::attach_profile(&profile, tmux_name)?;
                        return Ok((
                            SessionTarget::tmux(profile.name.clone(), tmux_name),
                            SessionKind::Direct(attached),
                            Some(idx),
                        ));
                    }
                }
                // Local shell sessions are named "local" / "local<id>".
                let is_local = name == "local"
                    || name
                        .strip_prefix("local")
                        .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()));
                if is_local {
                    if let Some(n) = name
                        .strip_prefix("local")
                        .and_then(|s| s.parse::<usize>().ok())
                    {
                        self.next_id = self.next_id.max(n + 1);
                    }
                    let profile = self.local_profile(name.clone());
                    let kind = if self.mux_addr.is_some() {
                        SessionKind::Mux
                    } else {
                        SessionKind::Direct(profile)
                    };
                    return Ok((SessionTarget::Profile(name.clone()), kind, None));
                }
                Err(format!("Saved profile or tmux target '{name}' not found"))
            }
        }
    }

    fn open_target(&mut self, requested: &SessionTarget) -> Result<usize, String> {
        let (target, kind, profile_idx) = self.resolve_saved_session(requested)?;
        if let Some(id) = self
            .sessions
            .iter()
            .find(|s| s.target == target && !s.closed)
            .map(|s| s.id)
        {
            return Ok(id);
        }
        let id = self.next_id;
        let name = target.display_name();
        self.push_session_target(id, name, kind, profile_idx, target);
        Ok(id)
    }

    /// Recreate all saved sessions (tabs + layout leaves) and apply the saved
    /// layout tree, focused session, and zoom state.
    fn restore_state(
        &mut self,
        saved: Option<&SavedLayout>,
        tabs: &[SessionTarget],
        active: Option<&SessionTarget>,
        zoomed: bool,
    ) {
        let mut requested_targets = Vec::new();
        for target in tabs {
            if !requested_targets.contains(target) {
                requested_targets.push(target.clone());
            }
        }
        if let Some(saved) = saved {
            for target in saved.targets() {
                if !requested_targets.contains(&target) {
                    requested_targets.push(target);
                }
            }
        }

        let mut by_target: HashMap<SessionTarget, usize> = HashMap::new();
        let mut spawned = Vec::new();
        for requested in requested_targets {
            let Ok((target, kind, profile_idx)) = self.resolve_saved_session(&requested) else {
                continue;
            };
            if let Some(id) = by_target.get(&target).copied().or_else(|| {
                self.sessions
                    .iter()
                    .find(|s| s.target == target && !s.closed)
                    .map(|s| s.id)
            }) {
                by_target.insert(requested, id);
                by_target.insert(target, id);
                continue;
            }
            let id = self.next_id;
            let name = target.display_name();
            self.push_session_target(id, name, kind, profile_idx, target.clone());
            by_target.insert(requested, id);
            by_target.insert(target, id);
            spawned.push(id);
        }

        let active_id = active.and_then(|target| by_target.get(target).copied());
        let mut layout = saved.and_then(|saved| {
            PaneLayout::from_saved(saved, |target| by_target.get(target).copied())
        });
        if let Some(aid) = active_id {
            layout = match layout {
                Some(l) if l.contains(aid) => Some(l),
                Some(l) => match l.ids().first().copied() {
                    Some(first) => Some(l.replace_leaf(first, aid)),
                    None => Some(PaneLayout::leaf(aid)),
                },
                None => Some(PaneLayout::leaf(aid)),
            };
        }
        if layout.is_none() {
            let fallback = active_id
                .or_else(|| spawned.first().copied())
                .or_else(|| self.sessions.first().map(|s| s.id));
            if let Some(id) = fallback {
                layout = Some(PaneLayout::leaf(id));
            }
        }
        match layout {
            Some(l) => {
                let ids = l.ids();
                self.active = active_id
                    .filter(|id| ids.contains(id))
                    .or_else(|| ids.first().copied())
                    .or_else(|| self.sessions.first().map(|s| s.id));
                self.zoomed = zoomed && ids.len() > 1 && self.active.is_some();
                self.layout = Some(l);
            }
            None => {
                if self.active.is_none() {
                    self.active = self.sessions.first().map(|s| s.id);
                    self.layout = self.active.map(PaneLayout::leaf);
                }
            }
        }
    }

    /// Reload the saved runtime state + layout from config and restore it
    /// (Ctrl+Shift+R). Existing sessions are reused by name.
    fn restore_workspace(&mut self) {
        let cfg = Config::load(&self.cfg_path).unwrap_or_default();
        self.restore_state(
            cfg.layout.as_ref(),
            &cfg.ui.tabs,
            cfg.ui.active.as_ref(),
            cfg.ui.zoomed,
        );
        self.persist_quiet();
    }

    fn persist_quiet(&mut self) {
        let _ = self.persist_profiles();
    }

    fn push_session(
        &mut self,
        id: usize,
        name: String,
        kind: SessionKind,
        profile_idx: Option<usize>,
    ) -> usize {
        let target = SessionTarget::Profile(name.clone());
        self.push_session_target(id, name, kind, profile_idx, target)
    }

    fn push_session_target(
        &mut self,
        id: usize,
        name: String,
        kind: SessionKind,
        profile_idx: Option<usize>,
        target: SessionTarget,
    ) -> usize {
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (resize_tx, resize_rx) = mpsc::unbounded_channel();
        let (close_tx, close_rx) = mpsc::unbounded_channel();
        let font_size = self
            .font_sizes
            .get(&name)
            .copied()
            .unwrap_or(self.settings.font_size);
        let parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            AppSettings::clamped_scrollback(self.settings.scrollback_lines),
            term::QueryResponder::with_clipboard(in_tx.clone(), self.clipboard_tx.clone()),
        );
        let detail = match &kind {
            SessionKind::Direct(p) => shell_label(p),
            SessionKind::Mux => "Mux session".to_string(),
        };
        match kind {
            SessionKind::Direct(p) => {
                if p.local {
                    let mut env: Vec<(String, String)> = self
                        .settings
                        .env
                        .iter()
                        .filter(|e| !e.name.trim().is_empty())
                        .map(|e| (e.name.trim().to_string(), e.value.clone()))
                        .collect();
                    for (k, v) in &p.env {
                        if !k.trim().is_empty() {
                            env.retain(|(ek, _)| ek != k);
                            env.push((k.clone(), v.clone()));
                        }
                    }
                    self.rt.spawn(pty::run_with_env(
                        id,
                        p.shell.clone(),
                        env,
                        p.start_directory().map(str::to_string),
                        self.out_tx.clone(),
                        in_rx,
                        resize_rx,
                    ));
                } else {
                    self.rt
                        .spawn(ssh::run(p, id, self.out_tx.clone(), in_rx, resize_rx));
                }
            }
            SessionKind::Mux => {
                let addr = self.mux_addr.clone().unwrap_or_default();
                self.rt.spawn(mux::proxy_run(
                    id,
                    addr,
                    self.out_tx.clone(),
                    in_rx,
                    resize_rx,
                    close_rx,
                ));
            }
        }
        self.next_id = self.next_id.max(id + 1);
        let session_pos = self.sessions.len();
        self.session_index.insert(id, session_pos);
        self.sessions.push(GuiSession {
            id,
            name,
            target,
            status: "starting".into(),
            detail,
            parser,
            in_tx,
            resize_tx,
            close_tx,
            closed: false,
            scroll: 0,
            profile_idx,
            last_output: Instant::now(),
            spoken_seen: HashSet::new(),
            voice_primed: false,
            output_text: String::new(),
            output_version: 0,
            voice_output_at: None,
            osc: OscScanner::new(),
            shell_state: ShellState::default(),
            font_size,
            keypad_app: false,
            keypad_pending_esc: false,
            attention: AttentionDetector::new(),
            attention_scanned_version: 0,
            attention_recheck_at: None,
        });
        id
    }

    fn local_profile(&self, name: String) -> Profile {
        Profile {
            name,
            host: "local".into(),
            user: std::env::var("USERNAME").unwrap_or_else(|_| "local".into()),
            port: 22,
            key: None,
            password: None,
            command: None,
            shell: self.default_shell.clone(),
            local: true,
            env: Default::default(),
            environment: None,
            start_dir: None,
        }
    }

    /// Distinct environment labels already used by saved sessions, in
    /// first-seen order (editor suggestions + sidebar grouping).
    fn known_environments(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in &self.profiles {
            if let Some(e) = p.environment_label() {
                if !out.iter().any(|x| x.eq_ignore_ascii_case(e)) {
                    out.push(e.to_string());
                }
            }
        }
        out
    }

    /// Open (or focus) the session for saved profile `idx`.
    fn open_profile(&mut self, idx: usize) {
        let Some(p) = self.profiles.get(idx).cloned() else {
            return;
        };
        if let Some(s) = self
            .sessions
            .iter()
            .find(|s| s.profile_idx == Some(idx) && !s.closed)
        {
            let sid = s.id;
            self.focus_session(sid);
            return;
        }
        let id = self.next_id;
        self.push_session(id, p.name.clone(), SessionKind::Direct(p), Some(idx));
        self.focus_session(id);
    }

    /// Open a fresh local shell tab.
    fn new_local(&mut self) {
        let id = self.next_id;
        let name = format!("local{id}");
        let profile = self.local_profile(name.clone());
        let kind = if self.mux_addr.is_some() {
            SessionKind::Mux
        } else {
            SessionKind::Direct(profile)
        };
        self.push_session(id, name, kind, None);
        self.focus_session(id);
    }

    /// Rearrange visible panes into a common developer layout, reusing current
    /// sessions and opening local shells when more panes are needed.
    fn apply_layout_preset(&mut self, preset: LayoutPreset) {
        let need = preset.panes();
        let mut ids: Vec<usize> = self.layout.as_ref().map(|l| l.ids()).unwrap_or_default();
        for s in &self.sessions {
            if ids.len() >= need {
                break;
            }
            if !ids.contains(&s.id) {
                ids.push(s.id);
            }
        }
        while ids.len() < need {
            let id = self.next_id;
            let name = format!("local{id}");
            let profile = self.local_profile(name.clone());
            let kind = if self.mux_addr.is_some() {
                SessionKind::Mux
            } else {
                SessionKind::Direct(profile)
            };
            self.push_session(id, name, kind, None);
            ids.push(id);
        }
        if ids.is_empty() {
            return;
        }
        ids.truncate(need);
        self.layout = Some(preset.build(&ids));
        if !self.active.is_some_and(|a| ids.contains(&a)) {
            self.active = ids.first().copied();
        }
        self.zoomed = false;
        self.selection = None;
        self.persist_quiet();
    }

    /// Manually restart an SSH session with the same profile (fresh connection
    /// / tmux attach). Used by the pane toolbar reconnect button.
    fn reconnect_session(&mut self, id: usize) {
        let Some(idx) = self.sessions.iter().position(|s| s.id == id) else {
            return;
        };
        let Some(pi) = self.sessions[idx].profile_idx else {
            return;
        };
        let Some(profile) = self.profiles.get(pi).cloned() else {
            return;
        };
        if profile.local {
            return;
        }
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (resize_tx, resize_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = mpsc::unbounded_channel();
        let parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            AppSettings::clamped_scrollback(self.settings.scrollback_lines),
            term::QueryResponder::with_clipboard(in_tx.clone(), self.clipboard_tx.clone()),
        );
        self.rt
            .spawn(ssh::run(profile, id, self.out_tx.clone(), in_rx, resize_rx));
        if let Some(s) = self.sessions.get_mut(idx) {
            s.in_tx = in_tx;
            s.resize_tx = resize_tx;
            s.close_tx = close_tx;
            s.parser = parser;
            s.status = "connecting".into();
            s.closed = false;
            s.scroll = 0;
            s.output_text.clear();
            s.output_version = s.output_version.wrapping_add(1);
            s.osc = OscScanner::default();
            s.shell_state = ShellState::default();
            s.voice_primed = false;
            s.voice_output_at = None;
            s.spoken_seen.clear();
            s.attention.reset();
            s.attention_scanned_version = 0;
            s.attention_recheck_at = None;
            s.last_output = Instant::now();
        }
        self.notice = Some((
            format!("Reconnecting {}", self.sessions[idx].name),
            Instant::now(),
        ));
    }

    fn session_pos(&self, id: usize) -> Option<usize> {
        self.session_index.get(&id).copied()
    }

    fn rebuild_session_index(&mut self) {
        self.session_index.clear();
        self.session_index.reserve(self.sessions.len());
        for (i, s) in self.sessions.iter().enumerate() {
            self.session_index.insert(s.id, i);
        }
    }

    /// Whether `id` is currently drawn in one of the visible panes (respecting
    /// zoom). Background tab output should not force immediate full repaints.
    fn is_session_visible(&self, id: usize) -> bool {
        let Some(layout) = &self.layout else {
            return false;
        };
        layout.contains(id) && (!self.zoomed || self.active == Some(id))
    }

    fn close_session(&mut self, id: usize) {
        self.revoke_computer_use(id);
        if let Some(idx) = self.session_pos(id) {
            let _ = self.sessions[idx].close_tx.send(());
        }
        self.session_index.remove(&id);
        if self.selection.is_some_and(|sel| sel.session == id) {
            self.selection = None;
        }
        self.pane_geoms.remove(&id);
        self.sessions.retain(|s| s.id != id);
        self.rebuild_session_index();
        if let Some(layout) = &self.layout {
            if layout.contains(id) {
                self.layout = layout.remove_leaf(id);
            }
        }
        if self.layout.is_none() {
            if let Some(first) = self.sessions.first().map(|s| s.id) {
                self.layout = Some(PaneLayout::leaf(first));
            }
        }
        let layout_ids = self.layout.as_ref().map(|l| l.ids()).unwrap_or_default();
        if self.sessions.is_empty() {
            self.active = None;
            self.layout = None;
            self.zoomed = false;
        } else if self
            .active
            .map(|a| !layout_ids.contains(&a))
            .unwrap_or(true)
        {
            self.active = layout_ids
                .first()
                .copied()
                .or_else(|| self.sessions.first().map(|s| s.id));
        }
        self.persist_quiet();
    }

    fn delete_profile(&mut self, idx: usize) {
        if idx >= self.profiles.len() {
            return;
        }
        self.profiles.remove(idx);
        for s in &mut self.sessions {
            match s.profile_idx {
                Some(pi) if pi == idx => s.profile_idx = None,
                Some(pi) if pi > idx => s.profile_idx = Some(pi - 1),
                _ => {}
            }
        }
        let _ = self.persist_profiles();
    }

    /// Start the background update check + download/stage worker. The staged
    /// build is installed and the app relaunched when it exits.
    fn start_update_check(&mut self, ctx: &egui::Context) {
        if self.updater.rx.is_some() || self.updater.staged.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.updater.rx = Some(rx);
        self.updater.state = UpdateState::Checking;
        let cfg_path = self.cfg_path.clone();
        std::thread::spawn(move || {
            let mut progress = |ev: update::UpdateEvent| {
                let _ = tx.send(ev);
            };
            if let Err(e) =
                update::check_and_stage_latest(&cfg_path, env!("CARGO_PKG_VERSION"), &mut progress)
            {
                let _ = tx.send(update::UpdateEvent::Failed(e));
            }
        });
        ctx.request_repaint();
    }

    fn poll_update(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.updater.rx.take() else {
            return;
        };
        let mut keep = false;
        loop {
            match rx.try_recv() {
                Ok(ev) => match ev {
                    update::UpdateEvent::Checking => {
                        self.updater.state = UpdateState::Checking;
                    }
                    update::UpdateEvent::UpToDate { version } => {
                        self.updater.state = UpdateState::UpToDate(version);
                    }
                    update::UpdateEvent::Downloading {
                        version,
                        downloaded,
                        total,
                    } => {
                        self.updater.state = UpdateState::Downloading {
                            version,
                            downloaded,
                            total,
                        };
                    }
                    update::UpdateEvent::Ready(staged) => {
                        let version = staged.version.clone();
                        self.updater.state = UpdateState::Ready(version.clone());
                        self.updater.staged = Some(staged);
                        self.notice = Some((
                            format!("deckterm v{version} downloaded — installs on exit"),
                            Instant::now(),
                        ));
                    }
                    update::UpdateEvent::Failed(e) => {
                        self.updater.state = UpdateState::Failed(e);
                    }
                },
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    keep = true;
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if matches!(
                        self.updater.state,
                        UpdateState::Checking | UpdateState::Downloading { .. }
                    ) {
                        self.updater.state =
                            UpdateState::Failed("Update check ended unexpectedly".into());
                    }
                    break;
                }
            }
        }
        if keep {
            self.updater.rx = Some(rx);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// Called on exit: swap in the staged executable and relaunch the new
    /// version through a detached helper process.
    fn install_staged_update(&mut self) {
        let Some(staged) = self.updater.staged.take() else {
            return;
        };
        let default_cfg = Config::default_path();
        let cfg_override = (self.cfg_path != default_cfg).then_some(self.cfg_path.as_path());
        if let Err(e) = staged.install_on_exit(cfg_override) {
            self.log_error(&format!("update install failed: {e}"));
        }
    }

    /// Persist a validated Settings draft. Existing per-pane font overrides are
    /// preserved; sessions without an override move to the new default size.
    fn apply_settings_draft(&mut self, draft: AppSettings) -> Result<(), String> {
        let old = self.settings.clone();
        self.settings = draft;
        if let Err(e) = self.persist_profiles() {
            self.settings = old;
            return Err(e);
        }
        for s in &mut self.sessions {
            if !self.font_sizes.contains_key(&s.name) {
                s.font_size = self.settings.font_size;
            }
        }
        Ok(())
    }

    /// Keep the Voice panel state in sync with the saved `voice_enabled`
    /// setting after Settings are applied or reloaded.
    fn sync_voice_enabled(&mut self) {
        let enabled = self.settings.voice_enabled;
        self.voice.set_enabled(enabled);
        self.persist_quiet();
    }

    /// Cancel Settings, discarding the live theme/font preview and reloading the
    /// saved values.
    fn cancel_settings_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.settings_open {
            return;
        }
        self.tools.settings_open = false;
        self.tools.settings_error = None;
        self.tools.settings_draft = self.settings.clone();
        configure_style(ctx, self.settings.theme);
        self.applied_theme = self.settings.theme;
        ctx.request_repaint();
    }

    fn persist_profiles(&mut self) -> Result<(), String> {
        let layout = self.layout.as_ref().map(|l| {
            let targets: HashMap<usize, SessionTarget> = self
                .sessions
                .iter()
                .map(|s| (s.id, s.target.clone()))
                .collect();
            l.to_saved(&targets)
        });
        let tabs: Vec<SessionTarget> = self.sessions.iter().map(|s| s.target.clone()).collect();
        let active = self
            .active
            .and_then(|id| self.sessions.iter().find(|s| s.id == id))
            .map(|s| s.target.clone());
        let ui = UiState {
            sidebar_open: Some(self.sidebar_open),
            voice_open: Some(self.voice.open),
            tabs,
            active,
            zoomed: self.zoomed,
            font_sizes: self.font_sizes.clone(),
            sidebar_width: Some(self.sidebar_width),
            explorer_roots: self.explorer.roots.clone(),
        };
        let cfg = Config {
            version: config::CONFIG_VERSION,
            ui,
            profiles: self.profiles.clone(),
            layout,
            workspaces: self.workspaces.clone(),
            settings: self.settings.clone(),
            tunnels: self.tunnels.clone(),
        };
        cfg.save(&self.cfg_path).map_err(|e| {
            let msg = format!("{e:#}");
            self.log_error(&format!("saving config: {msg}"));
            msg
        })
    }

    // ---- command history ---------------------------------------------------

    fn record_history(&mut self, command: String, session: &str) {
        self.history.record(&command, session, history::now_unix());
        let _ = self.history.save(&self.history_path);
    }

    // ---- workspaces (projects) ---------------------------------------------

    /// Open every session of workspace `idx` as one balanced split layout.
    /// Existing sessions are reused; missing profiles are spawned.
    fn open_workspace(&mut self, idx: usize) {
        let Some(ws) = self.workspaces.get(idx).cloned() else {
            return;
        };
        let mut ids = Vec::new();
        let mut errors = Vec::new();
        for target in &ws.sessions {
            match self.open_target(target) {
                Ok(id) if !ids.contains(&id) => ids.push(id),
                Ok(_) => {}
                Err(error) => errors.push(format!("{}: {error}", target.display_name())),
            }
        }
        if !errors.is_empty() {
            self.notice = Some((
                format!("Workspace '{}': {}", ws.name, errors.join(" · ")),
                Instant::now(),
            ));
        }
        if ids.is_empty() {
            return;
        }
        if let Some(layout) = workspace::layout_from_ids(&ids) {
            self.layout = Some(layout);
            self.active = Some(ids[0]);
            self.zoomed = false;
            self.persist_quiet();
        } else {
            let first = ids[0];
            self.focus_session(first);
        }
    }

    /// Validate and apply the workspace editor contents to `workspaces`.
    fn apply_workspace_editor(&mut self) -> Result<usize, String> {
        let ed = self
            .workspace_editor
            .as_ref()
            .ok_or_else(|| "no workspace editor".to_string())?;
        let name = ed.name.trim().to_string();
        if name.is_empty() {
            return Err("workspace name is required".into());
        }
        let mut sessions = Vec::new();
        for target in &ed.members {
            if !sessions.contains(target) {
                sessions.push(target.clone());
            }
        }
        let idx = match ed.idx {
            Some(i) if i < self.workspaces.len() => {
                self.workspaces[i] = Workspace {
                    name,
                    sessions: sessions.clone(),
                };
                i
            }
            _ => {
                self.workspaces.push(Workspace { name, sessions });
                self.workspaces.len() - 1
            }
        };
        self.persist_profiles()?;
        Ok(idx)
    }

    // ---- remote tmux manager ------------------------------------------------

    fn open_tmux_dialog(&mut self) {
        self.tmux_ui.mode = TmuxUiMode::Manage;
        self.tmux_ui.selected_targets.clear();
        let Some(first_ssh) = self.profiles.iter().position(|p| !p.local) else {
            self.tmux_ui.open = true;
            self.tmux_ui.profile_idx = None;
            self.tmux_ui.sessions.clear();
            self.tmux_ui.loading = false;
            self.tmux_ui.error =
                Some("No SSH profile configured. Add a saved SSH session first.".into());
            return;
        };
        let idx = self
            .tmux_ui
            .profile_idx
            .filter(|i| *i < self.profiles.len() && !self.profiles[*i].local)
            .unwrap_or(first_ssh);
        self.tmux_ui.mode = TmuxUiMode::Manage;
        self.tmux_ui.open = true;
        self.tmux_ui.profile_idx = Some(idx);
        self.tmux_ui.sessions.clear();
        self.refresh_tmux();
    }

    fn open_workspace_tmux_picker(&mut self) {
        self.tmux_ui.mode = TmuxUiMode::WorkspacePicker;
        self.tmux_ui.selected_targets.clear();
        let Some(first_ssh) = self.profiles.iter().position(|p| !p.local) else {
            self.tmux_ui.open = true;
            self.tmux_ui.profile_idx = None;
            self.tmux_ui.sessions.clear();
            self.tmux_ui.loading = false;
            self.tmux_ui.error =
                Some("No SSH profile configured. Add a saved SSH session first.".into());
            return;
        };
        let idx = self
            .tmux_ui
            .profile_idx
            .filter(|i| *i < self.profiles.len() && !self.profiles[*i].local)
            .unwrap_or(first_ssh);
        self.tmux_ui.open = true;
        self.tmux_ui.profile_idx = Some(idx);
        self.tmux_ui.sessions.clear();
        self.refresh_tmux();
    }

    fn refresh_tmux(&mut self) {
        let Some(profile) = self
            .tmux_ui
            .profile_idx
            .and_then(|i| self.profiles.get(i))
            .filter(|p| !p.local)
            .cloned()
        else {
            self.tmux_ui.error = Some("Select an SSH profile".into());
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        self.rt.spawn(async move {
            let _ = tx.send(tmux::list(&profile).await);
        });
        self.tmux_ui.rx = Some(rx);
        self.tmux_ui.loading = true;
        self.tmux_ui.error = None;
    }

    fn tmux_create(&mut self, name: String) {
        let Some(profile) = self
            .tmux_ui
            .profile_idx
            .and_then(|i| self.profiles.get(i))
            .cloned()
        else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        self.rt.spawn(async move {
            let res = match tmux::create(&profile, &name).await {
                Ok(()) => tmux::list(&profile).await,
                Err(e) => Err(e),
            };
            let _ = tx.send(res);
        });
        self.tmux_ui.rx = Some(rx);
        self.tmux_ui.loading = true;
        self.tmux_ui.error = None;
    }

    fn tmux_kill(&mut self, name: String) {
        let Some(profile) = self
            .tmux_ui
            .profile_idx
            .and_then(|i| self.profiles.get(i))
            .cloned()
        else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        self.rt.spawn(async move {
            let res = match tmux::kill(&profile, &name).await {
                Ok(()) => tmux::list(&profile).await,
                Err(e) => Err(e),
            };
            let _ = tx.send(res);
        });
        self.tmux_ui.rx = Some(rx);
        self.tmux_ui.loading = true;
        self.tmux_ui.error = None;
    }

    /// Attach to a remote tmux session by opening an SSH session whose command
    /// is `tmux new-session -A -s <name>` (creating it if needed).
    fn tmux_attach(&mut self, name: &str) {
        let Some(pi) = self.tmux_ui.profile_idx else {
            return;
        };
        let Some(profile) = self.profiles.get(pi) else {
            return;
        };
        let target = SessionTarget::tmux(profile.name.clone(), name);
        match self.open_target(&target) {
            Ok(id) => {
                self.focus_session(id);
                self.tmux_ui.open = false;
            }
            Err(error) => self.tmux_ui.error = Some(error),
        }
    }

    fn poll_tmux(&mut self) {
        let Some(rx) = &self.tmux_ui.rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(list)) => {
                self.tmux_ui.sessions = list;
                self.tmux_ui.loading = false;
                self.tmux_ui.rx = None;
            }
            Ok(Err(e)) => {
                self.tmux_ui.error = Some(e);
                self.tmux_ui.loading = false;
                self.tmux_ui.rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.tmux_ui.loading = false;
                self.tmux_ui.rx = None;
            }
        }
    }

    fn commit_editor(&mut self) -> Result<usize, String> {
        let ed = self
            .editor
            .as_ref()
            .ok_or_else(|| "no editor".to_string())?;
        let prof = ed.to_profile()?;
        let idx = match ed.idx {
            Some(i) if i < self.profiles.len() => {
                self.profiles[i] = prof;
                i
            }
            _ => {
                self.profiles.push(prof);
                self.profiles.len() - 1
            }
        };
        self.persist_profiles()?;
        Ok(idx)
    }

    fn apply_editor_action(&mut self, action: EditorAction) {
        match action {
            EditorAction::Cancel => self.editor = None,
            EditorAction::Delete => {
                if let Some(idx) = self.editor.as_ref().and_then(|e| e.idx) {
                    self.confirm_delete = Some(idx);
                }
                self.editor = None;
            }
            EditorAction::Save => match self.commit_editor() {
                Ok(_) => self.editor = None,
                Err(e) => {
                    if let Some(ed) = self.editor.as_mut() {
                        ed.error = Some(e);
                    }
                }
            },
            EditorAction::SaveOpen => match self.commit_editor() {
                Ok(idx) => {
                    self.editor = None;
                    self.open_profile(idx);
                }
                Err(e) => {
                    if let Some(ed) = self.editor.as_mut() {
                        ed.error = Some(e);
                    }
                }
            },
        }
    }

    // ---- update / panels ---------------------------------------------------

    fn drain_messages(&mut self) -> bool {
        // Visible output and status changes repaint immediately. Background
        // output is drained during polling; if a burst exceeds this frame's
        // work budget, an immediate follow-up frame continues the backlog.
        let mut needs_repaint = false;
        let mut errors: Vec<String> = Vec::new();
        let mut notices: Vec<AttentionNotice> = Vec::new();
        let mut closed_sessions = Vec::new();
        let attention_enabled = self.settings.attention.enabled;
        let min_command_ms = self.settings.attention.min_command_ms;
        let drain_started = Instant::now();
        let mut output_messages = 0;
        loop {
            if output_messages > 0
                && (output_messages >= MAX_OUTPUT_MESSAGES_PER_FRAME
                    || drain_started.elapsed() >= OUTPUT_DRAIN_BUDGET)
            {
                // Leave unread messages in the channel in order. The next UI
                // frame continues draining without dropping or reordering data.
                needs_repaint = true;
                break;
            }
            let Ok((id, msg)) = self.out_rx.try_recv() else {
                break;
            };
            if matches!(&msg, SessionMsg::Output(_)) {
                output_messages += 1;
            }
            let visible = self.is_session_visible(id);
            let focused = self.active == Some(id);
            let Some(idx) = self.session_pos(id) else {
                continue;
            };
            let s = &mut self.sessions[idx];
            match msg {
                SessionMsg::Output(bytes) => {
                    // Track DEC application keypad mode (ESC = / ESC >).
                    for &b in &bytes {
                        if s.keypad_pending_esc {
                            if b == b'=' {
                                s.keypad_app = true;
                            } else if b == b'>' {
                                s.keypad_app = false;
                            }
                            s.keypad_pending_esc = false;
                        } else if b == 0x1b {
                            s.keypad_pending_esc = true;
                        }
                    }
                    let events = s.osc.feed(&bytes);
                    for ev in &events {
                        s.shell_state.apply(ev);
                    }
                    search::push_terminal_output(&mut s.output_text, &bytes);
                    s.output_version = s.output_version.wrapping_add(1);
                    s.parser.process(&bytes);
                    s.last_output = Instant::now();
                    s.attention_recheck_at = None;
                    if focused && s.attention.has_attention() {
                        s.attention.on_focus();
                        needs_repaint = true;
                    }
                    let now = Instant::now();
                    let fired = if attention_enabled {
                        s.attention.on_output(now, &events, focused, min_command_ms)
                    } else {
                        None
                    };
                    if let Some(sig) = fired {
                        notices.push(AttentionNotice {
                            name: s.name.clone(),
                            kind: sig.kind,
                            reason: sig.reason,
                        });
                        needs_repaint = true;
                    }
                    if visible {
                        self.last_activity = Instant::now();
                        needs_repaint = true;
                    }
                }
                SessionMsg::Status(st) => {
                    if st.starts_with("error") {
                        errors.push(format!("session {id} ({name}): {st}", name = s.name));
                        let sig = AttentionSignal {
                            kind: AttentionKind::Error,
                            source: AttentionSource::Error,
                            reason: st.clone(),
                            strong: true,
                        };
                        if let Some(fired) = s.attention.force(Instant::now(), sig, focused) {
                            notices.push(AttentionNotice {
                                name: s.name.clone(),
                                kind: fired.kind,
                                reason: fired.reason,
                            });
                        }
                    }
                    s.status = st;
                    needs_repaint = true;
                }
                SessionMsg::Closed => {
                    s.closed = true;
                    closed_sessions.push(id);
                    let sig = AttentionSignal {
                        kind: AttentionKind::Finished,
                        source: AttentionSource::Closed,
                        reason: "Terminal closed".into(),
                        strong: true,
                    };
                    if let Some(fired) = s.attention.force(Instant::now(), sig, focused) {
                        notices.push(AttentionNotice {
                            name: s.name.clone(),
                            kind: fired.kind,
                            reason: fired.reason,
                        });
                    }
                    s.attention_recheck_at = None;
                    needs_repaint = true;
                }
            }
        }
        for id in closed_sessions {
            self.revoke_computer_use(id);
        }
        for line in errors {
            self.log_error(&line);
        }
        if !notices.is_empty() {
            self.pending_attention_notices.extend(notices);
            needs_repaint = true;
        }
        needs_repaint
    }

    /// Let Windows/macOS IME compose text for the active terminal when no
    /// dialog or text field owns the keyboard. Without this egui disables IME
    /// (`set_ime_allowed(false)`) and Vietnamese Telex/VNI input never commits.
    fn enable_terminal_ime(&self, ctx: &egui::Context) {
        if self.active.is_none()
            || self.shortcuts_open
            || self.editor.is_some()
            || self.confirm_delete.is_some()
            || self.voice.confirm_send.is_some()
            || self.palette.is_some()
            || self.history_ui.open
            || self.workspace_editor.is_some()
            || self.tmux_ui.open
            || self.tmux_ui.confirm_kill.is_some()
            || self.tools.any_dialog_open()
            || ctx.memory(|m| m.focused().is_some())
        {
            return;
        }
        let rect = self
            .pane_geoms
            .values()
            .next()
            .map(|g| g.rect)
            .unwrap_or_else(|| ctx.screen_rect());
        let cursor = Rect::from_min_size(
            Pos2::new(rect.left() + 2.0, rect.bottom() - 18.0),
            Vec2::new(2.0, 16.0),
        );
        ctx.output_mut(|o| {
            o.ime = Some(egui::output::IMEOutput {
                rect,
                cursor_rect: cursor,
            })
        });
    }

    /// Window-level shortcuts (MobaXterm-style tabs): Ctrl+Tab / Ctrl+Shift+Tab
    /// cycle tabs, Ctrl+1..9 jump to a tab, Ctrl+Shift+T new local tab,
    /// Ctrl+Shift+W close the active tab.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let modal = self.editor.is_some()
            || self.confirm_delete.is_some()
            || self.voice.confirm_send.is_some()
            || self.palette.is_some()
            || self.history_ui.open
            || self.workspace_editor.is_some()
            || self.tmux_ui.open
            || self.tmux_ui.confirm_kill.is_some()
            || self.tools.any_dialog_open();
        if modal {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F1)) {
            self.shortcuts_open = !self.shortcuts_open;
        }
        if self.shortcuts_open || ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        struct Shortcuts {
            next: bool,
            prev: bool,
            new_tab: bool,
            close_tab: bool,
            toggle_side: bool,
            toggle_voice: bool,
            open_palette: bool,
            open_history: bool,
            split_side: bool,
            split_down: bool,
            toggle_explorer: bool,
            restore: bool,
            zoom: bool,
            select: Option<usize>,
        }
        let sc = ctx.input(|i| {
            let ctrl = i.modifiers.ctrl;
            let shift = i.modifiers.shift;
            let alt = i.modifiers.alt;
            let mut select = None;
            if ctrl && !shift {
                for (idx, k) in [
                    egui::Key::Num1,
                    egui::Key::Num2,
                    egui::Key::Num3,
                    egui::Key::Num4,
                    egui::Key::Num5,
                    egui::Key::Num6,
                    egui::Key::Num7,
                    egui::Key::Num8,
                    egui::Key::Num9,
                ]
                .into_iter()
                .enumerate()
                {
                    if i.key_pressed(k) {
                        select = Some(idx);
                        break;
                    }
                }
            }
            Shortcuts {
                next: ctrl && i.key_pressed(egui::Key::Tab) && !shift,
                prev: ctrl && i.key_pressed(egui::Key::Tab) && shift,
                new_tab: ctrl
                    && shift
                    && (i.key_pressed(egui::Key::T) || i.key_pressed(egui::Key::N)),
                close_tab: ctrl && shift && i.key_pressed(egui::Key::W),
                toggle_side: ctrl && !shift && i.key_pressed(egui::Key::B),
                toggle_voice: ctrl && shift && i.key_pressed(egui::Key::U),
                open_palette: ctrl && !shift && i.key_pressed(egui::Key::K),
                open_history: ctrl && shift && i.key_pressed(egui::Key::H),
                split_side: ctrl && shift && i.key_pressed(egui::Key::D),
                split_down: ctrl && shift && i.key_pressed(egui::Key::E),
                toggle_explorer: ctrl && shift && i.key_pressed(egui::Key::O),
                restore: ctrl && shift && i.key_pressed(egui::Key::R),
                zoom: alt && !ctrl && !shift && i.key_pressed(egui::Key::Enter),
                select,
            }
        });
        if sc.open_palette {
            self.palette = Some(PaletteState::open());
        }
        let open_search =
            ctx.input(|i| i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(egui::Key::F));
        if open_search {
            self.open_search_dialog();
        }
        if ctx.input(|i| i.modifiers.ctrl && !i.modifiers.shift && i.key_pressed(egui::Key::Comma))
        {
            self.open_settings_dialog();
        }
        if ctx.input(|i| i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(egui::Key::A)) {
            self.open_ai_dialog();
        }
        if ctx.input(|i| i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(egui::Key::Y)) {
            self.tools.approvals_open = true;
        }
        let font_delta = ctx.input(|i| {
            let mut d = 0.0;
            if i.modifiers.ctrl && !i.modifiers.shift {
                if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                    d += 1.0;
                }
                if i.key_pressed(egui::Key::Minus) {
                    d -= 1.0;
                }
            }
            d
        });
        if font_delta != 0.0 {
            self.change_active_font(font_delta);
        }
        if sc.open_history {
            if self.history_ui.open {
                self.history_ui.open = false;
            } else {
                self.history_ui.open();
            }
        }
        if sc.toggle_side {
            self.sidebar_open = !self.sidebar_open;
            self.persist_quiet();
        }
        if sc.toggle_voice && self.settings.voice_enabled {
            self.voice.open = !self.voice.open;
            self.persist_quiet();
        }
        if sc.zoom {
            self.toggle_zoom();
        }
        if sc.split_side {
            self.split_focused(SplitDir::Vertical);
        }
        if sc.split_down {
            self.split_focused(SplitDir::Horizontal);
        }
        if sc.toggle_explorer {
            self.toggle_explorer();
        }
        if sc.restore {
            self.restore_workspace();
        }
        if sc.new_tab {
            self.new_local();
        }
        if sc.close_tab {
            if let Some(id) = self.active {
                self.close_session(id);
            }
        }
        if let Some(idx) = sc.select {
            if let Some(s) = self.sessions.get(idx) {
                let id = s.id;
                self.focus_session(id);
            }
        }
        if sc.next || sc.prev {
            if let Some(pos) = self.sessions.iter().position(|s| Some(s.id) == self.active) {
                let n = self.sessions.len();
                let target = if sc.next {
                    (pos + 1) % n
                } else {
                    (pos + n - 1) % n
                };
                let id = self.sessions[target].id;
                self.focus_session(id);
            }
        }
    }

    fn toggle_zoom(&mut self) {
        let multi = self
            .layout
            .as_ref()
            .map(|l| l.ids().len() > 1)
            .unwrap_or(false);
        self.zoomed = multi && !self.zoomed;
        self.persist_quiet();
    }

    /// Keyboard shortcuts reference overlay (F1): grouped key → action list.
    fn show_shortcuts(&mut self, ctx: &egui::Context) {
        if !self.shortcuts_open {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.shortcuts_open = false;
            return;
        }
        let mut close = false;
        let sections = shortcut_sections(self.settings.voice_enabled);
        egui::Window::new("Keyboard shortcuts")
            .collapsible(false)
            .resizable(false)
            .default_width(620.0)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(
                        "Work faster — drag in the terminal to select text (copied automatically on release).",
                    )
                    .size(11.0)
                    .color(text_dim()),
                );
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .max_height(480.0)
                    .show(ui, |ui| {
                        for (title, rows) in sections {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(title)
                                    .size(11.5)
                                    .strong()
                                    .color(accent_color()),
                            );
                            egui::Grid::new(title)
                                .num_columns(2)
                                .spacing([18.0, 5.0])
                                .show(ui, |ui| {
                                    for (keys, desc) in rows {
                                        ui.label(
                                            RichText::new(keys)
                                                .size(11.5)
                                                .monospace()
                                                .color(text_color()),
                                        );
                                        ui.label(
                                            RichText::new(desc)
                                                .size(11.5)
                                                .color(text_dim()),
                                        );
                                        ui.end_row();
                                    }
                                });
                        }
                    });
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Close").strong())
                                .fill(accent_color())
                                .rounding(6.0),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                    ui.label(
                        RichText::new("Toggle with F1 · Esc closes")
                            .size(10.5)
                            .color(text_faint()),
                    );
                });
            });
        if close {
            self.shortcuts_open = false;
        }
    }

    /// Text of the current terminal selection (if any).
    fn selection_text(&self) -> Option<String> {
        let sel = self.selection?;
        let idx = self.session_pos(sel.session)?;
        let s = self.sessions.get(idx)?;
        selection_text(s.parser.screen(), sel.anchor, sel.head)
    }

    /// Return the active SGR mouse mode for a terminal session.
    fn sgr_mouse_mode(&self, session: usize) -> Option<vt100::MouseProtocolMode> {
        let idx = self.session_pos(session)?;
        let screen = self.sessions.get(idx)?.parser.screen();
        let mode = screen.mouse_protocol_mode();
        (mode != vt100::MouseProtocolMode::None
            && screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr)
            .then_some(mode)
    }

    fn send_sgr_mouse_event(
        &self,
        session: usize,
        kind: crossterm::event::MouseEventKind,
        cell: CellPoint,
        modifiers: egui::Modifiers,
    ) -> bool {
        let Some(idx) = self.session_pos(session) else {
            return false;
        };
        let terminal = &self.sessions[idx];
        if self.sgr_mouse_mode(session).is_none() {
            return false;
        }
        let mut key_modifiers = crossterm::event::KeyModifiers::NONE;
        if modifiers.shift {
            key_modifiers |= crossterm::event::KeyModifiers::SHIFT;
        }
        if modifiers.alt {
            key_modifiers |= crossterm::event::KeyModifiers::ALT;
        }
        if modifiers.ctrl {
            key_modifiers |= crossterm::event::KeyModifiers::CONTROL;
        }
        let event = crossterm::event::MouseEvent {
            kind,
            column: cell.col,
            row: cell.row,
            modifiers: key_modifiers,
        };
        let Some(bytes) = crate::key::encode_mouse_sgr(&event) else {
            return false;
        };
        let _ = terminal.in_tx.send(bytes);
        true
    }

    /// Forward SGR mouse events when enabled; otherwise preserve text selection.
    fn handle_terminal_mouse(&mut self, ctx: &egui::Context) {
        if self.editor.is_some()
            || self.confirm_delete.is_some()
            || self.voice.confirm_send.is_some()
            || self.palette.is_some()
            || self.history_ui.open
            || self.workspace_editor.is_some()
            || self.tmux_ui.open
            || self.tmux_ui.confirm_kill.is_some()
            || self.shortcuts_open
            || self.tools.any_dialog_open()
        {
            return;
        }
        let pointer_events = ctx.input(|i| i.events.clone());
        let pointer_modifiers = ctx.input(|i| i.modifiers);
        let mut forwarded_mouse = false;
        for event in pointer_events {
            match event {
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    let mouse_button = match button {
                        egui::PointerButton::Primary => crossterm::event::MouseButton::Left,
                        egui::PointerButton::Secondary => crossterm::event::MouseButton::Right,
                        egui::PointerButton::Middle => crossterm::event::MouseButton::Middle,
                        egui::PointerButton::Extra1 | egui::PointerButton::Extra2 => continue,
                    };
                    if pressed {
                        // Shift+drag bypasses mouse reporting (tmux, vim, full-screen
                        // TUIs) and selects text locally for the clipboard, like
                        // xterm / Terminal.app / Windows Terminal.
                        let force_local = modifiers.shift;
                        let target = self
                            .pane_geoms
                            .iter()
                            .find(|(_, geom)| geom.rect.contains(pos))
                            .map(|(&id, geom)| (id, *geom));
                        if let Some((session, geom)) = target
                            && !force_local
                        {
                            if let Some(mode) = self.sgr_mouse_mode(session) {
                                let cell = geom.cell_at(pos);
                                if self.send_sgr_mouse_event(
                                    session,
                                    crossterm::event::MouseEventKind::Down(mouse_button),
                                    cell,
                                    modifiers,
                                ) {
                                    self.mouse_capture = Some(GuiMouseCapture {
                                        session,
                                        button: mouse_button,
                                        mode,
                                        last_cell: cell,
                                    });
                                    forwarded_mouse = true;
                                }
                            }
                        }
                    } else if let Some(capture) =
                        self.mouse_capture.filter(|c| c.button == mouse_button)
                    {
                        let cell = capture.last_cell;
                        if capture.mode != vt100::MouseProtocolMode::Press {
                            self.send_sgr_mouse_event(
                                capture.session,
                                crossterm::event::MouseEventKind::Up(mouse_button),
                                cell,
                                modifiers,
                            );
                        }
                        self.mouse_capture = None;
                        forwarded_mouse = true;
                    }
                }
                egui::Event::PointerMoved(pos) => {
                    if let Some(mut capture) = self.mouse_capture {
                        let cell = self
                            .pane_geoms
                            .get(&capture.session)
                            .map(|geom| geom.cell_at(pos))
                            .unwrap_or(capture.last_cell);
                        if cell != capture.last_cell
                            && matches!(
                                capture.mode,
                                vt100::MouseProtocolMode::ButtonMotion
                                    | vt100::MouseProtocolMode::AnyMotion
                            )
                            && self.send_sgr_mouse_event(
                                capture.session,
                                crossterm::event::MouseEventKind::Drag(capture.button),
                                cell,
                                pointer_modifiers,
                            )
                        {
                            capture.last_cell = cell;
                            self.mouse_capture = Some(capture);
                        }
                        forwarded_mouse = true;
                    } else if !pointer_modifiers.shift
                        && let Some((session, geom)) = self
                            .pane_geoms
                            .iter()
                            .find(|(_, geom)| geom.rect.contains(pos))
                            .map(|(&id, geom)| (id, *geom))
                        && self.sgr_mouse_mode(session) == Some(vt100::MouseProtocolMode::AnyMotion)
                    {
                        self.send_sgr_mouse_event(
                            session,
                            crossterm::event::MouseEventKind::Moved,
                            geom.cell_at(pos),
                            pointer_modifiers,
                        );
                        forwarded_mouse = true;
                    }
                }
                _ => {}
            }
        }
        if forwarded_mouse {
            self.selection = None;
            ctx.request_repaint();
            return;
        }
        let (pos, down, pressed, released, double, triple) = ctx.input(|i| {
            (
                i.pointer.interact_pos(),
                i.pointer.primary_down(),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
                i.pointer
                    .button_double_clicked(egui::PointerButton::Primary),
                i.pointer
                    .button_triple_clicked(egui::PointerButton::Primary),
            )
        });
        let hit = pos.and_then(|p| {
            self.pane_geoms
                .iter()
                .find(|(_, g)| g.rect.contains(p))
                .map(|(&id, &g)| (id, g.cell_at(p)))
        });
        if double || triple {
            if let Some((session, cell)) = hit {
                let bounds = self.session_pos(session).and_then(|idx| {
                    let s = &self.sessions[idx];
                    if triple {
                        row_bounds_at(s.parser.screen(), cell.row, cell.col)
                    } else {
                        word_bounds_at(s.parser.screen(), cell.row, cell.col)
                    }
                });
                match bounds {
                    Some((anchor, head)) => {
                        self.selection = Some(Selection {
                            session,
                            anchor,
                            head,
                        });
                        if let Some(text) = self.selection_text() {
                            let count = text.chars().count();
                            ctx.copy_text(text);
                            self.notice = Some((
                                format!("Copied {count} character(s) to clipboard"),
                                Instant::now(),
                            ));
                        }
                    }
                    None => self.selection = None,
                }
            }
            ctx.request_repaint();
            return;
        }
        if pressed {
            self.selection = hit.map(|(session, cell)| Selection {
                session,
                anchor: cell,
                head: cell,
            });
        }
        if down {
            if let (Some(sel), Some(p)) = (self.selection.as_mut(), pos) {
                if let Some(g) = self.pane_geoms.get(&sel.session) {
                    let cell = g.cell_at(p);
                    if sel.head != cell {
                        sel.head = cell;
                        ctx.request_repaint();
                    }
                }
            }
        }
        if released {
            if let Some(sel) = self.selection {
                if sel.anchor == sel.head {
                    self.selection = None;
                } else if let Some(text) = self.selection_text() {
                    let count = text.chars().count();
                    ctx.copy_text(text);
                    self.notice = Some((
                        format!("Copied {count} character(s) to clipboard"),
                        Instant::now(),
                    ));
                }
            }
        }
    }

    /// Inline autosuggestion for the active terminal (fish-style), sourced
    /// from the command history. Returns the suffix to append after the text
    /// the user has typed so far. Matching is exact UTF-8 prefix matching, so
    /// it works for any language (English, Vietnamese with diacritics, …).
    /// Only offered at a live normal-screen shell prompt while the current
    /// line was built by plain typing (no arrows/history recall/Tab/paste).
    fn active_suggestion(&self) -> Option<String> {
        let id = self.active?;
        let s = self.sessions.get(self.session_pos(id)?)?;
        if s.closed || s.status != "running" || s.scroll != 0 || self.selection.is_some() {
            return None;
        }
        let screen = s.parser.screen();
        if screen.alternate_screen() || screen.hide_cursor() {
            return None;
        }
        let typed = self.typing.trusted_prefix()?;
        let mut fallback: Option<&str> = None;
        for e in self.history.entries() {
            if e.command.len() <= typed.len() || !e.command.starts_with(typed) {
                continue;
            }
            if e.session == s.name {
                return Some(e.command[typed.len()..].to_string());
            }
            if fallback.is_none() {
                fallback = Some(e.command.as_str());
            }
        }
        fallback.map(|cmd| cmd[typed.len()..].to_string())
    }

    fn terminal_dialog_open(&self) -> bool {
        self.editor.is_some()
            || self.confirm_delete.is_some()
            || self.voice.confirm_send.is_some()
            || self.palette.is_some()
            || self.history_ui.open
            || self.workspace_editor.is_some()
            || self.tmux_ui.open
            || self.tmux_ui.confirm_kill.is_some()
            || self.shortcuts_open
            || self.tools.any_dialog_open()
    }

    fn terminal_input_blocked(&self, ctx: &egui::Context) -> bool {
        self.terminal_dialog_open() || ctx.memory(|m| m.focused().is_some())
    }

    /// Paste dropped filesystem paths into the terminal under the pointer.
    /// Never inserts an Enter key or reads the dropped file contents.
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let files = ctx.input(|i| i.raw.dropped_files.clone());
        if files.is_empty() {
            return;
        }
        let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
            return;
        };
        let Some(session_id) = self
            .pane_geoms
            .iter()
            .find(|(_, geom)| geom.rect.contains(pos))
            .map(|(&id, _)| id)
        else {
            return;
        };
        let Some(idx) = self.session_pos(session_id) else {
            return;
        };
        if self.sessions[idx].closed {
            return;
        }

        let mut text = String::new();
        for file in files {
            let Some(path) = file.path else {
                continue;
            };
            let path = path.to_string_lossy();
            if path.chars().any(char::is_control) {
                self.notice = Some((
                    "Dropped file path contains control characters; not pasted.".into(),
                    Instant::now(),
                ));
                return;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&path);
        }
        if text.is_empty() {
            return;
        }

        self.focus_session(session_id);
        let Some(idx) = self.session_pos(session_id) else {
            return;
        };
        let bracketed_paste = self.sessions[idx].parser.screen().bracketed_paste();
        let mut bytes = Vec::with_capacity(text.len() + if bracketed_paste { 12 } else { 0 });
        if bracketed_paste {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(text.as_bytes());
        if bracketed_paste {
            bytes.extend_from_slice(b"\x1b[201~");
        }
        self.selection = None;
        self.typing.mark_dirty();
        self.sessions[idx].scroll = 0;
        self.sessions[idx].parser.screen_mut().set_scrollback(0);
        let _ = self.sessions[idx].in_tx.send(bytes);
        self.last_activity = Instant::now();
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        if !self.terminal_dialog_open() {
            self.handle_dropped_files(ctx);
        }
        if self.terminal_input_blocked(ctx) {
            return;
        }
        let Some(id) = self.active else {
            return;
        };
        let Some(idx) = self.session_pos(id) else {
            return;
        };
        let (app_cursor, bracketed_paste) = {
            let s = &self.sessions[idx];
            (
                s.parser.screen().application_cursor(),
                s.parser.screen().bracketed_paste(),
            )
        };
        let mut events = ctx.input(|i| i.events.clone());
        if !self.pending_terminal_tab_events.is_empty() {
            let deferred = std::mem::take(&mut self.pending_terminal_tab_events);
            for (index, event) in deferred {
                events.insert(index.min(events.len()), event);
            }
        }
        if events.is_empty() {
            return;
        }
        let mut bytes: Vec<u8> = Vec::new();
        let mut new_commands: Vec<String> = Vec::new();
        for ev in events {
            match ev {
                egui::Event::Text(t) => {
                    self.typing.type_text(&t);
                    bytes.extend_from_slice(t.as_bytes());
                }
                // Windows/macOS IME commits (Telex/VNI, Japanese, Chinese…).
                // egui-winit delivers these as `ImeEvent::Commit`, not `Text`,
                // so without this branch composed Vietnamese text never
                // reached the PTY.
                egui::Event::Ime(egui::ImeEvent::Commit(t)) => {
                    self.typing.type_text(&t);
                    bytes.extend_from_slice(t.as_bytes());
                }
                // Ctrl+C / Ctrl+Shift+C / Ctrl+Insert. Copy when a selection
                // exists, otherwise behave like the terminal (SIGINT).
                egui::Event::Copy => {
                    if let Some(text) = self.selection_text() {
                        ctx.copy_text(text);
                        self.selection = None;
                    } else {
                        self.typing.reset();
                        bytes.extend_from_slice(&[0x03]);
                    }
                }
                // Ctrl+X: copy selection if any, otherwise ^X to the child.
                egui::Event::Cut => {
                    if let Some(text) = self.selection_text() {
                        ctx.copy_text(text);
                        self.selection = None;
                    } else {
                        self.typing.reset();
                        bytes.extend_from_slice(&[0x18]);
                    }
                }
                // Ctrl+V / Ctrl+Shift+V / Shift+Insert.
                egui::Event::Paste(t) => {
                    // Multi-line paste cannot be tracked as one typed line.
                    self.typing.mark_dirty();
                    self.selection = None;
                    let normalized = t.replace("\r\n", "\n").replace('\r', "\n");
                    if bracketed_paste {
                        // Bracketed paste is literal text: keep '\n' line endings.
                        // Rewriting them to '\r' makes tmux and full-screen TUIs
                        // treat each line as Enter instead of one pasted block.
                        bytes.extend_from_slice(b"\x1b[200~");
                        bytes.extend_from_slice(normalized.as_bytes());
                        bytes.extend_from_slice(b"\x1b[201~");
                    } else {
                        bytes.extend_from_slice(normalized.replace('\n', "\r").as_bytes());
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    let reserved = (is_reserved_shortcut(key, modifiers)
                        && (key != egui::Key::F9 || self.settings.voice_enabled))
                        || (key == egui::Key::F5 && self.explorer.open);
                    if reserved {
                        continue;
                    }
                    match key {
                        egui::Key::Enter
                            if modifiers.shift && !modifiers.ctrl && !modifiers.alt =>
                        {
                            self.typing.mark_dirty();
                        }
                        egui::Key::Enter if !modifiers.ctrl && !modifiers.alt => {
                            if let Some(cmd) = self.typing.commit() {
                                new_commands.push(cmd);
                            }
                        }
                        egui::Key::Backspace if !modifiers.ctrl && !modifiers.alt => {
                            self.typing.backspace();
                        }
                        egui::Key::Escape => self.typing.reset(),
                        egui::Key::C if modifiers.ctrl => self.typing.reset(),
                        // Tab accepts the inline history suggestion when the
                        // ghost text is showing; otherwise it falls through to
                        // the shell's own completion unchanged.
                        egui::Key::Tab if !modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                            if let Some(suffix) = self.active_suggestion() {
                                self.typing.type_text(&suffix);
                                bytes.extend_from_slice(suffix.as_bytes());
                                continue;
                            }
                            self.typing.mark_dirty();
                        }
                        egui::Key::ArrowLeft
                        | egui::Key::ArrowRight
                        | egui::Key::ArrowUp
                        | egui::Key::ArrowDown
                        | egui::Key::Home
                        | egui::Key::End
                        | egui::Key::Delete
                        | egui::Key::Insert
                        | egui::Key::PageUp
                        | egui::Key::PageDown => self.typing.mark_dirty(),
                        _ if modifiers.ctrl || modifiers.alt => self.typing.mark_dirty(),
                        _ => {}
                    }
                    if let Some(seq) = encode_key(key, modifiers, app_cursor) {
                        bytes.extend_from_slice(&seq);
                    }
                }
                _ => {}
            }
        }
        if !new_commands.is_empty() {
            let session_name = self.sessions[idx].name.clone();
            for cmd in new_commands {
                self.record_history(cmd, &session_name);
            }
        }
        if bytes.is_empty() {
            return;
        }
        self.selection = None;
        let now = Instant::now();
        if let Some(s) = self.sessions.get_mut(idx) {
            s.scroll = 0;
            s.parser.screen_mut().set_scrollback(0);
            let _ = s.in_tx.send(bytes);
            s.attention.on_focus();
            s.attention.on_user_input(now);
            s.attention_recheck_at = None;
        }
        self.last_activity = now;
    }

    fn spawn_tool<T: Send + 'static>(
        &self,
        fut: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> std::sync::mpsc::Receiver<Result<T, String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.rt.spawn(async move {
            let _ = tx.send(fut.await);
        });
        rx
    }

    fn spawn_blocking_tool<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> std::sync::mpsc::Receiver<Result<T, String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx
    }

    fn remote_profile(&self, idx: Option<usize>) -> Option<(usize, Profile)> {
        if let Some(i) = idx {
            let p = self.profiles.get(i)?;
            if !p.local {
                return Some((i, p.clone()));
            }
        }
        self.profiles
            .iter()
            .enumerate()
            .find(|(_, p)| !p.local)
            .map(|(i, p)| (i, p.clone()))
    }

    fn approvals_path(&self) -> PathBuf {
        config::state_path(&self.cfg_path, "approvals.json")
    }

    /// Append an error line to the log file beside the config.
    fn log_error(&self, message: &str) {
        let line = format!(
            "{} {}\r\n",
            history::now_unix(),
            message.replace(['\r', '\n'], " ")
        );
        if let Some(dir) = self.log_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
        {
            use std::io::Write;
            let _ = file.write_all(line.as_bytes());
        }
    }

    fn save_approvals(&self) {
        let store = ApprovalStore {
            next_id: self.tools.next_approval_id,
            pending: self.tools.approvals.clone(),
            history: self
                .tools
                .approvals_history
                .iter()
                .rev()
                .take(100)
                .cloned()
                .rev()
                .collect(),
        };
        if let Ok(text) = serde_json::to_string_pretty(&store) {
            if let Err(e) =
                crate::fsutil::write_atomic_backup(&self.approvals_path(), text.as_bytes())
            {
                self.log_error(&format!("saving approvals: {e}"));
            }
        }
    }

    fn notify_approval(&self, source: &str) {
        system_beep(880, 140);
        system_toast(
            "deckterm approval",
            &format!("{source}: action waiting for approval"),
        );
    }

    fn resolve_approval(&mut self, id: usize, approve: bool) {
        let req = self.tools.approvals.iter().find(|r| r.id == id).cloned();
        let action = self.tools.pending_tool_actions.remove(&id);
        self.tools.approvals.retain(|r| r.id != id);
        if let Some(r) = req {
            let at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            self.tools.approvals_history.push(ApprovalDecision {
                id: r.id,
                source: r.source.clone(),
                description: r.description.clone(),
                approved: approve,
                at,
            });
            match action {
                Some(PendingToolAction::AiTool(reply)) => {
                    let _ = reply.send(approve);
                }
                Some(PendingToolAction::McpCall { server, tool, args }) => {
                    if approve {
                        self.tools.mcp_loading = true;
                        self.tools.mcp_output.clear();
                        self.tools.mcp_rx = Some(self.spawn_blocking_tool(move || {
                            let mut client = mcp::McpClient::connect(&server)?;
                            let result = client.call_tool(&tool, args)?;
                            Ok(McpActionResult::Output(mcp::render_tool_result(&result)))
                        }));
                    } else {
                        self.tools.mcp_output = "Denied by user.".into();
                    }
                }
                None => {
                    if approve {
                        if let Some(cmd) = r.command {
                            self.send_to_active(&cmd);
                        }
                    }
                }
            }
        } else if let Some(PendingToolAction::AiTool(reply)) = action {
            let _ = reply.send(approve);
        }
        self.save_approvals();
    }

    fn push_approval(
        &mut self,
        source: &str,
        description: String,
        command: Option<String>,
    ) -> usize {
        let desc = description.trim().to_string();
        if desc.is_empty() {
            return usize::MAX;
        }
        if let Some(existing) = self
            .tools
            .approvals
            .iter()
            .find(|a| a.description == desc && a.command == command)
        {
            return existing.id;
        }
        let id = self.tools.next_approval_id;
        self.tools.next_approval_id += 1;
        self.tools.approvals.push(ApprovalRequest {
            id,
            source: source.to_string(),
            description: desc,
            command,
        });
        self.save_approvals();
        self.notify_approval(source);
        id
    }

    fn start_file_list(&mut self) {
        let Some((_, profile)) = self.remote_profile(self.tools.files_profile) else {
            self.tools.files_error = Some("No SSH profile configured.".into());
            return;
        };
        let path = if self.tools.files_path.trim().is_empty() {
            "/".to_string()
        } else {
            self.tools.files_path.trim().to_string()
        };
        self.tools.files_loading = true;
        self.tools.files_error = None;
        self.tools.files_message = None;
        let fut = async move {
            transfer::list(&profile, &path)
                .await
                .map(FileResult::List)
                .map_err(|e| format!("{e:#}"))
        };
        self.tools.files_rx = Some(self.spawn_tool(fut));
    }

    fn open_settings_dialog(&mut self) {
        self.tools.settings_draft = self.settings.clone();
        self.tools.settings_error = None;
        self.tools.settings_open = true;
    }

    fn open_search_dialog(&mut self) {
        self.tools.search_open = true;
        self.tools.search_query.clear();
        self.tools.search_selected = 0;
    }

    fn open_files_dialog(&mut self) {
        self.tools.files_open = true;
        if self.tools.files_profile.is_none() {
            self.tools.files_profile = self.remote_profile(None).map(|(i, _)| i);
        }
        if self.tools.files_entries.is_empty() && self.tools.files_rx.is_none() {
            self.start_file_list();
        }
    }

    fn open_tunnels_dialog(&mut self) {
        self.tools.tunnels_open = true;
        self.tools.tunnels_error = None;
    }

    fn open_monitor_dialog(&mut self) {
        self.tools.monitor_open = true;
        if self.tools.monitor_profile.is_none() {
            self.tools.monitor_profile = self.remote_profile(None).map(|(i, _)| i);
        }
        if self.tools.monitor_metrics.is_none() {
            self.refresh_monitor();
        }
    }

    fn open_agents_dialog(&mut self) {
        self.tools.agents_open = true;
        if self.tools.agent_profile.is_none() {
            self.tools.agent_profile = self.remote_profile(None).map(|(i, _)| i);
        }
        self.refresh_agents();
    }

    fn open_ai_dialog(&mut self) {
        self.tools.ai_open = true;
    }

    fn open_mcp_dialog(&mut self) {
        self.tools.mcp_open = true;
        self.tools.mcp_error = None;
    }

    fn open_known_hosts_dialog(&mut self) {
        self.tools.known_hosts_open = true;
        self.tools.known_hosts_path = ssh::known_hosts_path().display().to_string();
        match ssh::read_known_hosts() {
            Ok(entries) => {
                self.tools.known_hosts = entries;
                self.tools.known_hosts_error = None;
            }
            Err(e) => {
                self.tools.known_hosts_error = Some(e);
            }
        }
    }

    fn open_ec2_dialog(&mut self) {
        self.tools.ec2_open = true;
        self.tools.ec2_error = None;
    }

    fn refresh_monitor(&mut self) {
        let Some((_, profile)) = self.remote_profile(self.tools.monitor_profile) else {
            self.tools.monitor_error = Some("No SSH profile configured.".into());
            return;
        };
        self.tools.monitor_loading = true;
        self.tools.monitor_error = None;
        self.tools.monitor_last = Some(Instant::now());
        self.tools.monitor_history = self
            .tools
            .monitor_histories
            .get(&profile.name)
            .cloned()
            .unwrap_or_default();
        let fut = async move { monitor::collect(&profile).await };
        self.tools.monitor_rx = Some(self.spawn_tool(fut));
    }

    fn refresh_agents(&mut self) {
        let Some((_, profile)) = self.remote_profile(self.tools.agent_profile) else {
            self.tools.agent_error = Some("No SSH profile configured.".into());
            return;
        };
        let repo = self.tools.agent_repo.trim().to_string();
        self.tools.agent_loading = true;
        self.tools.agent_error = None;
        let fut = async move { load_agent_state(&profile, &repo).await };
        self.tools.agent_rx = Some(self.spawn_tool(fut));
    }

    fn remove_agent_worktree(&mut self, path: String) {
        let Some((_, profile)) = self.remote_profile(self.tools.agent_profile) else {
            self.tools.agent_error = Some("No SSH profile configured.".into());
            return;
        };
        let repo = self.tools.agent_repo.trim().to_string();
        self.tools.agent_loading = true;
        self.tools.agent_error = None;
        let fut = async move {
            agent::remove_worktree(&profile, &repo, &path, false).await?;
            load_agent_state(&profile, &repo).await
        };
        self.tools.agent_rx = Some(self.spawn_tool(fut));
    }

    fn start_agent_session(&mut self) {
        let Some((_, profile)) = self.remote_profile(self.tools.agent_profile) else {
            self.tools.agent_error = Some("No SSH profile configured.".into());
            return;
        };
        let kind = self.tools.agent_kind;
        let label = self.tools.agent_label.trim().to_string();
        let repo = self.tools.agent_repo.trim().to_string();
        let repo_for_load = repo.clone();
        let branch = self.tools.agent_branch.trim().to_string();
        self.tools.agent_loading = true;
        self.tools.agent_error = None;
        let fut = async move {
            agent::start(
                &profile,
                kind,
                &label,
                if repo.is_empty() {
                    None
                } else {
                    Some(repo.as_str())
                },
                if branch.is_empty() {
                    None
                } else {
                    Some(branch.as_str())
                },
            )
            .await?;
            load_agent_state(&profile, &repo_for_load).await
        };
        self.tools.agent_rx = Some(self.spawn_tool(fut));
    }

    fn stop_agent_session(&mut self, session: String) {
        let Some((_, profile)) = self.remote_profile(self.tools.agent_profile) else {
            self.tools.agent_error = Some("No SSH profile configured.".into());
            return;
        };
        let repo_for_load = self.tools.agent_repo.trim().to_string();
        self.tools.agent_loading = true;
        self.tools.agent_error = None;
        let fut = async move {
            agent::stop(&profile, &session).await?;
            load_agent_state(&profile, &repo_for_load).await
        };
        self.tools.agent_rx = Some(self.spawn_tool(fut));
    }

    fn start_sso_login(&mut self) {
        let start_url = self.tools.sso_start_url.trim().to_string();
        let region = self.tools.sso_region.trim().to_string();
        self.tools.sso_loading = true;
        self.tools.sso_error = None;
        self.tools.sso_message = None;
        self.tools.sso_device = None;
        self.tools.sso_rx = Some(self.spawn_blocking_tool(move || {
            aws_sso::start_device_auth(&start_url, &region).map(SsoResult::Started)
        }));
    }

    fn poll_sso_login(&mut self) {
        let Some(mut device) = self.tools.sso_device.clone() else {
            self.tools.sso_error = Some("Start SSO login first.".into());
            return;
        };
        self.tools.sso_loading = true;
        self.tools.sso_error = None;
        self.tools.sso_rx =
            Some(
                self.spawn_blocking_tool(move || match aws_sso::poll_token(&mut device)? {
                    None => Ok(SsoResult::Polled(None)),
                    Some(token) => {
                        let dir = aws_sso::default_cache_dir();
                        let path =
                            aws_sso::store_token(&dir, &device.start_url, &device.region, &token)?;
                        Ok(SsoResult::Stored(path.display().to_string()))
                    }
                }),
            );
    }

    fn refresh_ec2(&mut self) {
        let region = self.tools.ec2_region.trim().to_string();
        let aws_profile = self.tools.ec2_aws_profile.trim().to_string();
        self.tools.ec2_loading = true;
        self.tools.ec2_error = None;
        self.tools.ec2_rx = Some(self.spawn_blocking_tool(move || {
            ec2::describe_instances_auto(
                if region.is_empty() {
                    None
                } else {
                    Some(region.as_str())
                },
                if aws_profile.is_empty() {
                    None
                } else {
                    Some(aws_profile.as_str())
                },
            )
        }));
    }

    fn authorize_computer_use(&self, token: &str) -> Result<usize, String> {
        let session_id = self
            .active
            .ok_or_else(|| "No active terminal session.".to_string())?;
        let session_key = session_id.to_string();
        let live = self
            .session_pos(session_id)
            .and_then(|idx| self.sessions.get(idx))
            .is_some_and(|session| !session.closed);
        self.computer_use_grants
            .authorize(token, &session_key, live)?;
        Ok(session_id)
    }

    fn current_computer_use_grant(&self) -> Option<(usize, String)> {
        let session_id = self.active?;
        let token = self
            .computer_use_grants
            .token_for(&session_id.to_string())?;
        self.authorize_computer_use(&token)
            .ok()
            .map(|_| (session_id, token))
    }

    fn grant_computer_use_to_active(&mut self) -> Result<(), String> {
        let session_id = self
            .active
            .ok_or_else(|| "Open a terminal session before granting AI access.".to_string())?;
        let live = self
            .session_pos(session_id)
            .and_then(|idx| self.sessions.get(idx))
            .is_some_and(|session| !session.closed);
        if !live {
            return Err("The active terminal session is closed.".into());
        }
        let session_key = session_id.to_string();
        self.computer_use_grants.grant(&session_key)?;
        self.computer_use_captures.remove(&session_id);
        if self.computer_use_bridge.is_none() {
            match computer_use::start_bridge(&self.rt.handle(), self.computer_use_broker.clone()) {
                Ok(bridge) => self.computer_use_bridge = Some(bridge),
                Err(error) => {
                    self.computer_use_grants.revoke(&session_key);
                    return Err(format!("Starting local MCP bridge: {error}"));
                }
            }
        }
        Ok(())
    }

    fn revoke_computer_use(&mut self, session_id: usize) {
        self.computer_use_grants.revoke(&session_id.to_string());
        self.computer_use_captures.remove(&session_id);
        if self
            .pending_computer_use_capture
            .as_ref()
            .is_some_and(|capture| capture.session_id == session_id)
        {
            if let Some(capture) = self.pending_computer_use_capture.take() {
                let _ = capture
                    .reply
                    .send(Err("Computer-use grant revoked.".into()));
            }
        }
        let any_grant = self.sessions.iter().any(|session| {
            !session.closed && self.computer_use_grants.has(&session.id.to_string())
        });
        if !any_grant {
            self.computer_use_bridge = None;
        }
    }

    fn computer_use_mcp_config(&self, session_id: usize) -> Result<String, String> {
        let session_key = session_id.to_string();
        let token = self
            .computer_use_grants
            .token_for(&session_key)
            .ok_or_else(|| "Grant AI access to the active session first.".to_string())?;
        let live = self
            .session_pos(session_id)
            .and_then(|idx| self.sessions.get(idx))
            .is_some_and(|session| !session.closed);
        self.computer_use_grants
            .authorize(&token, &session_key, live)?;
        let address = self
            .computer_use_bridge
            .as_ref()
            .map(computer_use::BridgeHandle::address)
            .ok_or_else(|| "The local MCP bridge is not running.".to_string())?;
        let command = std::env::current_exe()
            .map_err(|error| format!("Finding Deckterm executable: {error}"))?;
        let config = serde_json::json!({
            "mcpServers": {
                "deckterm-computer-use": {
                    "command": command.to_string_lossy(),
                    "args": ["--computer-use-mcp"],
                    "env": {
                        "DECKTERM_COMPUTER_USE_ADDR": address.to_string(),
                        "DECKTERM_COMPUTER_USE_TOKEN": token
                    }
                }
            }
        });
        serde_json::to_string_pretty(&config).map_err(|error| error.to_string())
    }

    fn process_computer_use_requests(&mut self, ctx: &egui::Context) {
        const MAX_REQUESTS_PER_FRAME: usize = 16;
        let mut processed = 0;
        while processed < MAX_REQUESTS_PER_FRAME {
            let request = match self.computer_use_rx.try_recv() {
                Ok(request) => request,
                Err(std::sync::mpsc::TryRecvError::Empty)
                | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            };
            processed += 1;
            self.handle_computer_use_request(request);
        }
        if processed == MAX_REQUESTS_PER_FRAME {
            ctx.request_repaint();
        }
    }

    fn handle_computer_use_request(&mut self, request: computer_use::GuiRequest) {
        let computer_use::GuiRequest {
            token,
            operation,
            reply,
        } = request;
        let session_id = match self.authorize_computer_use(&token) {
            Ok(session_id) => session_id,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        match operation {
            computer_use::Operation::Screenshot => {
                if self.pending_computer_use_capture.is_some() {
                    let _ = reply.send(Err("A terminal screenshot is already in progress.".into()));
                } else {
                    self.pending_computer_use_capture = Some(PendingComputerUseCapture {
                        session_id,
                        token,
                        reply,
                        started_at: Instant::now(),
                        frame: None,
                    });
                }
            }
            computer_use::Operation::Mouse(action) => {
                let result = self
                    .send_computer_use_mouse(session_id, &action)
                    .map(|()| computer_use::Response::Mouse);
                let _ = reply.send(result);
            }
        }
    }

    fn computer_use_screenshot_obscured(&self) -> bool {
        self.editor.is_some()
            || self.confirm_delete.is_some()
            || self.voice.confirm_send.is_some()
            || self.palette.is_some()
            || self.history_ui.open
            || self.workspace_editor.is_some()
            || self.tmux_ui.open
            || self.tmux_ui.confirm_kill.is_some()
            || self.shortcuts_open
            || self.tools.settings_open
            || self.tools.search_open
            || self.tools.files_open
            || self.tools.tunnels_open
            || self.tools.monitor_open
            || self.tools.ec2_open
            || self.tools.sso_open
            || self.tools.agents_open
            || self.tools.approvals_open
            || self.tools.known_hosts_open
            || self.tools.mcp_open
    }

    fn begin_computer_use_capture(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_computer_use_capture.as_ref() else {
            return;
        };
        if pending.frame.is_some() {
            return;
        }
        let session_id = pending.session_id;
        let token = pending.token.clone();
        if self.computer_use_screenshot_obscured() {
            if let Some(pending) = self.pending_computer_use_capture.take() {
                let _ = pending.reply.send(Err(
                    "Close other Deckterm dialogs before capturing the terminal pane.".into(),
                ));
            }
            return;
        }
        if let Err(error) = self.authorize_computer_use(&token) {
            if let Some(pending) = self.pending_computer_use_capture.take() {
                let _ = pending.reply.send(Err(error));
            }
            return;
        }
        let Some(pane) = self.pane_geoms.get(&session_id).copied() else {
            if let Some(pending) = self.pending_computer_use_capture.take() {
                let _ = pending
                    .reply
                    .send(Err("The granted terminal pane is not visible.".into()));
            }
            return;
        };
        let Some(session) = self
            .session_pos(session_id)
            .and_then(|idx| self.sessions.get(idx))
        else {
            if let Some(pending) = self.pending_computer_use_capture.take() {
                let _ = pending
                    .reply
                    .send(Err("Terminal session no longer exists.".into()));
            }
            return;
        };
        let frame = ComputerUseCaptureFrame {
            pane,
            pixels_per_point: ctx.pixels_per_point(),
            scroll: session.scroll,
            output_version: session.output_version,
        };
        if let Some(pending) = self.pending_computer_use_capture.as_mut() {
            pending.frame = Some(frame);
        }
        self.suppress_ai_dialog_for_capture_frame = self.tools.ai_open;
        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
        ctx.request_repaint();
    }

    fn handle_computer_use_screenshot(&mut self, ctx: &egui::Context) {
        let screenshot = ctx.input(|input| {
            input.raw.events.iter().find_map(|event| match event {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = screenshot {
            if let Some(pending) = self.pending_computer_use_capture.take() {
                let result = (|| {
                    let active = self.authorize_computer_use(&pending.token)?;
                    if active != pending.session_id {
                        return Err("The granted terminal is no longer active.".into());
                    }
                    let frame = pending
                        .frame
                        .ok_or_else(|| "Screenshot frame was not prepared.".to_string())?;
                    let (png, width, height) =
                        crop_pane_png(&image, frame.pane.rect, frame.pixels_per_point)?;
                    self.computer_use_captures.insert(
                        pending.session_id,
                        ComputerUseCapture {
                            width,
                            height,
                            rows: frame.pane.rows,
                            cols: frame.pane.cols,
                            scroll: frame.scroll,
                            output_version: frame.output_version,
                        },
                    );
                    Ok(computer_use::Response::Screenshot(
                        computer_use::Screenshot { png, width, height },
                    ))
                })();
                let _ = pending.reply.send(result);
            }
        }
        if self
            .pending_computer_use_capture
            .as_ref()
            .is_some_and(|pending| pending.started_at.elapsed() > Duration::from_secs(8))
        {
            if let Some(pending) = self.pending_computer_use_capture.take() {
                let _ = pending
                    .reply
                    .send(Err("Terminal screenshot timed out.".into()));
            }
        }
        if self.pending_computer_use_capture.is_some() {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
    }

    fn send_computer_use_mouse(
        &self,
        session_id: usize,
        action: &computer_use::MouseAction,
    ) -> Result<(), String> {
        let capture = self.computer_use_captures.get(&session_id).ok_or_else(|| {
            "Capture the terminal pane before sending a mouse action.".to_string()
        })?;
        let session = self
            .session_pos(session_id)
            .and_then(|idx| self.sessions.get(idx))
            .filter(|session| !session.closed)
            .ok_or_else(|| "Terminal session is closed.".to_string())?;
        let (rows, cols) = session.parser.screen().size();
        if rows.get() != capture.rows || cols.get() != capture.cols {
            return Err("Terminal size changed since the screenshot; capture it again.".into());
        }
        if session.scroll != capture.scroll || session.output_version != capture.output_version {
            return Err("Terminal changed since the screenshot; capture it again.".into());
        }
        if capture.scroll != 0 {
            return Err("Return to the live terminal view before sending a mouse action.".into());
        }
        let mode = self
            .sgr_mouse_mode(session_id)
            .ok_or_else(|| "Terminal app has not enabled SGR mouse mode.".to_string())?;
        let cell_at = |x: u32, y: u32| -> Result<CellPoint, String> {
            if x >= capture.width
                || y >= capture.height
                || capture.width == 0
                || capture.height == 0
            {
                return Err("Mouse coordinates must be inside the last screenshot.".into());
            }
            let col = ((u64::from(x) * u64::from(capture.cols)) / u64::from(capture.width))
                .min(u64::from(capture.cols.saturating_sub(1))) as u16;
            let row = ((u64::from(y) * u64::from(capture.rows)) / u64::from(capture.height))
                .min(u64::from(capture.rows.saturating_sub(1))) as u16;
            Ok(CellPoint { row, col })
        };
        let send = |kind, point| {
            self.send_sgr_mouse_event(session_id, kind, point, egui::Modifiers::default())
                .then_some(())
                .ok_or_else(|| "Terminal no longer accepts SGR mouse events.".to_string())
        };
        use crossterm::event::{MouseButton, MouseEventKind};
        match action {
            computer_use::MouseAction::Click { button, x, y } => {
                let button = match button.as_str() {
                    "left" => MouseButton::Left,
                    "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    _ => return Err("Unsupported mouse button.".into()),
                };
                let cell = cell_at(*x, *y)?;
                send(MouseEventKind::Down(button), cell)?;
                if mode == vt100::MouseProtocolMode::Press {
                    Ok(())
                } else {
                    send(MouseEventKind::Up(button), cell)
                }
            }
            computer_use::MouseAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => {
                if mode != vt100::MouseProtocolMode::ButtonMotion
                    && mode != vt100::MouseProtocolMode::AnyMotion
                {
                    return Err("Terminal app has not enabled button-motion reporting.".into());
                }
                let from = cell_at(*from_x, *from_y)?;
                let to = cell_at(*to_x, *to_y)?;
                send(MouseEventKind::Down(MouseButton::Left), from)?;
                let drag = send(MouseEventKind::Drag(MouseButton::Left), to);
                let release = send(MouseEventKind::Up(MouseButton::Left), to);
                drag.and(release)
            }
            computer_use::MouseAction::Move { x, y } => {
                if mode != vt100::MouseProtocolMode::AnyMotion {
                    return Err("Terminal app has not enabled any-motion reporting.".into());
                }
                send(MouseEventKind::Moved, cell_at(*x, *y)?)
            }
            computer_use::MouseAction::Scroll { direction, x, y } => {
                let kind = match direction.as_str() {
                    "up" => MouseEventKind::ScrollUp,
                    "down" => MouseEventKind::ScrollDown,
                    _ => return Err("Unsupported scroll direction.".into()),
                };
                send(kind, cell_at(*x, *y)?)
            }
        }
    }

    fn ask_ai(&mut self, prompt_override: Option<&str>) {
        let prompt = prompt_override
            .map(str::to_string)
            .unwrap_or_else(|| self.tools.ai_prompt.trim().to_string());
        if prompt.is_empty() {
            return;
        }
        let current_grant = self.current_computer_use_grant();
        let computer_use_token = current_grant.as_ref().map(|(_, token)| token.clone());
        let terminal_context_omitted =
            self.tools.ai_include_context && self.active.is_some() && current_grant.is_none();
        let mut user = prompt.clone();
        if self.tools.ai_include_context {
            if let Some((session_id, _)) = &current_grant {
                if let Some(session) = self
                    .session_pos(*session_id)
                    .and_then(|idx| self.sessions.get(idx))
                {
                    let context = &session.output_text;
                    let tail: String = context
                        .chars()
                        .rev()
                        .take(8000)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    if !tail.trim().is_empty() {
                        user.push_str("\n\nTerminal output:\n```\n");
                        user.push_str(&tail);
                        user.push_str("\n```");
                    }
                }
            }
        }
        if self.tools.ai_include_project && !self.tools.ai_project_root.trim().is_empty() {
            let root = std::path::PathBuf::from(self.tools.ai_project_root.trim());
            let hits = rag::search_project(&root, &prompt, 4);
            let context = rag::format_context(&hits);
            if !context.is_empty() {
                let capped: String = context.chars().take(9000).collect();
                user.push_str("\n\n");
                user.push_str(&capped);
            }
        }
        let user_msg = ChatMessage::user(user);
        let system = ChatMessage::system(
            "You are a concise terminal assistant inside deckterm. For Deckterm computer-use tools, inspect only the granted active terminal and send only mouse actions the user requests. Do not type, execute commands, access files, or control the desktop with computer-use. Other configured MCP tools retain their separate permissions.",
        );
        let mut messages = vec![system];
        for m in self
            .tools
            .ai_history
            .iter()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            messages.push(m.clone());
        }
        messages.push(user_msg);
        // Persist the visible user turn (without attached context blobs).
        self.tools.ai_history.push(ChatMessage::user(prompt));
        let history_path = self.cfg_path.with_extension("ai.json");
        let _ = ai::save_history(&history_path, &self.tools.ai_history);
        let ai_cfg = self.settings.ai.clone();
        let mcp_servers = self.settings.mcp_servers.clone();
        let computer_use_broker = self.computer_use_broker.clone();
        let (delta_tx, delta_rx) = std::sync::mpsc::channel::<String>();
        let (approval_tx, approval_rx) =
            std::sync::mpsc::channel::<(String, String, std::sync::mpsc::Sender<bool>)>();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Connect configured MCP servers and expose their tools to the model.
            let mut clients: Vec<(String, mcp::McpClient)> = Vec::new();
            let mut defs: Vec<serde_json::Value> = Vec::new();
            let mut mapping: Vec<(String, usize, String)> = Vec::new();
            if computer_use_token.is_some() {
                defs.push(ai::function_tool(
                    "deckterm_computer_use_screenshot",
                    "Capture the active terminal pane as a transient PNG image. Requires the active-session grant; no screenshot is saved.",
                    serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
                ));
                defs.push(ai::function_tool(
                    "deckterm_computer_use_mouse",
                    "Send one SGR mouse action inside the active terminal, using pixel coordinates from the latest screenshot. This never types text.",
                    serde_json::json!({
                        "type":"object",
                        "properties":{
                            "action":{"type":"string","enum":["click","drag","move","scroll"]},
                            "button":{"type":"string","enum":["left","right","middle"]},
                            "direction":{"type":"string","enum":["up","down"]},
                            "x":{"type":"integer","minimum":0},
                            "y":{"type":"integer","minimum":0},
                            "to_x":{"type":"integer","minimum":0},
                            "to_y":{"type":"integer","minimum":0}
                        },
                        "required":["action","x","y"],
                        "additionalProperties":false
                    }),
                ));
            }
            for server in &mcp_servers {
                let label = if server.name.trim().is_empty() {
                    "mcp".to_string()
                } else {
                    server.name.trim().to_string()
                };
                let Ok(mut client) = mcp::McpClient::connect(server) else {
                    continue;
                };
                let Ok(tools) = client.list_tools() else {
                    continue;
                };
                let idx = clients.len();
                for t in tools {
                    let clean = |s: &str| -> String {
                        s.chars()
                            .map(|c| {
                                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                                    c
                                } else {
                                    '_'
                                }
                            })
                            .collect()
                    };
                    let api_name = format!("{}_{}", clean(&label), clean(&t.name));
                    let schema = if t.input_schema.is_object() {
                        t.input_schema.clone()
                    } else {
                        serde_json::json!({"type": "object", "properties": {}})
                    };
                    defs.push(ai::function_tool(&api_name, &t.description, schema));
                    mapping.push((api_name, idx, t.name));
                }
                clients.push((label, client));
            }
            let mut execute = |name: &str,
                               args: serde_json::Value|
             -> Result<ai::ToolResult, String> {
                if name == "deckterm_computer_use_screenshot" {
                    let token = computer_use_token
                        .as_deref()
                        .ok_or_else(|| "Computer-use grant is no longer active.".to_string())?;
                    return match computer_use_broker
                        .perform(token, computer_use::Operation::Screenshot)?
                    {
                        computer_use::Response::Screenshot(screenshot) => {
                            Ok(ai::ToolResult::PngImage {
                                description: format!(
                                    "Screenshot of the active terminal pane ({}×{} pixels).",
                                    screenshot.width, screenshot.height
                                ),
                                png: screenshot.png,
                            })
                        }
                        computer_use::Response::Mouse => {
                            Err("Screenshot request returned a mouse result.".into())
                        }
                    };
                }
                if name == "deckterm_computer_use_mouse" {
                    let token = computer_use_token
                        .as_deref()
                        .ok_or_else(|| "Computer-use grant is no longer active.".to_string())?;
                    let action = computer_use::parse_mouse_action(&args)?;
                    return match computer_use_broker
                        .perform(token, computer_use::Operation::Mouse(action))?
                    {
                        computer_use::Response::Mouse => Ok(ai::ToolResult::Text(
                            serde_json::json!({"ok":true,"message":"Mouse action sent."}),
                        )),
                        computer_use::Response::Screenshot(_) => {
                            Err("Mouse request returned a screenshot result.".into())
                        }
                    };
                }
                let Some((_, client_idx, orig)) = mapping.iter().find(|(api, _, _)| api == name)
                else {
                    return Err(format!("unknown tool {name}"));
                };
                if !ai_cfg.auto_approve_tools {
                    let server_label = clients[*client_idx].0.clone();
                    let mut rendered =
                        serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
                    if rendered.chars().count() > 500 {
                        rendered = rendered.chars().take(500).collect::<String>() + "…";
                    }
                    let description = format!(
                        "AI wants to call MCP tool `{orig}` on server `{server_label}`\nArguments: {rendered}"
                    );
                    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
                    if approval_tx
                        .send(("AI / MCP tool".into(), description, reply_tx))
                        .is_err()
                    {
                        return Err("approval UI is closed".into());
                    }
                    match reply_rx.recv_timeout(std::time::Duration::from_secs(120)) {
                        Ok(true) => {}
                        Ok(false) => return Err("tool call denied by user".into()),
                        Err(_) => return Err("tool approval timed out".into()),
                    }
                }
                let result = clients[*client_idx].1.call_tool(orig, args)?;
                Ok(ai::ToolResult::Text(serde_json::Value::String(
                    mcp::render_tool_result(&result),
                )))
            };
            let mut on_delta = |d: &str| {
                let _ = delta_tx.send(d.to_string());
            };
            let result =
                ai::chat_with_tools(&ai_cfg, &messages, &defs, &mut execute, &mut on_delta);
            let _ = tx.send(result);
        });
        self.tools.ai_loading = true;
        self.tools.ai_error = terminal_context_omitted.then(|| {
            "Active terminal context was not attached: grant AI access to this session first."
                .into()
        });
        self.tools.ai_usage = None;
        self.tools.ai_answer = Some(String::new());
        self.tools.ai_delta_rx = Some(delta_rx);
        self.tools.ai_rx = Some(rx);
        self.tools.tool_approval_rx = Some(approval_rx);
        self.tools.ai_prompt.clear();
    }

    fn mcp_load_tools(&mut self) {
        let Some(idx) = self.tools.mcp_server_idx else {
            self.tools.mcp_error = Some("Choose an MCP server in Settings first.".into());
            return;
        };
        let Some(server) = self.settings.mcp_servers.get(idx).cloned() else {
            self.tools.mcp_error = Some("MCP server not found.".into());
            return;
        };
        self.tools.mcp_loading = true;
        self.tools.mcp_error = None;
        self.tools.mcp_rx = Some(self.spawn_blocking_tool(move || {
            let mut client = mcp::McpClient::connect(&server)?;
            client.list_tools().map(McpActionResult::Tools)
        }));
    }

    fn mcp_call_tool(&mut self) {
        let Some(idx) = self.tools.mcp_server_idx else {
            self.tools.mcp_error = Some("Choose an MCP server in Settings first.".into());
            return;
        };
        let Some(tool_idx) = self.tools.mcp_tool else {
            self.tools.mcp_error = Some("Choose a tool after listing tools.".into());
            return;
        };
        let Some(server) = self.settings.mcp_servers.get(idx).cloned() else {
            return;
        };
        let Some(tool) = self.tools.mcp_tools.get(tool_idx).cloned() else {
            return;
        };
        let args_text = if self.tools.mcp_args.trim().is_empty() {
            "{}".to_string()
        } else {
            self.tools.mcp_args.trim().to_string()
        };
        let args: serde_json::Value = match serde_json::from_str(&args_text) {
            Ok(v) => v,
            Err(e) => {
                self.tools.mcp_error = Some(format!("Arguments must be valid JSON: {e}"));
                return;
            }
        };
        let server_name = if server.name.trim().is_empty() {
            server.command.clone()
        } else {
            server.name.clone()
        };
        let mut rendered = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
        if rendered.chars().count() > 500 {
            rendered = rendered.chars().take(500).collect::<String>() + "…";
        }
        let description = format!(
            "Call MCP tool `{}` on server `{server_name}`\nArguments: {rendered}",
            tool.name
        );
        self.tools.mcp_error = None;
        let id = self.push_approval("MCP tool", description, None);
        if id != usize::MAX {
            self.tools.pending_tool_actions.insert(
                id,
                PendingToolAction::McpCall {
                    server,
                    tool: tool.name.clone(),
                    args,
                },
            );
            self.tools.mcp_output = "Waiting for approval in Approval Center…".into();
        }
    }

    fn poll_tools(&mut self) {
        self.poll_explorer();
        if let Some(rx) = self.tools.tool_approval_rx.take() {
            loop {
                match rx.try_recv() {
                    Ok((source, description, reply)) => {
                        let id = self.push_approval(&source, description, None);
                        if id != usize::MAX {
                            self.tools
                                .pending_tool_actions
                                .insert(id, PendingToolAction::AiTool(reply));
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        self.tools.tool_approval_rx = Some(rx);
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }
        if let Some(rx) = self.tools.files_rx.take() {
            match rx.try_recv() {
                Ok(Ok(FileResult::List(entries))) => {
                    self.tools.files_entries = entries;
                    self.tools.files_loading = false;
                    self.tools.files_error = None;
                }
                Ok(Ok(FileResult::Content { path, text })) => {
                    self.tools.files_editor = Some((path, text));
                    self.tools.files_loading = false;
                }
                Ok(Ok(FileResult::Done(msg))) => {
                    self.tools.files_message = Some(msg);
                    self.tools.files_loading = false;
                    self.start_file_list();
                }
                Ok(Err(e)) => {
                    self.tools.files_error = Some(e);
                    self.tools.files_loading = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.tools.files_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tools.files_loading = false;
                }
            }
        }
        if let Some(rx) = self.tools.monitor_rx.take() {
            match rx.try_recv() {
                Ok(Ok(m)) => {
                    let alerts = m.alerts(&self.settings);
                    if alerts
                        .iter()
                        .any(|a| !self.tools.monitor_last_alerts.contains(a))
                    {
                        system_beep(660, 160);
                        system_toast("deckterm monitor alert", &alerts.join(" · "));
                    }
                    self.tools.monitor_last_alerts = alerts;
                    self.tools.monitor_history.push(m.clone());
                    if self.tools.monitor_history.len() > 60 {
                        let excess = self.tools.monitor_history.len() - 60;
                        self.tools.monitor_history.drain(..excess);
                    }
                    if let Some(pi) = self.tools.monitor_profile {
                        if let Some(name) = self.profiles.get(pi).map(|p| p.name.clone()) {
                            self.tools
                                .monitor_histories
                                .insert(name, self.tools.monitor_history.clone());
                            let path = self.cfg_path.with_extension("monitor.json");
                            let _ = monitor::save_histories(&path, &self.tools.monitor_histories);
                        }
                    }
                    self.tools.monitor_metrics = Some(m);
                    self.tools.monitor_loading = false;
                }
                Ok(Err(e)) => {
                    self.tools.monitor_error = Some(e);
                    self.tools.monitor_loading = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.tools.monitor_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tools.monitor_loading = false;
                }
            }
        }
        if let Some(rx) = self.tools.ec2_rx.take() {
            match rx.try_recv() {
                Ok(Ok(list)) => {
                    self.tools.ec2_instances = list;
                    self.tools.ec2_loading = false;
                    self.tools.ec2_error = None;
                }
                Ok(Err(e)) => {
                    self.tools.ec2_error = Some(e);
                    self.tools.ec2_loading = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.tools.ec2_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tools.ec2_loading = false;
                }
            }
        }
        if let Some(rx) = self.tools.sso_rx.take() {
            match rx.try_recv() {
                Ok(Ok(SsoResult::Started(dev))) => {
                    self.tools.sso_device = Some(dev);
                    self.tools.sso_loading = false;
                    self.tools.sso_error = None;
                }
                Ok(Ok(SsoResult::Polled(None))) => {
                    self.tools.sso_message = Some("Waiting for approval in the browser…".into());
                    self.tools.sso_loading = false;
                }
                Ok(Ok(SsoResult::Polled(Some(_)))) => {
                    self.tools.sso_loading = false;
                }
                Ok(Ok(SsoResult::Stored(path))) => {
                    self.tools.sso_loading = false;
                    self.tools.sso_device = None;
                    self.tools.sso_message = Some(format!("SSO token cached: {path}"));
                }
                Ok(Err(e)) => {
                    self.tools.sso_error = Some(e);
                    self.tools.sso_loading = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.tools.sso_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tools.sso_loading = false;
                }
            }
        }
        if let Some(rx) = self.tools.agent_rx.take() {
            match rx.try_recv() {
                Ok(Ok(load)) => {
                    for (session, text) in &load.captures {
                        if let Some(prompt) = agent::pending_approval(text) {
                            self.push_approval(&format!("Agent {session}"), prompt, None);
                        }
                    }
                    for (kind, sig) in &load.log_attention {
                        if sig.kind == AttentionKind::InputNeeded {
                            self.push_approval(
                                &format!("Agent transcript ({kind})"),
                                sig.reason.clone(),
                                None,
                            );
                        }
                    }
                    self.tools.agent_sessions = load.sessions;
                    self.tools.agent_captures = load.captures;
                    self.tools.agent_worktrees = load.worktrees;
                    self.tools.agent_log_usage = load.log_usage;
                    self.tools.agent_loading = false;
                    self.tools.agent_error = None;
                }
                Ok(Err(e)) => {
                    self.tools.agent_error = Some(e);
                    self.tools.agent_loading = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.tools.agent_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tools.agent_loading = false;
                }
            }
        }
        if let Some(drx) = self.tools.ai_delta_rx.take() {
            loop {
                match drx.try_recv() {
                    Ok(delta) => {
                        if let Some(ans) = self.tools.ai_answer.as_mut() {
                            ans.push_str(&delta);
                        } else {
                            self.tools.ai_answer = Some(delta);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        self.tools.ai_delta_rx = Some(drx);
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }
        if let Some(rx) = self.tools.ai_rx.take() {
            match rx.try_recv() {
                Ok(Ok(reply)) => {
                    self.tools
                        .ai_history
                        .push(ChatMessage::assistant(reply.content.clone()));
                    self.tools.ai_answer = Some(reply.content);
                    self.tools.ai_usage = Some(reply.usage);
                    self.tools.ai_loading = false;
                    let path = self.cfg_path.with_extension("ai.json");
                    let _ = ai::save_history(&path, &self.tools.ai_history);
                }
                Ok(Err(e)) => {
                    self.tools.ai_error = Some(e);
                    self.tools.ai_loading = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.tools.ai_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tools.ai_loading = false;
                }
            }
        }
        if let Some(rx) = self.tools.mcp_rx.take() {
            match rx.try_recv() {
                Ok(Ok(McpActionResult::Tools(tools))) => {
                    self.tools.mcp_tools = tools;
                    self.tools.mcp_tool = None;
                    self.tools.mcp_loading = false;
                    self.tools.mcp_error = None;
                }
                Ok(Ok(McpActionResult::Output(text))) => {
                    self.tools.mcp_output = text;
                    self.tools.mcp_loading = false;
                    self.tools.mcp_error = None;
                }
                Ok(Err(e)) => {
                    self.tools.mcp_error = Some(e);
                    self.tools.mcp_loading = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.tools.mcp_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tools.mcp_loading = false;
                }
            }
        }
        if self.tools.monitor_open && !self.tools.monitor_loading && self.tools.monitor_rx.is_none()
        {
            let interval = Duration::from_secs(self.settings.monitor_interval_secs.max(1));
            if self
                .tools
                .monitor_last
                .is_none_or(|t| t.elapsed() >= interval)
            {
                self.refresh_monitor();
            }
        }
    }

    fn change_active_font(&mut self, delta: f32) {
        let Some(id) = self.active else {
            return;
        };
        if let Some(idx) = self.session_pos(id)
            && let Some(s) = self.sessions.get_mut(idx)
        {
            s.font_size = AppSettings::clamped_font_size(s.font_size + delta);
            self.font_sizes.insert(s.name.clone(), s.font_size);
            self.persist_quiet();
        }
    }

    fn run_file_cmd(&mut self, cmd: FileCmd) {
        let Some((_, profile)) = self.remote_profile(self.tools.files_profile) else {
            self.tools.files_error = Some("No SSH profile configured.".into());
            return;
        };
        self.tools.files_loading = true;
        self.tools.files_error = None;
        let progress = self.tools.files_progress.clone();
        *progress.lock().unwrap() = None;
        let fut = async move {
            let set_progress = |label: &str, done: u64, total: u64| {
                if let Ok(mut g) = progress.lock() {
                    *g = Some((label.to_string(), done, total));
                }
            };
            match cmd {
                FileCmd::List(path) => transfer::list(&profile, &path)
                    .await
                    .map(FileResult::List)
                    .map_err(|e| format!("{e:#}")),
                FileCmd::Read(path) => {
                    let data = transfer::read(&profile, &path)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    let text = String::from_utf8(data).map_err(|_| {
                        "file is not valid UTF-8 (binary); use Download".to_string()
                    })?;
                    Ok(FileResult::Content { path, text })
                }
                FileCmd::SaveAndClose(path, text) => {
                    transfer::write(&profile, &path, text.as_bytes())
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    Ok(FileResult::Done(format!("Saved {path}")))
                }
                FileCmd::Remove(path, is_dir) => {
                    if is_dir {
                        transfer::remove_dir(&profile, &path).await
                    } else {
                        transfer::remove_file(&profile, &path).await
                    }
                    .map_err(|e| format!("{e:#}"))?;
                    Ok(FileResult::Done(format!("Removed {path}")))
                }
                FileCmd::Mkdir(path) => {
                    transfer::create_dir(&profile, &path)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    Ok(FileResult::Done(format!("Created {path}")))
                }
                FileCmd::Upload(local, remote) => {
                    let path = std::path::Path::new(&local).to_path_buf();
                    set_progress("Uploading", 0, 1);
                    let n = transfer::upload(&profile, &path, &remote)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    set_progress("Uploading", n, n);
                    Ok(FileResult::Done(format!("Uploaded {n} bytes → {remote}")))
                }
                FileCmd::Download(remote, local) => {
                    let path = std::path::Path::new(&local).to_path_buf();
                    let size = transfer::list(&profile, &remote)
                        .await
                        .ok()
                        .and_then(|_| std::fs::metadata(&local).ok().map(|m| m.len()))
                        .unwrap_or(0);
                    set_progress("Downloading", 0, size);
                    let n = transfer::download(&profile, &remote, &path)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    set_progress("Downloading", n, n);
                    Ok(FileResult::Done(format!("Downloaded {n} bytes → {local}")))
                }
                FileCmd::UploadDir(local, remote) => {
                    let n = transfer::upload_dir_progress(
                        &profile,
                        std::path::Path::new(&local),
                        &remote,
                        |d, t| set_progress("Uploading", d, t),
                    )
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                    Ok(FileResult::Done(format!(
                        "Uploaded directory ({n} bytes) → {remote}"
                    )))
                }
                FileCmd::DownloadDir(remote, local) => {
                    let n = transfer::download_dir_progress(
                        &profile,
                        &remote,
                        std::path::Path::new(&local),
                        |d, t| set_progress("Downloading", d, t),
                    )
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                    Ok(FileResult::Done(format!(
                        "Downloaded directory ({n} bytes) → {local}"
                    )))
                }
                FileCmd::Rename(old, new) => {
                    transfer::rename(&profile, &old, &new)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    Ok(FileResult::Done(format!("Renamed → {new}")))
                }
                FileCmd::Chmod(path, mode) => {
                    transfer::chmod(&profile, &path, mode)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    Ok(FileResult::Done(format!("chmod {mode:o} {path}")))
                }
            }
        };
        self.tools.files_rx = Some(self.spawn_tool(fut));
    }

    /// Spawn an ad-hoc profile (not saved in config) and focus its session.
    fn open_adhoc_profile(&mut self, mut profile: Profile) {
        let base = profile.name.clone();
        let mut n = 1;
        while self.profiles.iter().any(|p| p.name == profile.name) {
            profile.name = format!("{base}-{n}");
            n += 1;
        }
        let id = self.next_id;
        let name = profile.name.clone();
        let kind = if self.mux_addr.is_some() && profile.local {
            SessionKind::Mux
        } else {
            SessionKind::Direct(profile)
        };
        self.push_session(id, name, kind, None);
        self.focus_session(id);
    }

    /// Move a session tab by `delta` positions (drag reorder / Alt+Shift+arrows).
    fn reorder_tab(&mut self, id: usize, delta: isize) {
        let Some(from) = self.session_pos(id) else {
            return;
        };
        let to = (from as isize + delta).clamp(0, self.sessions.len() as isize - 1) as usize;
        if to != from {
            let item = self.sessions.remove(from);
            self.sessions.insert(to, item);
            self.rebuild_session_index();
            self.persist_quiet();
        }
    }

    fn apply_actions(&mut self, actions: Vec<UiAction>) {
        for a in actions {
            match a {
                UiAction::OpenProfile(i) => self.open_profile(i),
                UiAction::EditProfile(i) => {
                    if let Some(p) = self.profiles.get(i).cloned() {
                        self.editor = Some(EditorState::from_profile(i, &p));
                    }
                }
                UiAction::DuplicateProfile(i) => {
                    if let Some(p) = self.profiles.get(i).cloned() {
                        self.editor = Some(EditorState::duplicate_from_profile(&p, &self.profiles));
                    }
                }
                UiAction::DeleteProfile(i) => self.confirm_delete = Some(i),
                UiAction::NewProfile => self.editor = Some(EditorState::new()),
                UiAction::ToggleEnv(key) => {
                    if !self.collapsed_envs.remove(&key) {
                        self.collapsed_envs.insert(key);
                    }
                }
                UiAction::NewTab => self.new_local(),
                UiAction::FocusTab(id) => self.focus_session(id),
                UiAction::ClearAttention(id) => self.clear_attention(id),
                UiAction::SnoozeAttention(id) => self.snooze_attention(id),
                UiAction::CloseTab(id) => self.close_session(id),
                UiAction::ToggleSidebar => {
                    self.sidebar_open = !self.sidebar_open;
                    self.persist_quiet();
                }
                UiAction::OpenPalette => self.palette = Some(PaletteState::open()),
                UiAction::ToggleVoice => {
                    if self.settings.voice_enabled {
                        self.voice.open = !self.voice.open;
                        self.persist_quiet();
                    }
                }
                UiAction::StopSpeaking => {
                    self.voice.tts.stop();
                    self.voice.last_spoken = None;
                }
                UiAction::FocusPane(id) => self.focus_session(id),
                UiAction::Split(dir) => self.split_focused(dir),
                UiAction::SplitPane(id, dir) => {
                    if self.layout.as_ref().is_some_and(|l| l.contains(id)) {
                        self.active = Some(id);
                    }
                    self.split_focused(dir);
                }
                UiAction::ToggleZoom => self.toggle_zoom(),
                UiAction::ZoomPane(id) => {
                    if self.layout.as_ref().is_some_and(|l| l.contains(id)) {
                        self.active = Some(id);
                    }
                    self.toggle_zoom();
                }
                UiAction::RestoreWorkspace => self.restore_workspace(),
                UiAction::OpenHistory => self.history_ui.open(),
                UiAction::OpenWorkspace(idx) => self.open_workspace(idx),
                UiAction::NewWorkspace => {
                    self.workspace_editor = Some(WorkspaceEditor::new());
                }
                UiAction::EditWorkspace(idx) => {
                    if let Some(ws) = self.workspaces.get(idx).cloned() {
                        self.workspace_editor = Some(WorkspaceEditor::from_workspace(idx, &ws));
                    }
                }
                UiAction::DeleteWorkspace(idx) => {
                    if idx < self.workspaces.len() {
                        self.workspaces.remove(idx);
                        let _ = self.persist_profiles();
                    }
                }
                UiAction::OpenTmux => self.open_tmux_dialog(),
                UiAction::ToggleShortcuts => {
                    self.shortcuts_open = !self.shortcuts_open;
                }
                UiAction::OpenSettings => self.open_settings_dialog(),
                UiAction::OpenSearch => self.open_search_dialog(),
                UiAction::OpenFiles => self.open_files_dialog(),
                UiAction::ToggleExplorer => self.toggle_explorer(),
                UiAction::OpenTunnels => self.open_tunnels_dialog(),
                UiAction::OpenMonitor => self.open_monitor_dialog(),
                UiAction::OpenKnownHosts => self.open_known_hosts_dialog(),
                UiAction::OpenAgents => self.open_agents_dialog(),
                UiAction::OpenApprovals => self.tools.approvals_open = true,
                UiAction::OpenAi => self.open_ai_dialog(),
                UiAction::OpenMcp => self.open_mcp_dialog(),
                UiAction::OpenEc2 => self.open_ec2_dialog(),
                UiAction::ReconnectSession(id) => self.reconnect_session(id),
                UiAction::LayoutPreset(preset) => self.apply_layout_preset(preset),
                UiAction::FontBigger => self.change_active_font(1.0),
                UiAction::FontSmaller => self.change_active_font(-1.0),
                UiAction::RunTemplate(idx) => {
                    if let Some(t) = self.settings.templates.get(idx).cloned() {
                        self.send_to_active(&t.command);
                    }
                }
                UiAction::ImportSshConfig => {
                    match crate::ssh_config::import_default(&self.profiles) {
                        Ok(new_profiles) if new_profiles.is_empty() => {
                            self.notice =
                                Some(("SSH config: no new hosts found".into(), Instant::now()));
                        }
                        Ok(new_profiles) => {
                            let names: Vec<String> =
                                new_profiles.iter().map(|p| p.name.clone()).collect();
                            let n = new_profiles.len();
                            self.profiles.extend(new_profiles);
                            match self.persist_profiles() {
                                Ok(()) => {
                                    self.notice = Some((
                                        format!("Imported {n} SSH host(s): {}", names.join(", ")),
                                        Instant::now(),
                                    ));
                                }
                                Err(e) => {
                                    self.notice = Some((
                                        format!("SSH import save failed: {e}"),
                                        Instant::now(),
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            self.notice = Some((format!("SSH config import: {e}"), Instant::now()));
                        }
                    }
                }
                UiAction::ExportSessionLog => {
                    let Some(id) = self.active else { continue };
                    let Some(idx) = self.session_pos(id) else {
                        continue;
                    };
                    let sess = &self.sessions[idx];
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let safe: String = sess
                        .name
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    let dir = std::env::var("DECKTERM_EXPORT_DIR")
                        .ok()
                        .filter(|d| !d.trim().is_empty())
                        .map(std::path::PathBuf::from)
                        .or_else(dirs::download_dir)
                        .or_else(dirs::home_dir)
                        .unwrap_or_else(|| {
                            self.cfg_path
                                .parent()
                                .unwrap_or(std::path::Path::new("."))
                                .to_path_buf()
                        });
                    let path = dir.join(format!("deckterm-{safe}-{stamp}.log"));
                    match std::fs::write(&path, sess.output_text.as_bytes()) {
                        Ok(()) => {
                            self.notice = Some((
                                format!("Session log exported: {}", path.display()),
                                Instant::now(),
                            ));
                            self.voice.last_spoken = Some(path.to_string_lossy().into_owned());
                        }
                        Err(e) => {
                            self.notice = Some((format!("Export log failed: {e}"), Instant::now()));
                        }
                    }
                }
                UiAction::ReorderTab { id, delta } => self.reorder_tab(id, delta),
                UiAction::OpenTunnel(idx) => {
                    if let Some(t) = self.tunnels.get(idx).cloned() {
                        if self.tunnel_stops.remove(&t.name).is_some() {
                            self.persist_quiet();
                        } else if let Some(p) =
                            self.profiles.iter().find(|p| p.name == t.profile).cloned()
                        {
                            let started = {
                                let _guard = self.rt.enter();
                                tunnel::start(t.clone(), p)
                            };
                            match started {
                                Ok(stop) => {
                                    self.tunnel_stops.insert(t.name.clone(), stop);
                                    self.tools.tunnels_error = None;
                                    self.persist_quiet();
                                }
                                Err(e) => self.tools.tunnels_error = Some(e),
                            }
                        } else {
                            self.tools.tunnels_error = Some(format!(
                                "profile '{}' not found for tunnel '{}'",
                                t.profile, t.name
                            ));
                        }
                    }
                }
            }
        }
    }

    // ---- voice mode --------------------------------------------------------

    fn start_listening(&mut self) {
        if self.voice.listening {
            return;
        }
        self.voice.stt_error = None;
        let started = if self.voice.noise_suppression {
            SttSession::start()
        } else {
            SttSession::start_raw()
        };
        match started {
            Ok(session) => {
                self.voice.stt = Some(session);
                self.voice.listening = true;
            }
            Err(e) => {
                self.voice.stt_error = Some(voice::friendly_stt_error(&e));
                self.voice.listening = false;
            }
        }
    }

    fn stop_listening(&mut self, flush: bool) {
        self.voice.ptt_release_at = None;
        if let Some(mut session) = self.voice.stt.take() {
            session.stop();
        }
        self.voice.listening = false;
        if flush {
            let text = self.voice.transcript.trim().to_string();
            self.voice.transcript.clear();
            if !text.is_empty() {
                self.submit_voice_text(text);
            }
        }
    }

    /// Route voice/transcript text to the active terminal, asking for
    /// confirmation first when it looks destructive.
    fn submit_voice_text(&mut self, text: String) {
        let t = text.trim().to_string();
        if t.is_empty() {
            return;
        }
        if voice::needs_confirmation(&t) {
            self.push_approval("Voice / history command", t.clone(), Some(t));
            self.tools.approvals_open = true;
        } else {
            self.send_to_active(&t);
        }
    }

    fn send_to_active(&mut self, text: &str) {
        let Some(id) = self.active else {
            return;
        };
        let session_name = self
            .sessions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let cmd = text.trim().to_string();
        if !cmd.is_empty() {
            self.record_history(cmd, &session_name);
        }
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(b'\r');
        let now = Instant::now();
        if let Some(idx) = self.session_pos(id)
            && let Some(s) = self.sessions.get_mut(idx)
        {
            s.scroll = 0;
            s.parser.screen_mut().set_scrollback(0);
            let _ = s.in_tx.send(bytes);
            s.attention.on_user_input(now);
            s.attention_recheck_at = None;
        }
        self.last_activity = now;
    }

    /// Per-frame voice pipeline: voice list, dictation events, push-to-talk
    /// (F9), and automatic reading of new terminal output once it goes quiet.
    /// Inert unless Voice mode is enabled in Settings.
    fn process_voice(&mut self, ctx: &egui::Context) {
        if !self.settings.voice_enabled {
            return;
        }
        if let Some(rx) = &self.voice.voices_rx {
            if let Ok(v) = rx.try_recv() {
                self.voice.voices = v;
                self.voice.voices_rx = None;
            }
        }

        // Dictation results.
        let mut events: Vec<SttEvent> = Vec::new();
        if let Some(session) = &self.voice.stt {
            while let Ok(ev) = session.rx.try_recv() {
                events.push(ev);
            }
        }
        let mut ended = false;
        for ev in events {
            match ev {
                SttEvent::Ready => self.voice.stt_error = None,
                SttEvent::Transcript(text) => {
                    if !self.voice.transcript.is_empty() && !self.voice.transcript.ends_with(' ') {
                        self.voice.transcript.push(' ');
                    }
                    self.voice.transcript.push_str(&text);
                    if self.voice.auto_send {
                        let t = std::mem::take(&mut self.voice.transcript);
                        self.submit_voice_text(t);
                    }
                }
                SttEvent::Error(e) => self.voice.stt_error = Some(e),
                SttEvent::Ended => ended = true,
            }
        }
        if ended {
            self.voice.listening = false;
            self.voice.stt = None;
            if self.voice.auto_send {
                let t = std::mem::take(&mut self.voice.transcript);
                if !t.trim().is_empty() {
                    self.submit_voice_text(t);
                }
            }
        }

        // Push-to-talk: hold F9 to talk; a short grace period after release
        // lets the recognizer emit its final phrase.
        let modal = self.editor.is_some()
            || self.confirm_delete.is_some()
            || self.voice.confirm_send.is_some()
            || self.palette.is_some();
        let text_focused = ctx.memory(|m| m.focused().is_some());
        let f9 = ctx.input(|i| i.key_down(egui::Key::F9));
        if f9 && !self.voice.ptt_started && !modal && !text_focused {
            self.voice.ptt_started = true;
            self.start_listening();
        }
        if !f9 && self.voice.ptt_started {
            self.voice.ptt_started = false;
            if self.voice.listening {
                self.voice.ptt_release_at = Some(Instant::now() + Duration::from_millis(450));
            }
        }
        if let Some(deadline) = self.voice.ptt_release_at {
            if Instant::now() >= deadline {
                self.stop_listening(true);
            }
        }

        // When switching sessions, mark the newly visible screen as already
        // considered so stale output is never read.
        let active = self.active;
        if active != self.voice.last_active {
            self.voice.last_active = active;
            if let Some(id) = active
                && let Some(idx) = self.session_pos(id)
            {
                let s = &mut self.sessions[idx];
                let screen = s.parser.screen().contents();
                if !screen.trim().is_empty() {
                    voice::prime_seen(&screen, &mut s.spoken_seen);
                    s.voice_primed = true;
                }
                s.voice_output_at = Some(s.last_output);
            }
        }

        // Auto-read: speak new lines of the active session after output has
        // been idle for a moment.
        let mode = self.voice.mode;
        let muted = self.voice.muted;
        let auto_read = self.voice.auto_read;
        if auto_read && mode != ReadingMode::Off {
            let speech = if let Some(id) = active
                && let Some(idx) = self.session_pos(id)
            {
                let s = &mut self.sessions[idx];
                if !s.voice_primed {
                    // Prime on the first non-empty screen so the shell
                    // banner / startup output is never read aloud.
                    let screen = s.parser.screen().contents();
                    if !screen.trim().is_empty() {
                        voice::prime_seen(&screen, &mut s.spoken_seen);
                        s.voice_primed = true;
                    }
                    s.voice_output_at = Some(s.last_output);
                    None
                } else if !s.closed
                    && s.voice_output_at != Some(s.last_output)
                    && s.last_output.elapsed() >= Duration::from_millis(700)
                {
                    // Only rescan the grid once per output burst after it has
                    // gone quiet; an idle terminal no longer allocates a full
                    // screen string every frame.
                    let screen = s.parser.screen().contents();
                    let speech = voice::speakable_new_output(&screen, &mut s.spoken_seen, mode);
                    s.voice_output_at = Some(s.last_output);
                    speech
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(text) = speech {
                if !muted {
                    let priority = voice::is_priority_speech(&text);
                    let voice_name = self.voice.selected_voice.clone();
                    self.voice
                        .tts
                        .speak(text.clone(), priority, &voice_name, self.voice.rate);
                    self.voice.last_spoken = Some(text);
                }
            }
        }
    }

    /// All command-palette entries matching `query` (fuzzy, case-insensitive).
    fn palette_items(&self, query: &str) -> Vec<PaletteItem> {
        let q = query.trim().to_lowercase();
        let mut items: Vec<PaletteItem> = Vec::new();
        let mut push = |label: String, hint: String, action: UiAction| {
            let hay = label.to_lowercase();
            if q.is_empty() || fuzzy_match(&hay, &q) {
                items.push(PaletteItem {
                    label,
                    hint,
                    action,
                });
            }
        };
        push(
            "New local session".into(),
            "Ctrl+Shift+N".into(),
            UiAction::NewTab,
        );
        push(
            "New saved session…".into(),
            String::new(),
            UiAction::NewProfile,
        );
        push(
            format!(
                "{} sidebar",
                if self.sidebar_open { "Hide" } else { "Show" }
            ),
            "Ctrl+B".into(),
            UiAction::ToggleSidebar,
        );
        if self.settings.voice_enabled {
            push(
                format!(
                    "{} voice panel",
                    if self.voice.open { "Hide" } else { "Show" }
                ),
                "Ctrl+Shift+U".into(),
                UiAction::ToggleVoice,
            );
            push(
                "Stop speaking".into(),
                String::new(),
                UiAction::StopSpeaking,
            );
        }
        push(
            "Increase terminal font size".into(),
            "Ctrl+=".into(),
            UiAction::FontBigger,
        );
        push(
            "Decrease terminal font size".into(),
            "Ctrl+-".into(),
            UiAction::FontSmaller,
        );
        push(
            "Import SSH config hosts…".into(),
            "~/.ssh/config".into(),
            UiAction::ImportSshConfig,
        );
        push(
            "Export active session log".into(),
            "".into(),
            UiAction::ExportSessionLog,
        );
        push("Settings…".into(), "Ctrl+,".into(), UiAction::OpenSettings);
        push(
            "Search terminal output…".into(),
            "Ctrl+Shift+F".into(),
            UiAction::OpenSearch,
        );
        push(
            "Remote files (SFTP)…".into(),
            String::new(),
            UiAction::OpenFiles,
        );
        push(
            "Remote files & editor".into(),
            "Ctrl+Shift+O".into(),
            UiAction::ToggleExplorer,
        );
        push(
            "Port forwarding (tunnels)…".into(),
            String::new(),
            UiAction::OpenTunnels,
        );
        push(
            "Remote monitoring…".into(),
            String::new(),
            UiAction::OpenMonitor,
        );
        push("Agent manager…".into(), String::new(), UiAction::OpenAgents);
        push(
            format!("Approval Center ({})", self.tools.approvals.len()),
            "Ctrl+Shift+Y".into(),
            UiAction::OpenApprovals,
        );
        push(
            "AI assistant…".into(),
            "Ctrl+Shift+A".into(),
            UiAction::OpenAi,
        );
        push("MCP tools…".into(), String::new(), UiAction::OpenMcp);
        push("EC2 / SSM…".into(), String::new(), UiAction::OpenEc2);
        for (idx, t) in self.settings.templates.iter().enumerate() {
            push(
                format!("Template: {}", t.name),
                t.command.clone(),
                UiAction::RunTemplate(idx),
            );
        }
        push(
            "Keyboard shortcuts".into(),
            "F1".into(),
            UiAction::ToggleShortcuts,
        );
        push(
            "Split pane side-by-side".into(),
            "Ctrl+Shift+D".into(),
            UiAction::Split(SplitDir::Vertical),
        );
        push(
            "Split pane stacked".into(),
            "Ctrl+Shift+E".into(),
            UiAction::Split(SplitDir::Horizontal),
        );
        push(
            "Toggle pane zoom".into(),
            "Alt+Enter".into(),
            UiAction::ToggleZoom,
        );
        push(
            "Restore workspace".into(),
            "Ctrl+Shift+R".into(),
            UiAction::RestoreWorkspace,
        );
        push(
            "Open command history".into(),
            "Ctrl+Shift+H".into(),
            UiAction::OpenHistory,
        );
        push(
            "Remote tmux sessions…".into(),
            "SSH host".into(),
            UiAction::OpenTmux,
        );
        for (idx, ws) in self.workspaces.iter().enumerate() {
            push(
                format!("Open workspace: {}", ws.name),
                format!("{} sessions", ws.sessions.len()),
                UiAction::OpenWorkspace(idx),
            );
            push(
                format!("Edit workspace: {}", ws.name),
                String::new(),
                UiAction::EditWorkspace(idx),
            );
        }
        for (idx, s) in self.sessions.iter().enumerate() {
            push(
                format!("Switch to {}", s.name),
                format!("Ctrl+{}", idx + 1),
                UiAction::FocusTab(s.id),
            );
            push(
                format!("Close {}", s.name),
                String::new(),
                UiAction::CloseTab(s.id),
            );
        }
        for (idx, p) in self.profiles.iter().enumerate() {
            push(
                format!("Open saved session: {}", p.name),
                shell_label(p),
                UiAction::OpenProfile(idx),
            );
            push(
                format!("Edit saved session: {}", p.name),
                String::new(),
                UiAction::EditProfile(idx),
            );
        }
        items
    }

    fn show_sidebar(&mut self, ctx: &egui::Context, actions: &mut Vec<UiAction>) {
        // Borrow profiles/workspaces directly and keep the small filter string
        // locally during the frame; cloning all saved sessions/workspaces every
        // repaint was expensive with many profiles.
        let mut filter = std::mem::take(&mut self.filter);
        let collapsed_envs = std::mem::take(&mut self.collapsed_envs);
        let profiles = &self.profiles;
        let workspaces = &self.workspaces;
        // One pass over open sessions instead of scanning all sessions once per
        // saved profile (and twice for active/open flags).
        let mut open_profiles: HashSet<usize> = HashSet::new();
        let mut attention_profiles: HashMap<usize, AttentionKind> = HashMap::new();
        let mut active_profile: Option<usize> = None;
        for s in &self.sessions {
            if !s.closed
                && let Some(pi) = s.profile_idx
            {
                open_profiles.insert(pi);
            }
            let kind = s.attention.kind();
            if kind.has_badge()
                && let Some(pi) = s.profile_idx
            {
                attention_profiles
                    .entry(pi)
                    .and_modify(|k| {
                        if kind > *k {
                            *k = kind;
                        }
                    })
                    .or_insert(kind);
            }
            if Some(s.id) == self.active {
                active_profile = s.profile_idx;
            }
        }
        let mut query = filter.trim().to_lowercase();
        let mut filter_id: Option<egui::Id> = None;
        let mut submit_filter = false;
        let sidebar_open = self.sidebar_open;
        let active_count = self.sessions.iter().filter(|s| !s.closed).count();
        let sidebar_width = self.sidebar_width;
        let sidebar_resp = egui::SidePanel::left("session_sidebar")
            .resizable(true)
            .default_width(sidebar_width)
            .min_width(200.0)
            .max_width(460.0)
            .frame(
                egui::Frame::none()
                    .fill(panel_bg())
                    .inner_margin(egui::Margin::symmetric(12.0, 12.0)),
            )
            .show_animated(ctx, sidebar_open, |ui| {
                // Brand header.
                ui.horizontal(|ui| {
                    icons::logo_widget(ui, 30.0, accent_color(), Color32::WHITE);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("deckterm")
                                .size(17.0)
                                .strong()
                                .color(text_color()),
                        );
                        ui.label(
                            RichText::new(format!(
                                "terminal workspace · v{}",
                                env!("CARGO_PKG_VERSION")
                            ))
                            .size(10.0)
                            .color(text_faint()),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::icon_button(
                            ui,
                            Icon::Sidebar,
                            22.0,
                            "Hide sidebar (Ctrl+B)",
                            text_dim(),
                            row_hover(),
                        )
                        .clicked()
                        {
                            actions.push(UiAction::ToggleSidebar);
                        }
                    });
                });
                ui.add_space(10.0);

                // Command/search row: filter sessions or open the palette.
                ui.horizontal(|ui| {
                    let palette_btn_w = 26.0;
                    let search_icon_w = 18.0;
                    let clear_w = if filter.is_empty() { 0.0 } else { 24.0 };
                    let w = (ui.available_width() - palette_btn_w - search_icon_w - clear_w - 12.0)
                        .max(60.0);
                    icons::icon(ui, Icon::Search, 14.0, text_faint());
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut filter)
                            .hint_text("Search sessions…")
                            .desired_width(w),
                    );
                    filter_id = Some(resp.id);
                    if resp.has_focus() {
                        if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submit_filter = true;
                        }
                        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !filter.is_empty() {
                            filter.clear();
                            resp.surrender_focus();
                            ctx.request_repaint();
                        }
                    }
                    if resp.changed() {
                        query = filter.trim().to_lowercase();
                    }
                    if !filter.is_empty()
                        && icons::icon_button(
                            ui,
                            Icon::Close,
                            20.0,
                            "Clear search",
                            text_dim(),
                            row_hover(),
                        )
                        .clicked()
                    {
                        filter.clear();
                        query.clear();
                        ctx.request_repaint();
                    }
                    if icons::icon_button(
                        ui,
                        Icon::Command,
                        24.0,
                        "Command palette (Ctrl+K)",
                        text_dim(),
                        row_hover(),
                    )
                    .clicked()
                    {
                        actions.push(UiAction::OpenPalette);
                    }
                });
                ui.add_space(8.0);

                // New session button.
                let new_w = ui.available_width();
                if icons::label_button(
                    ui,
                    icons::LabelButton::new(Icon::Plus, "New session", Color32::WHITE)
                        .fill(accent_color())
                        .width(new_w)
                        .height(32.0)
                        .icon_size(15.0)
                        .text_size(12.5)
                        .strong()
                        .rounding(8.0),
                )
                .on_hover_text("Create a saved session")
                .clicked()
                {
                    actions.push(UiAction::NewProfile);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let gap = 6.0;
                    let w = ((ui.available_width() - gap) * 0.5).max(60.0);
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::History, "History", text_color())
                            .fill(card_bg())
                            .width(w)
                            .height(28.0)
                            .icon_size(13.0)
                            .text_size(11.0),
                    )
                    .on_hover_text("Command history (Ctrl+Shift+H)")
                    .clicked()
                    {
                        actions.push(UiAction::OpenHistory);
                    }
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Server, "Remote tmux", text_color())
                            .fill(card_bg())
                            .width(w)
                            .height(28.0)
                            .icon_size(13.0)
                            .text_size(11.0),
                    )
                    .on_hover_text("List/attach/kill tmux sessions on an SSH host")
                    .clicked()
                    {
                        actions.push(UiAction::OpenTmux);
                    }
                });
                ui.add_space(10.0);

                let matches = |p: &Profile| {
                    query.is_empty()
                        || p.name.to_lowercase().contains(&query)
                        || p.host.to_lowercase().contains(&query)
                        || p.user.to_lowercase().contains(&query)
                        || shell_label(p).to_lowercase().contains(&query)
                        || p.environment_label()
                            .is_some_and(|e| e.to_lowercase().contains(&query))
                };
                let shown = profiles.iter().filter(|p| matches(p)).count();
                if submit_filter
                    && let Some((i, _)) = profiles.iter().enumerate().find(|(_, p)| matches(p))
                {
                    actions.push(UiAction::OpenProfile(i));
                    if let Some(id) = filter_id {
                        ui.memory_mut(|m| m.surrender_focus(id));
                    }
                    ctx.request_repaint();
                }

                let footer_h = 70.0;
                let list_h = (ui.available_height() - footer_h).max(80.0);
                egui::ScrollArea::vertical()
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // ---- Environments: saved sessions grouped by label ----
                        ui.horizontal(|ui| {
                            icons::icon(ui, Icon::Layers, 12.0, text_faint());
                            ui.label(
                                RichText::new("ENVIRONMENTS")
                                    .size(10.5)
                                    .strong()
                                    .color(text_faint()),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let count = if query.is_empty() {
                                    format!("{active_count} Active")
                                } else {
                                    format!("{shown} / {}", profiles.len())
                                };
                                ui.label(RichText::new(count).size(10.5).color(text_faint()));
                            });
                        })
                        .response
                        .on_hover_text(
                            "Saved sessions grouped by their Environment label. \
                             Set it in the session editor (e.g. SIT, UAT, PROD).",
                        );
                        ui.add_space(3.0);

                        if profiles.is_empty() {
                            ui.add_space(6.0);
                            ui.label(RichText::new("No saved sessions yet.").color(text_dim()));
                            ui.label(
                                RichText::new("Click “+ New session” to create one.")
                                    .color(text_faint())
                                    .size(12.0),
                            );
                        } else if shown == 0 {
                            ui.add_space(6.0);
                            ui.label(RichText::new("No matches.").color(text_dim()));
                            if ui.small_button("Clear search").clicked() {
                                filter.clear();
                            }
                        } else {
                            let groups = group_profiles_by_environment(profiles, |p| matches(p));
                            for group in &groups {
                                let key = env_key(group.name.as_deref());
                                // A search shows every matching group expanded.
                                let collapsed = query.is_empty() && collapsed_envs.contains(&key);
                                draw_env_header(
                                    ui,
                                    group.name.as_deref(),
                                    group.indices.len(),
                                    collapsed,
                                    actions,
                                );
                                if !collapsed {
                                    for &i in &group.indices {
                                        let p = &profiles[i];
                                        draw_session_row(
                                            ui,
                                            p,
                                            open_profiles.contains(&i),
                                            active_profile == Some(i),
                                            attention_profiles.get(&i).copied(),
                                            i,
                                            actions,
                                        );
                                    }
                                }
                            }
                        }
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // ---- Workspace presets: launch several sessions together ----
                        ui.horizontal(|ui| {
                            icons::icon(ui, Icon::Play, 12.0, text_faint());
                            ui.label(
                                RichText::new("WORKSPACE PRESETS")
                                    .size(10.5)
                                    .strong()
                                    .color(text_faint()),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if icons::label_button(
                                    ui,
                                    icons::LabelButton::new(Icon::Plus, "Preset", text_dim())
                                        .height(20.0)
                                        .icon_size(11.0)
                                        .text_size(10.5)
                                        .frame(false),
                                )
                                .on_hover_text(
                                    "Create a preset that opens several sessions together in split panes",
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::NewWorkspace);
                                }
                            });
                        })
                        .response
                        .on_hover_text(
                            "A workspace preset is a one-click launch: it opens the chosen \
                             sessions side by side. It does not group or move saved sessions — \
                             use each session's Environment for grouping.",
                        );
                        ui.add_space(2.0);
                        for (i, ws) in workspaces.iter().enumerate() {
                            draw_workspace_row(ui, ws, i, actions);
                        }
                        if workspaces.is_empty() {
                            ui.label(
                                RichText::new("None yet — launch several sessions at once.")
                                    .size(10.5)
                                    .color(text_faint()),
                            );
                        }
                    });

                // Machine footer, anchored to the bottom of the sidebar
                // without overlapping the scrollable session list.
                if ui.available_height() > footer_h {
                    ui.add_space(ui.available_height() - footer_h);
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    icons::icon(ui, Icon::Monitor, 11.0, text_faint());
                    ui.label(
                        RichText::new("LOCAL MACHINE · WINDOWS")
                            .size(10.0)
                            .strong()
                            .color(text_faint()),
                    );
                });
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    icons::icon(ui, Icon::Edit, 11.0, text_faint());
                    ui.label(
                        RichText::new("Click to open · Edit · delete")
                            .size(10.5)
                            .color(text_faint()),
                    );
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    icons::icon(ui, Icon::Terminal, 11.0, accent_color());
                    ui.label(
                        RichText::new(format!("deckterm v{}", env!("CARGO_PKG_VERSION")))
                            .size(10.0)
                            .color(text_faint()),
                    );
                });
            });
        self.filter = filter;
        self.collapsed_envs = collapsed_envs;
        if let Some(resp) = sidebar_resp {
            let new_w = resp.response.rect.width().clamp(200.0, 460.0);
            if (new_w - self.sidebar_width).abs() > 1.0
                && ctx.input(|i| i.pointer.primary_released())
            {
                self.sidebar_width = new_w;
                self.persist_quiet();
            }
        }
    }

    fn show_tabs(&mut self, ctx: &egui::Context, actions: &mut Vec<UiAction>) {
        let open_count = self.sessions.iter().filter(|s| !s.closed).count();
        let active = self.active;
        let scroll_active = self.last_tab_scroll_active != active;
        self.last_tab_scroll_active = active;
        let sessions = &self.sessions;
        let sidebar_open = self.sidebar_open;
        let voice_enabled = self.settings.voice_enabled;
        let voice_open = voice_enabled && self.voice.open;
        let voice_busy = voice_enabled && (self.voice.listening || self.voice.tts.is_speaking());
        let attention_kinds: Vec<AttentionKind> = sessions
            .iter()
            .filter_map(|s| s.attention.has_attention().then_some(s.attention.kind()))
            .collect();
        let attention_count = attention_kinds.len();
        let attention_kind = attention_kinds
            .iter()
            .copied()
            .max()
            .unwrap_or(AttentionKind::None);
        let attention_top = sessions
            .iter()
            .filter(|s| s.attention.has_attention())
            .max_by_key(|s| s.attention.kind());
        let attention_id = attention_top.map(|s| s.id);
        let attention_reason = attention_top
            .map(|s| {
                format!(
                    "{} — {} ({})",
                    s.name,
                    s.attention.reason(),
                    s.attention.source_label()
                )
            })
            .unwrap_or_default();
        let mut tab_rects: Vec<(usize, Rect)> = Vec::new();
        let mut drag_stop: Option<(usize, Pos2)> = None;
        egui::TopBottomPanel::top("tabs_bar")
            .frame(
                egui::Frame::none()
                    .fill(app_bg())
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                // Row 1: workspace title + command palette entry point.
                ui.horizontal(|ui| {
                    if !sidebar_open
                        && icons::label_button(
                            ui,
                            icons::LabelButton::new(Icon::Sidebar, "Sessions", text_color())
                                .height(25.0)
                                .icon_size(14.0)
                                .text_size(11.5)
                                .fill(card_bg()),
                        )
                        .on_hover_text("Show sidebar (Ctrl+B)")
                        .clicked()
                    {
                        actions.push(UiAction::ToggleSidebar);
                    }
                    icons::icon(ui, Icon::Monitor, 16.0, text_dim());
                    ui.label(
                        RichText::new("Local machine")
                            .size(15.0)
                            .strong()
                            .color(text_color()),
                    );
                    ui.label(
                        RichText::new(format!("· {open_count} active"))
                            .size(12.0)
                            .color(text_dim()),
                    );
                    if let Some(attn_id) = attention_id {
                        let label = if attention_count > 1 {
                            format!("{} ({})", attention_kind.label(), attention_count)
                        } else {
                            attention_kind.label().to_string()
                        };
                        if icons::label_button(
                            ui,
                            icons::LabelButton::new(
                                Icon::Bell,
                                &label,
                                attention_fg_for(attention_kind),
                            )
                            .fill(attention_color(attention_kind))
                            .height(24.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .strong()
                            .rounding(12.0),
                        )
                        .on_hover_text(format!(
                            "{attention_reason} — click to open and clear"
                        ))
                        .clicked()
                        {
                            actions.push(UiAction::FocusTab(attn_id));
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::label_button(
                            ui,
                            icons::LabelButton::new(Icon::Search, "Search", text_dim())
                                .height(25.0)
                                .icon_size(14.0)
                                .text_size(11.5)
                                .frame(false),
                        )
                        .on_hover_text("Command palette (Ctrl+K)")
                        .clicked()
                        {
                            actions.push(UiAction::OpenPalette);
                        }
                        icons::menu_button(ui, Icon::Layout, "Layouts", text_dim(), |ui| {
                            for preset in LayoutPreset::ALL {
                                let count = preset.panes();
                                let label = format!(
                                    "{}  · {} pane{}",
                                    preset.label(),
                                    count,
                                    if count == 1 { "" } else { "s" }
                                );
                                if icons::menu_item(ui, layout_icon(preset), &label, text_color())
                                    .clicked()
                                {
                                    actions.push(UiAction::LayoutPreset(preset));
                                    ui.close_menu();
                                }
                            }
                        });
                        icons::menu_button(ui, Icon::Tools, "Tools", text_dim(), |ui| {
                            let items: [(Icon, &str, UiAction); 12] = [
                                (Icon::Settings, "Settings…", UiAction::OpenSettings),
                                (Icon::Folder, "Remote files & editor", UiAction::ToggleExplorer),
                                (Icon::Folder, "Remote files (SFTP)…", UiAction::OpenFiles),
                                (Icon::Link, "Port forwarding…", UiAction::OpenTunnels),
                                (Icon::Activity, "Monitoring…", UiAction::OpenMonitor),
                                (Icon::Shield, "Known hosts…", UiAction::OpenKnownHosts),
                                (Icon::Bot, "Agents (Claude / Codex)…", UiAction::OpenAgents),
                                (Icon::CheckCircle, "Approval Center…", UiAction::OpenApprovals),
                                (Icon::Sparkles, "AI assistant…", UiAction::OpenAi),
                                (Icon::Tools, "MCP tools…", UiAction::OpenMcp),
                                (Icon::Cloud, "EC2 / SSM…", UiAction::OpenEc2),
                                (Icon::Search, "Search output…", UiAction::OpenSearch),
                            ];
                            for (ic, label, act) in items {
                                if icons::menu_item(ui, ic, label, text_color()).clicked() {
                                    actions.push(act);
                                    ui.close_menu();
                                }
                            }
                        });
                        if icons::label_button(
                            ui,
                            icons::LabelButton::new(Icon::Keyboard, "Shortcuts", text_dim())
                                .height(25.0)
                                .icon_size(14.0)
                                .text_size(11.5)
                                .frame(false),
                        )
                        .on_hover_text("Keyboard shortcuts (F1)")
                        .clicked()
                        {
                            actions.push(UiAction::ToggleShortcuts);
                        }
                        if voice_enabled {
                            let voice_fg = if voice_open { Color32::WHITE } else { text_dim() };
                            let voice_icon = if voice_busy { Icon::Volume } else { Icon::Mic };
                            let mut voice_btn =
                                icons::LabelButton::new(voice_icon, "Voice", voice_fg)
                                    .height(26.0)
                                    .icon_size(14.0)
                                    .text_size(11.5)
                                    .rounding(14.0);
                            if voice_open {
                                voice_btn = voice_btn.fill(accent_color());
                            } else {
                                voice_btn = voice_btn.frame(false);
                            }
                            if icons::label_button(ui, voice_btn)
                                .on_hover_text(
                                    "Voice panel (experimental · Ctrl+Shift+U) · hold F9 to talk · auto-read responses",
                                )
                                .clicked()
                            {
                                actions.push(UiAction::ToggleVoice);
                            }
                        }
                    });
                });
                ui.add_space(6.0);
                // Row 2: session chips.
                egui::ScrollArea::horizontal().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (
                            id,
                            name,
                            selected,
                            closed,
                            error,
                            running,
                            is_ssh,
                            attention,
                            attention_reason,
                        ) in sessions.iter().map(|s| {
                            (
                                s.id,
                                s.name.as_str(),
                                Some(s.id) == active,
                                s.closed,
                                s.status.starts_with("error"),
                                s.status == "running",
                                s.detail.starts_with("SSH"),
                                s.attention.kind(),
                                s.attention.reason(),
                            )
                        })
                        {
                            let has_attention = attention.has_badge();
                            let dot_color = if has_attention {
                                if selected {
                                    Color32::WHITE
                                } else {
                                    attention_color(attention)
                                }
                            } else if closed {
                                text_dim()
                            } else if error {
                                red_color()
                            } else if running {
                                if selected { Color32::WHITE } else { green_color() }
                            } else {
                                orange_color()
                            };
                            let label_color = if selected {
                                Color32::WHITE
                            } else if closed {
                                text_dim()
                            } else {
                                text_color()
                            };
                            let fill = if selected { accent_color() } else { card_bg() };
                            // Custom-drawn pill with click + drag sense so tabs
                            // can be reordered by dragging them.
                            let galley = ui.painter().layout_no_wrap(
                                name.to_string(),
                                FontId::proportional(13.0),
                                label_color,
                            );
                            let pad_l = 10.0;
                            let dot_w = 8.0;
                            let icon_w = 14.0;
                            let gap = 6.0;
                            let pad_r = 12.0;
                            let attn_w = if has_attention { 16.0 } else { 0.0 };
                            let width = pad_l
                                + dot_w
                                + gap
                                + icon_w
                                + gap
                                + galley.size().x
                                + attn_w
                                + pad_r;
                            let (rect, resp) = ui.allocate_exact_size(
                                Vec2::new(width, 28.0),
                                egui::Sense::click_and_drag(),
                            );
                            if selected && scroll_active {
                                resp.scroll_to_me(Some(egui::Align::Center));
                            }
                            let fill = if resp.hovered() && !selected {
                                row_active()
                            } else {
                                fill
                            };
                            ui.painter().rect_filled(rect, 14.0, fill);
                            let cy = rect.center().y;
                            ui.painter().circle_filled(
                                Pos2::new(rect.left() + pad_l + 4.0, cy),
                                3.2,
                                dot_color,
                            );
                            let ic = if is_ssh { Icon::Server } else { Icon::Terminal };
                            icons::paint(
                                ui.painter(),
                                Rect::from_center_size(
                                    Pos2::new(rect.left() + pad_l + dot_w + gap + icon_w * 0.5, cy),
                                    Vec2::splat(icon_w),
                                ),
                                ic,
                                13.0,
                                if selected { Color32::WHITE } else { text_dim() },
                            );
                            let label_x = rect.left() + pad_l + dot_w + gap + icon_w + gap;
                            let label_w = galley.size().x;
                            ui.painter().galley(
                                Pos2::new(label_x, cy - galley.size().y * 0.5),
                                galley,
                                label_color,
                            );
                            if has_attention {
                                let badge_c = Pos2::new(label_x + label_w + 12.0, cy);
                                ui.painter().circle_filled(
                                    badge_c,
                                    6.5,
                                    if selected {
                                        Color32::WHITE
                                    } else {
                                        attention_color(attention)
                                    },
                                );
                                ui.painter().text(
                                    badge_c,
                                    Align2::CENTER_CENTER,
                                    attention_mark(attention),
                                    FontId::proportional(10.5),
                                    if selected {
                                        accent_color()
                                    } else {
                                        attention_fg_for(attention)
                                    },
                                );
                            }
                            let resp = if has_attention {
                                resp.on_hover_text(format!(
                                    "{} — {} — click to open and clear",
                                    attention.label(),
                                    attention_reason
                                ))
                            } else {
                                resp
                            };
                            if resp.clicked_by(egui::PointerButton::Middle) {
                                actions.push(UiAction::CloseTab(id));
                            } else if resp.clicked() {
                                actions.push(UiAction::FocusTab(id));
                            }
                            if resp.drag_stopped() {
                                if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                                    drag_stop = Some((id, pos));
                                }
                            }
                            if resp.dragged() {
                                let pos = ui.input(|i| i.pointer.interact_pos()).unwrap_or(rect.center());
                                ui.painter().circle_filled(pos, 3.0, accent_color());
                            }
                            tab_rects.push((id, rect));
                            if icons::icon_button(
                                ui,
                                Icon::Close,
                                20.0,
                                "Close session (Ctrl+Shift+W)",
                                if selected { Color32::WHITE } else { text_dim() },
                                row_active(),
                            )
                            .clicked()
                            {
                                actions.push(UiAction::CloseTab(id));
                            }
                            ui.add_space(5.0);
                        }
                        let new_tab = draw_new_tab_button(ui);
                        if new_tab_requested(&new_tab) {
                            actions.push(UiAction::NewTab);
                        }
                    });
                });
            });
        if let Some((id, pos)) = drag_stop {
            let from = sessions.iter().position(|s| s.id == id);
            let target = tab_rects
                .iter()
                .enumerate()
                .min_by(|(_, (_, a)), (_, (_, b))| {
                    let da = (a.center().x - pos.x).abs();
                    let db = (b.center().x - pos.x).abs();
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(i, _)| i);
            if let (Some(from), Some(to)) = (from, target) {
                if from != to {
                    actions.push(UiAction::ReorderTab {
                        id,
                        delta: to as isize - from as isize,
                    });
                }
            }
        }
    }

    fn show_status(&mut self, ctx: &egui::Context) {
        let info = self.records_active_info();
        let open_count = self.sessions.iter().filter(|s| !s.closed).count();
        let detail = self
            .active
            .and_then(|id| self.session_pos(id))
            .and_then(|idx| self.sessions.get(idx))
            .map(|s| match s.shell_state.status_suffix() {
                Some(extra) => format!("{} · {}", s.detail, extra),
                None => s.detail.clone(),
            })
            .unwrap_or_else(|| "Local".into());
        let (cols, rows) = (self.last_cols, self.last_rows);
        let is_ssh = detail.starts_with("SSH");
        let voice_state: Option<(Icon, String, Color32)> = if !self.settings.voice_enabled {
            None
        } else if self.voice.listening {
            Some((Icon::Mic, "Listening".into(), accent_color()))
        } else if self.voice.tts.is_speaking() {
            Some((Icon::Volume, "Speaking".into(), green_color()))
        } else if self.voice.muted {
            Some((Icon::Volume, "Voice muted".into(), orange_color()))
        } else {
            None
        };
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::none()
                    .fill(panel_bg())
                    .inner_margin(egui::Margin::symmetric(12.0, 5.0)),
            )
            .show(ctx, |ui| {
                let compact = ui.available_width() < 560.0;
                ui.horizontal(|ui| match info {
                    Some((name, status, scroll, error)) => {
                        let color = status_color(&status, error);
                        let (badge, _) = status_badge(&status, false);
                        let dot_pos = ui.cursor().left_center() + Vec2::new(4.0, 0.0);
                        ui.painter().circle_filled(dot_pos, 3.5, color);
                        ui.add_space(10.0);
                        icons::icon(
                            ui,
                            if is_ssh { Icon::Server } else { Icon::Monitor },
                            13.0,
                            text_dim(),
                        );
                        if !compact {
                            ui.label(
                                RichText::new(format!("Local · {detail} · Windows"))
                                    .size(11.5)
                                    .color(text_dim()),
                            );
                            ui.label(RichText::new("·").size(11.5).color(text_faint()));
                        }
                        ui.label(RichText::new(name).strong().size(11.5).color(text_color()));
                        ui.label(RichText::new(format!("· {badge}")).size(11.5).color(color));
                        if scroll > 0 && !compact {
                            ui.label(
                                RichText::new(format!("· scrollback +{scroll} (type to return)"))
                                    .size(11.5)
                                    .color(orange_color()),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("UTF-8 · {cols}×{rows}"))
                                    .size(11.0)
                                    .color(text_faint()),
                            );
                            if let Some((ic, label, color)) = &voice_state {
                                ui.label(RichText::new(label).size(11.0).color(*color));
                                icons::icon(ui, *ic, 12.0, *color);
                            }
                            if !compact {
                                let ready = self
                                    .notice
                                    .as_ref()
                                    .filter(|(_, at)| at.elapsed() < Duration::from_secs(8))
                                    .map(|(msg, _)| msg.as_str())
                                    .unwrap_or("Ready");
                                ui.label(
                                    RichText::new(format!("Sessions: {open_count} · {ready}"))
                                        .size(11.0)
                                        .color(text_dim()),
                                );
                            }
                        });
                    }
                    None => {
                        ui.label(
                            RichText::new("No active session")
                                .size(11.5)
                                .color(text_dim()),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("UTF-8 · {cols}×{rows}"))
                                    .size(11.0)
                                    .color(text_faint()),
                            );
                            if let Some((ic, label, color)) = &voice_state {
                                ui.label(RichText::new(label).size(11.0).color(*color));
                                icons::icon(ui, *ic, 12.0, *color);
                            }
                        });
                    }
                });
            });
    }

    fn records_active_info(&self) -> Option<(String, String, usize, bool)> {
        let id = self.active?;
        let idx = self.session_pos(id)?;
        let s = self.sessions.get(idx)?;
        let status = if s.closed {
            "closed".to_string()
        } else {
            s.status.clone()
        };
        let error = s.status.starts_with("error");
        Some((s.name.clone(), status, s.scroll, error))
    }

    fn show_terminal(&mut self, ctx: &egui::Context, actions: &mut Vec<UiAction>) {
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(bg_color()))
            .show(ctx, |ui| {
                let full = ui.available_rect_before_wrap();
                let Some(layout) = self.layout.clone() else {
                    ui.vertical_centered(|ui| {
                        ui.add_space((full.height() * 0.22).max(36.0));
                        icons::logo_widget(ui, 60.0, accent_color(), Color32::WHITE);
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("No session open")
                                .size(22.0)
                                .strong()
                                .color(text_color()),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Pick a saved session from the sidebar, or open the command palette with Ctrl+K.",
                            )
                            .size(13.0)
                            .color(text_dim()),
                        );
                        ui.add_space(18.0);
                        let open_local = icons::label_button(
                            ui,
                            icons::LabelButton::new(
                                Icon::Terminal,
                                "Open local shell",
                                Color32::WHITE,
                            )
                            .fill(accent_color())
                            .width(210.0)
                            .height(36.0)
                            .icon_size(15.0)
                            .text_size(13.0)
                            .strong()
                            .rounding(8.0),
                        );
                        if new_tab_requested(&open_local) {
                            actions.push(UiAction::NewTab);
                        }
                        ui.add_space(8.0);
                        if icons::label_button(
                            ui,
                            icons::LabelButton::new(Icon::Server, "New saved session", text_color())
                                .fill(card_bg())
                                .width(210.0)
                                .height(32.0)
                                .icon_size(14.0)
                                .text_size(12.0)
                                .rounding(8.0),
                        )
                        .clicked()
                        {
                            actions.push(UiAction::NewProfile);
                        }
                    });
                    return;
                };
                // Repair the active/layout invariant if needed.
                if let Some(id) = self.active {
                    if !layout.contains(id) {
                        self.active = layout
                            .ids()
                            .first()
                            .copied()
                            .or_else(|| self.sessions.first().map(|s| s.id));
                    }
                } else {
                    self.active = layout
                        .ids()
                        .first()
                        .copied()
                        .or_else(|| self.sessions.first().map(|s| s.id));
                }

                let area = workspace::RectF {
                    x: full.min.x,
                    y: full.min.y,
                    w: full.width(),
                    h: full.height(),
                };
                let mut leaves: Vec<workspace::LeafRect> = Vec::new();
                let mut dividers: Vec<workspace::Divider> = Vec::new();
                if self.zoomed {
                    if let Some(id) = self.active {
                        leaves.push(workspace::LeafRect {
                            id,
                            rect: area,
                            path: Vec::new(),
                        });
                    }
                } else {
                    workspace::compute(&layout, area, &mut leaves, &mut dividers);
                }

                // Draggable dividers between panes.
                let mut divider_released = false;
                for div in &dividers {
                    let drect = Rect::from_min_size(
                        Pos2::new(div.rect.x, div.rect.y),
                        Vec2::new(div.rect.w, div.rect.h),
                    );
                    let resp = ui.interact(
                        drect,
                        ui.id().with(("pane_divider", div.path.clone())),
                        egui::Sense::drag(),
                    );
                    let hovered = resp.hovered() || resp.dragged();
                    ui.painter().rect_filled(
                        drect,
                        0.0,
                        if hovered { accent_color() } else { border_color() },
                    );
                    if hovered {
                        ui.ctx().set_cursor_icon(match div.dir {
                            SplitDir::Vertical => egui::CursorIcon::ResizeHorizontal,
                            SplitDir::Horizontal => egui::CursorIcon::ResizeVertical,
                        });
                    }
                    if resp.dragged() && div.span > 1.0 {
                        let delta = resp.drag_delta();
                        let d = match div.dir {
                            SplitDir::Vertical => delta.x,
                            SplitDir::Horizontal => delta.y,
                        };
                        if d != 0.0 {
                            if let Some(layout) = &self.layout {
                                self.layout = Some(layout.adjust_ratio(&div.path, d / div.span));
                            }
                        }
                    }
                    if resp.drag_stopped() {
                        divider_released = true;
                    }
                }
                if divider_released {
                    self.persist_quiet();
                }

                for leaf in &leaves {
                    let rect = Rect::from_min_size(
                        Pos2::new(leaf.rect.x, leaf.rect.y),
                        Vec2::new(leaf.rect.w, leaf.rect.h),
                    );
                    let focused = self.active == Some(leaf.id);
                    let zoomed = self.zoomed;
                    self.draw_pane(ui, rect, leaf.id, focused, zoomed, actions);
                }
            });
    }

    /// Draw one terminal pane: header with session identity + badge + pane
    /// toolbar (split/zoom/close), vt100 grid, scrollback and overlays.
    #[allow(clippy::too_many_arguments)]
    fn draw_pane(
        &mut self,
        ui: &egui::Ui,
        full: Rect,
        id: usize,
        focused: bool,
        zoomed: bool,
        actions: &mut Vec<UiAction>,
    ) {
        let Some(idx) = self.session_pos(id) else {
            return;
        };
        let settings_open = self.tools.settings_open;
        let draft_font = self.tools.settings_draft.font_size;
        let (name, stat, closed, detail, font_size, attention, attention_reason) = {
            let s = &self.sessions[idx];
            (
                s.name.clone(),
                s.status.clone(),
                s.closed,
                s.detail.clone(),
                effective_pane_font_size(s.font_size, settings_open, draft_font),
                s.attention.kind(),
                format!("{} ({})", s.attention.reason(), s.attention.source_label()),
            )
        };
        let has_attention = attention.has_badge();
        let painter_all = ui.painter_at(full);
        painter_all.rect_filled(full, 0.0, bg_color());
        let header_h = if full.height() > 80.0 { 34.0 } else { 0.0 };
        let rect = if header_h > 0.0 {
            let header = Rect::from_min_size(full.min, Vec2::new(full.width(), header_h));
            painter_all.rect_filled(header, 0.0, card_bg());
            painter_all.line_segment(
                [
                    Pos2::new(header.left(), header.bottom() - 0.5),
                    Pos2::new(header.right(), header.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, border_color()),
            );
            let title_icon = if detail.starts_with("SSH") {
                Icon::Server
            } else {
                Icon::Terminal
            };
            icons::paint(
                &painter_all,
                Rect::from_center_size(
                    Pos2::new(header.left() + 18.0, header.center().y),
                    Vec2::splat(14.0),
                ),
                title_icon,
                14.0,
                text_dim(),
            );
            let title = format!("{:02} · {name}", idx + 1);
            let galley = painter_all.layout_job(egui::text::LayoutJob::simple_singleline(
                title,
                FontId::proportional(13.0),
                text_color(),
            ));
            let title_pos = Pos2::new(
                header.left() + 30.0,
                header.center().y - galley.size().y * 0.5,
            );
            let title_w = galley.size().x;
            painter_all.galley(title_pos, galley, text_color());
            let (lifecycle_text, lifecycle_color) = status_badge(&stat, closed);
            let toolbar_reserve = (if detail.starts_with("SSH") {
                168.0
            } else {
                142.0
            }) + if has_attention { 26.0 } else { 0.0 };
            let badge_left = title_pos.x + title_w + 10.0;
            let max_badge_right = header.right() - toolbar_reserve;
            let (mut badge_text, mut badge_color) = (lifecycle_text, lifecycle_color);
            let mut compact_attention = false;
            if has_attention {
                badge_color = attention_color(attention);
                let label = attention.label();
                let full = painter_all.layout_no_wrap(
                    label.to_string(),
                    FontId::proportional(10.0),
                    badge_color,
                );
                let full_w = 30.0 + full.size().x;
                if badge_left + full_w <= max_badge_right {
                    badge_text = label.into();
                } else {
                    badge_text = attention_mark(attention).into();
                    compact_attention = true;
                }
            }
            let badge_w = if compact_attention {
                22.0
            } else if has_attention {
                30.0 + painter_all
                    .layout_no_wrap(badge_text.clone(), FontId::proportional(10.0), badge_color)
                    .size()
                    .x
            } else {
                76.0
            };
            let badge_rect = Rect::from_min_size(
                Pos2::new(badge_left, header.center().y - 9.0),
                Vec2::new(badge_w, 18.0),
            );
            let mut attention_hovered = false;
            let mut attention_clicked = false;
            if has_attention {
                let resp = ui.interact(
                    badge_rect,
                    ui.id().with(("pane_attention", id)),
                    egui::Sense::click(),
                );
                attention_hovered = resp.hovered();
                attention_clicked = resp.clicked();
                resp.on_hover_text(format!(
                    "{} — {} — click to clear; clock button snoozes until next input",
                    attention.label(),
                    attention_reason
                ));
                if attention_hovered {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    badge_color = attention_color(attention);
                }
            }
            let badge_fill = if has_attention && attention_hovered {
                attention_color(attention)
            } else {
                badge_color.gamma_multiply(0.16)
            };
            let badge_stroke = if has_attention && attention_hovered {
                badge_color
            } else {
                badge_color.gamma_multiply(0.55)
            };
            painter_all.rect(
                badge_rect,
                9.0,
                badge_fill,
                Stroke::new(1.0_f32, badge_stroke),
            );
            if compact_attention {
                painter_all.text(
                    badge_rect.center(),
                    Align2::CENTER_CENTER,
                    attention_mark(attention),
                    FontId::proportional(10.5),
                    if attention_hovered {
                        attention_fg_for(attention)
                    } else {
                        badge_color
                    },
                );
            } else {
                let text_color = if has_attention && attention_hovered {
                    attention_fg_for(attention)
                } else {
                    badge_color
                };
                painter_all.circle_filled(
                    Pos2::new(badge_rect.left() + 10.0, badge_rect.center().y),
                    3.0,
                    text_color,
                );
                painter_all.text(
                    Pos2::new(badge_rect.left() + 18.0, badge_rect.center().y),
                    Align2::LEFT_CENTER,
                    &badge_text,
                    FontId::proportional(10.0),
                    text_color,
                );
            }
            if attention_clicked {
                actions.push(UiAction::ClearAttention(id));
            }

            // Per-pane toolbar (reconnect / split / zoom / close).
            let btn_w = 22.0;
            let btn_h = 20.0;
            let gap = 4.0;
            let mut bx = header.right() - 8.0 - btn_w;
            let by = header.center().y - btn_h * 0.5;
            let mut defs: Vec<(Icon, &str, UiAction)> = vec![
                (
                    Icon::Close,
                    "Close session (Ctrl+Shift+W)",
                    UiAction::CloseTab(id),
                ),
                (
                    Icon::Maximize,
                    "Toggle pane zoom (Alt+Enter)",
                    UiAction::ZoomPane(id),
                ),
                (
                    Icon::SplitHorizontal,
                    "Split stacked (Ctrl+Shift+E)",
                    UiAction::SplitPane(id, SplitDir::Horizontal),
                ),
                (
                    Icon::SplitVertical,
                    "Split side-by-side (Ctrl+Shift+D)",
                    UiAction::SplitPane(id, SplitDir::Vertical),
                ),
                (
                    Icon::Folder,
                    "Remote files & editor (Ctrl+Shift+O)",
                    UiAction::ToggleExplorer,
                ),
            ];
            if detail.starts_with("SSH") {
                defs.insert(
                    0,
                    (
                        Icon::Refresh,
                        "Reconnect SSH session",
                        UiAction::ReconnectSession(id),
                    ),
                );
            }
            if has_attention {
                defs.insert(
                    0,
                    (
                        Icon::Clock,
                        "Snooze notifications until next input",
                        UiAction::SnoozeAttention(id),
                    ),
                );
            }
            let mut buttons_left = header.right() - 8.0;
            for (ic, tip, act) in defs {
                let r = Rect::from_min_size(Pos2::new(bx, by), Vec2::new(btn_w, btn_h));
                buttons_left = r.left();
                let resp = ui
                    .interact(
                        r,
                        ui.id().with(("pane_btn", id, ic as u8)),
                        egui::Sense::click(),
                    )
                    .on_hover_text(tip);
                let hov = resp.hovered();
                if hov {
                    painter_all.rect(r, 4.0, row_hover(), Stroke::new(1.0_f32, border_color()));
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                icons::paint(
                    &painter_all,
                    r,
                    ic,
                    13.0,
                    if hov { Color32::WHITE } else { text_dim() },
                );
                if resp.clicked() {
                    actions.push(act);
                }
                bx -= btn_w + gap;
            }
            let info_right = buttons_left - 10.0;
            if info_right - header.left() > 300.0 {
                let info = if zoomed {
                    format!("Local · {detail} · zoomed")
                } else {
                    format!("Local · {detail}")
                };
                let info_galley =
                    painter_all.layout_no_wrap(info, FontId::proportional(11.0), text_dim());
                let icon_x = info_right - 7.0;
                let text_x = icon_x - 8.0 - info_galley.size().x;
                if text_x - header.left() > 180.0 {
                    let ic = if detail.starts_with("SSH") {
                        Icon::Server
                    } else {
                        Icon::Monitor
                    };
                    icons::paint(
                        &painter_all,
                        Rect::from_center_size(
                            Pos2::new(icon_x, header.center().y),
                            Vec2::splat(12.0),
                        ),
                        ic,
                        12.0,
                        text_dim(),
                    );
                    painter_all.galley(
                        Pos2::new(text_x, header.center().y - info_galley.size().y * 0.5),
                        info_galley,
                        text_dim(),
                    );
                }
            }
            Rect::from_min_max(
                Pos2::new(full.left() + 1.0, full.top() + header_h),
                Pos2::new(full.right() - 1.0, full.bottom() - 1.0),
            )
        } else {
            Rect::from_min_max(
                Pos2::new(full.left() + 1.0, full.top() + 1.0),
                Pos2::new(full.right() - 1.0, full.bottom() - 1.0),
            )
        };
        let painter = ui.painter_at(rect);
        // Clicking a pane focuses it and returns keyboard focus from any text
        // input (sidebar filter, voice transcript, …).
        let clicked_here = ui.input(|i| {
            i.pointer.primary_pressed() && i.pointer.hover_pos().is_some_and(|p| rect.contains(p))
        });
        if clicked_here {
            if !focused {
                actions.push(UiAction::FocusPane(id));
            } else if has_attention {
                actions.push(UiAction::ClearAttention(id));
            }
            ui.ctx().memory_mut(|m| m.stop_text_input());
        }
        let font = FontId::monospace(font_size);
        let (cw, ch) = ui
            .ctx()
            .fonts(|f| (f.glyph_width(&font, ' '), f.row_height(&font)));
        // epaint rounds the running text cursor to whole physical pixels
        // after every glyph, so painted ASCII runs advance round(cw * ppp)
        // per cell while the cursor block below is placed at ccol * cell_w.
        // With a fractional cell width (Windows 125%/150% DPI scaling) the
        // gap between the last painted glyph and the cursor grows with every
        // character typed. Snap the cell width to the same physical pixel
        // grid so painted runs and the cursor stay aligned.
        let ppp = ui.ctx().pixels_per_point();
        let cell_w = snap_cell_width(cw, ppp);
        let cell_h = ch.max(1.0);
        let cols = ((rect.width() / cell_w).floor() as i64).clamp(1, 1000) as u16;
        let rows = ((rect.height() / cell_h).floor() as i64).clamp(1, 1000) as u16;
        if focused {
            self.last_cols = cols;
            self.last_rows = rows;
        }
        let pane_geom = PaneGeom {
            rect,
            cell_w,
            cell_h,
            cols,
            rows,
        };
        self.pane_geoms.insert(id, pane_geom);
        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        let hovered = hover_pos.is_some_and(|p| rect.contains(p));
        let wheel = ui.input(|i| i.raw_scroll_delta.y);
        let search_query = if self.tools.search_open {
            self.tools.search_query.clone()
        } else {
            String::new()
        };

        // Inline history suggestion for the focused terminal (painted as
        // dim ghost text after the cursor; Tab fills it).
        let ghost_suffix = if focused && self.active == Some(id) {
            self.active_suggestion()
        } else {
            None
        };
        let Some(s) = self.sessions.get_mut(idx) else {
            return;
        };

        // Keep the PTY/vt100 grid in sync with the pane size.
        let (cur_rows, cur_cols) = s.parser.screen().size();
        if cur_rows.get() != rows || cur_cols.get() != cols {
            s.parser.set_size(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
            );
            let _ = s.resize_tx.send((cols as u32, rows as u32));
        }
        // Wheel scrolls through scrollback.
        if hovered && wheel != 0.0 {
            self.selection = None;
            if let Some(pos) = hover_pos {
                handle_mouse_wheel(s, wheel, pane_geom.cell_at(pos));
            }
        }
        let max = s.parser.screen().scrollback_len();
        if s.scroll > max {
            s.scroll = max;
        }
        s.parser.screen_mut().set_scrollback(s.scroll);

        draw_screen(
            &painter,
            rect,
            s.parser.screen(),
            &font,
            cell_w,
            cell_h,
            s.scroll == 0,
        );
        if let Some(suffix) = &ghost_suffix {
            let screen = s.parser.screen();
            let (crow, ccol) = screen.cursor_position();
            let (srows, scols) = screen.size();
            if s.scroll == 0 && !screen.hide_cursor() && crow < srows.get() && ccol < scols.get() {
                painter.text(
                    Pos2::new(
                        rect.left() + ccol as f32 * cell_w,
                        rect.top() + crow as f32 * cell_h + cell_h * 0.5,
                    ),
                    Align2::LEFT_CENTER,
                    suffix,
                    font.clone(),
                    text_dim().gamma_multiply(0.8),
                );
            }
        }
        if !search_query.trim().is_empty() {
            paint_search_highlights(
                &painter,
                rect,
                s.parser.screen(),
                cols as usize,
                rows as usize,
                cell_w,
                cell_h,
                &search_query,
            );
        }
        if let Some(sel) = self.selection {
            if sel.session == id {
                paint_selection(&painter, rect, cell_w, cell_h, sel);
            }
        }

        if s.closed {
            painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(0, 0, 0, 150));
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                format!("— {} closed —", s.name),
                FontId::proportional(16.0),
                Color32::from_gray(200),
            );
        } else if s.status.starts_with("error") {
            let msg = s.status.trim_start_matches("error:").trim();
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                format!("{}\n{msg}", s.name),
                FontId::proportional(15.0),
                Color32::from_rgb(240, 110, 110),
            );
        }
        let border_col = if focused {
            accent_color()
        } else {
            border_color()
        };
        painter.rect_stroke(full.shrink(0.5), 0.0, Stroke::new(1.0_f32, border_col));
    }

    fn show_editor(&mut self, ctx: &egui::Context) {
        if self.editor.is_none() {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.editor = None;
            return;
        }
        let mut action: Option<EditorAction> = None;
        let known_envs = self.known_environments();
        {
            let ed = self.editor.as_mut().unwrap();
            let title = if ed.idx.is_some() {
                "Edit session"
            } else {
                "New session"
            };
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .default_width(400.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    egui::Grid::new("profile_fields")
                        .num_columns(2)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            let w = 280.0;
                            ui.label("Name");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.name).desired_width(w),
                            );
                            ui.end_row();
                            ui.label("Host");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.host).desired_width(w),
                            );
                            ui.end_row();
                            ui.label("User");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.user).desired_width(w),
                            );
                            ui.end_row();
                            ui.label("Port");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.port).desired_width(w),
                            );
                            ui.end_row();
                            ui.label("Key");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.key).desired_width(w),
                            );
                            ui.end_row();
                            ui.label("Password");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.password)
                                    .password(true)
                                    .desired_width(w),
                            );
                            ui.end_row();
                            ui.label("Command");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.command).desired_width(w),
                            );
                            ui.end_row();
                            ui.label("Environment");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut ed.environment)
                                        .hint_text("Group label — e.g. SIT, UAT, PROD")
                                        .desired_width(170.0),
                                );
                                if !known_envs.is_empty() {
                                    egui::ComboBox::from_id_salt("editor_env_pick")
                                        .width(100.0)
                                        .selected_text("Existing…")
                                        .show_ui(ui, |ui| {
                                            for e in &known_envs {
                                                if ui
                                                    .selectable_label(
                                                        ed.environment.eq_ignore_ascii_case(e),
                                                        e,
                                                    )
                                                    .clicked()
                                                {
                                                    ed.environment = e.clone();
                                                }
                                            }
                                        });
                                }
                            });
                            ui.end_row();
                            ui.label("Start folder");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.start_dir)
                                    .hint_text(if ed.local {
                                        "Local path — C:/projects/app or ~/app"
                                    } else {
                                        "Remote path — /srv/app or ~/app (or C:/…) "
                                    })
                                    .desired_width(w),
                            )
                            .on_hover_text(
                                "Folder the session opens in. Local: shell working directory. \
                                 Remote: cd before the shell / `-c` for tmux new-session; \
                                 Windows remote paths use `pushd`.",
                            );
                            ui.end_row();
                            ui.label("Local");
                            ui.checkbox(&mut ed.local, "run a local shell instead of SSH");
                            ui.end_row();
                            if ed.local {
                                ui.label("Terminal");
                                let current = SHELL_PRESETS
                                    .iter()
                                    .find(|(k, _)| *k == ed.shell_preset)
                                    .map(|(_, label)| *label)
                                    .unwrap_or("Command Prompt (cmd)");
                                egui::ComboBox::from_id_salt("editor_shell_preset")
                                    .width(w)
                                    .selected_text(current)
                                    .show_ui(ui, |ui| {
                                        for (key, label) in SHELL_PRESETS {
                                            ui.selectable_value(
                                                &mut ed.shell_preset,
                                                key.to_string(),
                                                label,
                                            );
                                        }
                                    });
                                ui.end_row();
                                if ed.shell_preset == "custom" {
                                    ui.label("Shell command");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut ed.shell)
                                            .hint_text(
                                                "bash, pwsh, wsl -d Ubuntu, C:/Program Files/Git/bin/bash.exe",
                                            )
                                            .desired_width(w),
                                    );
                                    ui.end_row();
                                }
                            }
                            ui.label("Env vars");
                            ui.vertical(|ui| {
                                let mut remove_env = None;
                                for (ei, e) in ed.env.iter_mut().enumerate() {
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut e.name)
                                                .hint_text("NAME")
                                                .desired_width(110.0),
                                        );
                                        ui.add(
                                            egui::TextEdit::singleline(&mut e.value)
                                                .hint_text("value")
                                                .desired_width(170.0),
                                        );
                                        if ui.small_button("×").clicked() {
                                            remove_env = Some(ei);
                                        }
                                    });
                                }
                                if let Some(ei) = remove_env {
                                    ed.env.remove(ei);
                                }
                                if ui.small_button("+ Env var").clicked() {
                                    ed.env.push(EnvVar::default());
                                }
                            });
                            ui.end_row();
                        });
                    if let Some(e) = &ed.error {
                        ui.colored_label(Color32::from_rgb(255, 100, 100), format!("Error: {e}"));
                    }
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if icons::label_button(
                            ui,
                            icons::LabelButton::new(Icon::Save, "Save", Color32::WHITE)
                                .fill(accent_color())
                                .height(28.0)
                                .icon_size(13.0)
                                .text_size(11.5)
                                .strong()
                                .rounding(6.0),
                        )
                        .clicked()
                        {
                            action = Some(EditorAction::Save);
                        }
                        if icons::label_button(
                            ui,
                            icons::LabelButton::new(Icon::Play, "Save & Open", text_color())
                                .fill(card_bg())
                                .height(28.0)
                                .icon_size(13.0)
                                .text_size(11.5)
                                .rounding(6.0),
                        )
                        .clicked()
                        {
                            action = Some(EditorAction::SaveOpen);
                        }
                        if ed.idx.is_some()
                            && icons::label_button(
                                ui,
                                icons::LabelButton::new(Icon::Trash, "Delete", Color32::WHITE)
                                    .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                                    .height(28.0)
                                    .icon_size(13.0)
                                    .text_size(11.5)
                                    .rounding(6.0),
                            )
                            .clicked()
                        {
                            action = Some(EditorAction::Delete);
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if icons::label_button(
                                    ui,
                                    icons::LabelButton::new(Icon::Close, "Cancel", text_color())
                                        .fill(card_bg())
                                        .height(28.0)
                                        .icon_size(13.0)
                                        .text_size(11.5)
                                        .rounding(6.0),
                                )
                                .clicked()
                                {
                                    action = Some(EditorAction::Cancel);
                                }
                            },
                        );
                    });
                });
        }
        if let Some(a) = action {
            self.apply_editor_action(a);
        }
    }

    fn show_confirm_delete(&mut self, ctx: &egui::Context) {
        let Some(idx) = self.confirm_delete else {
            return;
        };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.confirm_delete = None;
            return;
        }
        let name = self
            .profiles
            .get(idx)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let mut act: Option<bool> = None;
        egui::Window::new("Delete session?")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!("Delete saved session “{name}”?"));
                ui.weak("Removes it from config.toml. Open tabs are kept.");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Trash, "Delete", Color32::WHITE)
                            .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                            .height(28.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .strong()
                            .rounding(6.0),
                    )
                    .clicked()
                    {
                        act = Some(true);
                    }
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Close, "Cancel", text_color())
                            .fill(card_bg())
                            .height(28.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .rounding(6.0),
                    )
                    .clicked()
                    {
                        act = Some(false);
                    }
                });
            });
        match act {
            Some(true) => {
                self.confirm_delete = None;
                self.delete_profile(idx);
            }
            Some(false) => self.confirm_delete = None,
            None => {}
        }
    }

    // ─────────────────── Remote file explorer & editor ───────────────────

    fn explorer_profile(&self) -> Option<(usize, Profile)> {
        self.remote_profile(self.explorer.profile)
    }

    /// Initial explorer root: the profile's `start_dir` when set (`~/x` → `x`,
    /// absolute stays absolute), otherwise `"."` (the SFTP home directory).
    /// Default explorer root for a profile: the root configured in the FILES
    /// panel (persisted per profile), else the profile's `start_dir`, else the
    /// remote home (`"."`).
    fn explorer_root_for(&self, profile: &Profile) -> String {
        if let Some(saved) = self.explorer.roots.get(&profile.name) {
            return normalize_remote_root(saved);
        }
        match profile.start_dir.as_deref().map(str::trim) {
            Some(dir) if !dir.is_empty() => normalize_remote_root(dir),
            _ => ".".into(),
        }
    }

    /// Change the explorer root folder and remember it for this profile.
    fn explorer_set_root(&mut self, input: String) {
        let root = normalize_remote_root(&input);
        if let Some((_, profile)) = self.explorer_profile() {
            self.explorer
                .roots
                .insert(profile.name.clone(), root.clone());
            self.persist_quiet();
        }
        self.explorer.root = root.clone();
        self.explorer.root_input = if root == "." {
            "~".into()
        } else {
            root.clone()
        };
        self.explorer.dirs.clear();
        self.explorer.expanded.clear();
        self.explorer.errors.clear();
        self.explorer.loading.clear();
        self.explorer.selected = None;
        self.explorer.expanded.insert(root.clone());
        self.explorer_list_dir(root);
    }

    fn toggle_explorer(&mut self) {
        self.explorer.open = !self.explorer.open;
        if !self.explorer.open {
            return;
        }
        if self.explorer.profile.is_none() {
            self.explorer.profile = self.remote_profile(None).map(|(i, _)| i);
        }
        if let Some((_, profile)) = self.explorer_profile() {
            if self.explorer.root.is_empty() {
                self.explorer.root = self.explorer_root_for(&profile);
            }
            if self.explorer.root_input.is_empty() {
                self.explorer.root_input = if self.explorer.root == "." {
                    "~".into()
                } else {
                    self.explorer.root.clone()
                };
            }
            let root = self.explorer.root.clone();
            self.explorer.expanded.insert(root.clone());
            if !self.explorer.dirs.contains_key(&root) && !self.explorer.loading.contains(&root) {
                self.explorer_list_dir(root);
            }
            self.explorer_probe_rtt();
        }
    }

    fn explorer_list_dir(&mut self, path: String) {
        let Some((_, profile)) = self.explorer_profile() else {
            self.explorer
                .errors
                .insert(path, "No SSH profile configured.".into());
            return;
        };
        if self.explorer.loading.contains(&path) {
            return;
        }
        self.explorer.loading.insert(path.clone());
        let tx = self.explorer.tx.clone();
        self.rt.spawn(async move {
            let started = Instant::now();
            let msg = match transfer::list_cached(&profile, &path).await {
                Ok(list) => ExplorerMsg::Listed {
                    path,
                    entries: list.entries,
                    cache_hit: list.cache_hit,
                    ms: started.elapsed().as_millis() as u64,
                },
                Err(e) => ExplorerMsg::Failed {
                    path,
                    what: "list".into(),
                    error: format!("{e:#}"),
                },
            };
            let _ = tx.send(msg);
        });
    }

    fn explorer_refresh(&mut self) {
        let Some((_, profile)) = self.explorer_profile() else {
            return;
        };
        transfer::invalidate_all(&profile);
        self.explorer.errors.clear();
        let root = self.explorer.root.clone();
        if root.is_empty() {
            return;
        }
        let mut paths: Vec<String> = vec![root.clone()];
        for p in self.explorer.expanded.iter() {
            if p != &root {
                paths.push(p.clone());
            }
        }
        for p in paths {
            self.explorer_list_dir(p);
        }
        self.explorer_probe_rtt();
    }

    fn explorer_probe_rtt(&mut self) {
        let Some((_, profile)) = self.explorer_profile() else {
            return;
        };
        let tx = self.explorer.tx.clone();
        self.rt.spawn(async move {
            if let Ok(ms) = transfer::rtt_ms(&profile).await {
                let _ = tx.send(ExplorerMsg::Rtt(ms));
            }
        });
    }

    const MAX_EDIT_BYTES: u64 = 10 * 1024 * 1024;
    /// Page size of the read-only viewer for large text files.
    const LARGE_PAGE: u64 = 64 * 1024;
    /// Page size of the hex viewer (512 rows of 16 bytes).
    const HEX_PAGE: u64 = 8 * 1024;

    /// Spawn a background read of `path` into its editor tab.
    fn explorer_spawn_read(&self, profile: Profile, path: String) {
        let tx = self.explorer.tx.clone();
        self.rt.spawn(async move {
            let started = Instant::now();
            let msg = match transfer::read(&profile, &path).await {
                // Above the edit limit: hand the first page to the read-only
                // viewer instead of loading the whole file into the editor.
                Ok(data) if data.len() as u64 > Self::MAX_EDIT_BYTES => {
                    let total = data.len() as u64;
                    let page = data[..Self::LARGE_PAGE as usize].to_vec();
                    ExplorerMsg::PageLoaded {
                        path,
                        offset: 0,
                        total,
                        data: page,
                    }
                }
                Ok(data) => {
                    if looks_binary(&data) {
                        let total = data.len() as u64;
                        let page = data[..Self::HEX_PAGE.min(data.len() as u64) as usize].to_vec();
                        ExplorerMsg::OpenedBinary {
                            path,
                            total,
                            data: page,
                        }
                    } else {
                        match String::from_utf8(data) {
                            Ok(text) => ExplorerMsg::Opened {
                                path,
                                text,
                                ms: started.elapsed().as_millis() as u64,
                            },
                            Err(err) => {
                                let data = err.into_bytes();
                                let total = data.len() as u64;
                                let page =
                                    data[..Self::HEX_PAGE.min(data.len() as u64) as usize].to_vec();
                                ExplorerMsg::OpenedBinary {
                                    path,
                                    total,
                                    data: page,
                                }
                            }
                        }
                    }
                }
                Err(e) => ExplorerMsg::Failed {
                    path,
                    what: "open".into(),
                    error: format!("{e:#}"),
                },
            };
            let _ = tx.send(msg);
        });
    }

    /// Spawn a range read for the read-only viewers (large text / hex).
    fn explorer_spawn_page(
        &self,
        profile: Profile,
        path: String,
        offset: u64,
        total: u64,
        len: u64,
    ) {
        let tx = self.explorer.tx.clone();
        self.rt.spawn(async move {
            let msg = match transfer::read_range(&profile, &path, offset, len).await {
                Ok(data) => ExplorerMsg::PageLoaded {
                    path,
                    offset,
                    total,
                    data,
                },
                Err(e) => ExplorerMsg::Failed {
                    path,
                    what: "page".into(),
                    error: format!("{e:#}"),
                },
            };
            let _ = tx.send(msg);
        });
    }

    fn explorer_open_file(&mut self, path: String) {
        if let Some(idx) = self.explorer.tabs.iter().position(|t| t.path == path) {
            self.explorer.active = Some(idx);
            return;
        }
        let name = path.rsplit('/').next().unwrap_or(&path).to_string();
        let size = self
            .explorer
            .dirs
            .values()
            .flatten()
            .find(|e| e.path == path)
            .map(|e| e.size);
        let Some((_, profile)) = self.explorer_profile() else {
            return;
        };
        if let Some(size) = size
            && size > Self::MAX_EDIT_BYTES
        {
            // Large file: open the read-only paged viewer (text or hex once
            // the first page reveals whether it is binary).
            self.explorer.tabs.push(EditorTab::pending(
                path.clone(),
                name,
                TabView::LargeText,
                size,
            ));
            self.explorer.active = Some(self.explorer.tabs.len() - 1);
            self.explorer_spawn_page(profile, path, 0, size, Self::LARGE_PAGE);
            return;
        }
        self.explorer
            .tabs
            .push(EditorTab::pending(path.clone(), name, TabView::Edit, 0));
        self.explorer.active = Some(self.explorer.tabs.len() - 1);
        self.explorer_spawn_read(profile, path);
    }

    fn explorer_reload_tab(&mut self, idx: usize) {
        let Some(tab) = self.explorer.tabs.get(idx) else {
            return;
        };
        let path = tab.path.clone();
        let view = tab.view;
        let offset = tab.page_offset;
        let total = tab.total_size;
        let Some((_, profile)) = self.explorer_profile() else {
            return;
        };
        if let Some(tab) = self.explorer.tabs.get_mut(idx) {
            tab.loading = true;
            tab.error = None;
            tab.find.dirty = true;
            tab.hl_cache = None;
        }
        match view {
            TabView::Edit => self.explorer_spawn_read(profile, path),
            TabView::LargeText | TabView::Hex => {
                let len = if view == TabView::Hex {
                    Self::HEX_PAGE
                } else {
                    Self::LARGE_PAGE
                };
                self.explorer_spawn_page(profile, path, offset, total, len);
            }
        }
    }

    fn explorer_save_active(&mut self) {
        let Some(idx) = self.explorer.active else {
            return;
        };
        let Some(tab) = self.explorer.tabs.get(idx) else {
            return;
        };
        if tab.view != TabView::Edit || !tab.is_dirty() {
            return;
        }
        let Some((_, profile)) = self.explorer_profile() else {
            return;
        };
        let path = tab.path.clone();
        let text = tab.text.clone();
        let tx = self.explorer.tx.clone();
        self.rt.spawn(async move {
            let started = Instant::now();
            let msg = match transfer::write_atomic(&profile, &path, text.as_bytes()).await {
                Ok(()) => ExplorerMsg::Saved {
                    path,
                    text,
                    ms: started.elapsed().as_millis() as u64,
                },
                Err(e) => ExplorerMsg::Failed {
                    path,
                    what: "save".into(),
                    error: format!("{e:#}"),
                },
            };
            let _ = tx.send(msg);
        });
    }

    fn close_explorer_tab(&mut self, idx: usize) {
        if idx >= self.explorer.tabs.len() {
            return;
        }
        let active = self.explorer.active.unwrap_or(0);
        self.explorer.tabs.remove(idx);
        let len = self.explorer.tabs.len();
        self.explorer.active = if len == 0 {
            None
        } else if active == idx {
            Some(active.min(len - 1))
        } else if active > idx {
            Some(active - 1)
        } else {
            Some(active)
        };
    }

    fn explorer_apply_modal(&mut self) {
        let Some(modal) = self.explorer.modal.take() else {
            return;
        };
        if let ExplorerModal::CloseTab { idx } = modal {
            self.close_explorer_tab(idx);
            return;
        }
        let Some((_, profile)) = self.explorer_profile() else {
            return;
        };
        match modal {
            ExplorerModal::Rename { path, name } => {
                let name = name.trim().to_string();
                if name.is_empty() || name.contains('/') {
                    return;
                }
                let parent = transfer::parent_path(&path);
                let new_path = if parent == "." {
                    name.clone()
                } else if parent == "/" {
                    format!("/{name}")
                } else {
                    format!("{parent}/{name}")
                };
                if new_path == path {
                    return;
                }
                let prefix = format!("{path}/");
                for tab in &mut self.explorer.tabs {
                    if tab.path == path {
                        tab.path = new_path.clone();
                        tab.name = name.clone();
                    } else if let Some(rest) = tab.path.strip_prefix(&prefix) {
                        tab.path = format!("{new_path}/{rest}");
                    }
                }
                if self.explorer.selected.as_deref() == Some(path.as_str()) {
                    self.explorer.selected = Some(new_path.clone());
                }
                self.explorer
                    .expanded
                    .retain(|p| p != &path && !p.starts_with(&prefix));
                self.explorer
                    .dirs
                    .retain(|k, _| k != &path && !k.starts_with(&prefix));
                let refresh = vec![parent, transfer::parent_path(&new_path)];
                let tx = self.explorer.tx.clone();
                self.rt.spawn(async move {
                    let msg = match transfer::rename(&profile, &path, &new_path).await {
                        Ok(()) => ExplorerMsg::Done {
                            message: format!("Renamed → {new_path}"),
                            refresh,
                        },
                        Err(e) => ExplorerMsg::Failed {
                            path,
                            what: "rename".into(),
                            error: format!("{e:#}"),
                        },
                    };
                    let _ = tx.send(msg);
                });
            }
            ExplorerModal::Create { dir, name, is_dir } => {
                let name = name.trim().to_string();
                if name.is_empty() || name.contains('/') {
                    return;
                }
                let target = if dir == "." {
                    name.clone()
                } else if dir == "/" {
                    format!("/{name}")
                } else {
                    format!("{dir}/{name}")
                };
                let tx = self.explorer.tx.clone();
                self.rt.spawn(async move {
                    let result = if is_dir {
                        transfer::create_dir(&profile, &target).await
                    } else {
                        transfer::write_atomic(&profile, &target, b"").await
                    };
                    let msg = match result {
                        Ok(()) => ExplorerMsg::Done {
                            message: format!("Created {target}"),
                            refresh: vec![dir],
                        },
                        Err(e) => ExplorerMsg::Failed {
                            path: target,
                            what: "create".into(),
                            error: format!("{e:#}"),
                        },
                    };
                    let _ = tx.send(msg);
                });
            }
            ExplorerModal::Delete { path, is_dir } => {
                let parent = transfer::parent_path(&path);
                let prefix = format!("{path}/");
                self.explorer
                    .tabs
                    .retain(|t| t.path != path && !(is_dir && t.path.starts_with(&prefix)));
                let len = self.explorer.tabs.len();
                self.explorer.active = if len == 0 {
                    None
                } else {
                    Some(self.explorer.active.unwrap_or(0).min(len - 1))
                };
                self.explorer
                    .expanded
                    .retain(|p| p != &path && !(is_dir && p.starts_with(&prefix)));
                self.explorer
                    .dirs
                    .retain(|k, _| k != &path && !(is_dir && k.starts_with(&prefix)));
                let tx = self.explorer.tx.clone();
                self.rt.spawn(async move {
                    let result = if is_dir {
                        transfer::remove_dir(&profile, &path).await
                    } else {
                        transfer::remove_file(&profile, &path).await
                    };
                    let msg = match result {
                        Ok(()) => ExplorerMsg::Done {
                            message: format!("Deleted {path}"),
                            refresh: vec![parent],
                        },
                        Err(e) => ExplorerMsg::Failed {
                            path,
                            what: "delete".into(),
                            error: format!("{e:#}"),
                        },
                    };
                    let _ = tx.send(msg);
                });
            }
            ExplorerModal::CloseTab { .. } => {}
        }
    }

    fn explorer_download(&mut self, path: String, name: String, is_dir: bool) {
        let Some((_, profile)) = self.explorer_profile() else {
            return;
        };
        let base = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(std::env::temp_dir);
        self.explorer.notice = Some((format!("Downloading {name}…"), Instant::now()));
        let tx = self.explorer.tx.clone();
        self.rt.spawn(async move {
            let target = base.join(&name);
            let started = Instant::now();
            let result = if is_dir {
                transfer::download_dir(&profile, &path, &target).await
            } else {
                transfer::download(&profile, &path, &target).await
            };
            let msg = match result {
                Ok(bytes) => ExplorerMsg::Done {
                    message: format!(
                        "Downloaded {name} ({}) to {} in {} ms",
                        human_size(bytes),
                        target.display(),
                        started.elapsed().as_millis()
                    ),
                    refresh: Vec::new(),
                },
                Err(e) => ExplorerMsg::Done {
                    message: format!("Download {name} failed: {e:#}"),
                    refresh: Vec::new(),
                },
            };
            let _ = tx.send(msg);
        });
    }

    /// Copy text requested by remote apps via OSC 52 (tmux copy-mode,
    /// neovim yank, …) to the OS clipboard.
    fn poll_clipboard(&mut self, ctx: &egui::Context) {
        while let Ok(text) = self.clipboard_rx.try_recv() {
            let count = text.chars().count();
            ctx.copy_text(text);
            self.notice = Some((
                format!("Copied {count} character(s) from app (OSC 52)"),
                Instant::now(),
            ));
        }
    }

    fn poll_explorer(&mut self) {
        let mut inbox = Vec::new();
        loop {
            match self.explorer.rx.try_recv() {
                Ok(msg) => inbox.push(msg),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
        for msg in inbox {
            match msg {
                ExplorerMsg::Listed {
                    path,
                    entries,
                    cache_hit,
                    ms,
                } => {
                    self.explorer.loading.remove(&path);
                    self.explorer.errors.remove(&path);
                    self.explorer.dirs.insert(path.clone(), entries);
                    self.explorer.notice = Some((
                        if cache_hit {
                            format!("Listed {path} from cache — 0 ms")
                        } else {
                            format!("Listed {path} — {ms} ms (1 RTT)")
                        },
                        Instant::now(),
                    ));
                }
                ExplorerMsg::Opened { path, text, ms } => {
                    if let Some(tab) = self.explorer.tabs.iter_mut().find(|t| t.path == path) {
                        tab.loading = false;
                        tab.error = None;
                        tab.view = TabView::Edit;
                        tab.total_size = text.len() as u64;
                        tab.text = text.clone();
                        tab.saved_text = text;
                        tab.find.dirty = true;
                        tab.hl_cache = None;
                    }
                    self.explorer.notice =
                        Some((format!("Opened {path} — {ms} ms"), Instant::now()));
                }
                ExplorerMsg::OpenedBinary { path, total, data } => {
                    if let Some(tab) = self.explorer.tabs.iter_mut().find(|t| t.path == path) {
                        tab.loading = false;
                        tab.error = None;
                        tab.view = TabView::Hex;
                        tab.total_size = total;
                        tab.page_offset = 0;
                        tab.page_bytes = data;
                    }
                    self.explorer.notice = Some((
                        format!("Opened {path} as hex — binary or non-UTF-8 content"),
                        Instant::now(),
                    ));
                }
                ExplorerMsg::PageLoaded {
                    path,
                    offset,
                    total,
                    data,
                } => {
                    if let Some(tab) = self.explorer.tabs.iter_mut().find(|t| t.path == path) {
                        tab.loading = false;
                        tab.error = None;
                        if tab.view == TabView::Edit {
                            // Full read exceeded the edit limit: switch to the
                            // read-only viewer.
                            tab.view = if looks_binary(&data) {
                                TabView::Hex
                            } else {
                                TabView::LargeText
                            };
                        }
                        if tab.view == TabView::LargeText && looks_binary(&data) {
                            tab.view = TabView::Hex;
                        }
                        tab.page_offset = offset;
                        tab.total_size = total.max(offset + data.len() as u64);
                        tab.page_bytes = data;
                    }
                }
                ExplorerMsg::Saved { path, text, ms } => {
                    if let Some(tab) = self.explorer.tabs.iter_mut().find(|t| t.path == path) {
                        tab.saved_text = text;
                    }
                    self.explorer.notice = Some((
                        format!("Saved {path} in {ms} ms — atomic rename, permissions kept"),
                        Instant::now(),
                    ));
                }
                ExplorerMsg::Done { message, refresh } => {
                    self.explorer.notice = Some((message, Instant::now()));
                    for dir in refresh {
                        self.explorer.dirs.remove(&dir);
                        self.explorer_list_dir(dir);
                    }
                }
                ExplorerMsg::Failed { path, what, error } => match what.as_str() {
                    "list" => {
                        self.explorer.loading.remove(&path);
                        self.explorer.errors.insert(path, error);
                    }
                    "open" | "page" => {
                        if let Some(tab) = self.explorer.tabs.iter_mut().find(|t| t.path == path) {
                            tab.loading = false;
                            tab.error = Some(error);
                        }
                    }
                    _ => {
                        self.explorer.notice =
                            Some((format!("{what} failed: {error}"), Instant::now()));
                    }
                },
                ExplorerMsg::Rtt(ms) => {
                    self.explorer.rtt_ms = Some(ms);
                }
            }
        }
    }

    fn apply_explorer_acts(&mut self, acts: Vec<ExplorerAct>) {
        for act in acts {
            match act {
                ExplorerAct::ToggleDir(path) => {
                    if self.explorer.expanded.contains(&path) {
                        self.explorer.expanded.remove(&path);
                    } else {
                        self.explorer.expanded.insert(path.clone());
                        if !self.explorer.dirs.contains_key(&path)
                            && !self.explorer.loading.contains(&path)
                        {
                            self.explorer_list_dir(path);
                        }
                    }
                }
                ExplorerAct::ListDir(path) => {
                    self.explorer.errors.remove(&path);
                    self.explorer_list_dir(path);
                }
                ExplorerAct::OpenFile(path) => self.explorer_open_file(path),
                ExplorerAct::ReloadTab(idx) => self.explorer_reload_tab(idx),
                ExplorerAct::Page { prev } => {
                    let Some(idx) = self.explorer.active else {
                        continue;
                    };
                    let Some(tab) = self.explorer.tabs.get(idx) else {
                        continue;
                    };
                    if tab.loading || tab.view == TabView::Edit {
                        continue;
                    }
                    let page = if tab.view == TabView::Hex {
                        Self::HEX_PAGE
                    } else {
                        Self::LARGE_PAGE
                    };
                    let total = tab.total_size;
                    let new_offset = if prev {
                        tab.page_offset.saturating_sub(page)
                    } else {
                        (tab.page_offset + page).min(total.saturating_sub(1))
                    };
                    if new_offset == tab.page_offset {
                        continue;
                    }
                    let path = tab.path.clone();
                    let Some((_, profile)) = self.explorer_profile() else {
                        continue;
                    };
                    if let Some(tab) = self.explorer.tabs.get_mut(idx) {
                        tab.loading = true;
                        tab.error = None;
                    }
                    self.explorer_spawn_page(profile, path, new_offset, total, page);
                }
                ExplorerAct::Refresh => self.explorer_refresh(),
                ExplorerAct::ProbeRtt => self.explorer_probe_rtt(),
                ExplorerAct::Save => self.explorer_save_active(),
                ExplorerAct::SelectTab(idx) => {
                    if idx < self.explorer.tabs.len() {
                        self.explorer.active = Some(idx);
                    }
                }
                ExplorerAct::CloseTab(idx) => {
                    if let Some(tab) = self.explorer.tabs.get(idx) {
                        if tab.is_dirty() {
                            self.explorer.modal = Some(ExplorerModal::CloseTab { idx });
                        } else {
                            self.close_explorer_tab(idx);
                        }
                    }
                }
                ExplorerAct::SetRoot(root) => self.explorer_set_root(root),
                ExplorerAct::SetProfile(idx) => {
                    if self.explorer.profile != Some(idx) {
                        self.explorer.profile = Some(idx);
                        self.explorer.dirs.clear();
                        self.explorer.expanded.clear();
                        self.explorer.loading.clear();
                        self.explorer.errors.clear();
                        self.explorer.selected = None;
                        self.explorer.tabs.clear();
                        self.explorer.active = None;
                        self.explorer.rtt_ms = None;
                        self.explorer.root = self
                            .explorer_profile()
                            .map(|(_, p)| self.explorer_root_for(&p))
                            .unwrap_or_default();
                        self.explorer.root_input = if self.explorer.root == "." {
                            "~".into()
                        } else {
                            self.explorer.root.clone()
                        };
                        let root = self.explorer.root.clone();
                        if !root.is_empty() {
                            self.explorer.expanded.insert(root.clone());
                            self.explorer_list_dir(root);
                        }
                        self.explorer_probe_rtt();
                    }
                }
                ExplorerAct::SetModal(m) => self.explorer.modal = Some(m),
                ExplorerAct::ConfirmModal => self.explorer_apply_modal(),
                ExplorerAct::CancelModal => self.explorer.modal = None,
                ExplorerAct::Download(path, name, is_dir) => {
                    self.explorer_download(path, name, is_dir)
                }
                ExplorerAct::ClosePanel => self.explorer.open = false,
            }
        }
    }

    /// Left dock panel: remote directory tree with filter, context menu and
    /// client-side cached listings.
    fn show_explorer_panel(&mut self, ctx: &egui::Context) {
        if !self.explorer.open {
            return;
        }
        let profiles: Vec<(usize, String)> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.local)
            .map(|(i, p)| (i, p.name.clone()))
            .collect();
        if profiles.is_empty() {
            self.explorer.open = false;
            return;
        }
        if self.explorer.profile.is_none() {
            self.explorer.profile = Some(profiles[0].0);
        }
        if self.explorer.root.is_empty()
            && let Some((_, profile)) = self.explorer_profile()
        {
            self.explorer.root = self.explorer_root_for(&profile);
            self.explorer.root_input = if self.explorer.root == "." {
                "~".into()
            } else {
                self.explorer.root.clone()
            };
            let root = self.explorer.root.clone();
            self.explorer.expanded.insert(root.clone());
            self.explorer_list_dir(root);
        }
        let mut acts: Vec<ExplorerAct> = Vec::new();
        {
            let ex = &mut self.explorer;
            let root = ex.root.clone();
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && ex.modal.is_some() {
                ex.modal = None;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F5)) && ctx.memory(|m| m.focused().is_none())
            {
                acts.push(ExplorerAct::Refresh);
            }
            egui::SidePanel::left("explorer_panel")
                .resizable(true)
                .default_width(300.0)
                .min_width(230.0)
                .max_width(540.0)
                .frame(
                    egui::Frame::none()
                        .fill(panel_bg())
                        .inner_margin(egui::Margin::symmetric(10.0, 10.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        icons::icon(ui, Icon::Folder, 15.0, accent_color());
                        ui.label(RichText::new("FILES").size(11.5).strong().color(text_dim()));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if icons::icon_button(
                                ui,
                                Icon::Close,
                                20.0,
                                "Hide explorer (Ctrl+Shift+O)",
                                text_dim(),
                                row_hover(),
                            )
                            .clicked()
                            {
                                acts.push(ExplorerAct::ClosePanel);
                            }
                            if icons::icon_button(
                                ui,
                                Icon::Refresh,
                                20.0,
                                "Refresh listings (F5)",
                                text_dim(),
                                row_hover(),
                            )
                            .clicked()
                            {
                                acts.push(ExplorerAct::Refresh);
                            }
                            if icons::icon_button(
                                ui,
                                Icon::File,
                                20.0,
                                "New file",
                                text_dim(),
                                row_hover(),
                            )
                            .clicked()
                            {
                                acts.push(ExplorerAct::SetModal(ExplorerModal::Create {
                                    dir: root.clone(),
                                    name: String::new(),
                                    is_dir: false,
                                }));
                            }
                            if icons::icon_button(
                                ui,
                                Icon::FolderPlus,
                                20.0,
                                "New folder",
                                text_dim(),
                                row_hover(),
                            )
                            .clicked()
                            {
                                acts.push(ExplorerAct::SetModal(ExplorerModal::Create {
                                    dir: root.clone(),
                                    name: String::new(),
                                    is_dir: true,
                                }));
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        let current = ex
                            .profile
                            .and_then(|i| profiles.iter().find(|(idx, _)| *idx == i))
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| "select host".into());
                        egui::ComboBox::from_id_salt("explorer_profile")
                            .selected_text(current)
                            .width(140.0)
                            .show_ui(ui, |ui| {
                                for (i, name) in &profiles {
                                    if ui.selectable_label(ex.profile == Some(*i), name).clicked() {
                                        acts.push(ExplorerAct::SetProfile(*i));
                                    }
                                }
                            });
                        let rtt = ex
                            .rtt_ms
                            .map(|ms| format!("RTT {ms} ms"))
                            .unwrap_or_else(|| "RTT …".into());
                        ui.label(
                            RichText::new(rtt)
                                .size(10.5)
                                .monospace()
                                .color(text_faint()),
                        );
                        if icons::icon_button(
                            ui,
                            Icon::Activity,
                            18.0,
                            "Measure round-trip time",
                            text_dim(),
                            row_hover(),
                        )
                        .clicked()
                        {
                            acts.push(ExplorerAct::ProbeRtt);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Root").size(11.0).color(text_dim()));
                        // Leave slack for the Go / ~ buttons so the row never
                        // pushes the resizable panel wider than its default.
                        let field_w = (ui.available_width() - 84.0).max(80.0);
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut ex.root_input)
                                .hint_text("/home/user/workspace or ~/app")
                                .desired_width(field_w),
                        );
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            acts.push(ExplorerAct::SetRoot(ex.root_input.clone()));
                        }
                        if ui
                            .small_button("Go")
                            .on_hover_text(
                                "Open this folder as the explorer root (saved for this profile)",
                            )
                            .clicked()
                        {
                            acts.push(ExplorerAct::SetRoot(ex.root_input.clone()));
                        }
                        if ui.small_button("~").on_hover_text("Home folder").clicked() {
                            acts.push(ExplorerAct::SetRoot("~".into()));
                        }
                    });
                    ui.add_space(4.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut ex.filter)
                            .hint_text("Filter this folder (client-side)…")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(4.0);
                    ui.separator();
                    egui::ScrollArea::both()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let filter = ex.filter.trim().to_lowercase();
                            draw_explorer_dir(ui, ex, &root, 0, &filter, &mut acts);
                        });
                    ui.separator();
                    if let Some((msg, at)) = &ex.notice {
                        if at.elapsed() < Duration::from_secs(8) {
                            ui.label(RichText::new(msg).size(10.5).color(accent_color()));
                        }
                    }
                });
            if ex.modal.is_some() {
                draw_explorer_modal(ctx, ex, &mut acts);
            }
        }
        self.apply_explorer_acts(acts);
    }

    /// Right dock panel: tabbed editor for remote files. Edits live in memory
    /// (zero latency); Ctrl+S writes atomically over SFTP.
    fn show_explorer_editor(&mut self, ctx: &egui::Context) {
        if self.explorer.tabs.is_empty() {
            return;
        }
        let mut acts: Vec<ExplorerAct> = Vec::new();
        {
            let ex = &mut self.explorer;
            egui::SidePanel::right("explorer_editor")
                .resizable(true)
                .default_width(560.0)
                .min_width(320.0)
                .max_width(1400.0)
                .frame(
                    egui::Frame::none()
                        .fill(card_bg())
                        .inner_margin(egui::Margin::symmetric(10.0, 10.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (i, tab) in ex.tabs.iter().enumerate() {
                            let label =
                                format!("{}{}", tab.name, if tab.is_dirty() { " ●" } else { "" });
                            let selected = ex.active == Some(i);
                            if ui
                                .selectable_label(selected, RichText::new(label).size(12.0))
                                .clicked()
                            {
                                acts.push(ExplorerAct::SelectTab(i));
                            }
                            if ui.small_button("×").on_hover_text("Close tab").clicked() {
                                acts.push(ExplorerAct::CloseTab(i));
                            }
                        }
                    });
                    ui.separator();
                    let Some(idx) = ex.active.filter(|i| *i < ex.tabs.len()) else {
                        ui.label(
                            RichText::new("No file selected")
                                .size(12.0)
                                .color(text_dim()),
                        );
                        return;
                    };
                    let (path, loading, error, name, view) = {
                        let t = &ex.tabs[idx];
                        (
                            t.path.clone(),
                            t.loading,
                            t.error.clone(),
                            t.name.clone(),
                            t.view,
                        )
                    };
                    let path_key = path.clone();
                    let dirty = ex.tabs[idx].is_dirty();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(path.as_str())
                                .size(11.0)
                                .monospace()
                                .color(text_dim()),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            match view {
                                TabView::Edit => {
                                    if ui
                                        .add_enabled(
                                            dirty,
                                            egui::Button::new(
                                                RichText::new("Save (Ctrl+S)").size(11.5),
                                            ),
                                        )
                                        .clicked()
                                    {
                                        acts.push(ExplorerAct::Save);
                                    }
                                    if ui.button(RichText::new("Reload").size(11.5)).clicked() {
                                        acts.push(ExplorerAct::ReloadTab(idx));
                                    }
                                    let find_on = ex.tabs[idx].find.open;
                                    if ui
                                        .selectable_label(find_on, RichText::new("Find").size(11.5))
                                        .on_hover_text("Find in file (Ctrl+F)")
                                        .clicked()
                                    {
                                        let f = &mut ex.tabs[idx].find;
                                        f.open = !f.open;
                                        f.dirty = true;
                                        f.focus_query = f.open;
                                    }
                                }
                                TabView::LargeText | TabView::Hex => {
                                    let t = &ex.tabs[idx];
                                    let total = t.total_size;
                                    let off = t.page_offset;
                                    let loaded = t.page_bytes.len() as u64;
                                    if ui
                                        .add_enabled(
                                            !loading && off + loaded < total,
                                            egui::Button::new(RichText::new("Next ▶").size(11.5)),
                                        )
                                        .clicked()
                                    {
                                        acts.push(ExplorerAct::Page { prev: false });
                                    }
                                    if ui
                                        .add_enabled(
                                            !loading && off > 0,
                                            egui::Button::new(RichText::new("◀ Prev").size(11.5)),
                                        )
                                        .clicked()
                                    {
                                        acts.push(ExplorerAct::Page { prev: true });
                                    }
                                    ui.label(
                                        RichText::new(format!(
                                            "{} · bytes {}–{} of {}",
                                            if view == TabView::Hex {
                                                "HEX"
                                            } else {
                                                "READ-ONLY"
                                            },
                                            off,
                                            off + loaded,
                                            human_size(total)
                                        ))
                                        .size(10.5)
                                        .monospace()
                                        .color(text_faint()),
                                    );
                                }
                            }
                        });
                    });
                    ui.separator();
                    // Ctrl+F opens the find bar while the editor (or find bar)
                    // has focus.
                    if view == TabView::Edit {
                        let te_id = ui.make_persistent_id(("explorer_editor", path_key.as_str()));
                        let editor_focused =
                            ctx.memory(|m| m.focused()) == Some(te_id) || ex.tabs[idx].find.open;
                        if editor_focused
                            && ctx.input(|i| {
                                (i.modifiers.ctrl || i.modifiers.command)
                                    && !i.modifiers.shift
                                    && i.key_pressed(egui::Key::F)
                            })
                        {
                            let f = &mut ex.tabs[idx].find;
                            f.open = true;
                            f.focus_query = true;
                        }
                        if ex.tabs[idx].find.open {
                            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                                ex.tabs[idx].find.open = false;
                            }
                            let tab = &mut ex.tabs[idx];
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Find").size(11.5).color(text_dim()));
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut tab.find.query)
                                        .hint_text("find in file…")
                                        .desired_width(170.0),
                                );
                                if tab.find.focus_query {
                                    resp.request_focus();
                                    tab.find.focus_query = false;
                                }
                                if resp.changed() {
                                    tab.find.dirty = true;
                                    tab.find.current = 0;
                                    tab.find.jump_pending = true;
                                }
                                // A singleline TextEdit surrenders focus on Enter,
                                // so detect the submit via lost_focus and keep
                                // the query focused for the next Enter.
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    let forward = !ui.input(|i| i.modifiers.shift);
                                    advance_match(tab, forward);
                                    resp.request_focus();
                                }
                                if ui
                                    .selectable_label(tab.find.case_sensitive, "Aa")
                                    .on_hover_text("Case sensitive")
                                    .clicked()
                                {
                                    tab.find.case_sensitive = !tab.find.case_sensitive;
                                    tab.find.dirty = true;
                                    tab.find.current = 0;
                                    tab.find.jump_pending = true;
                                }
                                let count = if tab.find.matches.is_empty() {
                                    "0/0".to_string()
                                } else {
                                    format!(
                                        "{}/{}",
                                        tab.find.current.min(tab.find.matches.len() - 1) + 1,
                                        tab.find.matches.len()
                                    )
                                };
                                ui.label(RichText::new(count).size(11.0).color(text_dim()));
                                if ui
                                    .small_button("◀")
                                    .on_hover_text("Previous (Shift+Enter)")
                                    .clicked()
                                {
                                    advance_match(tab, false);
                                }
                                if ui.small_button("▶").on_hover_text("Next (Enter)").clicked() {
                                    advance_match(tab, true);
                                }
                                if ui.small_button("×").on_hover_text("Close find").clicked() {
                                    tab.find.open = false;
                                }
                            });
                        }
                        // Recompute matches once after the query changes.
                        if ex.tabs[idx].find.dirty {
                            let tab = &mut ex.tabs[idx];
                            tab.find.matches = compute_matches(
                                &tab.text,
                                &tab.find.query,
                                tab.find.case_sensitive,
                            );
                            tab.find.dirty = false;
                            if tab.find.current >= tab.find.matches.len() {
                                tab.find.current = 0;
                            }
                        }
                    }
                    if loading {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new(format!("Loading {name}…"))
                                    .size(12.0)
                                    .color(text_dim()),
                            );
                        });
                    } else if let Some(err) = error {
                        ui.label(
                            RichText::new(format!("⚠ {err}"))
                                .size(12.0)
                                .color(red_color()),
                        );
                    } else {
                        match view {
                            TabView::Edit => {
                                let font_id = egui::TextStyle::Monospace.resolve(ui.style());
                                let font_size = font_id.size;
                                let row_h = ui.fonts(|f| f.row_height(&font_id));
                                let char_w = ui.fonts(|f| f.glyph_width(&font_id, '0'));
                                let line_count = ex.tabs[idx].line_count();
                                let gutter_w =
                                    (line_count.to_string().len() as f32 * char_w + 14.0).max(30.0);
                                let avail_h = ui.available_height();
                                let tab = &mut ex.tabs[idx];
                                // Jump to the current find match (cursor + scroll).
                                let jump = if tab.find.jump_pending && !tab.find.matches.is_empty()
                                {
                                    let m = tab.find.matches
                                        [tab.find.current.min(tab.find.matches.len() - 1)];
                                    Some(m)
                                } else {
                                    None
                                };
                                tab.find.jump_pending = false;
                                let light = is_light_theme();
                                let current = if tab.find.matches.is_empty() {
                                    None
                                } else {
                                    Some(tab.find.current.min(tab.find.matches.len() - 1))
                                };
                                let hash = layout_job_hash(
                                    &tab.text,
                                    &path_key,
                                    font_size,
                                    &tab.find.matches,
                                    current,
                                    light,
                                );
                                if tab.hl_cache.as_ref().map(|(h, _)| *h) != Some(hash) {
                                    let job = build_layout_job(
                                        &tab.text,
                                        &path_key,
                                        &font_id,
                                        &tab.find.matches,
                                        current,
                                    );
                                    tab.hl_cache = job.map(|j| (hash, j));
                                }
                                let cached_job = tab.hl_cache.as_ref().map(|(_, j)| j.clone());
                                let text_ref = &mut tab.text;
                                // The editor lives in a ScrollArea (a TextEdit
                                // grows to the full galley height) with per-tab
                                // id salts so cursor, selection, undo and scroll
                                // stay independent per open file.
                                ui.horizontal_top(|ui| {
                                    let strip = ui
                                        .allocate_exact_size(
                                            egui::vec2(gutter_w, avail_h),
                                            egui::Sense::hover(),
                                        )
                                        .0;
                                    let mut job_slot = cached_job;
                                    let font_for_layouter = font_id.clone();
                                    let mut layouter = move |ui: &egui::Ui,
                                                              text: &str,
                                                              _wrap: f32|
                                          -> std::sync::Arc<egui::Galley> {
                                        let mut job = job_slot.take().unwrap_or_else(|| {
                                            egui::text::LayoutJob::simple(
                                                text.to_string(),
                                                font_for_layouter.clone(),
                                                text_color(),
                                                f32::INFINITY,
                                            )
                                        });
                                        // Code never wraps: one logical line is
                                        // one visual row, which keeps the line
                                        // numbers aligned and lets long lines
                                        // scroll horizontally.
                                        job.wrap.max_width = f32::INFINITY;
                                        let galley = ui.fonts(|f| f.layout_job(job.clone()));
                                        job_slot = Some(job);
                                        galley
                                    };
                                    let out = egui::ScrollArea::both()
                                        .id_salt(("explorer_editor_scroll", path_key.as_str()))
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            if let Some(m) = jump {
                                                let te_id = ui.make_persistent_id((
                                                    "explorer_editor",
                                                    path_key.as_str(),
                                                ));
                                                let mut st =
                                                    egui::widgets::text_edit::TextEditState::load(
                                                        ui.ctx(),
                                                        te_id,
                                                    )
                                                    .unwrap_or_default();
                                                st.cursor.set_char_range(Some(
                                                    egui::text_selection::CCursorRange::two(
                                                        egui::text::CCursor::new(m.start_char),
                                                        egui::text::CCursor::new(m.end_char),
                                                    ),
                                                ));
                                                st.store(ui.ctx(), te_id);
                                                let line = text_ref
                                                    [..m.start_byte.min(text_ref.len())]
                                                    .matches('\n')
                                                    .count();
                                                let y = line as f32 * row_h;
                                                ui.scroll_to_rect(
                                                    egui::Rect::from_min_size(
                                                        egui::pos2(0.0, y),
                                                        egui::vec2(1.0, row_h),
                                                    ),
                                                    Some(egui::Align::Center),
                                                );
                                            }
                                            let resp = ui.add(
                                                egui::TextEdit::multiline(text_ref)
                                                    .id_salt(("explorer_editor", path_key.as_str()))
                                                    .code_editor()
                                                    .desired_width(f32::INFINITY)
                                                    .desired_rows(24)
                                                    .layouter(&mut layouter),
                                            );
                                            if resp.has_focus()
                                                && ctx.input(|i| {
                                                    (i.modifiers.ctrl || i.modifiers.command)
                                                        && i.key_pressed(egui::Key::S)
                                                })
                                            {
                                                acts.push(ExplorerAct::Save);
                                            }
                                        });
                                    // Line-number gutter painted after the
                                    // scroll area so it stays pinned while
                                    // scrolling horizontally and follows the
                                    // vertical scroll offset.
                                    let painter = ui.painter_at(strip);
                                    painter.rect_filled(strip, 0.0, panel_bg());
                                    let y0 = out.inner_rect.top() - out.state.offset.y + 2.0;
                                    for i in 0..line_count {
                                        let y = y0 + i as f32 * row_h;
                                        if y + row_h < strip.top() || y > strip.bottom() {
                                            continue;
                                        }
                                        painter.text(
                                            egui::pos2(strip.right() - 6.0, y + row_h * 0.5),
                                            egui::Align2::RIGHT_CENTER,
                                            format!("{}", i + 1),
                                            font_id.clone(),
                                            text_faint(),
                                        );
                                    }
                                    painter.line_segment(
                                        [
                                            egui::pos2(strip.right(), strip.top()),
                                            egui::pos2(strip.right(), strip.bottom()),
                                        ],
                                        egui::Stroke::new(1.0_f32, border_color()),
                                    );
                                });
                            }
                            TabView::LargeText => {
                                let text =
                                    String::from_utf8_lossy(&ex.tabs[idx].page_bytes).into_owned();
                                egui::ScrollArea::both()
                                    .id_salt(("explorer_viewer", path_key.as_str()))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(text)
                                                    .monospace()
                                                    .size(12.5)
                                                    .color(text_color()),
                                            )
                                            .selectable(true),
                                        );
                                    });
                            }
                            TabView::Hex => {
                                let tab = &ex.tabs[idx];
                                let dump = hex_dump(&tab.page_bytes, tab.page_offset);
                                egui::ScrollArea::both()
                                    .id_salt(("explorer_viewer", path_key.as_str()))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(dump)
                                                    .monospace()
                                                    .size(12.5)
                                                    .color(text_color()),
                                            )
                                            .selectable(true),
                                        );
                                    });
                            }
                        }
                    }
                });
        }
        self.apply_explorer_acts(acts);
    }

    /// Voice panel (right side): push-to-talk, transcript, TTS settings and
    /// speech queue status.
    fn show_voice_panel(&mut self, ctx: &egui::Context, actions: &mut Vec<UiAction>) {
        let open = self.settings.voice_enabled && self.voice.open;
        let target = self
            .active
            .and_then(|id| self.session_pos(id))
            .and_then(|idx| self.sessions.get(idx))
            .map(|s| format!("{} · {}", s.name, s.detail))
            .unwrap_or_else(|| "No active session".into());
        let mut start_req = false;
        let mut stop_req = false;
        let mut send_req = false;
        let mut test_req = false;
        let mut stop_speech_req = false;
        egui::SidePanel::right("voice_panel")
            .resizable(true)
            .default_width(312.0)
            .min_width(250.0)
            .max_width(440.0)
            .frame(
                egui::Frame::none()
                    .fill(panel_bg())
                    .inner_margin(egui::Margin::symmetric(12.0, 12.0)),
            )
            .show_animated(ctx, open, |ui| {
                ui.horizontal(|ui| {
                    icons::icon(ui, Icon::Mic, 19.0, accent_color());
                    ui.label(RichText::new("Voice").size(17.0).strong().color(text_color()));
                    egui::Frame::none()
                        .fill(Color32::from_rgba_unmultiplied(0xfb, 0xbf, 0x24, 36))
                        .rounding(9.0)
                        .inner_margin(egui::Margin::symmetric(7.0, 2.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("EXPERIMENTAL")
                                    .size(9.0)
                                    .strong()
                                    .color(orange_color()),
                            );
                        })
                        .response
                        .on_hover_text(
                            "Voice mode is experimental: dictation and speech playback \
                             can be unstable on some systems.",
                        );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::icon_button(
                            ui,
                            Icon::Close,
                            22.0,
                            "Hide voice panel (Ctrl+Shift+U)",
                            text_dim(),
                            row_hover(),
                        )
                        .clicked()
                        {
                            actions.push(UiAction::ToggleVoice);
                        }
                    });
                });
                ui.label(
                    RichText::new("Experimental · neural EN/VI · local fallback")
                        .size(10.5)
                        .color(text_faint()),
                );
                ui.add_space(6.0);

                let (status_icon, status, color) = if self.voice.listening {
                    (Icon::Mic, "Listening…", accent_color())
                } else if self.voice.tts.is_speaking() {
                    (Icon::Volume, "Speaking…", green_color())
                } else if self.voice.muted {
                    (Icon::Pause, "Paused (muted)", orange_color())
                } else {
                    (Icon::CheckCircle, "Ready", green_color())
                };
                ui.horizontal(|ui| {
                    icons::icon(ui, status_icon, 14.0, color);
                    ui.label(RichText::new(status).size(12.0).color(color));
                });
                ui.label(
                    RichText::new(format!("Target: {target}"))
                        .size(11.0)
                        .color(text_dim()),
                );
                if let Some(err) = self.voice.tts.last_error() {
                    ui.add_space(4.0);
                    egui::Frame::none()
                        .fill(Color32::from_rgb(0x2a, 0x14, 0x16))
                        .rounding(6.0)
                        .inner_margin(egui::Margin::symmetric(8.0, 6.0))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("Speech output: {err}"))
                                        .size(11.0)
                                        .color(red_color()),
                                )
                                .wrap(),
                            );
                        });
                }
                ui.add_space(8.0);

                // Push to talk.
                let voice_w = ui.available_width();
                if self.voice.listening {
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Stop, "Stop listening", Color32::WHITE)
                            .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                            .width(voice_w)
                            .height(34.0)
                            .icon_size(14.0)
                            .text_size(12.5)
                            .strong()
                            .rounding(8.0),
                    )
                    .on_hover_text("Stop dictation and send the transcript")
                    .clicked()
                    {
                        stop_req = true;
                    }
                    ui.label(
                        RichText::new("Speak now — recognized text appears below.")
                            .size(10.5)
                            .color(text_dim()),
                    );
                } else if icons::label_button(
                    ui,
                    icons::LabelButton::new(Icon::Mic, "Start listening (hold F9)", Color32::WHITE)
                        .fill(accent_color())
                        .width(voice_w)
                        .height(34.0)
                        .icon_size(14.0)
                        .text_size(12.5)
                        .strong()
                        .rounding(8.0),
                )
                .on_hover_text("Windows dictation via System.Speech")
                .clicked()
                {
                    start_req = true;
                }
                if let Some(err) = &self.voice.stt_error {
                    ui.add_space(4.0);
                    egui::Frame::none()
                        .fill(Color32::from_rgb(0x2a, 0x14, 0x16))
                        .rounding(6.0)
                        .inner_margin(egui::Margin::symmetric(8.0, 6.0))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("Speech input: {err}"))
                                        .size(11.0)
                                        .color(red_color()),
                                )
                                .wrap(),
                            );
                        });
                }
                ui.add_space(8.0);

                // Transcript.
                ui.horizontal(|ui| {
                    icons::icon(ui, Icon::File, 12.0, text_faint());
                    ui.label(
                        RichText::new("VOICE TRANSCRIPT")
                            .size(10.5)
                            .strong()
                            .color(text_faint()),
                    );
                });
                ui.add(
                    egui::TextEdit::multiline(&mut self.voice.transcript)
                        .hint_text("Say something, or type a prompt/command here…")
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Send, "Send to terminal", Color32::WHITE)
                            .fill(accent_color())
                            .height(28.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .strong()
                            .rounding(6.0),
                    )
                    .clicked()
                    {
                        send_req = true;
                    }
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Trash, "Clear", text_dim())
                            .fill(card_bg())
                            .height(28.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .rounding(6.0),
                    )
                    .clicked()
                    {
                        self.voice.transcript.clear();
                    }
                });
                ui.checkbox(&mut self.voice.auto_send, "Auto-send recognized speech");
                ui.checkbox(
                    &mut self.voice.noise_suppression,
                    "Suppress background noise (RNNoise)",
                )
                .on_hover_text(
                    "Captures the microphone, removes ambient noise with RNNoise and sends only speech segments to Windows dictation",
                );
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                // Speech output settings.
                ui.horizontal(|ui| {
                    icons::icon(ui, Icon::Volume, 12.0, text_faint());
                    ui.label(
                        RichText::new("SPEECH OUTPUT")
                            .size(10.5)
                            .strong()
                            .color(text_faint()),
                    );
                });
                ui.checkbox(&mut self.voice.auto_read, "Auto-read responses (active session)");
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Reading mode").size(11.5).color(text_dim()));
                    for m in ReadingMode::all() {
                        if ui
                            .selectable_label(self.voice.mode == m, m.label())
                            .clicked()
                        {
                            self.voice.mode = m;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Voice").size(11.5).color(text_dim()));
                    let selected = voice::voice_label(&self.voice.selected_voice);
                    let mut options: Vec<(String, String)> = Vec::new();
                    options.push((String::new(), voice::AUTO_VOICE_LABEL.to_string()));
                    for opt in voice::NEURAL_VOICES {
                        options.push((opt.id.to_string(), opt.label.to_string()));
                    }
                    for v in &self.voice.voices {
                        options.push((v.clone(), format!("Local · {v}")));
                    }
                    egui::ComboBox::from_id_salt("voice_select")
                        .selected_text(selected)
                        .width(190.0)
                        .show_ui(ui, |ui| {
                            for (id, label) in options {
                                if ui
                                    .selectable_label(self.voice.selected_voice == id, label)
                                    .clicked()
                                {
                                    self.voice.selected_voice = id;
                                }
                            }
                        });
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Speed").size(11.5).color(text_dim()));
                    ui.add(egui::Slider::new(&mut self.voice.rate, -5..=5));
                });
                ui.horizontal(|ui| {
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Play, "Test voice", text_color())
                            .fill(card_bg())
                            .height(27.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .rounding(6.0),
                    )
                    .clicked()
                    {
                        test_req = true;
                    }
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Stop, "Stop speaking", text_color())
                            .fill(card_bg())
                            .height(27.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .rounding(6.0),
                    )
                    .clicked()
                    {
                        stop_speech_req = true;
                    }
                });
                ui.checkbox(&mut self.voice.muted, "Mute / pause automatic speech");

                let pending = self.voice.tts.pending();
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Speech queue: {pending} pending"))
                        .size(11.0)
                        .color(text_dim()),
                );
                if let Some(cur) = self.voice.tts.current() {
                    ui.label(
                        RichText::new(format!("Speaking: {}", truncate_chars(&cur, 90)))
                            .size(11.0)
                            .color(green_color()),
                    );
                }
                if let Some(last) = &self.voice.last_spoken {
                    ui.label(
                        RichText::new(format!("Last read: {}", truncate_chars(last, 110)))
                            .size(10.5)
                            .color(text_faint()),
                    );
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "F9 hold = push to talk · code/diffs/logs are skipped · approval requests jump the queue",
                    )
                    .size(10.0)
                    .color(text_faint()),
                );
            });
        if start_req {
            self.start_listening();
        }
        if stop_req {
            self.stop_listening(true);
        }
        if send_req {
            let t = std::mem::take(&mut self.voice.transcript);
            self.submit_voice_text(t);
        }
        if test_req {
            let voice_name = self.voice.selected_voice.clone();
            self.voice.tts.speak(
                "Hello. Xin chào, đây là TermFlow. Sẵn sàng đọc tiếng Anh và tiếng Việt.",
                true,
                &voice_name,
                self.voice.rate,
            );
        }
        if stop_speech_req {
            self.voice.tts.stop();
            self.voice.last_spoken = None;
        }
    }

    /// Confirmation before sending a destructive command from voice input.
    fn show_confirm_send(&mut self, ctx: &egui::Context) {
        let Some(text) = self.voice.confirm_send.clone() else {
            return;
        };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.voice.confirm_send = None;
            return;
        }
        let mut act: Option<bool> = None;
        egui::Window::new("Run command?")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Voice input looks like a destructive command:")
                        .color(orange_color()),
                );
                ui.add_space(4.0);
                ui.label(RichText::new(&text).monospace().color(text_color()));
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Confirm before sending it to the active terminal.")
                        .size(11.5)
                        .color(text_dim()),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Play, "Run command", Color32::WHITE)
                            .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                            .height(28.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .strong()
                            .rounding(6.0),
                    )
                    .clicked()
                    {
                        act = Some(true);
                    }
                    if icons::label_button(
                        ui,
                        icons::LabelButton::new(Icon::Close, "Cancel", text_color())
                            .fill(card_bg())
                            .height(28.0)
                            .icon_size(13.0)
                            .text_size(11.5)
                            .rounding(6.0),
                    )
                    .clicked()
                    {
                        act = Some(false);
                    }
                });
            });
        match act {
            Some(true) => {
                self.voice.confirm_send = None;
                self.send_to_active(&text);
            }
            Some(false) => self.voice.confirm_send = None,
            None => {}
        }
    }

    /// Command Center overlay (Ctrl+Shift+H): fuzzy search over command
    /// history with favorites first; click or Enter re-runs in the active pane.
    fn show_history(&mut self, ctx: &egui::Context) {
        if !self.history_ui.open {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.history_ui.open = false;
            return;
        }
        let query = self.history_ui.query.clone();
        let matched = self.history.search(&query);
        {
            let st = &mut self.history_ui;
            if matched.is_empty() {
                st.selected = 0;
            } else {
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                    st.selected = st.selected.saturating_sub(1);
                }
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                    st.selected = (st.selected + 1).min(matched.len() - 1);
                }
                if st.selected >= matched.len() {
                    st.selected = matched.len() - 1;
                }
            }
        }
        let sel = self.history_ui.selected;
        let now = history::now_unix();
        let rows: Vec<HistoryRow> = matched
            .iter()
            .filter_map(|&idx| {
                self.history.entries().get(idx).map(|e| HistoryRow {
                    idx,
                    command: e.command.clone(),
                    session: e.session.clone(),
                    at: e.at,
                    favorite: e.favorite,
                })
            })
            .collect();
        let mut run: Option<String> = None;
        let mut toggle_fav: Option<usize> = None;
        let mut remove: Option<usize> = None;
        let mut clear = false;
        if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
            if let Some(row) = rows.get(sel) {
                run = Some(row.command.clone());
            }
        }
        {
            let st = &mut self.history_ui;
            egui::Area::new(egui::Id::new("command_history"))
                .order(egui::Order::Foreground)
                .anchor(Align2::CENTER_TOP, [0.0, 72.0])
                .show(ctx, |ui| {
                    egui::Frame::none()
                        .fill(card_bg())
                        .stroke(Stroke::new(1.0_f32, border_color()))
                        .rounding(10.0)
                        .inner_margin(egui::Margin::same(12.0))
                        .show(ui, |ui| {
                            ui.set_width(620.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Command History")
                                        .size(15.0)
                                        .strong()
                                        .color(text_color()),
                                );
                                ui.label(
                                    RichText::new(format!("{} entries", rows.len()))
                                        .size(11.0)
                                        .color(text_faint()),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("Clear")
                                                        .size(11.0)
                                                        .color(text_dim()),
                                                )
                                                .frame(false),
                                            )
                                            .on_hover_text(
                                                "Remove all non-favorite entries",
                                            )
                                            .clicked()
                                        {
                                            clear = true;
                                        }
                                    },
                                );
                            });
                            ui.label(
                                RichText::new(
                                    "Favorites are kept on clear · click or Enter runs in the active terminal",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                            ui.add_space(6.0);
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut st.query)
                                    .hint_text("Search commands (fuzzy)…")
                                    .desired_width(f32::INFINITY),
                            );
                            if st.focus_requested {
                                resp.request_focus();
                                st.focus_requested = false;
                            }
                            if resp.changed() {
                                st.selected = 0;
                            }
                            ui.add_space(8.0);
                            egui::ScrollArea::vertical()
                                .max_height(340.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    if rows.is_empty() {
                                        ui.label(
                                            RichText::new(if query.trim().is_empty() {
                                                "No commands recorded yet — type a command in the terminal."
                                            } else {
                                                "No matching commands."
                                            })
                                            .size(12.0)
                                            .color(text_dim()),
                                        );
                                    }
                                    for (i, row) in rows.iter().enumerate() {
                                        if let Some(click) =
                                            draw_history_row(ui, row, i, i == sel, now)
                                        {
                                            match click {
                                                HistoryRowClick::Run => {
                                                    run = Some(row.command.clone());
                                                }
                                                HistoryRowClick::ToggleFav(idx) => {
                                                    toggle_fav = Some(idx);
                                                }
                                                HistoryRowClick::Delete(idx) => {
                                                    remove = Some(idx);
                                                }
                                            }
                                        }
                                    }
                                });
                        });
                });
        }
        if let Some(idx) = toggle_fav {
            self.history.toggle_favorite_at(idx);
            let _ = self.history.save(&self.history_path);
        }
        if let Some(idx) = remove {
            self.history.remove_at(idx);
            let _ = self.history.save(&self.history_path);
            self.history_ui.selected = self.history_ui.selected.saturating_sub(1);
        }
        if clear {
            self.history.clear_non_favorites();
            let _ = self.history.save(&self.history_path);
            self.history_ui.selected = 0;
        }
        if let Some(cmd) = run {
            self.history_ui.open = false;
            self.submit_voice_text(cmd);
        }
    }

    /// Workspace (project) editor dialog: name + checked saved sessions.
    fn show_workspace_editor(&mut self, ctx: &egui::Context) {
        if self.workspace_editor.is_none() {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.workspace_editor = None;
            return;
        }
        let profiles = self.profiles.clone();
        let mut action: Option<EditorAction> = None;
        let mut open_tmux_picker = false;
        {
            let ed = self.workspace_editor.as_mut().unwrap();
            let title = if ed.idx.is_some() {
                "Edit workspace preset"
            } else {
                "New workspace preset"
            };
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .default_width(430.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(
                            "A workspace preset is a one-click launch: it opens the selected \
                             sessions side by side in split panes. It does not group sessions — \
                             set each session's Environment (SIT, UAT, PROD, …) for that.",
                        )
                        .size(11.0)
                        .color(text_dim()),
                    );
                    ui.add_space(6.0);
                    ui.label("Preset name");
                    ui.add(
                        egui::TextEdit::singleline(&mut ed.name)
                            .hint_text("e.g. Morning dev stack")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("SESSIONS TO OPEN TOGETHER")
                            .size(10.5)
                            .strong()
                            .color(text_faint()),
                    );
                    ui.horizontal(|ui| {
                        ui.label("Saved SSH profiles");
                        if btn_secondary(ui, Icon::Plus, "Add tmux sessions…").clicked() {
                            open_tmux_picker = true;
                        }
                    });
                    egui::ScrollArea::vertical()
                        .max_height(120.0)
                        .show(ui, |ui| {
                            if profiles.is_empty() {
                                ui.label(
                                    RichText::new(
                                        "No saved profiles yet — add one or choose a tmux target.",
                                    )
                                    .size(11.5)
                                    .color(text_dim()),
                                );
                            }
                            for p in &profiles {
                                let target = SessionTarget::Profile(p.name.clone());
                                let mut included = ed.members.contains(&target);
                                let label = format!(
                                    "{} · {} · {}",
                                    p.name,
                                    p.environment_label().unwrap_or("no environment"),
                                    shell_label(p)
                                );
                                if ui.checkbox(&mut included, label).changed() {
                                    if included {
                                        if !ed.members.contains(&target) {
                                            ed.members.push(target);
                                        }
                                    } else {
                                        ed.members.retain(|member| member != &target);
                                    }
                                }
                            }
                        });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("PRESET MEMBERS · top to bottom is pane order")
                            .size(10.5)
                            .strong()
                            .color(text_faint()),
                    );
                    let mut member_edit = None;
                    egui::ScrollArea::vertical()
                        .max_height(150.0)
                        .show(ui, |ui| {
                            if ed.members.is_empty() {
                                ui.label(
                                    RichText::new("No sessions selected.")
                                        .size(11.5)
                                        .color(text_dim()),
                                );
                            }
                            for (i, member) in ed.members.iter().enumerate() {
                                let (label, valid) = workspace_target_label(member, &profiles);
                                ui.horizontal(|ui| {
                                    let text = RichText::new(label).size(11.0);
                                    ui.label(if valid {
                                        text.color(text_dim())
                                    } else {
                                        text.color(red_color())
                                    });
                                    if ui.small_button("↑").on_hover_text("Move up").clicked() {
                                        member_edit = Some(WorkspaceMemberEdit::MoveUp(i));
                                    }
                                    if ui.small_button("↓").on_hover_text("Move down").clicked() {
                                        member_edit = Some(WorkspaceMemberEdit::MoveDown(i));
                                    }
                                    if ui
                                        .small_button("×")
                                        .on_hover_text("Remove from preset")
                                        .clicked()
                                    {
                                        member_edit = Some(WorkspaceMemberEdit::Remove(i));
                                    }
                                });
                            }
                        });
                    match member_edit {
                        Some(WorkspaceMemberEdit::MoveUp(i)) if i > 0 => ed.members.swap(i, i - 1),
                        Some(WorkspaceMemberEdit::MoveDown(i)) if i + 1 < ed.members.len() => {
                            ed.members.swap(i, i + 1)
                        }
                        Some(WorkspaceMemberEdit::Remove(i)) if i < ed.members.len() => {
                            ed.members.remove(i);
                        }
                        _ => {}
                    }
                    if let Some(e) = &ed.error {
                        ui.colored_label(red_color(), format!("Error: {e}"));
                    }
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if btn_primary(ui, Icon::Save, "Save").clicked() {
                            action = Some(EditorAction::Save);
                        }
                        if btn_secondary(ui, Icon::Play, "Save & Open").clicked() {
                            action = Some(EditorAction::SaveOpen);
                        }
                        if ed.idx.is_some() && btn_danger(ui, Icon::Trash, "Delete").clicked() {
                            action = Some(EditorAction::Delete);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                                action = Some(EditorAction::Cancel);
                            }
                        });
                    });
                });
        }
        if open_tmux_picker {
            self.open_workspace_tmux_picker();
        }
        match action {
            Some(EditorAction::Save) => match self.apply_workspace_editor() {
                Ok(_) => self.workspace_editor = None,
                Err(e) => {
                    if let Some(ed) = self.workspace_editor.as_mut() {
                        ed.error = Some(e);
                    }
                }
            },
            Some(EditorAction::SaveOpen) => match self.apply_workspace_editor() {
                Ok(idx) => {
                    self.workspace_editor = None;
                    self.open_workspace(idx);
                }
                Err(e) => {
                    if let Some(ed) = self.workspace_editor.as_mut() {
                        ed.error = Some(e);
                    }
                }
            },
            Some(EditorAction::Delete) => {
                if let Some(ed) = self.workspace_editor.take() {
                    if let Some(i) = ed.idx {
                        if i < self.workspaces.len() {
                            self.workspaces.remove(i);
                            let _ = self.persist_profiles();
                        }
                    }
                }
            }
            Some(EditorAction::Cancel) => self.workspace_editor = None,
            None => {}
        }
    }

    /// Remote tmux manager dialog: pick an SSH profile, list/create/attach/kill
    /// tmux sessions on the remote host.
    fn show_tmux_dialog(&mut self, ctx: &egui::Context) {
        if !self.tmux_ui.open {
            return;
        }
        if self.tmux_ui.mode == TmuxUiMode::WorkspacePicker {
            self.show_workspace_tmux_picker(ctx);
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.tmux_ui.open = false;
            return;
        }
        let ssh_profiles: Vec<(usize, String, String)> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.local)
            .map(|(i, p)| {
                (
                    i,
                    p.name.clone(),
                    format!("{}@{}:{}", p.user, p.host, p.port),
                )
            })
            .collect();
        let mut close = false;
        let mut select_profile: Option<usize> = None;
        let mut refresh = false;
        let mut create_req = false;
        let mut attach_req: Option<String> = None;
        let mut kill_req: Option<String> = None;
        {
            let tui = &mut self.tmux_ui;
            egui::Window::new("Remote tmux sessions")
                .collapsible(false)
                .resizable(false)
                .default_width(520.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(
                            "Manage tmux sessions on an SSH host (EC2). Attach opens an SSH tab running `tmux new-session -A -s <name>`.",
                        )
                        .size(10.5)
                        .color(text_faint()),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("SSH profile");
                        let selected_label = tui
                            .profile_idx
                            .and_then(|i| {
                                ssh_profiles
                                    .iter()
                                    .find(|(pi, _, _)| *pi == i)
                                    .map(|(_, n, a)| format!("{n} · {a}"))
                            })
                            .unwrap_or_else(|| "Select…".into());
                        egui::ComboBox::from_id_salt("tmux_profile")
                            .selected_text(selected_label)
                            .width(260.0)
                            .show_ui(ui, |ui| {
                                for (pi, name, addr) in &ssh_profiles {
                                    if ui
                                        .selectable_label(
                                            tui.profile_idx == Some(*pi),
                                            format!("{name} · {addr}"),
                                        )
                                        .clicked()
                                    {
                                        select_profile = Some(*pi);
                                    }
                                }
                            });
                        if btn_secondary(ui, Icon::Refresh, "Refresh").clicked() {
                            refresh = true;
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut tui.new_name)
                                .hint_text("new tmux session name (e.g. claude)")
                                .desired_width(240.0),
                        );
                        if btn_primary(ui, Icon::Plus, "Create").clicked() {
                            create_req = true;
                        }
                        if tui.loading {
                            ui.spinner();
                            ui.label(RichText::new("working…").size(11.0).color(text_dim()));
                        }
                    });
                    if let Some(err) = &tui.error {
                        ui.add_space(4.0);
                        ui.colored_label(red_color(), format!("tmux: {err}"));
                    }
                    ui.add_space(6.0);
                    ui.separator();
                    if tui.sessions.is_empty() && !tui.loading && tui.error.is_none() {
                        ui.label(
                            RichText::new("No tmux sessions reported.").size(12.0).color(text_dim()),
                        );
                    }
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for s in &tui.sessions {
                                ui.horizontal(|ui| {
                                    let attached = if s.attached { " · attached" } else { "" };
                                    ui.label(
                                        RichText::new(&s.name).monospace().size(12.5).color(text_color()),
                                    );
                                    ui.label(
                                        RichText::new(format!("{} window(s){attached}", s.windows))
                                            .size(10.5)
                                            .color(text_dim()),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if icons::label_button(
                                                ui,
                                                icons::LabelButton::new(
                                                    Icon::Trash,
                                                    "Kill",
                                                    red_color(),
                                                )
                                                .height(24.0)
                                                .icon_size(12.0)
                                                .text_size(11.0)
                                                .frame(false),
                                            )
                                            .on_hover_text("tmux kill-session")
                                            .clicked()
                                            {
                                                kill_req = Some(s.name.clone());
                                            }
                                            if icons::label_button(
                                                ui,
                                                icons::LabelButton::new(
                                                    Icon::Play,
                                                    "Attach",
                                                    Color32::WHITE,
                                                )
                                                .fill(accent_color())
                                                .height(25.0)
                                                .icon_size(12.0)
                                                .text_size(11.0)
                                                .strong()
                                                .rounding(6.0),
                                            )
                                            .on_hover_text(
                                                "Open an SSH tab attached to this tmux session",
                                            )
                                            .clicked()
                                            {
                                                attach_req = Some(s.name.clone());
                                            }
                                        },
                                    );
                                });
                            }
                        });
                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(
                                "tmux keeps running on the server when deckterm closes.",
                            )
                            .size(10.0)
                            .color(text_faint()),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if btn_secondary(ui, Icon::Close, "Close").clicked() {
                                close = true;
                            }
                        });
                    });
                });
        }
        if close {
            self.tmux_ui.open = false;
            self.tmux_ui.confirm_kill = None;
        }
        if let Some(pi) = select_profile {
            self.tmux_ui.profile_idx = Some(pi);
            self.refresh_tmux();
        }
        if refresh {
            self.refresh_tmux();
        }
        if create_req {
            let name = std::mem::take(&mut self.tmux_ui.new_name);
            self.tmux_create(name);
        }
        if let Some(name) = attach_req {
            self.tmux_attach(&name);
        }
        if let Some(name) = kill_req {
            self.tmux_ui.confirm_kill = Some(name);
        }
    }

    /// Pick one or more remote tmux sessions to add to the open workspace preset.
    fn show_workspace_tmux_picker(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.tmux_ui.open = false;
            self.tmux_ui.mode = TmuxUiMode::Manage;
            self.tmux_ui.selected_targets.clear();
            return;
        }
        let ssh_profiles: Vec<(usize, String, String)> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, profile)| !profile.local)
            .map(|(i, profile)| {
                (
                    i,
                    profile.name.clone(),
                    format!("{}@{}:{}", profile.user, profile.host, profile.port),
                )
            })
            .collect();
        let current_profile_name = self
            .tmux_ui
            .profile_idx
            .and_then(|i| self.profiles.get(i))
            .filter(|profile| !profile.local)
            .map(|profile| profile.name.clone());
        let mut select_profile = None;
        let mut refresh = false;
        let mut add_to_workspace = false;
        let mut cancel = false;
        {
            let tmux_ui = &mut self.tmux_ui;
            egui::Window::new("Add tmux sessions to workspace")
                .collapsible(false)
                .resizable(false)
                .default_width(520.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(
                            "Choose an SSH profile, then select tmux sessions. Repeat with other profiles before adding. Opening a preset creates the named tmux session if it no longer exists.",
                        )
                        .size(10.5)
                        .color(text_faint()),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("SSH profile");
                        let selected_label = tmux_ui
                            .profile_idx
                            .and_then(|i| ssh_profiles.iter().find(|(pi, _, _)| *pi == i))
                            .map(|(_, name, address)| format!("{name} · {address}"))
                            .unwrap_or_else(|| "Select…".into());
                        egui::ComboBox::from_id_salt("workspace_tmux_profile")
                            .selected_text(selected_label)
                            .width(300.0)
                            .show_ui(ui, |ui| {
                                for (pi, name, address) in &ssh_profiles {
                                    if ui
                                        .selectable_label(
                                            tmux_ui.profile_idx == Some(*pi),
                                            format!("{name} · {address}"),
                                        )
                                        .clicked()
                                    {
                                        select_profile = Some(*pi);
                                    }
                                }
                            });
                        if btn_secondary(ui, Icon::Refresh, "Refresh").clicked() {
                            refresh = true;
                        }
                        if tmux_ui.loading {
                            ui.spinner();
                        }
                    });
                    if let Some(error) = &tmux_ui.error {
                        ui.colored_label(red_color(), format!("tmux: {error}"));
                    }
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .show(ui, |ui| {
                            if tmux_ui.sessions.is_empty() && !tmux_ui.loading {
                                ui.label(RichText::new("No tmux sessions reported.").size(11.5).color(text_dim()));
                            }
                            for session in &tmux_ui.sessions {
                                let target = current_profile_name
                                    .as_ref()
                                    .map(|profile| SessionTarget::tmux(profile.clone(), session.name.clone()));
                                if let Some(target) = target {
                                    let mut selected = tmux_ui.selected_targets.contains(&target);
                                    let valid_name = tmux::sanitize_name(&session.name).is_some();
                                    let attached = if session.attached { " · attached" } else { "" };
                                    let response = ui.add_enabled_ui(valid_name, |ui| {
                                        ui.checkbox(
                                            &mut selected,
                                            format!("{} · {} window(s){attached}", session.name, session.windows),
                                        )
                                    });
                                    if response.inner.changed() {
                                        if selected {
                                            if !tmux_ui.selected_targets.contains(&target) {
                                                tmux_ui.selected_targets.push(target);
                                            }
                                        } else {
                                            tmux_ui.selected_targets.retain(|item| item != &target);
                                        }
                                    }
                                    if !valid_name {
                                        ui.weak("Unsupported tmux session name");
                                    }
                                }
                            }
                        });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let count = tmux_ui.selected_targets.len();
                        if ui
                            .add_enabled(count > 0, egui::Button::new(format!("Add {count} to preset")))
                            .clicked()
                        {
                            add_to_workspace = true;
                        }
                        if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
        }
        if let Some(profile_idx) = select_profile {
            self.tmux_ui.profile_idx = Some(profile_idx);
            self.refresh_tmux();
        }
        if refresh {
            self.refresh_tmux();
        }
        if add_to_workspace {
            let selected = std::mem::take(&mut self.tmux_ui.selected_targets);
            if let Some(editor) = self.workspace_editor.as_mut() {
                append_workspace_targets(&mut editor.members, selected);
            }
            self.tmux_ui.open = false;
            self.tmux_ui.mode = TmuxUiMode::Manage;
        } else if cancel {
            self.tmux_ui.open = false;
            self.tmux_ui.mode = TmuxUiMode::Manage;
            self.tmux_ui.selected_targets.clear();
        }
    }

    /// Confirmation before killing a remote tmux session (destructive).
    fn show_confirm_tmux_kill(&mut self, ctx: &egui::Context) {
        let Some(name) = self.tmux_ui.confirm_kill.clone() else {
            return;
        };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.tmux_ui.confirm_kill = None;
            return;
        }
        let mut act: Option<bool> = None;
        egui::Window::new("Kill tmux session?")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!("Kill remote tmux session “{name}”?"));
                ui.weak("Processes running inside it (e.g. Claude/Codex) will be terminated.");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Kill session").strong().color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                            .rounding(6.0),
                        )
                        .clicked()
                    {
                        act = Some(true);
                    }
                    if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                        act = Some(false);
                    }
                });
            });
        match act {
            Some(true) => {
                self.tmux_ui.confirm_kill = None;
                self.tmux_kill(name);
            }
            Some(false) => self.tmux_ui.confirm_kill = None,
            None => {}
        }
    }

    /// Command palette (Ctrl+K): fuzzy search over sessions and actions.
    /// Close the topmost tool dialog on Escape. Settings needs special handling
    /// because its draft previews live; nested editors close before their host.
    fn handle_dialog_escape(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            return;
        }
        if self.tools.tunnel_editor.is_some() {
            self.tools.tunnel_editor = None;
        } else if self.tools.files_editor.is_some() {
            self.tools.files_editor = None;
        } else if self.tools.mcp_open {
            self.tools.mcp_open = false;
        } else if self.tools.ai_open {
            self.tools.ai_open = false;
        } else if self.tools.approvals_open {
            self.tools.approvals_open = false;
        } else if self.tools.agents_open {
            self.tools.agents_open = false;
        } else if self.tools.sso_open {
            self.tools.sso_open = false;
        } else if self.tools.ec2_open {
            self.tools.ec2_open = false;
        } else if self.tools.known_hosts_open {
            self.tools.known_hosts_open = false;
        } else if self.tools.monitor_open {
            self.tools.monitor_open = false;
        } else if self.tools.tunnels_open {
            self.tools.tunnels_open = false;
        } else if self.tools.files_open {
            self.tools.files_open = false;
        } else if self.tools.search_open {
            self.tools.search_open = false;
        } else if self.tools.settings_open {
            self.cancel_settings_dialog(ctx);
        } else {
            return;
        }
        ctx.request_repaint();
    }

    fn show_tool_dialogs(&mut self, ctx: &egui::Context) {
        self.handle_dialog_escape(ctx);
        self.show_settings_dialog(ctx);
        self.show_search_dialog(ctx);
        self.show_files_dialog(ctx);
        self.show_tunnels_dialog(ctx);
        self.show_monitor_dialog(ctx);
        self.show_known_hosts_dialog(ctx);
        self.show_ec2_dialog(ctx);
        self.show_sso_dialog(ctx);
        self.show_agents_dialog(ctx);
        self.show_approvals_dialog(ctx);
        self.show_ai_dialog(ctx);
        self.show_mcp_dialog(ctx);
    }

    fn show_settings_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.settings_open {
            return;
        }
        let mut open = true;
        let mut draft = std::mem::take(&mut self.tools.settings_draft);
        let mut save = false;
        let mut cancel = false;
        let mut check_update = false;
        let mut active_tab = self.tools.settings_tab;
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(640.0)
            .min_width(600.0)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for tab in SettingsTab::ALL {
                        let resp = ui.selectable_label(
                            active_tab == tab,
                            RichText::new(tab.label()).strong(),
                        );
                        if resp.clicked() {
                            active_tab = tab;
                        }
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(430.0)
                    .show(ui, |ui| match active_tab {
                        SettingsTab::Appearance => {
                            ui.label(
                                RichText::new("Appearance").strong().color(accent_color()),
                            );
                            ui.horizontal(|ui| {
                                ui.label("Theme");
                                let dark = ui.selectable_value(
                                    &mut draft.theme,
                                    AppTheme::Dark,
                                    "Dark",
                                );
                                let light = ui.selectable_value(
                                    &mut draft.theme,
                                    AppTheme::Light,
                                    "Light",
                                );
                                if dark.changed() || light.changed() {
                                    // Preview the new theme immediately; Save keeps it,
                                    // Cancel / closing reloads the saved theme.
                                    configure_style(ctx, draft.theme);
                                    self.applied_theme = draft.theme;
                                }
                            });
                            ui.label(
                                RichText::new(
                                    "Preview applies immediately. Save stores it; Cancel reloads the saved theme. Light theme also switches the terminal ANSI 16-color palette to a high-contrast light palette.",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("Terminal font size (default)");
                                let changed = ui
                                    .add(
                                        egui::Slider::new(&mut draft.font_size, 9.0..=28.0)
                                            .step_by(1.0),
                                    )
                                    .changed();
                                if changed {
                                    draft.font_size =
                                        AppSettings::clamped_font_size(draft.font_size);
                                    ctx.request_repaint();
                                }
                                ui.label(format!("{:.0}px", draft.font_size));
                            });
                            ui.label(
                                RichText::new(
                                    "Preview applies immediately. Save stores it; Cancel reloads the saved font size. Per-pane override: Ctrl+= / Ctrl+- adjusts the focused pane.",
                                )
                                .size(11.0)
                                .color(text_dim()),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("Scrollback lines per pane");
                                let mut lines = draft.scrollback_lines as u32;
                                if ui
                                    .add(egui::DragValue::new(&mut lines).range(1_000..=100_000))
                                    .changed()
                                {
                                    draft.scrollback_lines = lines as usize;
                                }
                                ui.label(
                                    RichText::new("applies to new sessions")
                                        .size(10.5)
                                        .color(text_faint()),
                                );
                            });
                        }
                        SettingsTab::Terminal => {
                            ui.label(
                                RichText::new("Environment variables").strong().color(accent_color()),
                            );
                            ui.label(
                                RichText::new("Passed to all local sessions.")
                                    .size(10.5)
                                    .color(text_faint()),
                            );
                            ui.add_space(4.0);
                            let mut remove_env = None;
                            for (i, e) in draft.env.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut e.name)
                                            .hint_text("NAME")
                                            .desired_width(150.0),
                                    );
                                    ui.label("=");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut e.value)
                                            .hint_text("value")
                                            .desired_width(300.0),
                                    );
                                    if ui.small_button("×").clicked() {
                                        remove_env = Some(i);
                                    }
                                });
                            }
                            if let Some(i) = remove_env {
                                draft.env.remove(i);
                            }
                            if ui.small_button("+ Add env var").clicked() {
                                draft.env.push(EnvVar::default());
                            }
                            if draft.env.is_empty() {
                                ui.label(
                                    RichText::new(
                                        "No environment variables configured.",
                                    )
                                    .size(11.0)
                                    .color(text_faint()),
                                );
                            }
                        }
                        SettingsTab::Attention => {
                            ui.label(
                                RichText::new("Background attention detection")
                                    .strong()
                                    .color(accent_color()),
                            );
                            ui.label(
                                RichText::new(
                                    "Strong evidence (OSC 133 command exit, terminal notifications/bell, approval prompts, closed/error) and a real shell prompt on the cursor row raise a badge. Silence alone never does. Focused terminals are never badged.",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut draft.attention.enabled,
                                "Enable prompt/screen attention detection",
                            );
                            egui::Grid::new("settings_attention_grid")
                                .num_columns(2)
                                .spacing([12.0, 8.0])
                                .show(ui, |ui| {
                                    ui.label("Prompt debounce (ms)");
                                    ui.add(
                                        egui::DragValue::new(&mut draft.attention.debounce_ms)
                                            .range(50..=2_000),
                                    );
                                    ui.end_row();
                                    ui.label("Quiet time before Finished (ms)");
                                    ui.add(
                                        egui::DragValue::new(&mut draft.attention.quiet_ms)
                                            .range(100..=5_000),
                                    );
                                    ui.end_row();
                                    ui.label("Ignore fast OSC completions under (ms)");
                                    ui.add(
                                        egui::DragValue::new(
                                            &mut draft.attention.min_command_ms,
                                        )
                                        .range(0..=60_000),
                                    );
                                    ui.end_row();
                                });
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Notifications (background sessions)")
                                    .strong()
                                    .color(text_color()),
                            );
                            ui.checkbox(
                                &mut draft.attention.notify_input,
                                "Notify for Needs input / Error",
                            );
                            ui.horizontal_wrapped(|ui| {
                                ui.checkbox(&mut draft.attention.beep_input, "Beep");
                                ui.checkbox(&mut draft.attention.toast_input, "Toast");
                                ui.add_enabled(
                                    draft.voice_enabled,
                                    egui::Checkbox::new(&mut draft.attention.speak_input, "Speak"),
                                )
                                .on_disabled_hover_text(
                                    "Enable Voice mode in Settings → Voice (experimental)",
                                );
                            });
                            if !draft.voice_enabled {
                                ui.label(
                                    RichText::new(
                                        "Speech alerts are off while Voice mode is disabled.",
                                    )
                                    .size(10.5)
                                    .color(text_faint()),
                                );
                            }
                            ui.checkbox(
                                &mut draft.attention.notify_finished,
                                "Notify when a background command finishes",
                            );
                            ui.horizontal_wrapped(|ui| {
                                ui.checkbox(&mut draft.attention.beep_finished, "Beep");
                                ui.checkbox(&mut draft.attention.toast_finished, "Toast");
                            });
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Custom input-needed patterns")
                                    .strong()
                                    .color(text_color()),
                            );
                            ui.label(
                                RichText::new(
                                    "Case-insensitive substrings added to the built-in approval/question patterns.",
                                )
                                .size(10.0)
                                .color(text_faint()),
                            );
                            let mut remove_pat = None;
                            for (i, p) in draft.attention.custom_input_patterns.iter_mut().enumerate()
                            {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(p)
                                            .hint_text("e.g. deploy to production?")
                                            .desired_width(430.0),
                                    );
                                    if ui.small_button("×").clicked() {
                                        remove_pat = Some(i);
                                    }
                                });
                            }
                            if let Some(i) = remove_pat {
                                draft.attention.custom_input_patterns.remove(i);
                            }
                            if ui.small_button("+ Add pattern").clicked() {
                                draft.attention.custom_input_patterns.push(String::new());
                            }
                            if draft.attention.custom_input_patterns.is_empty() {
                                ui.label(
                                    RichText::new("Using built-in patterns only.")
                                        .size(10.5)
                                        .color(text_faint()),
                                );
                            }
                        }
                        SettingsTab::Monitoring => {
                            ui.label(
                                RichText::new("Monitoring thresholds")
                                    .strong()
                                    .color(accent_color()),
                            );
                            ui.label(
                                RichText::new("Alerts surface in the Monitor panel and status bar.")
                                    .size(10.5)
                                    .color(text_faint()),
                            );
                            ui.add_space(4.0);
                            egui::Grid::new("settings_monitor_grid")
                                .num_columns(2)
                                .spacing([12.0, 8.0])
                                .show(ui, |ui| {
                                    ui.label("Sample interval (s)");
                                    ui.add(
                                        egui::DragValue::new(&mut draft.monitor_interval_secs)
                                            .range(1..=300),
                                    );
                                    ui.end_row();
                                    ui.label("CPU alert threshold (%)");
                                    ui.add(
                                        egui::DragValue::new(&mut draft.cpu_alert_percent)
                                            .range(1.0..=100.0),
                                    );
                                    ui.end_row();
                                    ui.label("RAM alert threshold (%)");
                                    ui.add(
                                        egui::DragValue::new(&mut draft.mem_alert_percent)
                                            .range(1.0..=100.0),
                                    );
                                    ui.end_row();
                                    ui.label("Disk alert threshold (%)");
                                    ui.add(
                                        egui::DragValue::new(&mut draft.disk_alert_percent)
                                            .range(1.0..=100.0),
                                    );
                                    ui.end_row();
                                });
                        }
                        SettingsTab::Templates => {
                            ui.label(
                                RichText::new("Command templates")
                                    .strong()
                                    .color(accent_color()),
                            );
                            ui.label(
                                RichText::new(
                                    "Reusable commands available from the command palette (Ctrl+K).",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                            ui.add_space(4.0);
                            let mut remove_tpl = None;
                            for (i, t) in draft.templates.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut t.name)
                                            .hint_text("Name")
                                            .desired_width(140.0),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut t.command)
                                            .hint_text("command sent to terminal")
                                            .desired_width(330.0),
                                    );
                                    if ui.small_button("×").clicked() {
                                        remove_tpl = Some(i);
                                    }
                                });
                            }
                            if let Some(i) = remove_tpl {
                                draft.templates.remove(i);
                            }
                            if ui.small_button("+ Add template").clicked() {
                                draft.templates.push(CommandTemplate::default());
                            }
                            if draft.templates.is_empty() {
                                ui.label(
                                    RichText::new("No command templates configured.")
                                        .size(11.0)
                                        .color(text_faint()),
                                );
                            }
                        }
                        SettingsTab::Ai => {
                            ui.label(
                                RichText::new("AI assistant (OpenAI-compatible)")
                                    .strong()
                                    .color(accent_color()),
                            );
                            ui.label(
                                RichText::new(
                                    "Used by the AI panel (Ctrl+Shift+A) with streaming and MCP tools.",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("Endpoint");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.ai.endpoint)
                                        .desired_width(430.0),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("Model");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.ai.model)
                                        .desired_width(160.0),
                                );
                                ui.label("API key env");
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.ai.api_key_env)
                                        .desired_width(160.0),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("API key (stored encrypted; optional)");
                                let mut key = draft.ai.api_key.clone().unwrap_or_default();
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut key)
                                            .hint_text("sk-… (or leave empty and use env var)")
                                            .password(true)
                                            .desired_width(320.0),
                                    )
                                    .changed()
                                {
                                    draft.ai.api_key = if key.trim().is_empty() {
                                        None
                                    } else {
                                        Some(key)
                                    };
                                }
                            });
                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut draft.ai.auto_approve_tools,
                                "Allow AI assistant to call MCP tools without approval",
                            );
                            ui.label(
                                RichText::new(
                                    "Off by default: every AI tool call waits in Approval Center; manual MCP calls also ask first.",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                        }
                        SettingsTab::Mcp => {
                            ui.label(
                                RichText::new("MCP servers (stdio / HTTP / SSE)")
                                    .strong()
                                    .color(accent_color()),
                            );
                            ui.label(
                                RichText::new(
                                    "Warning: stdio MCP servers execute the configured command on this machine. Only add servers you trust.",
                                )
                                .size(10.5)
                                .color(orange_color()),
                            );
                            ui.add_space(4.0);
                            let mut remove_mcp = None;
                            for (i, s) in draft.mcp_servers.iter_mut().enumerate() {
                                ui.group(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut s.name)
                                                .hint_text("Name")
                                                .desired_width(90.0),
                                        );
                                        let current = if s.transport.is_empty() {
                                            "stdio"
                                        } else {
                                            s.transport.as_str()
                                        };
                                        egui::ComboBox::from_id_salt(("mcp_transport", i))
                                            .selected_text(current)
                                            .width(80.0)
                                            .show_ui(ui, |ui| {
                                                for t in ["stdio", "http", "sse"] {
                                                    ui.selectable_value(
                                                        &mut s.transport,
                                                        t.to_string(),
                                                        t,
                                                    );
                                                }
                                            });
                                        if s.transport == "http" || s.transport == "sse" {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut s.url)
                                                    .hint_text("http(s)://host/mcp or /sse")
                                                    .desired_width(300.0),
                                            );
                                        } else {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut s.command)
                                                    .hint_text("command")
                                                    .desired_width(110.0),
                                            );
                                            let mut args = s.args.join(" ");
                                            if ui
                                                .add(
                                                    egui::TextEdit::singleline(&mut args)
                                                        .hint_text("arguments")
                                                        .desired_width(180.0),
                                                )
                                                .changed()
                                            {
                                                s.args = args
                                                    .split_whitespace()
                                                    .map(str::to_string)
                                                    .collect();
                                            }
                                        }
                                        if ui.small_button("×").clicked() {
                                            remove_mcp = Some(i);
                                        }
                                    });
                                    if s.transport == "stdio" || s.transport.is_empty() {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("env")
                                                    .size(10.0)
                                                    .color(text_faint()),
                                            );
                                            let mut rem = None;
                                            for (ei, e) in s.env.iter_mut().enumerate() {
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut e.name)
                                                        .hint_text("NAME")
                                                        .desired_width(75.0),
                                                );
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut e.value)
                                                        .hint_text("value")
                                                        .desired_width(95.0),
                                                );
                                                if ui.small_button("×").clicked() {
                                                    rem = Some(ei);
                                                }
                                            }
                                            if let Some(ei) = rem {
                                                s.env.remove(ei);
                                            }
                                            if ui.small_button("+env").clicked() {
                                                s.env.push(EnvVar::default());
                                            }
                                        });
                                    } else {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("headers")
                                                    .size(10.0)
                                                    .color(text_faint()),
                                            );
                                            let mut rem = None;
                                            for (ei, e) in s.headers.iter_mut().enumerate() {
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut e.name)
                                                        .hint_text("Authorization")
                                                        .desired_width(100.0),
                                                );
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut e.value)
                                                        .hint_text("Bearer …")
                                                        .desired_width(200.0),
                                                );
                                                if ui.small_button("×").clicked() {
                                                    rem = Some(ei);
                                                }
                                            }
                                            if let Some(ei) = rem {
                                                s.headers.remove(ei);
                                            }
                                            if ui.small_button("+header").clicked() {
                                                s.headers.push(EnvVar::default());
                                            }
                                        });
                                    }
                                });
                            }
                            if let Some(i) = remove_mcp {
                                draft.mcp_servers.remove(i);
                            }
                            if ui.small_button("+ Add MCP server").clicked() {
                                draft.mcp_servers.push(McpServerConfig::default());
                            }
                            if draft.mcp_servers.is_empty() {
                                ui.label(
                                    RichText::new("No MCP servers configured.")
                                        .size(11.0)
                                        .color(text_faint()),
                                );
                            }
                        }
                        SettingsTab::Voice => {
                            ui.label(
                                RichText::new("Voice mode (experimental)")
                                    .strong()
                                    .color(accent_color()),
                            );
                            ui.checkbox(
                                &mut draft.voice_enabled,
                                "Enable Voice mode (speech input and speech output)",
                            );
                            ui.label(
                                RichText::new(
                                    "Off by default: voice is experimental and can be unstable on some systems. When disabled, the Voice button, F9 push-to-talk, Ctrl+Shift+U and automatic reading are hidden/inactive. Once enabled, open the Voice panel to choose voices, reading mode, speed and auto-send.",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Requires a working microphone for dictation and Windows speech synthesis (or network access for the neural voices) for playback.",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                        }
                        SettingsTab::Updates => {
                            ui.label(
                                RichText::new("Application updates")
                                    .strong()
                                    .color(accent_color()),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "Current version: v{}",
                                    env!("CARGO_PKG_VERSION")
                                ))
                                .size(12.0)
                                .color(text_dim()),
                            );
                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut draft.auto_update,
                                "Check for updates automatically on startup",
                            );
                            ui.label(
                                RichText::new(
                                    "When a newer release is found, deckterm downloads the portable build, verifies its SHA-256 checksum, installs it when you exit, and relaunches the new version.",
                                )
                                .size(10.5)
                                .color(text_faint()),
                            );
                            ui.add_space(6.0);
                            match &self.updater.state {
                                UpdateState::Idle => {
                                    ui.label(
                                        RichText::new("Not checked yet.")
                                            .size(11.0)
                                            .color(text_dim()),
                                    );
                                }
                                UpdateState::Checking => {
                                    ui.label(
                                        RichText::new("Checking GitHub Releases…")
                                            .size(11.0)
                                            .color(text_dim()),
                                    );
                                }
                                UpdateState::UpToDate(version) => {
                                    ui.label(
                                        RichText::new(format!(
                                            "Up to date (v{version} is the latest release)."
                                        ))
                                        .size(11.0)
                                        .color(green_color()),
                                    );
                                }
                                UpdateState::Downloading {
                                    version,
                                    downloaded,
                                    total,
                                } => {
                                    let label = match total {
                                        Some(total) if *total > 0 => format!(
                                            "Downloading v{version}… {:.1} / {:.1} MB",
                                            *downloaded as f64 / 1_048_576.0,
                                            *total as f64 / 1_048_576.0
                                        ),
                                        _ => format!(
                                            "Downloading v{version}… {:.1} MB",
                                            *downloaded as f64 / 1_048_576.0
                                        ),
                                    };
                                    ui.label(
                                        RichText::new(label).size(11.0).color(text_dim()),
                                    );
                                }
                                UpdateState::Ready(version) => {
                                    ui.label(
                                        RichText::new(format!(
                                            "Update v{version} downloaded and verified — installs automatically when you exit, then relaunches deckterm."
                                        ))
                                        .size(11.0)
                                        .color(green_color()),
                                    );
                                }
                                UpdateState::Failed(err) => {
                                    ui.label(
                                        RichText::new(format!("Update check failed: {err}"))
                                            .size(11.0)
                                            .color(red_color()),
                                    );
                                }
                            }
                            ui.add_space(6.0);
                            let busy = self.updater.rx.is_some();
                            let ready = self.updater.staged.is_some();
                            ui.horizontal(|ui| {
                                let resp = btn_secondary(
                                    ui,
                                    Icon::Refresh,
                                    "Check for updates now",
                                );
                                if !busy && !ready && resp.clicked() {
                                    check_update = true;
                                }
                                if busy {
                                    ui.label(
                                        RichText::new("Working…")
                                            .size(10.5)
                                            .color(text_faint()),
                                    );
                                }
                            });
                        }
                    });
                if let Some(e) = &self.tools.settings_error {
                    ui.colored_label(red_color(), e);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if btn_primary(ui, Icon::Save, "Save").clicked() {
                        save = true;
                    }
                    if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        self.tools.settings_tab = active_tab;
        if save {
            self.tools.settings_error = None;
            if let Some((tab, msg)) = validate_settings(&draft) {
                self.tools.settings_tab = tab;
                self.tools.settings_draft = draft;
                self.tools.settings_error = Some(msg);
                ctx.request_repaint();
                return;
            }
            draft.font_size = AppSettings::clamped_font_size(draft.font_size);
            draft.scrollback_lines = AppSettings::clamped_scrollback(draft.scrollback_lines);
            draft.attention = draft.attention.clamped();
            let auto_update_was_enabled = self.settings.auto_update;
            match self.apply_settings_draft(draft.clone()) {
                Ok(()) => {
                    self.tools.settings_open = false;
                    self.tools.settings_error = None;
                    self.tools.settings_draft = self.settings.clone();
                    configure_style(ctx, self.settings.theme);
                    self.applied_theme = self.settings.theme;
                    self.sync_voice_enabled();
                    if !auto_update_was_enabled && self.settings.auto_update {
                        self.start_update_check(ctx);
                    }
                    self.notice = Some(("Settings saved".into(), Instant::now()));
                    ctx.request_repaint();
                    return;
                }
                Err(e) => {
                    self.tools.settings_draft = draft;
                    self.tools.settings_error = Some(format!("Could not save settings: {e}"));
                    ctx.request_repaint();
                    return;
                }
            }
        }
        self.tools.settings_draft = draft;
        if check_update {
            self.start_update_check(ctx);
        }
        if cancel || !open {
            self.cancel_settings_dialog(ctx);
        }
    }

    fn show_search_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.search_open {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.tools.search_open = false;
            return;
        }
        let active_id = self.active;
        let active_version = active_id
            .and_then(|id| self.session_pos(id))
            .map(|idx| self.sessions[idx].output_version)
            .unwrap_or(0);
        let query = self.tools.search_query.clone();
        if self.tools.search_cache_session != active_id
            || self.tools.search_cache_version != active_version
            || self.tools.search_cache_query != query
        {
            let hits = active_id
                .and_then(|id| self.session_pos(id))
                .map(|idx| search::search_lines(&self.sessions[idx].output_text, &query, 300))
                .unwrap_or_default();
            self.tools.search_cache_session = active_id;
            self.tools.search_cache_version = active_version;
            self.tools.search_cache_query = query.clone();
            self.tools.search_cache_hits = hits;
        }
        let hits = std::mem::take(&mut self.tools.search_cache_hits);
        let mut open = true;
        let mut close_clicked = false;
        let mut copy: Option<String> = None;
        let mut jump_line: Option<usize> = None;
        let selected = self.tools.search_selected;
        egui::Window::new("Search terminal output")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(620.0)
            .anchor(Align2::CENTER_TOP, [0.0, 60.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Find");
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.tools.search_query)
                            .desired_width(360.0)
                            .hint_text("text to search in retained output"),
                    );
                    if self.tools.search_selected == 0 && !resp.has_focus() {
                        resp.request_focus();
                    }
                    ui.label(
                        RichText::new(format!("{} matches", hits.len()))
                            .size(11.5)
                            .color(text_dim()),
                    );
                });
                ui.add_space(4.0);
                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    if let Some(h) = hits.get(selected) {
                        jump_line = Some(h.line);
                    }
                }
                egui::ScrollArea::vertical()
                    .max_height(340.0)
                    .show(ui, |ui| {
                        for (i, h) in hits.iter().enumerate() {
                            let label = format!("{:>5}  {}", h.line, h.text);
                            let sel = i == selected;
                            if ui
                                .selectable_label(sel, RichText::new(label).monospace().size(11.5))
                                .clicked()
                            {
                                self.tools.search_selected = i;
                                copy = Some(h.text.clone());
                                jump_line = Some(h.line);
                            }
                        }
                        if hits.is_empty() && !query.trim().is_empty() {
                            ui.label(RichText::new("No matches").color(text_dim()));
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    if btn_secondary(ui, Icon::Copy, "Copy selected line").clicked() {
                        if let Some(h) = hits.get(self.tools.search_selected) {
                            copy = Some(h.text.clone());
                        }
                    }
                    if btn_secondary(ui, Icon::Close, "Close").clicked() {
                        close_clicked = true;
                    }
                    ui.label(
                        RichText::new("Ctrl+Shift+F toggles · Esc closes")
                            .size(10.5)
                            .color(text_faint()),
                    );
                });
            });
        self.tools.search_cache_hits = hits;
        if close_clicked {
            open = false;
        }
        if let Some(text) = copy {
            ctx.copy_text(text);
        }
        if let Some(line) = jump_line {
            self.jump_to_output_line(line);
        }
        if !open {
            self.tools.search_open = false;
        }
    }

    /// Scroll the active terminal so the given 1-based retained-output line
    /// is visible in the viewport.
    fn jump_to_output_line(&mut self, line: usize) {
        let Some(id) = self.active else { return };
        let Some(idx) = self.session_pos(id) else {
            return;
        };
        let Some(s) = self.sessions.get_mut(idx) else {
            return;
        };
        let total = s.output_text.lines().count().max(1);
        let rows = s.parser.screen().size().0.get() as usize;
        let age = total.saturating_sub(line);
        let want = age.saturating_sub(rows.saturating_sub(1));
        let max = s.parser.screen().scrollback_len();
        let scroll = want.min(max);
        s.scroll = scroll;
        s.parser.screen_mut().set_scrollback(scroll);
    }

    fn show_files_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.files_open {
            return;
        }
        let profiles: Vec<(usize, String)> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.local)
            .map(|(i, p)| (i, p.name.clone()))
            .collect();
        let mut open = true;
        let mut cmd: Option<FileCmd> = None;
        let mut editor_state = self.tools.files_editor.take();
        {
            let tools = &mut self.tools;
            egui::Window::new("Remote files (SFTP)")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(660.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Host");
                        let current = tools
                            .files_profile
                            .and_then(|i| profiles.iter().find(|(idx, _)| *idx == i))
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| "select SSH profile".into());
                        egui::ComboBox::from_id_salt("sftp_profile")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                for (i, name) in &profiles {
                                    ui.selectable_value(&mut tools.files_profile, Some(*i), name);
                                }
                            });
                        if btn_secondary(ui, Icon::Refresh, "Connect / Refresh").clicked() {
                            cmd = Some(FileCmd::List(tools.files_path.clone()));
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Path");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.files_path).desired_width(280.0),
                        );
                        if btn_secondary(ui, Icon::ArrowRight, "Go").clicked() {
                            cmd = Some(FileCmd::List(tools.files_path.clone()));
                        }
                        if btn_secondary(ui, Icon::Upload, "Up").clicked() {
                            let up = transfer::normalize_path(&format!(
                                "{}/..",
                                tools.files_path.trim_end_matches('/')
                            ));
                            tools.files_path = up.clone();
                            cmd = Some(FileCmd::List(up));
                        }
                    });
                    if tools.files_loading {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Working over SSH/SFTP…");
                        });
                    }
                    if let Some(e) = &tools.files_error {
                        ui.colored_label(red_color(), e);
                    }
                    if let Ok(guard) = tools.files_progress.lock() {
                        if let Some((label, done, total)) = guard.as_ref() {
                            let pct = if *total > 0 {
                                (*done as f32 / *total as f32) * 100.0
                            } else {
                                0.0
                            };
                            ui.label(
                                RichText::new(format!(
                                    "{label}: {done} / {total} bytes ({pct:.0}%)"
                                ))
                                .size(10.5)
                                .color(accent_color()),
                            );
                            ui.add(egui::ProgressBar::new(pct / 100.0).desired_width(300.0));
                        }
                    }
                    if let Some(m) = &tools.files_message {
                        ui.label(RichText::new(m).color(green_color()));
                    }
                    ui.separator();
                    egui::ScrollArea::both().max_height(240.0).show(ui, |ui| {
                        for entry in &tools.files_entries {
                            let size = if entry.is_dir {
                                String::new()
                            } else {
                                format!("  · {} B", entry.size)
                            };
                            let selected =
                                tools.files_selected.as_deref() == Some(entry.path.as_str());
                            let label = format!("{}{size}", entry.name);
                            ui.horizontal(|ui| {
                                icons::icon(
                                    ui,
                                    if entry.is_dir {
                                        Icon::Folder
                                    } else {
                                        Icon::File
                                    },
                                    14.0,
                                    if entry.is_dir {
                                        orange_color()
                                    } else {
                                        text_dim()
                                    },
                                );
                                if ui.selectable_label(selected, label).clicked() {
                                    tools.files_selected = Some(entry.path.clone());
                                    if entry.is_dir {
                                        tools.files_path = entry.path.clone();
                                        cmd = Some(FileCmd::List(entry.path.clone()));
                                    } else {
                                        cmd = Some(FileCmd::Read(entry.path.clone()));
                                    }
                                }
                            });
                        }
                        if tools.files_entries.is_empty() && !tools.files_loading {
                            ui.label(RichText::new("(empty or not connected)").color(text_dim()));
                        }
                    });
                    ui.separator();
                    let selected = tools.files_selected.clone();
                    ui.horizontal(|ui| {
                        let sel_label = selected.as_deref().unwrap_or("(no file selected)");
                        ui.label(RichText::new(sel_label).size(11.0).monospace());
                    });
                    ui.horizontal(|ui| {
                        if btn_secondary(ui, Icon::Edit, "Open / Edit").clicked() {
                            if let Some(p) = &selected {
                                cmd = Some(FileCmd::Read(p.clone()));
                            }
                        }
                        if btn_secondary(ui, Icon::Download, "Download").clicked() {
                            if let (Some(remote), false) =
                                (&selected, tools.files_local_path.trim().is_empty())
                            {
                                let is_dir = tools
                                    .files_entries
                                    .iter()
                                    .find(|e| &e.path == remote)
                                    .is_some_and(|e| e.is_dir);
                                let local = tools.files_local_path.trim().to_string();
                                cmd = Some(if is_dir {
                                    FileCmd::DownloadDir(remote.clone(), local)
                                } else {
                                    FileCmd::Download(remote.clone(), local)
                                });
                            }
                        }
                        if icons::label_button(
                            ui,
                            icons::LabelButton::new(Icon::Trash, "Delete", red_color())
                                .fill(card_bg())
                                .height(28.0)
                                .icon_size(13.0)
                                .text_size(11.5)
                                .rounding(6.0),
                        )
                        .clicked()
                        {
                            if let Some(p) = &selected {
                                let is_dir = tools
                                    .files_entries
                                    .iter()
                                    .find(|e| &e.path == p)
                                    .is_some_and(|e| e.is_dir);
                                cmd = Some(FileCmd::Remove(p.clone(), is_dir));
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Local path");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.files_local_path)
                                .hint_text("C:/Users/me/file.txt")
                                .desired_width(250.0),
                        );
                        if btn_secondary(ui, Icon::Upload, "Upload to this folder").clicked() {
                            let local = tools.files_local_path.trim().to_string();
                            if !local.is_empty() {
                                let name = std::path::Path::new(&local)
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("upload.bin")
                                    .to_string();
                                let dir = tools.files_path.trim_end_matches('/');
                                let remote = format!("{dir}/{name}");
                                let is_dir = std::path::Path::new(&local).is_dir();
                                cmd = Some(if is_dir {
                                    FileCmd::UploadDir(local, remote)
                                } else {
                                    FileCmd::Upload(local, remote)
                                });
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("New folder");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.files_new_path)
                                .desired_width(200.0),
                        );
                        if btn_primary(ui, Icon::FolderPlus, "Create").clicked() {
                            let n = tools.files_new_path.trim().to_string();
                            if !n.is_empty() {
                                let remote = format!(
                                    "{}/{}",
                                    tools.files_path.trim_end_matches('/'),
                                    n.trim_start_matches('/')
                                );
                                tools.files_new_path.clear();
                                cmd = Some(FileCmd::Mkdir(remote));
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Rename selected to");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.files_rename_to)
                                .hint_text("new-name")
                                .desired_width(200.0),
                        );
                        if btn_secondary(ui, Icon::Edit, "Rename").clicked() {
                            if let Some(old) = &selected {
                                let new_name = tools
                                    .files_rename_to
                                    .trim()
                                    .trim_start_matches('/')
                                    .to_string();
                                if !new_name.is_empty() {
                                    let dir = old.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                                    let new = if dir.is_empty() {
                                        format!("/{new_name}")
                                    } else {
                                        format!("{dir}/{new_name}")
                                    };
                                    tools.files_rename_to.clear();
                                    cmd = Some(FileCmd::Rename(old.clone(), new));
                                }
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Permissions (octal)");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.files_mode).desired_width(70.0),
                        );
                        if btn_secondary(ui, Icon::Lock, "Chmod selected").clicked() {
                            if let Some(path) = &selected {
                                match transfer::parse_mode(&tools.files_mode) {
                                    Ok(mode) => cmd = Some(FileCmd::Chmod(path.clone(), mode)),
                                    Err(e) => tools.files_error = Some(e),
                                }
                            }
                        }
                    });
                });
        }
        if let Some((path, mut text)) = editor_state.take() {
            let mut edit_open = true;
            let mut edit_cancel = false;
            let mut save = false;
            egui::Window::new(format!("Edit {path}"))
                .open(&mut edit_open)
                .collapsible(false)
                .resizable(true)
                .default_width(620.0)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut text)
                                    .code_editor()
                                    .desired_rows(18)
                                    .desired_width(590.0),
                            );
                        });
                    ui.horizontal(|ui| {
                        if btn_primary(ui, Icon::Save, "Save").clicked() {
                            save = true;
                        }
                        if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                            edit_cancel = true;
                        }
                    });
                });
            if edit_cancel {
                edit_open = false;
            }
            if save {
                cmd = Some(FileCmd::SaveAndClose(path, text));
            } else if edit_open {
                editor_state = Some((path, text));
            }
        }
        self.tools.files_editor = editor_state;
        if let Some(c) = cmd {
            self.run_file_cmd(c);
        }
        if !open {
            self.tools.files_open = false;
            self.tools.files_editor = None;
        }
    }

    fn show_tunnels_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.tunnels_open {
            return;
        }
        let mut open = true;
        let mut actions: Vec<UiAction> = Vec::new();
        let mut edit_idx: Option<Option<usize>> = None;
        let mut delete_idx: Option<usize> = None;
        let running: Vec<bool> = self
            .tunnels
            .iter()
            .map(|t| self.tunnel_stops.contains_key(&t.name))
            .collect();
        let tunnels = self.tunnels.clone();
        {
            let tools = &mut self.tools;
            egui::Window::new("Port forwarding (SSH tunnels)")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(620.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new("Local (-L) and dynamic SOCKS5 (-D) tunnels run over SSH.")
                            .size(11.0)
                            .color(text_dim()),
                    );
                    if let Some(e) = &tools.tunnels_error {
                        ui.colored_label(red_color(), e);
                    }
                    egui::ScrollArea::vertical()
                        .max_height(300.0)
                        .show(ui, |ui| {
                            for (i, t) in tunnels.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    let dot = if running.get(i).copied().unwrap_or(false) {
                                        RichText::new("● running").color(green_color())
                                    } else {
                                        RichText::new("○ stopped").color(text_dim())
                                    };
                                    ui.label(dot.size(11.0));
                                    ui.label(RichText::new(&t.name).strong());
                                    ui.label(
                                        RichText::new(t.summary()).size(11.0).color(text_dim()),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if running.get(i).copied().unwrap_or(false) {
                                                if btn_secondary(ui, Icon::Stop, "Stop").clicked() {
                                                    actions.push(UiAction::OpenTunnel(i));
                                                }
                                            } else if btn_primary(ui, Icon::Play, "Start").clicked()
                                            {
                                                actions.push(UiAction::OpenTunnel(i));
                                            }
                                            if ui.button("Edit").clicked() {
                                                edit_idx = Some(Some(i));
                                            }
                                            if ui.button("Delete").clicked() {
                                                delete_idx = Some(i);
                                            }
                                        },
                                    );
                                });
                            }
                        });
                    ui.separator();
                    if ui.button("+ New tunnel").clicked() {
                        edit_idx = Some(None);
                    }
                });
        }
        if let Some(di) = delete_idx {
            if di < self.tunnels.len() {
                let t = self.tunnels.remove(di);
                self.tunnel_stops.remove(&t.name);
                self.persist_quiet();
            }
        }
        if let Some(sel) = edit_idx {
            let mut ed = match sel {
                Some(i) => {
                    let t = &self.tunnels[i];
                    let (kind_local, kind_remote, remote_host, remote_port) = match &t.kind {
                        TunnelKind::Local {
                            remote_host,
                            remote_port,
                        } => (true, false, remote_host.clone(), remote_port.to_string()),
                        TunnelKind::Remote {
                            target_host,
                            target_port,
                        } => (false, true, target_host.clone(), target_port.to_string()),
                        TunnelKind::Dynamic => (false, false, String::new(), String::new()),
                    };
                    TunnelEditor {
                        idx: Some(i),
                        name: t.name.clone(),
                        profile: t.profile.clone(),
                        listen_host: t.listen_host.clone(),
                        listen_port: t.listen_port.to_string(),
                        kind_local,
                        kind_remote,
                        remote_host,
                        remote_port,
                        error: None,
                    }
                }
                None => TunnelEditor {
                    idx: None,
                    name: String::new(),
                    profile: self
                        .profiles
                        .iter()
                        .find(|p| !p.local)
                        .map(|p| p.name.clone())
                        .unwrap_or_default(),
                    listen_host: "127.0.0.1".into(),
                    listen_port: "1080".into(),
                    kind_local: true,
                    kind_remote: false,
                    remote_host: "127.0.0.1".into(),
                    remote_port: "8080".into(),
                    error: None,
                },
            };
            let profiles: Vec<(String, String)> = self
                .profiles
                .iter()
                .filter(|p| !p.local)
                .map(|p| (p.name.clone(), format!("{}@{}", p.user, p.host)))
                .collect();
            let mut keep = true;
            let mut save = false;
            egui::Window::new(if ed.idx.is_some() {
                "Edit tunnel"
            } else {
                "New tunnel"
            })
            .collapsible(false)
            .resizable(false)
            .default_width(400.0)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::Grid::new("tunnel_fields")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Name");
                        ui.add(egui::TextEdit::singleline(&mut ed.name).desired_width(260.0));
                        ui.end_row();
                        ui.label("SSH profile");
                        let current = if ed.profile.is_empty() {
                            "(select)".to_string()
                        } else {
                            ed.profile.clone()
                        };
                        egui::ComboBox::from_id_salt("tunnel_profile")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                for (name, desc) in &profiles {
                                    ui.selectable_value(
                                        &mut ed.profile,
                                        name.clone(),
                                        format!("{name} · {desc}"),
                                    );
                                }
                            });
                        ui.end_row();
                        ui.label("Listen host");
                        ui.add(
                            egui::TextEdit::singleline(&mut ed.listen_host).desired_width(180.0),
                        );
                        ui.end_row();
                        ui.label("Listen port");
                        ui.add(
                            egui::TextEdit::singleline(&mut ed.listen_port).desired_width(100.0),
                        );
                        ui.end_row();
                        ui.label("Type");
                        ui.horizontal(|ui| {
                            if ui
                                .radio_value(&mut ed.kind_local, true, "Local (-L)")
                                .clicked()
                            {
                                ed.kind_remote = false;
                            }
                            if ui
                                .radio_value(&mut ed.kind_remote, true, "Remote (-R)")
                                .clicked()
                            {
                                ed.kind_local = false;
                            }
                            if ui
                                .radio_value(&mut ed.kind_local, false, "SOCKS5 (-D)")
                                .clicked()
                            {
                                ed.kind_remote = false;
                            }
                        });
                        ui.end_row();
                        if ed.kind_local {
                            ui.label("Remote host");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.remote_host)
                                    .desired_width(200.0),
                            );
                            ui.end_row();
                            ui.label("Remote port");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.remote_port)
                                    .desired_width(100.0),
                            );
                            ui.end_row();
                        } else if ed.kind_remote {
                            ui.label("Local target host");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.remote_host)
                                    .desired_width(200.0),
                            );
                            ui.end_row();
                            ui.label("Local target port");
                            ui.add(
                                egui::TextEdit::singleline(&mut ed.remote_port)
                                    .desired_width(100.0),
                            );
                            ui.end_row();
                        }
                    });
                if let Some(e) = &ed.error {
                    ui.colored_label(red_color(), e);
                }
                ui.horizontal(|ui| {
                    if btn_primary(ui, Icon::Save, "Save").clicked() {
                        save = true;
                    }
                    if btn_secondary(ui, Icon::Close, "Cancel").clicked() {
                        keep = false;
                    }
                });
            });
            if save {
                let parse = |s: &str, what: &str| -> Result<u16, String> {
                    s.trim()
                        .parse::<u16>()
                        .ok()
                        .filter(|p| *p > 0)
                        .ok_or_else(|| format!("{what} must be 1-65535"))
                };
                let build = || -> Result<TunnelConfig, String> {
                    let kind = if ed.kind_local {
                        TunnelKind::Local {
                            remote_host: ed.remote_host.trim().to_string(),
                            remote_port: parse(&ed.remote_port, "remote port")?,
                        }
                    } else if ed.kind_remote {
                        TunnelKind::Remote {
                            target_host: ed.remote_host.trim().to_string(),
                            target_port: parse(&ed.remote_port, "local target port")?,
                        }
                    } else {
                        TunnelKind::Dynamic
                    };
                    let cfg = TunnelConfig {
                        name: ed.name.trim().to_string(),
                        profile: ed.profile.trim().to_string(),
                        listen_host: ed.listen_host.trim().to_string(),
                        listen_port: parse(&ed.listen_port, "listen port")?,
                        kind,
                    };
                    cfg.validate()?;
                    if cfg.profile.is_empty() {
                        return Err("choose an SSH profile".into());
                    }
                    Ok(cfg)
                };
                match build() {
                    Ok(cfg) => {
                        if let Some(i) = ed.idx {
                            let old_name = self.tunnels[i].name.clone();
                            self.tunnel_stops.remove(&old_name);
                            self.tunnels[i] = cfg;
                        } else {
                            self.tunnels.push(cfg);
                        }
                        self.persist_quiet();
                        keep = false;
                    }
                    Err(e) => ed.error = Some(e),
                }
            }
            if keep {
                self.tools.tunnel_editor = Some(ed);
            }
        }
        self.apply_actions(actions);
        if !open {
            self.tools.tunnels_open = false;
        }
    }

    fn show_monitor_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.monitor_open {
            return;
        }
        let profiles: Vec<(usize, String)> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.local)
            .map(|(i, p)| (i, p.name.clone()))
            .collect();
        let mut open = true;
        let mut refresh = false;
        let mut metrics = self.tools.monitor_metrics.clone();
        let tools = &mut self.tools;
        egui::Window::new("Remote monitoring")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("SSH host");
                    let current = tools
                        .monitor_profile
                        .and_then(|i| profiles.iter().find(|(idx, _)| *idx == i))
                        .map(|(_, n)| n.clone())
                        .unwrap_or_else(|| "select".into());
                    egui::ComboBox::from_id_salt("monitor_profile")
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            for (i, name) in &profiles {
                                ui.selectable_value(&mut tools.monitor_profile, Some(*i), name);
                            }
                        });
                    if btn_secondary(ui, Icon::Refresh, "Refresh").clicked() {
                        refresh = true;
                    }
                    if tools.monitor_loading {
                        ui.spinner();
                    }
                });
                if let Some(e) = &tools.monitor_error {
                    ui.colored_label(red_color(), e);
                }
                if let Some(m) = &metrics {
                    let alerts = m.alerts(&self.settings);
                    for a in alerts {
                        ui.colored_label(orange_color(), format!("⚠ {a}"));
                    }
                    // Sparkline of recent CPU / memory / disk samples.
                    if tools.monitor_history.len() >= 2 {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(520.0, 64.0), egui::Sense::hover());
                        let painter = ui.painter_at(rect);
                        painter.rect_filled(rect, 4.0, card_bg());
                        painter.rect_stroke(rect, 4.0, Stroke::new(1.0_f32, border_color()));
                        let n = tools.monitor_history.len();
                        let series = [
                            (accent_color(), 0usize),
                            (green_color(), 1usize),
                            (orange_color(), 2usize),
                        ];
                        for (color, kind) in series {
                            let pts: Vec<Pos2> = tools
                                .monitor_history
                                .iter()
                                .enumerate()
                                .map(|(i, h)| {
                                    let v = match kind {
                                        0 => h.cpu_percent,
                                        1 => h.mem_used_percent,
                                        _ => h.disk_used_percent,
                                    }
                                    .clamp(0.0, 100.0)
                                        as f32;
                                    let x = rect.left()
                                        + 4.0
                                        + (i as f32 / (n - 1).max(1) as f32) * (rect.width() - 8.0);
                                    let y =
                                        rect.bottom() - 4.0 - (v / 100.0) * (rect.height() - 8.0);
                                    Pos2::new(x, y)
                                })
                                .collect();
                            for w in pts.windows(2) {
                                painter.line_segment([w[0], w[1]], Stroke::new(1.5_f32, color));
                            }
                        }
                        ui.label(
                            RichText::new(format!(
                                "CPU (blue) · Memory (green) · Disk (orange) — last {n} samples"
                            ))
                            .size(10.0)
                            .color(text_faint()),
                        );
                    }
                    ui.separator();
                    egui::Grid::new("monitor_metrics")
                        .num_columns(2)
                        .spacing([20.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("CPU");
                            ui.label(format!("{:.1}%", m.cpu_percent));
                            ui.end_row();
                            ui.label("Memory");
                            ui.label(format!(
                                "{:.1}% ({} / {} MB)",
                                m.mem_used_percent,
                                m.mem_used_kb() / 1024,
                                m.mem_total_kb / 1024
                            ));
                            ui.end_row();
                            ui.label("Disk /");
                            ui.label(format!(
                                "{:.1}% ({} / {} MB)",
                                m.disk_used_percent,
                                m.disk_used_kb / 1024,
                                m.disk_total_kb / 1024
                            ));
                            ui.end_row();
                            ui.label("Load average");
                            ui.label(format!(
                                "{:.2} {:.2} {:.2}",
                                m.load[0], m.load[1], m.load[2]
                            ));
                            ui.end_row();
                        });
                    ui.separator();
                    ui.label(RichText::new("Top processes").strong());
                    egui::Grid::new("monitor_ps")
                        .num_columns(4)
                        .striped(true)
                        .show(ui, |ui| {
                            ui.label("PID");
                            ui.label("Command");
                            ui.label("CPU %");
                            ui.label("MEM %");
                            ui.end_row();
                            for p in &m.processes {
                                ui.label(p.pid.to_string());
                                ui.label(&p.command);
                                ui.label(format!("{:.1}", p.cpu_percent));
                                ui.label(format!("{:.1}", p.mem_percent));
                                ui.end_row();
                            }
                        });
                } else if !tools.monitor_loading {
                    ui.label(RichText::new("No metrics yet — press Refresh.").color(text_dim()));
                }
                let _ = &mut metrics;
            });
        if refresh {
            self.refresh_monitor();
        }
        if !open {
            self.tools.monitor_open = false;
        }
    }

    fn show_known_hosts_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.known_hosts_open {
            return;
        }
        let mut open = true;
        let mut remove_line: Option<usize> = None;
        let mut refresh = false;
        let entries = self.tools.known_hosts.clone();
        let path = self.tools.known_hosts_path.clone();
        let error = self.tools.known_hosts_error.clone();
        egui::Window::new("Known hosts")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(660.0)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!("Pinned host keys · {path}"))
                        .size(11.0)
                        .color(text_dim()),
                );
                ui.label(
                    RichText::new(
                        "TOFU keys are recorded on first connect and refused if they change. Remove an entry to re-trust on the next connection.",
                    )
                    .size(10.5)
                    .color(text_faint()),
                );
                ui.horizontal(|ui| {
                    if btn_secondary(ui, Icon::Refresh, "Refresh").clicked() {
                        refresh = true;
                    }
                    ui.label(
                        RichText::new(format!("{} host key(s)", entries.len()))
                            .size(10.5)
                            .color(text_dim()),
                    );
                });
                if let Some(e) = &error {
                    ui.colored_label(red_color(), e);
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(420.0)
                    .show(ui, |ui| {
                        if entries.is_empty() {
                            ui.label(RichText::new("No pinned hosts yet.").color(text_dim()));
                        }
                        for entry in &entries {
                            ui.horizontal(|ui| {
                                if let Some(marker) = &entry.marker {
                                    ui.label(RichText::new(marker).size(10.0).color(orange_color()));
                                }
                                ui.label(RichText::new(&entry.hosts).monospace().strong());
                                ui.label(
                                    RichText::new(format!("{} · {}", entry.key_type, entry.fingerprint))
                                        .size(10.5)
                                        .color(text_dim()),
                                );
                                if icons::icon_button(
                                    ui,
                                    Icon::Trash,
                                    22.0,
                                    "Delete this known_hosts entry",
                                    red_color(),
                                    row_hover(),
                                )
                                .clicked()
                                {
                                    remove_line = Some(entry.line);
                                }
                            });
                        }
                    });
            });
        if refresh {
            self.open_known_hosts_dialog();
        }
        if let Some(line) = remove_line {
            match ssh::remove_known_host_line(line) {
                Ok(()) => self.open_known_hosts_dialog(),
                Err(e) => self.tools.known_hosts_error = Some(e),
            }
        }
        if !open {
            self.tools.known_hosts_open = false;
        }
    }

    fn show_ec2_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.ec2_open {
            return;
        }
        let mut open = true;
        let mut refresh = false;
        let mut open_ssh: Option<String> = None;
        let mut open_ssm: Option<String> = None;
        let mut open_sso = false;
        {
            let tools = &mut self.tools;
            egui::Window::new("EC2 instances & SSM")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(680.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Region");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.ec2_region)
                                .hint_text("e.g. ap-southeast-1")
                                .desired_width(150.0),
                        );
                        ui.label("AWS profile");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.ec2_aws_profile)
                                .hint_text("default")
                                .desired_width(140.0),
                        );
                        if btn_secondary(ui, Icon::Refresh, "Refresh").clicked() {
                            refresh = true;
                        }
                        if btn_secondary(ui, Icon::Key, "AWS SSO login…").clicked() {
                            open_sso = true;
                        }
                        if tools.ec2_loading {
                            ui.spinner();
                        }
                    });
                    ui.label(
                        RichText::new(
                            "Built-in SigV4 inventory + cached SSO role credentials (falls back to AWS CLI). SSM opening requires session-manager-plugin.",
                        )
                        .size(10.5)
                        .color(text_dim()),
                    );
                    if let Some(e) = &tools.ec2_error {
                        ui.colored_label(red_color(), e);
                    }
                    egui::ScrollArea::both().max_height(320.0).show(ui, |ui| {
                        for inst in &tools.ec2_instances {
                            ui.horizontal(|ui| {
                                let dot = if inst.state == "running" {
                                    RichText::new("●").color(green_color())
                                } else {
                                    RichText::new("○").color(text_dim())
                                };
                                ui.label(dot);
                                ui.label(RichText::new(&inst.name).strong());
                                ui.label(RichText::new(&inst.id).monospace().size(11.0));
                                ui.label(RichText::new(&inst.state).size(11.0).color(text_dim()));
                                ui.label(
                                    RichText::new(format!(
                                        "{} · {}",
                                        inst.instance_type,
                                        inst.public_ip
                                            .as_deref()
                                            .or(inst.private_ip.as_deref())
                                            .unwrap_or("-")
                                    ))
                                    .size(11.0)
                                    .color(text_dim()),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.button("SSM").clicked() {
                                        open_ssm = Some(inst.id.clone());
                                    }
                                    if ui.button("SSH").clicked() {
                                        open_ssh = Some(inst.id.clone());
                                    }
                                });
                            });
                        }
                        if tools.ec2_instances.is_empty() && !tools.ec2_loading {
                            ui.label(RichText::new("No instances loaded — press Refresh.").color(text_dim()));
                        }
                    });
                });
        }
        if open_sso {
            self.tools.sso_open = true;
            self.tools.sso_error = None;
        }
        if refresh {
            self.refresh_ec2();
        }
        let instances = self.tools.ec2_instances.clone();
        let region = self.tools.ec2_region.trim().to_string();
        let aws_prof = self.tools.ec2_aws_profile.trim().to_string();
        if let Some(id) = open_ssh {
            if let Some(inst) = instances.iter().find(|i| i.id == id) {
                match ec2::ssh_profile(inst, "ubuntu") {
                    Ok(p) => self.open_adhoc_profile(p),
                    Err(e) => self.tools.ec2_error = Some(e),
                }
            }
        }
        if let Some(id) = open_ssm {
            if let Some(inst) = instances.iter().find(|i| i.id == id) {
                let p = ec2::ssm_profile(
                    inst,
                    if region.is_empty() {
                        None
                    } else {
                        Some(&region)
                    },
                    if aws_prof.is_empty() {
                        None
                    } else {
                        Some(&aws_prof)
                    },
                );
                self.open_adhoc_profile(p);
            }
        }
        if !open {
            self.tools.ec2_open = false;
        }
    }

    fn show_sso_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.sso_open {
            return;
        }
        let mut open = true;
        let mut start = false;
        let mut poll = false;
        let mut copy_code: Option<String> = None;
        {
            let tools = &mut self.tools;
            egui::Window::new("AWS SSO login (device flow)")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(520.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("Start URL (IAM Identity Center)");
                    ui.add(
                        egui::TextEdit::singleline(&mut tools.sso_start_url)
                            .hint_text("https://d-1234567890.awsapps.com/start")
                            .desired_width(480.0),
                    );
                    ui.horizontal(|ui| {
                        ui.label("Region");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.sso_region).desired_width(160.0),
                        );
                        if ui.button("Start login").clicked() {
                            start = true;
                        }
                        if tools.sso_device.is_some() && ui.button("Poll status").clicked() {
                            poll = true;
                        }
                        if tools.sso_loading {
                            ui.spinner();
                        }
                    });
                    if let Some(dev) = &tools.sso_device {
                        ui.separator();
                        ui.label(
                            RichText::new(format!("User code: {}", dev.user_code))
                                .monospace()
                                .strong(),
                        );
                        ui.label(RichText::new(format!("Open: {}", dev.best_url())).monospace());
                        if ui.button("Copy code").clicked() {
                            copy_code = Some(dev.user_code.clone());
                        }
                        if ui.button("Copy URL").clicked() {
                            copy_code = Some(dev.best_url().to_string());
                        }
                        ui.label(
                            RichText::new("Complete the browser sign-in, then press Poll status.")
                                .size(10.5)
                                .color(text_dim()),
                        );
                    }
                    if let Some(msg) = &tools.sso_message {
                        ui.label(RichText::new(msg).color(green_color()));
                    }
                    if let Some(e) = &tools.sso_error {
                        ui.colored_label(red_color(), e);
                    }
                });
        }
        if start {
            self.start_sso_login();
        }
        if poll {
            self.poll_sso_login();
        }
        if let Some(t) = copy_code {
            ctx.copy_text(t);
        }
        if !open {
            self.tools.sso_open = false;
        }
    }

    fn show_agents_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.agents_open {
            return;
        }
        let profiles: Vec<(usize, String)> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.local)
            .map(|(i, p)| (i, p.name.clone()))
            .collect();
        let mut open = true;
        let mut refresh = false;
        let mut start = false;
        let mut stop: Option<String> = None;
        let mut attach: Option<String> = None;
        let mut remove_wt: Option<String> = None;
        let sessions = self.tools.agent_sessions.clone();
        let captures = self.tools.agent_captures.clone();
        let worktrees = self.tools.agent_worktrees.clone();
        let log_usage = self.tools.agent_log_usage.clone();
        {
            let tools = &mut self.tools;
            egui::Window::new("Agent manager (Claude Code / Codex)")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(700.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("SSH host");
                        let current = tools
                            .agent_profile
                            .and_then(|i| profiles.iter().find(|(idx, _)| *idx == i))
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| "select".into());
                        egui::ComboBox::from_id_salt("agent_profile")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                for (i, name) in &profiles {
                                    ui.selectable_value(&mut tools.agent_profile, Some(*i), name);
                                }
                            });
                        if btn_secondary(ui, Icon::Refresh, "Refresh").clicked() {
                            refresh = true;
                        }
                        if tools.agent_loading {
                            ui.spinner();
                        }
                    });
                    ui.horizontal(|ui| {
                        for k in AgentKind::all() {
                            ui.selectable_value(&mut tools.agent_kind, k, k.label());
                        }
                        ui.label("Label");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.agent_label)
                                .hint_text("task1")
                                .desired_width(90.0),
                        );
                        ui.label("Repo");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.agent_repo)
                                .hint_text("/home/ubuntu/app (optional)")
                                .desired_width(200.0),
                        );
                        ui.label("Branch");
                        ui.add(
                            egui::TextEdit::singleline(&mut tools.agent_branch)
                                .hint_text("feat-x (optional)")
                                .desired_width(110.0),
                        );
                        if btn_primary(ui, Icon::Bot, "Start agent").clicked() {
                            start = true;
                        }
                    });
                    ui.label(
                        RichText::new(
                            "With Repo set, each agent gets its own git worktree at <repo>-worktrees/<branch>. Pending approval prompts are added to the Approval Center.",
                        )
                        .size(10.5)
                        .color(text_dim()),
                    );
                    if let Some(e) = &tools.agent_error {
                        ui.colored_label(red_color(), e);
                    }
                    ui.separator();
                    egui::ScrollArea::vertical().max_height(330.0).show(ui, |ui| {
                        for s in &sessions {
                            let cap = captures.get(&s.name).map(String::as_str).unwrap_or("");
                            let pending = agent::pending_approval(cap);
                            ui.horizontal(|ui| {
                                let (label, color) = if pending.is_some() {
                                    ("⏳ approval", orange_color())
                                } else {
                                    ("● running", green_color())
                                };
                                ui.label(RichText::new(label).color(color).size(11.0));
                                ui.label(RichText::new(&s.name).monospace());
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if btn_secondary(ui, Icon::Play, "Attach").clicked() {
                                        attach = Some(s.name.clone());
                                    }
                                    if btn_secondary(ui, Icon::Stop, "Stop").clicked() {
                                        stop = Some(s.name.clone());
                                    }
                                });
                            });
                            if let Some(p) = pending {
                                ui.label(
                                    RichText::new(format!("   {p}"))
                                        .size(10.5)
                                        .color(orange_color())
                                        .monospace(),
                                );
                            }
                            let mut usage = agent::parse_usage(cap);
                            if usage.is_empty() {
                                if let Some(kind) = agent::kind_from_session(&s.name) {
                                    if let Some(u) = log_usage.get(kind.key()) {
                                        usage = u.clone();
                                    }
                                }
                            }
                            if !usage.is_empty() {
                                ui.label(
                                    RichText::new(format!("   usage: {}", usage.display()))
                                        .size(10.0)
                                        .color(text_faint()),
                                );
                            }
                        }
                        if sessions.is_empty() && !tools.agent_loading {
                            ui.label(RichText::new("No agent-* tmux sessions on this host.").color(text_dim()));
                        }
                        if !worktrees.is_empty() {
                            ui.separator();
                            ui.label(RichText::new(format!("Git worktrees ({})", worktrees.len())).strong().color(text_dim()));
                            for (wi, wt) in worktrees.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    let branch = wt.branch.as_deref().unwrap_or("(detached)");
                                    ui.label(RichText::new(format!("{} · {}", branch, wt.path)).monospace().size(10.5).color(text_color()));
                                    if wi > 0 {
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if ui.button("Remove worktree").clicked() {
                                                remove_wt = Some(wt.path.clone());
                                            }
                                        });
                                    }
                                });
                            }
                        }
                    });
                });
        }
        if refresh {
            self.refresh_agents();
        }
        if start {
            self.start_agent_session();
        }
        if let Some(s) = stop {
            self.stop_agent_session(s);
        }
        if let Some(s) = attach {
            if let Some(pi) = self.tools.agent_profile {
                self.tmux_ui.profile_idx = Some(pi);
                self.tmux_attach(&s);
            }
        }
        if let Some(p) = remove_wt {
            self.remove_agent_worktree(p);
        }
        if !open {
            self.tools.agents_open = false;
        }
    }

    fn show_approvals_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.approvals_open {
            return;
        }
        let mut open = true;
        let mut decision: Option<(usize, bool)> = None;
        let requests = self.tools.approvals.clone();
        egui::Window::new(format!("Approval Center ({})", requests.len()))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(620.0)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                if requests.is_empty() {
                    ui.label(RichText::new("No pending approvals.").color(text_dim()));
                }
                egui::ScrollArea::vertical()
                    .max_height(360.0)
                    .show(ui, |ui| {
                        for r in &requests {
                            ui.group(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&r.source).strong().color(accent_color()),
                                    );
                                    ui.label(
                                        RichText::new(format!("#{}", r.id))
                                            .size(10.5)
                                            .color(text_faint()),
                                    );
                                });
                                ui.label(RichText::new(&r.description).monospace().size(11.5));
                                ui.horizontal(|ui| {
                                    if icons::label_button(
                                        ui,
                                        icons::LabelButton::new(
                                            Icon::CheckCircle,
                                            "Approve",
                                            Color32::WHITE,
                                        )
                                        .fill(green_color())
                                        .height(28.0)
                                        .icon_size(13.0)
                                        .text_size(11.5)
                                        .strong()
                                        .rounding(6.0),
                                    )
                                    .clicked()
                                    {
                                        decision = Some((r.id, true));
                                    }
                                    if icons::label_button(
                                        ui,
                                        icons::LabelButton::new(
                                            Icon::XCircle,
                                            "Deny",
                                            Color32::WHITE,
                                        )
                                        .fill(red_color())
                                        .height(28.0)
                                        .icon_size(13.0)
                                        .text_size(11.5)
                                        .rounding(6.0),
                                    )
                                    .clicked()
                                    {
                                        decision = Some((r.id, false));
                                    }
                                });
                            });
                        }
                    });
                let history = self.tools.approvals_history.clone();
                if !history.is_empty() {
                    ui.separator();
                    ui.label(RichText::new("Recent decisions").strong().color(text_dim()));
                    egui::ScrollArea::vertical()
                        .max_height(140.0)
                        .show(ui, |ui| {
                            for d in history.iter().rev().take(20) {
                                let (label, color) = if d.approved {
                                    ("Approved", green_color())
                                } else {
                                    ("Denied", red_color())
                                };
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(label).color(color).size(10.5));
                                    ui.label(
                                        RichText::new(format!("#{} · {}", d.id, d.source))
                                            .size(10.5)
                                            .color(text_dim()),
                                    );
                                    ui.label(
                                        RichText::new(d.description.replace('\n', " "))
                                            .monospace()
                                            .size(10.0),
                                    );
                                });
                            }
                        });
                }
            });
        if let Some((id, approve)) = decision {
            self.resolve_approval(id, approve);
        }
        if !open {
            self.tools.approvals_open = false;
        }
    }

    fn show_ai_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.ai_open || self.suppress_ai_dialog_for_capture_frame {
            return;
        }
        let active_id = self.active;
        let active_name = active_id.and_then(|id| {
            self.session_pos(id)
                .and_then(|idx| self.sessions.get(idx))
                .map(|session| session.name.clone())
        });
        let has_computer_use_grant = self.current_computer_use_grant().is_some();
        let mut grant_computer_use: Option<bool> = None;
        let mut copy_mcp_config = false;
        let mut open = true;
        let mut ask: Option<Option<String>> = None;
        let mut copy: Option<String> = None;
        let mut send: Option<String> = None;
        {
            let tools = &mut self.tools;
            egui::Window::new("AI assistant")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(620.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} · {}",
                            self.settings.ai.model, self.settings.ai.endpoint
                        ))
                        .size(10.5)
                        .color(text_dim()),
                    );
                    ui.horizontal(|ui| {
                        if has_computer_use_grant {
                            ui.label(
                                RichText::new(format!(
                                    "AI access granted · {}",
                                    active_name.as_deref().unwrap_or("active session")
                                ))
                                .size(10.5)
                                .color(text_dim()),
                            );
                            if ui.button("Revoke access").clicked() {
                                grant_computer_use = Some(false);
                            }
                            if ui.button("Copy MCP config").clicked() {
                                copy_mcp_config = true;
                            }
                        } else if let Some(name) = active_name.as_deref() {
                            if ui.button(format!("Grant AI access · {name}")).clicked() {
                                grant_computer_use = Some(true);
                            }
                        } else {
                            ui.add_enabled(false, egui::Button::new("Grant AI access"));
                        }
                    });
                    ui.label(
                        RichText::new(
                            "Grant covers Deckterm terminal text, pane screenshots, and SGR mouse actions; it expires on revoke or session close. Other MCP servers keep their existing permissions. Sent data cannot be recalled. No typing or desktop control.",
                        )
                        .size(10.0)
                        .color(text_faint()),
                    );
                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut tools.ai_include_context,
                            "Include active terminal output",
                        );
                        ui.checkbox(&mut tools.ai_include_project, "Project RAG");
                        if btn_secondary(ui, Icon::Warning, "Explain error from terminal").clicked()
                        {
                            ask = Some(Some(
                                "Explain the error in this terminal output and how to fix it."
                                    .to_string(),
                            ));
                        }
                    });
                    if tools.ai_include_project {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Project root").size(10.5).color(text_dim()));
                            ui.add(
                                egui::TextEdit::singleline(&mut tools.ai_project_root)
                                    .desired_width(460.0),
                            );
                        });
                    }
                    ui.add(
                        egui::TextEdit::multiline(&mut tools.ai_prompt)
                            .desired_rows(3)
                            .desired_width(580.0)
                            .hint_text("Ask about the error, a command, or your project…"),
                    );
                    ui.horizontal(|ui| {
                        if btn_primary(ui, Icon::Send, "Ask").clicked() {
                            ask = Some(None);
                        }
                        if tools.ai_loading {
                            ui.spinner();
                            ui.label("Thinking…");
                        }
                        if ui.button("Clear conversation").clicked() {
                            tools.ai_history.clear();
                            tools.ai_answer = None;
                            tools.ai_usage = None;
                        }
                    });
                    if let Some(e) = &tools.ai_error {
                        ui.colored_label(red_color(), e);
                    }
                    egui::ScrollArea::vertical()
                        .max_height(300.0)
                        .show(ui, |ui| {
                            if let Some(ans) = &tools.ai_answer {
                                ui.label(
                                    RichText::new(ans)
                                        .monospace()
                                        .size(11.5)
                                        .color(text_color()),
                                );
                            } else {
                                ui.label(RichText::new("No answer yet.").color(text_dim()));
                            }
                        });
                    if let Some(ans) = &tools.ai_answer {
                        ui.horizontal(|ui| {
                            if btn_secondary(ui, Icon::Copy, "Copy answer").clicked() {
                                copy = Some(ans.clone());
                            }
                            if btn_secondary(ui, Icon::Send, "Send answer to terminal").clicked() {
                                send = Some(ans.clone());
                            }
                        });
                    }
                });
        }
        if let Some(grant) = grant_computer_use {
            if grant {
                match self.grant_computer_use_to_active() {
                    Ok(()) => self.tools.ai_error = None,
                    Err(error) => self.tools.ai_error = Some(error),
                }
            } else if let Some(session_id) = active_id {
                self.revoke_computer_use(session_id);
                self.tools.ai_error = None;
            }
        }
        if copy_mcp_config {
            match active_id.map(|id| self.computer_use_mcp_config(id)) {
                Some(Ok(config)) => {
                    ctx.copy_text(config);
                    self.notice = Some((
                        "MCP config copied; its token expires when this grant or session ends"
                            .into(),
                        Instant::now(),
                    ));
                }
                Some(Err(error)) => self.tools.ai_error = Some(error),
                None => self.tools.ai_error = Some("No active session.".into()),
            }
        }
        if let Some(p) = ask {
            match p {
                Some(prefill) => {
                    self.tools.ai_prompt = prefill.clone();
                    self.ask_ai(Some(&prefill));
                }
                None => self.ask_ai(None),
            }
        }
        if let Some(t) = copy {
            ctx.copy_text(t);
        }
        if let Some(t) = send {
            self.tools.ai_prompt = t;
        }
        if !open {
            self.tools.ai_open = false;
        }
    }

    fn show_mcp_dialog(&mut self, ctx: &egui::Context) {
        if !self.tools.mcp_open {
            return;
        }
        let servers: Vec<(usize, String)> = self
            .settings
            .mcp_servers
            .iter()
            .enumerate()
            .map(|(i, s)| {
                (
                    i,
                    if s.name.is_empty() {
                        format!("server-{i}")
                    } else {
                        s.name.clone()
                    },
                )
            })
            .collect();
        let mut open = true;
        let mut list_tools = false;
        let mut call_tool = false;
        {
            let tools = &mut self.tools;
            egui::Window::new("MCP tools")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(620.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("MCP server");
                        let current = tools
                            .mcp_server_idx
                            .and_then(|i| servers.iter().find(|(idx, _)| *idx == i))
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| "select (configure in Settings)".into());
                        egui::ComboBox::from_id_salt("mcp_server")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                for (i, name) in &servers {
                                    ui.selectable_value(&mut tools.mcp_server_idx, Some(*i), name);
                                }
                            });
                        if ui.button("List tools").clicked() {
                            list_tools = true;
                        }
                        if tools.mcp_loading {
                            ui.spinner();
                        }
                    });
                    if let Some(e) = &tools.mcp_error {
                        ui.colored_label(red_color(), e);
                    }
                    ui.label("Tools");
                    egui::ScrollArea::vertical()
                        .max_height(160.0)
                        .show(ui, |ui| {
                            for (i, t) in tools.mcp_tools.iter().enumerate() {
                                let selected = tools.mcp_tool == Some(i);
                                if ui
                                    .selectable_label(
                                        selected,
                                        format!("{} — {}", t.name, t.description),
                                    )
                                    .clicked()
                                {
                                    tools.mcp_tool = Some(i);
                                }
                            }
                            if tools.mcp_tools.is_empty() {
                                ui.label(RichText::new("No tools listed.").color(text_dim()));
                            }
                        });
                    ui.label("Arguments (JSON)");
                    ui.add(
                        egui::TextEdit::multiline(&mut tools.mcp_args)
                            .code_editor()
                            .desired_rows(4)
                            .desired_width(580.0),
                    );
                    if btn_primary(ui, Icon::Tools, "Call tool").clicked() {
                        call_tool = true;
                    }
                    ui.separator();
                    ui.label("Result");
                    egui::ScrollArea::vertical()
                        .max_height(180.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new(&tools.mcp_output).monospace().size(11.5));
                        });
                });
        }
        if list_tools {
            self.mcp_load_tools();
        }
        if call_tool {
            self.mcp_call_tool();
        }
        if !open {
            self.tools.mcp_open = false;
        }
    }

    fn show_palette(&mut self, ctx: &egui::Context) {
        let Some(query) = self.palette.as_ref().map(|p| p.query.clone()) else {
            return;
        };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.palette = None;
            return;
        }
        let items = self.palette_items(&query);
        if let Some(pal) = self.palette.as_mut() {
            if !items.is_empty() {
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                    pal.selected = pal.selected.saturating_sub(1);
                }
                if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                    pal.selected = (pal.selected + 1).min(items.len() - 1);
                }
                if pal.selected >= items.len() {
                    pal.selected = items.len() - 1;
                }
            } else {
                pal.selected = 0;
            }
        }
        let sel = self.palette.as_ref().map(|p| p.selected).unwrap_or(0);
        let mut chosen: Option<UiAction> = None;
        if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
            if let Some(it) = items.get(sel) {
                chosen = Some(it.action);
            }
        }
        egui::Area::new(egui::Id::new("command_palette"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_TOP, [0.0, 72.0])
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(card_bg())
                    .stroke(Stroke::new(1.0_f32, border_color()))
                    .rounding(10.0)
                    .inner_margin(egui::Margin::same(12.0))
                    .show(ui, |ui| {
                        ui.set_width(520.0);
                        let mut query_changed = false;
                        if let Some(pal) = self.palette.as_mut() {
                            let resp = ui
                                .add(
                                    egui::TextEdit::singleline(&mut pal.query)
                                        .hint_text("Type a command or search sessions…")
                                        .desired_width(f32::INFINITY),
                                )
                                .on_hover_text("Esc to close · ↑/↓ to navigate · Enter to run");
                            if pal.focus_requested {
                                resp.request_focus();
                                pal.focus_requested = false;
                            }
                            query_changed = resp.changed();
                        }
                        if query_changed {
                            if let Some(pal) = self.palette.as_mut() {
                                pal.selected = 0;
                            }
                        }
                        ui.add_space(8.0);
                        egui::ScrollArea::vertical()
                            .max_height(340.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                if items.is_empty() {
                                    ui.label(
                                        RichText::new("No matching commands or sessions")
                                            .size(12.0)
                                            .color(text_dim()),
                                    );
                                }
                                for (i, it) in items.iter().enumerate() {
                                    let selected = i == sel;
                                    let frame = egui::Frame::none()
                                        .fill(if selected {
                                            row_active()
                                        } else {
                                            Color32::TRANSPARENT
                                        })
                                        .rounding(6.0)
                                        .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                icons::icon(
                                                    ui,
                                                    action_icon(it.action),
                                                    15.0,
                                                    if selected {
                                                        text_color()
                                                    } else {
                                                        text_dim()
                                                    },
                                                );
                                                ui.add_space(2.0);
                                                ui.label(
                                                    RichText::new(&it.label)
                                                        .size(13.0)
                                                        .color(text_color()),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if !it.hint.is_empty() {
                                                            ui.label(
                                                                RichText::new(&it.hint)
                                                                    .size(11.0)
                                                                    .color(text_faint()),
                                                            );
                                                        }
                                                    },
                                                );
                                            });
                                        });
                                    let click = ui.interact(
                                        frame.response.rect,
                                        ui.id().with(("palette_item", i)),
                                        egui::Sense::click(),
                                    );
                                    if click.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if click.clicked() {
                                        chosen = Some(it.action);
                                    }
                                    ui.add_space(2.0);
                                }
                            });
                    });
            });
        if let Some(a) = chosen {
            self.palette = None;
            self.apply_actions(vec![a]);
        }
    }
}

impl eframe::App for GuiApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // Windows-style clipboard shortcuts (Ctrl+C/X/V) must work on every
        // platform: egui-winit only maps the native ones (Cmd+C/X/V on macOS).
        // Text fields take Ctrl+C/X/V; the terminal takes Ctrl+Shift+C/X/V so
        // plain Ctrl+C stays SIGINT there.
        if !raw_input.events.is_empty() {
            let text_focused = ctx.memory(|m| m.focused().is_some());
            let terminal_active = self.active.is_some() && !self.terminal_dialog_open();
            let mut rewritten = Vec::with_capacity(raw_input.events.len());
            for event in std::mem::take(&mut raw_input.events) {
                let translated = translate_clipboard_event(
                    &event,
                    text_focused,
                    terminal_active,
                    &read_clipboard_text,
                );
                rewritten.push(translated.unwrap_or(event));
            }
            raw_input.events = rewritten;
        }
        if self.active.is_none() || self.terminal_input_blocked(ctx) {
            return;
        }
        // Plain Tab must never reach egui's focus traversal while a terminal
        // is focused: egui would move keyboard focus to the next widget and a
        // following Enter would activate it (e.g. the New Session button).
        // Strip Tab presses unconditionally — even when other keys (Enter)
        // arrive in the same frame — and defer them to `handle_input`, which
        // either fills the history suggestion or sends a real tab to the
        // shell. Ctrl+Tab is excluded so pane cycling still reaches egui.
        let is_terminal_tab = |event: &egui::Event| {
            matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Tab,
                    modifiers,
                    ..
                } if !modifiers.command && !modifiers.alt && !modifiers.ctrl
            )
        };
        if !raw_input.events.iter().any(|event| {
            is_terminal_tab(event) && matches!(event, egui::Event::Key { pressed: true, .. })
        }) {
            return;
        }
        let mut remaining = Vec::with_capacity(raw_input.events.len());
        for (index, event) in std::mem::take(&mut raw_input.events)
            .into_iter()
            .enumerate()
        {
            if is_terminal_tab(&event) {
                self.pending_terminal_tab_events.push((index, event));
            } else {
                remaining.push(event);
            }
        }
        raw_input.events = remaining;
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.suppress_ai_dialog_for_capture_frame = false;
        let theme = effective_ui_theme(
            self.settings.theme,
            self.tools.settings_open,
            self.tools.settings_draft.theme,
        );
        if self.applied_theme != theme {
            configure_style(ctx, theme);
            self.applied_theme = theme;
        }
        let had_messages = self.drain_messages();
        self.poll_clipboard(ctx);
        self.poll_tools();
        self.handle_computer_use_screenshot(ctx);
        self.poll_update(ctx);
        // Keep timers (push-to-talk release, dictation, speech) responsive even
        // when no session is live.
        if self.voice.listening {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.voice.ptt_release_at.is_some() || self.voice.tts.is_speaking() {
            ctx.request_repaint_after(Duration::from_millis(30));
        } else if self.voice.open {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        if self.tmux_ui.loading {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        self.poll_tmux();
        self.process_voice(ctx);
        if self.update_attention() {
            ctx.request_repaint();
        }
        self.flush_attention_notices();
        self.handle_shortcuts(ctx);
        self.handle_terminal_mouse(ctx);
        self.handle_input(ctx);

        let mut actions: Vec<UiAction> = Vec::new();
        // Top toolbar + status bar span the full window; side panels fill the
        // area between them (avoids toolbar clipping in narrow layouts).
        self.show_tabs(ctx, &mut actions);
        self.show_status(ctx);
        self.show_sidebar(ctx, &mut actions);
        self.show_voice_panel(ctx, &mut actions);
        self.show_explorer_panel(ctx);
        self.show_explorer_editor(ctx);
        self.apply_actions(actions);
        let mut central_actions: Vec<UiAction> = Vec::new();
        // Only currently visible panes may receive pointer selection; stale
        // rects from background tabs must not win hit testing.
        self.pane_geoms.clear();
        self.show_terminal(ctx, &mut central_actions);
        self.apply_actions(central_actions);
        self.process_computer_use_requests(ctx);
        self.begin_computer_use_capture(ctx);
        self.show_editor(ctx);
        self.show_confirm_delete(ctx);
        self.show_confirm_send(ctx);
        self.show_palette(ctx);
        self.show_history(ctx);
        self.show_workspace_editor(ctx);
        self.show_tmux_dialog(ctx);
        self.show_confirm_tmux_kill(ctx);
        self.show_shortcuts(ctx);
        self.show_tool_dialogs(ctx);
        // Schedule the next frame after all UI actions: immediate for visible
        // output, ~60 fps for 250 ms after input/output (snappy echo), 20 fps
        // for the next 2 s, then 5 fps while everything is idle.
        if had_messages {
            ctx.request_repaint();
        } else if self.sessions.iter().any(|s| !s.closed) {
            let idle = self.last_activity.elapsed();
            let delay = if idle < Duration::from_millis(250) {
                16
            } else if idle < Duration::from_secs(2) {
                50
            } else {
                200
            };
            ctx.request_repaint_after(Duration::from_millis(delay));
        }
        self.enable_terminal_ime(ctx);
    }

    /// Save the running state (open tabs, layout, focus, panels) when the app
    /// exits; the next launch restores it. A staged update is installed and
    /// the new version relaunched by a detached helper after this process exits.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist_quiet();
        self.install_staged_update();
    }
}

fn crop_pane_png(
    image: &egui::ColorImage,
    rect: Rect,
    pixels_per_point: f32,
) -> Result<(Vec<u8>, u32, u32), String> {
    let [image_width, image_height] = image.size;
    if image_width == 0 || image_height == 0 {
        return Err("The GUI returned an empty screenshot.".into());
    }
    if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
        return Err("Invalid screenshot pixel scale.".into());
    }
    let x0 = (rect.left() * pixels_per_point)
        .floor()
        .clamp(0.0, image_width as f32) as usize;
    let y0 = (rect.top() * pixels_per_point)
        .floor()
        .clamp(0.0, image_height as f32) as usize;
    let x1 = (rect.right() * pixels_per_point)
        .ceil()
        .clamp(x0 as f32, image_width as f32) as usize;
    let y1 = (rect.bottom() * pixels_per_point)
        .ceil()
        .clamp(y0 as f32, image_height as f32) as usize;
    let width = x1.saturating_sub(x0);
    let height = y1.saturating_sub(y0);
    let pixel_count = (width as u64)
        .checked_mul(height as u64)
        .filter(|count| *count > 0 && *count <= 16_777_216)
        .ok_or_else(|| "Terminal pane screenshot size is invalid or too large.".to_string())?;
    let mut rgba = Vec::with_capacity(pixel_count as usize * 4);
    for y in y0..y1 {
        for pixel in &image.pixels[y * image_width + x0..y * image_width + x1] {
            rgba.extend_from_slice(&pixel.to_srgba_unmultiplied());
        }
    }
    let width = u32::try_from(width).map_err(|error| error.to_string())?;
    let height = u32::try_from(height).map_err(|error| error.to_string())?;
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|error| format!("encoding terminal screenshot: {error}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|error| format!("encoding terminal screenshot: {error}"))?;
    }
    Ok((png, width, height))
}

/// Order two selection corners top-left first.
fn normalize_selection(a: CellPoint, b: CellPoint) -> (CellPoint, CellPoint) {
    if (a.row, a.col) <= (b.row, b.col) {
        (a, b)
    } else {
        (b, a)
    }
}

/// Plain text of an inclusive cell range on the visible screen. Wrapped rows
/// are joined by vt100; trailing whitespace of the selection is trimmed.
fn selection_text(screen: &vt100::Screen, a: CellPoint, b: CellPoint) -> Option<String> {
    let (start, end) = normalize_selection(a, b);
    if start == end {
        return None;
    }
    let (rows, cols) = screen.size();
    let max_row = rows.get().saturating_sub(1);
    let max_col = cols.get().saturating_sub(1);
    let start = CellPoint {
        row: start.row.min(max_row),
        col: start.col.min(max_col),
    };
    let end = CellPoint {
        row: end.row.min(max_row),
        col: end.col.min(max_col),
    };
    if start == end {
        return None;
    }
    // `contents_between` takes an exclusive end column; the selection's end
    // cell is inclusive.
    let text = screen.contents_between(start.row, start.col, end.row, end.col + 1);
    let text = text.trim_end().to_string();
    if text.is_empty() { None } else { Some(text) }
}

/// Characters treated as one word for terminal double-click selection.
fn is_terminal_word_char(ch: char) -> bool {
    ch.is_alphanumeric()
        || matches!(
            ch,
            '_' | '-' | '.' | '/' | '\\' | ':' | '@' | '~' | '+' | '%'
        )
}

/// Visible glyph at a cell, skipping wide-character continuation columns.
fn cell_visible_char(screen: &vt100::Screen, row: u16, col: u16) -> Option<char> {
    let cell = screen.cell(row, col)?;
    if cell.is_wide_continuation() {
        return None;
    }
    cell.contents()
        .chars()
        .next()
        .filter(|c| !c.is_whitespace())
}

/// Inclusive bounds of the word at `(row, col)` for double-click selection.
fn word_bounds_at(screen: &vt100::Screen, row: u16, col: u16) -> Option<(CellPoint, CellPoint)> {
    let cols = screen.size().1.get();
    if row >= screen.size().0.get() || col >= cols {
        return None;
    }
    let base = if screen
        .cell(row, col)
        .is_some_and(|c| c.is_wide_continuation())
    {
        col.saturating_sub(1)
    } else {
        col
    };
    if !cell_visible_char(screen, row, base).is_some_and(is_terminal_word_char) {
        return None;
    }
    let mut start = base;
    while start > 0 {
        let prev = start - 1;
        if screen
            .cell(row, prev)
            .is_some_and(|c| c.is_wide_continuation())
        {
            let base_prev = prev.saturating_sub(1);
            match cell_visible_char(screen, row, base_prev) {
                Some(c) if is_terminal_word_char(c) => start = base_prev,
                _ => break,
            }
        } else {
            match cell_visible_char(screen, row, prev) {
                Some(c) if is_terminal_word_char(c) => start = prev,
                _ => break,
            }
        }
    }
    let mut end = base;
    while end + 1 < cols {
        let next = end + 1;
        if screen
            .cell(row, next)
            .is_some_and(|c| c.is_wide_continuation())
        {
            end = next;
            continue;
        }
        match cell_visible_char(screen, row, next) {
            Some(c) if is_terminal_word_char(c) => end = next,
            _ => break,
        }
    }
    if end <= start {
        return None;
    }
    Some((CellPoint { row, col: start }, CellPoint { row, col: end }))
}

/// Inclusive bounds of the non-blank content on a visible row (triple-click).
fn row_bounds_at(screen: &vt100::Screen, row: u16, col: u16) -> Option<(CellPoint, CellPoint)> {
    let cols = screen.size().1.get();
    if row >= screen.size().0.get() || col >= cols {
        return None;
    }
    let has_glyph = |c: u16| {
        screen
            .cell(row, c)
            .is_some_and(|cell| cell.is_wide_continuation() || !cell.contents().trim().is_empty())
    };
    let start = (0..cols).find(|&c| has_glyph(c))?;
    let end = (0..cols).rev().find(|&c| has_glyph(c))?;
    if end <= start {
        return None;
    }
    Some((CellPoint { row, col: start }, CellPoint { row, col: end }))
}

/// Highlight visible occurrences of the search query on a terminal grid.
#[allow(clippy::too_many_arguments)]
fn paint_search_highlights(
    painter: &egui::Painter,
    rect: Rect,
    screen: &vt100::Screen,
    cols: usize,
    rows: usize,
    cell_w: f32,
    cell_h: f32,
    query: &str,
) {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return;
    }
    for (row, line) in screen.contents().lines().take(rows).enumerate() {
        let lower = line.to_lowercase();
        let mut from = 0usize;
        while from < lower.len()
            && let Some(pos) = lower[from..].find(&q)
        {
            let start_byte = from + pos;
            let col = lower[..start_byte].chars().count();
            let len = lower[start_byte..start_byte + q.len().min(lower.len() - start_byte)]
                .chars()
                .count()
                .max(1);
            from = start_byte + q.len().max(1);
            if col >= cols {
                break;
            }
            let width = len.min(cols - col) as f32 * cell_w;
            let r = Rect::from_min_size(
                Pos2::new(
                    rect.min.x + col as f32 * cell_w,
                    rect.min.y + row as f32 * cell_h,
                ),
                Vec2::new(width, cell_h),
            );
            painter.rect_filled(
                r,
                0.0,
                Color32::from_rgba_unmultiplied(0xfb, 0xbf, 0x24, 95),
            );
        }
    }
}

/// Paint the translucent highlight of a terminal selection.
fn paint_selection(painter: &egui::Painter, rect: Rect, cell_w: f32, cell_h: f32, sel: Selection) {
    let (start, end) = normalize_selection(sel.anchor, sel.head);
    if start == end {
        return;
    }
    let color = Color32::from_rgba_unmultiplied(0x39, 0x78, 0xdf, 110);
    for row in start.row..=end.row {
        let from_col = if row == start.row { start.col } else { 0 };
        let x0 = rect.left() + from_col as f32 * cell_w;
        let (x1, y) = if row == end.row {
            (
                rect.left() + (end.col as f32 + 1.0) * cell_w,
                rect.top() + row as f32 * cell_h,
            )
        } else {
            (rect.right(), rect.top() + row as f32 * cell_h)
        };
        let r = Rect::from_min_max(
            Pos2::new(x0, y),
            Pos2::new(x1.min(rect.right()), (y + cell_h).min(rect.bottom())),
        );
        painter.rect_filled(r, 0.0, color);
    }
}

/// Paint a run of ASCII cells sharing one style as a single text layout.
/// Terminals are monospaced, so grouping cells avoids one string allocation,
/// one layout-cache lookup and one shape per character per frame.
#[allow(clippy::too_many_arguments)]
fn paint_terminal_run(
    painter: &egui::Painter,
    origin: Pos2,
    start_col: u16,
    end_col: u16,
    y_px: f32,
    cell_w: f32,
    cell_h: f32,
    text: String,
    font: &FontId,
    color: Color32,
    bold: bool,
    underline: bool,
) {
    if text.is_empty() || end_col <= start_col || text.bytes().all(|b| b == b' ') {
        return;
    }
    let x_px = origin.x + start_col as f32 * cell_w;
    let pos = Pos2::new(x_px, y_px + cell_h * 0.5);
    let galley = painter.layout_no_wrap(text, font.clone(), color);
    let top = pos.y - galley.size().y * 0.5;
    painter.galley(Pos2::new(x_px, top), galley.clone(), color);
    if bold {
        painter.galley(Pos2::new(x_px + 0.6, top), galley, color);
    }
    if underline {
        painter.line_segment(
            [
                Pos2::new(x_px, y_px + cell_h - 1.0),
                Pos2::new(origin.x + end_col as f32 * cell_w, y_px + cell_h - 1.0),
            ],
            Stroke::new(1.0_f32, color),
        );
    }
}

/// Draw a (possibly scrolled) vt100 screen into the egui painter.
fn draw_screen(
    painter: &egui::Painter,
    rect: Rect,
    screen: &vt100::Screen,
    font: &FontId,
    cell_w: f32,
    cell_h: f32,
    live_view: bool,
) {
    let (rows, cols) = screen.size();
    let rows = rows.get();
    let cols = cols.get();
    let origin = rect.min;
    let default_bg = bg_color();
    // Columns that intersect the pane; constant for every row.
    let mut visible_cols = 0u16;
    while visible_cols < cols && origin.x + visible_cols as f32 * cell_w < rect.right() {
        visible_cols += 1;
    }
    // Resolve each cell's fg/bg once per row and reuse it for both background
    // runs and glyph painting. With many panes this avoids 2-3 color lookups
    // plus contrast adaptation per cell per frame.
    let mut row_colors: Vec<(Color32, Color32)> =
        vec![(Color32::TRANSPARENT, default_bg); visible_cols as usize];

    for y in 0..rows {
        let y_px = origin.y + y as f32 * cell_h;
        if y_px >= rect.bottom() {
            break;
        }
        for x in 0..visible_cols {
            row_colors[x as usize] = match screen.cell(y, x) {
                Some(cell) => cell_colors(cell),
                None => (Color32::TRANSPARENT, default_bg),
            };
        }

        // Backgrounds: coalesce horizontal runs that share a background color.
        let mut x = 0u16;
        while x < visible_cols {
            let bg = row_colors[x as usize].1;
            if bg == default_bg {
                x += 1;
                continue;
            }
            let start = x;
            let mut end = x + 1;
            while end < visible_cols && row_colors[end as usize].1 == bg {
                end += 1;
            }
            let r = Rect::from_min_size(
                Pos2::new(origin.x + start as f32 * cell_w, y_px),
                Vec2::new((end - start) as f32 * cell_w, cell_h),
            );
            painter.rect_filled(r, 0.0, bg);
            x = end;
        }

        // Glyphs: batch contiguous ASCII cells that share a style into one
        // text layout, falling back to cell-by-cell painting for wide/CJK and
        // combining-mark glyphs that need special scaling.
        let mut run_text = String::new();
        let mut run_start = 0u16;
        let mut run_end = 0u16;
        let mut run_color = Color32::TRANSPARENT;
        let mut run_bold = false;
        let mut run_underline = false;

        for x in 0..visible_cols {
            let Some(cell) = screen.cell(y, x) else {
                if run_end > run_start {
                    paint_terminal_run(
                        painter,
                        origin,
                        run_start,
                        run_end,
                        y_px,
                        cell_w,
                        cell_h,
                        std::mem::take(&mut run_text),
                        font,
                        run_color,
                        run_bold,
                        run_underline,
                    );
                }
                run_start = 0;
                run_end = 0;
                continue;
            };
            if cell.is_wide_continuation() {
                if run_end > run_start {
                    paint_terminal_run(
                        painter,
                        origin,
                        run_start,
                        run_end,
                        y_px,
                        cell_w,
                        cell_h,
                        std::mem::take(&mut run_text),
                        font,
                        run_color,
                        run_bold,
                        run_underline,
                    );
                }
                run_start = 0;
                run_end = 0;
                continue;
            }
            let contents = cell.contents();
            let (fg, _) = row_colors[x as usize];
            let color = if cell.dim() {
                fg.gamma_multiply(0.6)
            } else {
                fg
            };
            let ascii = contents.is_empty()
                || contents == " "
                || (contents.len() == 1 && contents.as_bytes()[0].is_ascii());
            if ascii {
                let ch = contents.chars().next().unwrap_or(' ');
                if run_end > run_start
                    && (color != run_color
                        || cell.bold() != run_bold
                        || cell.underline() != run_underline)
                {
                    paint_terminal_run(
                        painter,
                        origin,
                        run_start,
                        run_end,
                        y_px,
                        cell_w,
                        cell_h,
                        std::mem::take(&mut run_text),
                        font,
                        run_color,
                        run_bold,
                        run_underline,
                    );
                    run_start = 0;
                    run_end = 0;
                }
                if run_end == run_start {
                    run_start = x;
                    run_color = color;
                    run_bold = cell.bold();
                    run_underline = cell.underline();
                }
                run_text.push(ch);
                run_end = x + 1;
                continue;
            }

            // Non-ASCII/wide glyph: flush the current ASCII run first.
            if run_end > run_start {
                paint_terminal_run(
                    painter,
                    origin,
                    run_start,
                    run_end,
                    y_px,
                    cell_w,
                    cell_h,
                    std::mem::take(&mut run_text),
                    font,
                    run_color,
                    run_bold,
                    run_underline,
                );
                run_start = 0;
                run_end = 0;
            }
            if contents.is_empty() || contents == " " {
                continue;
            }
            let x_px = origin.x + x as f32 * cell_w;
            let pos = Pos2::new(x_px, y_px + cell_h * 0.5);
            let mut glyph_font = font.clone();
            if cell.is_wide() {
                let probe = painter.layout_no_wrap(contents.to_string(), font.clone(), color);
                let target = cell_w * 2.0;
                if probe.size().x > target + 0.1 && probe.size().x > 0.0 {
                    glyph_font.size *= target / probe.size().x;
                }
            }
            painter.text(
                pos,
                Align2::LEFT_CENTER,
                contents,
                glyph_font.clone(),
                color,
            );
            if cell.bold() {
                painter.text(
                    Pos2::new(x_px + 0.6, pos.y),
                    Align2::LEFT_CENTER,
                    contents,
                    glyph_font,
                    color,
                );
            }
            if cell.underline() {
                painter.line_segment(
                    [
                        Pos2::new(x_px, y_px + cell_h - 1.0),
                        Pos2::new(x_px + cell_w, y_px + cell_h - 1.0),
                    ],
                    Stroke::new(1.0_f32, color),
                );
            }
        }
        if run_end > run_start {
            paint_terminal_run(
                painter,
                origin,
                run_start,
                run_end,
                y_px,
                cell_w,
                cell_h,
                std::mem::take(&mut run_text),
                font,
                run_color,
                run_bold,
                run_underline,
            );
        }
    }

    // Cursor (only in live view, never while scrolled into scrollback).
    let (crow, ccol) = screen.cursor_position();
    if live_view && !screen.hide_cursor() && crow < rows && ccol < cols {
        let cr = Rect::from_min_size(
            Pos2::new(
                origin.x + ccol as f32 * cell_w,
                origin.y + crow as f32 * cell_h,
            ),
            Vec2::new(cell_w, cell_h),
        );
        let cursor_fill = if is_light_theme() {
            Color32::from_rgba_unmultiplied(0x17, 0x20, 0x2b, 90)
        } else {
            Color32::from_rgba_unmultiplied(0xe6, 0xed, 0xf3, 150)
        };
        painter.rect_filled(cr, 0.0, cursor_fill);
    }
}

/// One environment group in the sidebar: all kept profiles sharing a label.
struct EnvGroup {
    name: Option<String>,
    indices: Vec<usize>,
}

/// Group saved sessions by their Environment label, preserving first-seen
/// order and putting the ungrouped bucket last.
fn group_profiles_by_environment(
    profiles: &[Profile],
    keep: impl Fn(&Profile) -> bool,
) -> Vec<EnvGroup> {
    let mut groups: Vec<EnvGroup> = Vec::new();
    for (i, p) in profiles.iter().enumerate() {
        if !keep(p) {
            continue;
        }
        let key = p.environment_label().map(str::to_string);
        let pos = match groups.iter().position(|g| g.name == key) {
            Some(pos) => pos,
            None => {
                groups.push(EnvGroup {
                    name: key,
                    indices: Vec::new(),
                });
                groups.len() - 1
            }
        };
        groups[pos].indices.push(i);
    }
    if let Some(pos) = groups.iter().position(|g| g.name.is_none())
        && pos + 1 != groups.len()
    {
        let ungrouped = groups.remove(pos);
        groups.push(ungrouped);
    }
    groups
}

/// Stable key for an environment group's collapsed state (`None` =
/// ungrouped). Labels are non-empty after trimming, so the sentinel cannot
/// collide with a real label.
fn env_key(name: Option<&str>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.unwrap_or("\0ungrouped").as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Colour for an environment chip. Well-known environment names get an
/// intuitive colour (PROD red, UAT amber, SIT purple, DEV green, staging
/// cyan); any other user-chosen label hashes into the same palette.
fn env_color(name: &str) -> Color32 {
    let low = name.to_ascii_lowercase();
    let palette = |i: u64| match i % 6 {
        0 => accent_color(),
        1 => pick(
            Color32::from_rgb(0xa7, 0x8b, 0xfa),
            Color32::from_rgb(0x6d, 0x28, 0xd9),
        ),
        2 => green_color(),
        3 => orange_color(),
        4 => red_color(),
        _ => pick(
            Color32::from_rgb(0x22, 0xd3, 0xee),
            Color32::from_rgb(0x0e, 0x74, 0x90),
        ),
    };
    if low.contains("prod") {
        palette(4)
    } else if low.contains("uat") || low.contains("qa") {
        palette(3)
    } else if low.contains("sit") {
        palette(1)
    } else if low.contains("dev") || low.contains("local") {
        palette(2)
    } else if low.contains("stag") {
        palette(5)
    } else {
        palette(env_key(Some(name)))
    }
}

/// One collapsible environment header in the sidebar: chevron, coloured label
/// chip (or "No environment"), and the number of sessions in the group.
fn draw_env_header(
    ui: &mut egui::Ui,
    name: Option<&str>,
    count: usize,
    collapsed: bool,
    actions: &mut Vec<UiAction>,
) {
    let row_h = 28.0;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), egui::Sense::click());
    if ui.rect_contains_pointer(rect) {
        ui.painter().rect_filled(rect, 6.0, row_hover());
    }
    let chev = if collapsed {
        Icon::ChevronRight
    } else {
        Icon::ChevronDown
    };
    let chev_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 15.0, rect.center().y),
        Vec2::splat(14.0),
    );
    icons::paint(ui.painter(), chev_rect, chev, 12.0, text_faint());
    let text_left = rect.left() + 28.0;
    match name {
        Some(env) => {
            let col = env_color(env);
            let galley =
                ui.painter()
                    .layout_no_wrap(env.to_string(), FontId::proportional(11.5), col);
            let chip = Rect::from_min_size(
                Pos2::new(text_left, rect.center().y - 9.0),
                Vec2::new(galley.size().x + 14.0, 18.0),
            );
            ui.painter().rect_filled(
                chip,
                9.0,
                Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 34),
            );
            ui.painter().with_clip_rect(chip).galley(
                Pos2::new(chip.left() + 7.0, rect.center().y - galley.size().y / 2.0),
                galley,
                col,
            );
        }
        None => {
            ui.painter().text(
                Pos2::new(text_left, rect.center().y),
                Align2::LEFT_CENTER,
                "No environment",
                FontId::proportional(11.5),
                text_faint(),
            );
        }
    }
    if count > 1 {
        ui.painter().text(
            Pos2::new(rect.right() - 4.0, rect.center().y),
            Align2::RIGHT_CENTER,
            count.to_string(),
            FontId::proportional(10.5),
            text_faint(),
        );
    }
    let resp = resp.on_hover_text(match name {
        Some(env) => format!("{env} — click to collapse or expand"),
        None => "Sessions without an Environment label — click to collapse or expand".into(),
    });
    if resp.clicked() {
        actions.push(UiAction::ToggleEnv(env_key(name)));
    }
    ui.add_space(1.0);
}

/// One saved-session row in the sidebar: status dot, name, subtitle (host or
/// local shell), and duplicate / edit / delete action buttons.
fn draw_session_row(
    ui: &mut egui::Ui,
    p: &Profile,
    is_open: bool,
    is_active: bool,
    attention: Option<AttentionKind>,
    idx: usize,
    actions: &mut Vec<UiAction>,
) {
    let row_h = 46.0;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), egui::Sense::click());
    let row_hovered = ui.rect_contains_pointer(rect);
    if is_active {
        ui.painter().rect_filled(rect, 6.0, row_active());
        let bar = Rect::from_min_size(
            Pos2::new(rect.left(), rect.top() + 7.0),
            Vec2::new(3.0, row_h - 14.0),
        );
        ui.painter().rect_filled(bar, 1.5, accent_color());
    } else if row_hovered {
        ui.painter().rect_filled(rect, 6.0, row_hover());
    }

    // Connection tile: terminal/server glyph with a live status pip.
    let tile = Rect::from_min_size(
        Pos2::new(rect.left() + 8.0, rect.center().y - 12.0),
        Vec2::splat(24.0),
    );
    ui.painter()
        .rect_filled(tile, 7.0, if is_active { card_bg() } else { row_hover() });
    let glyph = if p.local {
        Icon::Terminal
    } else {
        Icon::Server
    };
    icons::paint(
        ui.painter(),
        tile,
        glyph,
        14.0,
        if is_active {
            accent_color()
        } else {
            text_dim()
        },
    );
    let dot = Pos2::new(tile.right() - 2.0, tile.bottom() - 2.0);
    let dot_color = if let Some(kind) = attention {
        attention_color(kind)
    } else if is_open {
        green_color()
    } else {
        text_dim()
    };
    ui.painter()
        .circle_filled(dot, 4.4, if is_active { row_active() } else { panel_bg() });
    ui.painter().circle_filled(dot, 3.0, dot_color);

    let text_left = rect.left() + 40.0;
    let btn_area = 94.0;
    let max_chars = (((rect.right() - btn_area - text_left) / 7.6).floor() as usize).max(4);
    let name = truncate_chars(&p.name, max_chars);
    let name_color = text_color();
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 15.0),
        Align2::LEFT_CENTER,
        &name,
        FontId::proportional(13.5),
        name_color,
    );

    let sub = if let Some(kind) = attention {
        format!("{} · {}", kind.label(), shell_label(p))
    } else {
        shell_label(p)
    };
    let max_sub = (((rect.right() - btn_area - text_left) / 6.3).floor() as usize).max(4);
    let sub = truncate_chars(&sub, max_sub);
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 32.0),
        Align2::LEFT_CENTER,
        &sub,
        FontId::proportional(10.5),
        attention.map(attention_color).unwrap_or_else(text_dim),
    );

    let by = rect.center().y - 11.0;
    let del_rect = Rect::from_min_size(Pos2::new(rect.right() - 28.0, by), Vec2::new(22.0, 22.0));
    let edit_rect = Rect::from_min_size(Pos2::new(rect.right() - 54.0, by), Vec2::new(22.0, 22.0));
    let copy_rect = Rect::from_min_size(Pos2::new(rect.right() - 80.0, by), Vec2::new(22.0, 22.0));
    let copy = icons::icon_button_at(
        ui,
        copy_rect,
        Icon::Copy,
        "Duplicate saved session",
        false,
        text_dim(),
        row_active(),
    );
    let del = icons::icon_button_at(
        ui,
        del_rect,
        Icon::Trash,
        "Delete saved session",
        false,
        text_dim(),
        row_active(),
    );
    let edit = icons::icon_button_at(
        ui,
        edit_rect,
        Icon::Edit,
        "Edit saved session",
        false,
        text_dim(),
        row_active(),
    );
    let del_clicked = del.clicked();
    let edit_clicked = edit.clicked();
    let copy_clicked = copy.clicked();

    if del_clicked {
        actions.push(UiAction::DeleteProfile(idx));
    } else if copy_clicked {
        actions.push(UiAction::DuplicateProfile(idx));
    } else if edit_clicked {
        actions.push(UiAction::EditProfile(idx));
    } else if resp.clicked() {
        actions.push(UiAction::OpenProfile(idx));
    }
    ui.add_space(2.0);
}

/// One workspace row in the sidebar: name, session-count subtitle, Edit / ×.
fn draw_workspace_row(ui: &mut egui::Ui, ws: &Workspace, idx: usize, actions: &mut Vec<UiAction>) {
    let row_h = 40.0;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), egui::Sense::click());
    let hovered = ui.rect_contains_pointer(rect);
    if hovered {
        ui.painter().rect_filled(rect, 6.0, row_hover());
    }
    let tile = Rect::from_min_size(
        Pos2::new(rect.left() + 8.0, rect.center().y - 10.0),
        Vec2::splat(20.0),
    );
    ui.painter().rect_filled(tile, 6.0, row_active());
    icons::paint(ui.painter(), tile, Icon::Play, 13.0, green_color());
    let text_left = rect.left() + 34.0;
    let btn_area = 62.0;
    let max_chars = (((rect.right() - btn_area - text_left) / 7.2).floor() as usize).max(4);
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 13.0),
        Align2::LEFT_CENTER,
        truncate_chars(&ws.name, max_chars),
        FontId::proportional(12.5),
        text_color(),
    );
    let sub = if ws.sessions.is_empty() {
        "edit to pick sessions".to_string()
    } else {
        let sessions = ws
            .sessions
            .iter()
            .map(SessionTarget::display_name)
            .collect::<Vec<_>>()
            .join(", ");
        format!("opens {} · {sessions}", ws.sessions.len())
    };
    let max_sub = (((rect.right() - btn_area - text_left) / 6.0).floor() as usize).max(4);
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 28.0),
        Align2::LEFT_CENTER,
        truncate_chars(&sub, max_sub),
        FontId::proportional(10.0),
        text_dim(),
    );
    let by = rect.center().y - 11.0;
    let del_rect = Rect::from_min_size(Pos2::new(rect.right() - 28.0, by), Vec2::new(22.0, 22.0));
    let edit_rect = Rect::from_min_size(Pos2::new(rect.right() - 54.0, by), Vec2::new(22.0, 22.0));
    let del = icons::icon_button_at(
        ui,
        del_rect,
        Icon::Trash,
        "Delete workspace",
        false,
        text_dim(),
        row_active(),
    );
    let edit = icons::icon_button_at(
        ui,
        edit_rect,
        Icon::Edit,
        "Edit workspace",
        false,
        text_dim(),
        row_active(),
    );
    let del_clicked = del.clicked();
    let edit_clicked = edit.clicked();
    let resp =
        resp.on_hover_text("Open all sessions in this preset together (side-by-side split layout)");
    if del_clicked {
        actions.push(UiAction::DeleteWorkspace(idx));
    } else if edit_clicked {
        actions.push(UiAction::EditWorkspace(idx));
    } else if resp.clicked() {
        actions.push(UiAction::OpenWorkspace(idx));
    }
    ui.add_space(2.0);
}

/// One command-history row in the Command Center overlay.
struct HistoryRow {
    idx: usize,
    command: String,
    session: String,
    at: u64,
    favorite: bool,
}

enum HistoryRowClick {
    Run,
    ToggleFav(usize),
    Delete(usize),
}

fn draw_history_row(
    ui: &mut egui::Ui,
    row: &HistoryRow,
    i: usize,
    selected: bool,
    now: u64,
) -> Option<HistoryRowClick> {
    let row_h = 40.0;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), egui::Sense::click());
    let hovered = ui.rect_contains_pointer(rect);
    if selected {
        ui.painter().rect_filled(rect, 6.0, row_active());
    } else if hovered {
        ui.painter().rect_filled(rect, 6.0, row_hover());
    }
    let text_left = rect.left() + 34.0;
    let right_btn = 24.0;
    let max_cmd = (((rect.right() - right_btn - text_left) / 7.3).floor() as usize).max(8);
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 13.0),
        Align2::LEFT_CENTER,
        truncate_chars(&row.command.replace('\n', " "), max_cmd),
        FontId::monospace(11.5),
        text_color(),
    );
    let meta = format!(
        "{} · {}",
        if row.session.is_empty() {
            "terminal"
        } else {
            &row.session
        },
        history::relative_time(row.at, now)
    );
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 28.0),
        Align2::LEFT_CENTER,
        truncate_chars(&meta, max_cmd),
        FontId::proportional(10.0),
        text_faint(),
    );
    let fav_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 6.0, rect.center().y - 10.0),
        Vec2::new(22.0, 20.0),
    );
    let del_rect = Rect::from_min_size(
        Pos2::new(rect.right() - 24.0, rect.center().y - 10.0),
        Vec2::new(20.0, 20.0),
    );
    let mut click: Option<HistoryRowClick> = None;
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        let fav = ui
            .put(
                fav_rect,
                egui::Button::new(
                    RichText::new(if row.favorite { "★" } else { "☆" })
                        .size(14.0)
                        .color(if row.favorite {
                            orange_color()
                        } else {
                            text_faint()
                        }),
                )
                .frame(false),
            )
            .on_hover_text("Toggle favorite");
        let del = ui
            .put(
                del_rect,
                egui::Button::new(RichText::new("×").size(14.0).color(text_dim())).frame(false),
            )
            .on_hover_text("Delete entry");
        if fav.clicked() {
            click = Some(HistoryRowClick::ToggleFav(row.idx));
        } else if del.clicked() {
            click = Some(HistoryRowClick::Delete(row.idx));
        } else if resp.clicked() {
            click = Some(HistoryRowClick::Run);
        }
    });
    let _ = i;
    ui.add_space(2.0);
    click
}

fn draw_new_tab_button(ui: &mut egui::Ui) -> egui::Response {
    icons::label_button(
        ui,
        icons::LabelButton::new(Icon::Plus, "New", text_dim())
            .height(24.0)
            .icon_size(13.0)
            .text_size(11.5)
            .frame(false),
    )
    .on_hover_text("New local shell (Ctrl+Shift+N)")
}

fn new_tab_requested(response: &egui::Response) -> bool {
    response.clicked_by(egui::PointerButton::Primary)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    } else {
        s.to_string()
    }
}

/// Keys reserved for window-level tab shortcuts (never sent to the child).
/// Read the OS clipboard for shortcuts egui-winit does not translate on this
/// platform (e.g. Ctrl+V on macOS). Reuses one arboard handle.
fn read_clipboard_text() -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    static CLIPBOARD: OnceLock<Mutex<Option<arboard::Clipboard>>> = OnceLock::new();
    let slot = CLIPBOARD.get_or_init(|| Mutex::new(arboard::Clipboard::new().ok()));
    let mut guard = slot.lock().ok()?;
    guard.as_mut()?.get_text().ok()
}

/// Rewrite Windows-style clipboard key presses that egui-winit does not map on
/// this OS (macOS only turns Cmd+C/X/V into `Event::Copy`/`Cut`/`Paste`).
/// Text fields accept Ctrl+C/X/V; the terminal accepts Ctrl+Shift+C/X/V —
/// plain Ctrl+C stays SIGINT there.
fn translate_clipboard_event(
    event: &egui::Event,
    text_focused: bool,
    terminal_active: bool,
    read_clipboard: &dyn Fn() -> Option<String>,
) -> Option<egui::Event> {
    let egui::Event::Key {
        key,
        pressed: true,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if !modifiers.ctrl || modifiers.alt {
        return None;
    }
    let in_text = text_focused;
    let in_terminal = !text_focused && terminal_active && modifiers.shift;
    if !in_text && !in_terminal {
        return None;
    }
    match key {
        egui::Key::C => Some(egui::Event::Copy),
        egui::Key::X => Some(egui::Event::Cut),
        egui::Key::V => read_clipboard().map(egui::Event::Paste),
        _ => None,
    }
}

fn is_reserved_shortcut(key: egui::Key, mods: egui::Modifiers) -> bool {
    use egui::Key as K;
    // F9 is push-to-talk (Voice mode), F1 is the shortcuts help overlay.
    if matches!(key, K::F9 | K::F1) && !mods.ctrl && !mods.alt && !mods.shift {
        return true;
    }
    if key == K::Enter && mods.alt && !mods.ctrl && !mods.shift {
        return true;
    }
    if !mods.ctrl {
        return false;
    }
    match key {
        K::Tab | K::K | K::B => true,
        K::T | K::N | K::W | K::D | K::E | K::R | K::H | K::U | K::O => mods.shift,
        K::Num1 | K::Num2 | K::Num3 | K::Num4 | K::Num5 | K::Num6 | K::Num7 | K::Num8 | K::Num9 => {
            !mods.shift
        }
        _ => false,
    }
}

/// Encode an egui key press as the byte sequence a terminal child expects.
/// Printable characters without Ctrl are delivered through `Event::Text`
/// instead, so they return `None` here.
/// Snap a glyph advance to whole physical pixels. epaint rounds the running
/// text cursor to the physical pixel grid after every glyph, so runs painted
/// with a fractional advance accumulate rounding drift per character. Using
/// the snapped value as the terminal cell width keeps painted runs and the
/// cell-aligned cursor block in lockstep. See `terminal_run_tracks_cell_grid`.
fn snap_cell_width(cw: f32, pixels_per_point: f32) -> f32 {
    ((cw * pixels_per_point).round() / pixels_per_point).max(1.0)
}

fn encode_key(key: egui::Key, mods: egui::Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    use egui::Key as K;
    let ctrl = mods.ctrl;
    let alt = mods.alt;
    let shift = mods.shift;
    let mut out: Vec<u8> = Vec::new();
    if alt {
        out.push(0x1b);
    }

    match key {
        K::A
        | K::B
        | K::C
        | K::D
        | K::E
        | K::F
        | K::G
        | K::H
        | K::I
        | K::J
        | K::K
        | K::L
        | K::M
        | K::N
        | K::O
        | K::P
        | K::Q
        | K::R
        | K::S
        | K::T
        | K::U
        | K::V
        | K::W
        | K::X
        | K::Y
        | K::Z => {
            if !ctrl {
                return None;
            }
            let name = format!("{key:?}");
            let b = *name.as_bytes().first()?;
            out.push(b.to_ascii_lowercase() & 0x1f);
        }
        K::Num0
        | K::Num1
        | K::Num2
        | K::Num3
        | K::Num4
        | K::Num5
        | K::Num6
        | K::Num7
        | K::Num8
        | K::Num9 => {
            // Ctrl+digits are reserved for tab selection (see
            // `is_reserved_shortcut`), so there is no control encoding.
            return None;
        }
        K::Space => {
            if !ctrl {
                return None;
            }
            out.push(0x00);
        }
        K::OpenBracket => {
            if !ctrl {
                return None;
            }
            out.push(0x1b);
        }
        K::Backslash => {
            if !ctrl {
                return None;
            }
            out.push(0x1c);
        }
        K::CloseBracket => {
            if !ctrl {
                return None;
            }
            out.push(0x1d);
        }
        K::Enter if shift && !ctrl && !alt => out.extend_from_slice(b"\x1b[13;2u"),
        K::Enter => out.push(b'\r'),
        K::Backspace => {
            if ctrl {
                out.push(0x08);
            } else {
                out.push(0x7f);
            }
        }
        K::Tab => {
            if shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        K::Escape => out.push(0x1b),
        K::ArrowUp => out.extend_from_slice(if app_cursor { b"\x1bOA" } else { b"\x1b[A" }),
        K::ArrowDown => out.extend_from_slice(if app_cursor { b"\x1bOB" } else { b"\x1b[B" }),
        K::ArrowRight => out.extend_from_slice(if app_cursor { b"\x1bOC" } else { b"\x1b[C" }),
        K::ArrowLeft => out.extend_from_slice(if app_cursor { b"\x1bOD" } else { b"\x1b[D" }),
        K::Home => out.extend_from_slice(if app_cursor { b"\x1bOH" } else { b"\x1b[H" }),
        K::End => out.extend_from_slice(if app_cursor { b"\x1bOF" } else { b"\x1b[F" }),
        K::Delete => out.extend_from_slice(b"\x1b[3~"),
        K::Insert => out.extend_from_slice(b"\x1b[2~"),
        K::PageUp => out.extend_from_slice(b"\x1b[5~"),
        K::PageDown => out.extend_from_slice(b"\x1b[6~"),
        K::F1 => out.extend_from_slice(b"\x1bOP"),
        K::F2 => out.extend_from_slice(b"\x1bOQ"),
        K::F3 => out.extend_from_slice(b"\x1bOR"),
        K::F4 => out.extend_from_slice(b"\x1bOS"),
        K::F5 => out.extend_from_slice(b"\x1b[15~"),
        K::F6 => out.extend_from_slice(b"\x1b[17~"),
        K::F7 => out.extend_from_slice(b"\x1b[18~"),
        K::F8 => out.extend_from_slice(b"\x1b[19~"),
        K::F9 => out.extend_from_slice(b"\x1b[20~"),
        K::F10 => out.extend_from_slice(b"\x1b[21~"),
        K::F11 => out.extend_from_slice(b"\x1b[23~"),
        K::F12 => out.extend_from_slice(b"\x1b[24~"),
        _ => return None,
    }

    Some(out)
}

/// Launch the native GUI window.
pub fn run(
    specs: Vec<SessionSpec>,
    mux_addr: Option<String>,
    default_shell: Option<String>,
    profiles: Vec<Profile>,
    cfg_path: PathBuf,
    saved_layout: Option<SavedLayout>,
    workspaces: Vec<Workspace>,
    ui_state: UiState,
) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([640.0, 400.0])
            .with_title("deckterm"),
        ..Default::default()
    };
    eframe::run_native(
        "deckterm",
        options,
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            let mut app = GuiApp::new(
                rt,
                specs,
                mux_addr,
                default_shell,
                profiles,
                cfg_path,
                saved_layout,
                workspaces,
                ui_state,
            );
            configure_style(&cc.egui_ctx, app.settings.theme);
            if app.settings.auto_update {
                app.start_update_check(&cc.egui_ctx);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_is_deferred_even_when_other_keys_arrive_in_same_frame() {
        // Regression: the Tab suppression only stripped Tab when it was the
        // sole key event of the frame. Pressing Tab and Enter quickly enough
        // to land in one frame leaked Tab into egui's focus traversal, which
        // moved keyboard focus to a widget (e.g. the New Session button) that
        // Enter then activated — opening a new session instead of running the
        // completed command.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-tab-defer-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, _rx) = fake_session_with_input(7, "tab-defer");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);

        let mk_key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        };
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 640.0),
            )),
            events: vec![mk_key(egui::Key::Tab), mk_key(egui::Key::Enter)],
            ..Default::default()
        };
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        eframe::App::raw_input_hook(&mut app, &ctx, &mut raw);

        assert_eq!(app.pending_terminal_tab_events.len(), 1);
        assert!(
            !raw.events.iter().any(|e| matches!(
                e,
                egui::Event::Key {
                    key: egui::Key::Tab,
                    ..
                }
            )),
            "plain Tab must be stripped from the frame even alongside Enter"
        );
        assert!(
            raw.events.iter().any(|e| matches!(
                e,
                egui::Event::Key {
                    key: egui::Key::Enter,
                    ..
                }
            )),
            "other keys must keep their original frame handling"
        );
        std::fs::remove_file(&cfg).ok();
    }

    #[test]
    fn terminal_run_tracks_cell_grid() {
        // Regression: epaint rounds the running text cursor to whole physical
        // pixels after each glyph. If the terminal cell width is fractional
        // (Windows 125%/150% DPI scaling), a painted run drifts away from the
        // cell-aligned cursor block by ~0.3px per typed character. The shipped
        // cell width must therefore be snapped so that a laid-out run of N
        // glyphs is exactly N cells wide on the pixel grid.
        for ppp in [1.0f32, 1.25, 1.5, 2.0] {
            for size in [12.0f32, 13.0, 14.0, 15.0, 16.0] {
                let fonts = egui::epaint::Fonts::new(ppp, 8192, app_font_definitions());
                let font = egui::FontId::monospace(size);
                let raw = fonts.glyph_width(&font, 'a');
                let cell_w = snap_cell_width(raw, ppp);
                let n = 40;
                let job = egui::text::LayoutJob::simple(
                    "a".repeat(n),
                    font,
                    Color32::WHITE,
                    f32::INFINITY,
                );
                let galley = fonts.layout_job(job);
                // epaint reports the galley width as the last glyph's raw
                // (unsnapped) advance on top of the rounded grid, so allow up
                // to one physical pixel of total slack. The old fractional
                // cell width drifted ~0.3px *per character*; snapping bounds
                // the total error to <1 physical pixel regardless of N.
                let expected = n as f32 * cell_w;
                let slack = 1.0 / ppp + 0.001;
                assert!(
                    (galley.size().x - expected).abs() < slack,
                    "ppp={ppp} size={size}: run width {} != {expected} \
                     (raw advance {raw}, cell {cell_w})",
                    galley.size().x
                );
            }
        }
    }

    #[test]
    fn color_cube_and_grayscale() {
        // 16 = black cube corner, 231 = white cube corner, 232/255 gray ends.
        assert_eq!(idx_to_color(16), Color32::from_rgb(0, 0, 0));
        assert_eq!(idx_to_color(231), Color32::from_rgb(255, 255, 255));
        assert_eq!(idx_to_color(232), Color32::from_rgb(8, 8, 8));
        assert_eq!(idx_to_color(255), Color32::from_rgb(238, 238, 238));
    }

    #[test]
    fn light_theme_uses_readable_ansi_palette() {
        let dark = |i: u8| {
            LIGHT_THEME.with(|c| c.set(false));
            idx_to_color(i)
        };
        let light = |i: u8| {
            LIGHT_THEME.with(|c| c.set(true));
            idx_to_color(i)
        };
        let (r, g, b) = ANSI16_LIGHT[1];
        assert_ne!(dark(1), light(1));
        assert_eq!(light(1), Color32::from_rgb(r, g, b));
        // White/bright-white must not disappear on the near-white light bg.
        for i in [7u8, 15] {
            let c = light(i);
            assert!(
                c.r() < 180 && c.g() < 180 && c.b() < 180,
                "ansi {i} too bright"
            );
        }
        // Color cube indices are theme-independent.
        assert_eq!(dark(196), light(196));
        LIGHT_THEME.with(|c| c.set(false));
    }

    #[test]
    fn configure_style_preview_and_restore() {
        let ctx = egui::Context::default();
        configure_style(&ctx, AppTheme::Light);
        assert!(is_light_theme());
        assert_eq!(idx_to_color(1), Color32::from_rgb(185, 28, 28));
        configure_style(&ctx, AppTheme::Dark);
        assert!(!is_light_theme());
        assert_eq!(idx_to_color(1), Color32::from_rgb(197, 15, 31));
    }

    #[test]
    fn light_theme_adapts_terminal_colors_for_contrast() {
        LIGHT_THEME.with(|c| c.set(true));
        let bg = bg_color();
        let (fg, out_bg) = adapt_light_terminal_colors(Color32::WHITE, bg);
        assert!(contrast_ratio(fg, out_bg) >= 4.5);
        assert_eq!(out_bg, bg, "default background must stay untouched");

        // White on an explicit near-white background: both softened and dark.
        let (fg, bg2) = adapt_light_terminal_colors(Color32::WHITE, Color32::WHITE);
        assert!(contrast_ratio(fg, bg2) >= 4.5);
        assert!(srgb_luminance(bg2) < 0.85);

        // White text on an intentional dark strip stays white.
        let dark = Color32::from_rgb(0x10, 0x10, 0x10);
        let (fg, out_bg) = adapt_light_terminal_colors(Color32::WHITE, dark);
        assert_eq!(fg, Color32::WHITE);
        assert_eq!(out_bg, dark);

        // Light-theme UI palette keeps readable dark text on soft surfaces.
        assert!(
            srgb_luminance(bg) < 0.88,
            "light terminal bg should be soft"
        );
        assert!(contrast_ratio(text_color(), panel_bg()) >= 7.0);
        assert!(contrast_ratio(text_dim(), panel_bg()) >= 4.5);
        LIGHT_THEME.with(|c| c.set(false));
    }

    #[test]
    fn open_settings_previews_draft_font_size() {
        assert_eq!(effective_pane_font_size(15.0, false, 22.0), 15.0);
        assert_eq!(effective_pane_font_size(15.0, true, 22.0), 22.0);
        // Draft values are still clamped if set outside the slider range.
        assert_eq!(effective_pane_font_size(15.0, true, 99.0), 28.0);
        assert_eq!(effective_pane_font_size(15.0, true, 2.0), 9.0);
    }

    #[test]
    fn open_settings_uses_draft_theme_for_preview() {
        // Settings open + unsaved draft must win over the saved theme every
        // frame (the update loop calls configure_style each frame).
        assert_eq!(
            effective_ui_theme(AppTheme::Dark, true, AppTheme::Light),
            AppTheme::Light
        );
        // Cancel / close falls back to the saved theme.
        assert_eq!(
            effective_ui_theme(AppTheme::Dark, false, AppTheme::Light),
            AppTheme::Dark
        );
        assert_eq!(
            effective_ui_theme(AppTheme::Light, true, AppTheme::Dark),
            AppTheme::Dark
        );
    }

    #[test]
    fn voice_is_disabled_by_default_and_enabled_from_settings() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-voice-optin-{}.toml", std::process::id()));
        for ext in ["toml", "approvals.json", "ai.json"] {
            let _ = std::fs::remove_file(cfg.with_extension(ext));
        }
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("cmd".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        assert!(!app.settings.voice_enabled);
        assert!(!app.voice.open);
        // Ctrl+Shift+U / palette toggle stays inert while voice is disabled.
        app.apply_actions(vec![UiAction::ToggleVoice]);
        assert!(!app.voice.open);

        // Enable via Settings → Save.
        let mut draft = app.settings.clone();
        draft.voice_enabled = true;
        app.apply_settings_draft(draft).unwrap();
        app.sync_voice_enabled();
        assert!(app.voice.open);
        let saved = Config::load(&cfg).unwrap();
        assert!(saved.settings.voice_enabled);
        assert_eq!(saved.ui.voice_open, Some(true));

        // Disable again closes the panel and persists the off state.
        let mut draft = app.settings.clone();
        draft.voice_enabled = false;
        app.apply_settings_draft(draft).unwrap();
        app.sync_voice_enabled();
        assert!(!app.voice.open);
        let saved = Config::load(&cfg).unwrap();
        assert!(!saved.settings.voice_enabled);
        assert_eq!(saved.ui.voice_open, Some(false));

        // A stale ui.voice_open = true from an older build is ignored while
        // voice is disabled, and restored once it is enabled.
        let mut ui = UiState::default();
        ui.voice_open = Some(true);
        let rt1 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app_off = GuiApp::new(
            rt1,
            Vec::new(),
            None,
            Some("cmd".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            ui.clone(),
        );
        assert!(!app_off.voice.open);

        let cfg_on = cfg.with_extension("on.toml");
        let mut doc = Config::load(&cfg).unwrap_or_default();
        doc.settings.voice_enabled = true;
        doc.save(&cfg_on).unwrap();
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app_on = GuiApp::new(
            rt2,
            Vec::new(),
            None,
            Some("cmd".into()),
            Vec::new(),
            cfg_on.clone(),
            None,
            Vec::new(),
            ui,
        );
        assert!(app_on.voice.open);
        let _ = std::fs::remove_file(&cfg_on);
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn voice_panel_and_shortcuts_are_hidden_until_enabled() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-voice-render-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("cmd".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.voice.open = true;
        app.shortcuts_open = true;

        let screen = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 1200.0))),
            ..Default::default()
        };

        // egui Windows lay out on the second frame; run two frames per check.
        {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let mut actions = Vec::new();
            let _ = ctx.run(screen(), |ctx| {
                app.show_voice_panel(ctx, &mut actions);
            });
            let out = ctx.run(screen(), |ctx| {
                app.show_voice_panel(ctx, &mut actions);
            });
            assert!(!text_shapes_contain(&out.shapes, "VOICE TRANSCRIPT"));
        }
        {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let _ = ctx.run(screen(), |ctx| {
                app.show_shortcuts(ctx);
            });
            let out = ctx.run(screen(), |ctx| {
                app.show_shortcuts(ctx);
            });
            assert!(text_shapes_contain(&out.shapes, "Keyboard shortcuts"));
            assert!(!text_shapes_contain(&out.shapes, "Push-to-talk"));
        }
        // Voice rows only appear in the shortcuts reference when enabled.
        let off = shortcut_sections(false);
        assert!(off.iter().all(|(title, rows)| {
            title != &"Voice & help"
                && rows
                    .iter()
                    .all(|(keys, desc)| !keys.contains("F9") && !desc.contains("Push-to-talk"))
        }));
        let on = shortcut_sections(true);
        assert!(on.iter().any(|(title, _)| title == &"Voice & help"));
        assert!(on.iter().any(|(_, rows)| {
            rows.iter()
                .any(|(keys, desc)| *keys == "F9 (hold)" && desc.contains("Push-to-talk"))
        }));

        app.settings.voice_enabled = true;
        app.voice.open = true;
        {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let mut actions = Vec::new();
            let _ = ctx.run(screen(), |ctx| {
                app.show_voice_panel(ctx, &mut actions);
            });
            let out = ctx.run(screen(), |ctx| {
                app.show_voice_panel(ctx, &mut actions);
            });
            assert!(text_shapes_contain(&out.shapes, "VOICE TRANSCRIPT"));
        }
        {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let _ = ctx.run(screen(), |ctx| {
                app.show_shortcuts(ctx);
            });
            let out = ctx.run(screen(), |ctx| {
                app.show_shortcuts(ctx);
            });
            assert!(text_shapes_contain(&out.shapes, "Keyboard shortcuts"));
        }
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn settings_validation_preserves_font_overrides_and_cancel_reverts_preview() {
        let mut draft = AppSettings::default();
        draft.env.push(EnvVar {
            name: "1BAD".into(),
            value: "x".into(),
        });
        assert_eq!(
            validate_settings(&draft).map(|(tab, _)| tab),
            Some(SettingsTab::Terminal)
        );
        draft.env.clear();
        draft.mcp_servers.push(McpServerConfig {
            name: "srv".into(),
            transport: "http".into(),
            url: "example.com/mcp".into(),
            ..Default::default()
        });
        assert_eq!(
            validate_settings(&draft).map(|(tab, _)| tab),
            Some(SettingsTab::Mcp)
        );
        draft.mcp_servers[0].url = "https://example.com/mcp".into();
        assert!(validate_settings(&draft).is_none());
        draft.mcp_servers.push(draft.mcp_servers[0].clone());
        assert_eq!(
            validate_settings(&draft).map(|(tab, _)| tab),
            Some(SettingsTab::Mcp)
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-settings-polish.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            vec![local_spec(1, "ps"), local_spec(2, "ps2")],
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.change_active_font(2.0);
        assert_eq!(app.sessions[0].font_size, 17.0);
        let mut saved = AppSettings::default();
        saved.font_size = 20.0;
        saved.theme = AppTheme::Light;
        app.apply_settings_draft(saved).unwrap();
        assert_eq!(app.sessions[0].font_size, 17.0, "override preserved");
        assert_eq!(app.sessions[1].font_size, 20.0, "new default applied");
        let loaded = Config::load(&cfg).unwrap();
        assert_eq!(loaded.settings.font_size, 20.0);
        assert_eq!(loaded.settings.theme, AppTheme::Light);
        assert_eq!(loaded.ui.font_sizes.get("ps").copied(), Some(17.0));

        // Escape from Settings discards the draft preview and restores the
        // saved theme; the same key closes a regular tool dialog.
        app.settings.theme = AppTheme::Dark;
        app.open_settings_dialog();
        app.tools.settings_draft.theme = AppTheme::Light;
        let ctx = egui::Context::default();
        configure_style(&ctx, AppTheme::Light);
        let esc = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(esc, |ctx| app.show_tool_dialogs(ctx));
        assert!(!app.tools.settings_open);
        assert_eq!(app.tools.settings_draft.theme, AppTheme::Dark);
        assert!(!is_light_theme());
        app.tools.mcp_open = true;
        let esc = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(esc, |ctx| app.show_tool_dialogs(ctx));
        assert!(!app.tools.mcp_open);
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn ascii_terminal_rows_batch_into_style_runs() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(80).unwrap(),
            100,
        );
        parser.process(b"plain ascii terminal row for batching\r\n");
        let ctx = egui::Context::default();
        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 400.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    draw_screen(
                        ui.painter(),
                        rect,
                        parser.screen(),
                        &FontId::monospace(15.0),
                        8.0,
                        18.0,
                        true,
                    );
                });
            },
        );
        let text_shapes = output
            .shapes
            .iter()
            .filter(|cs| matches!(cs.shape, egui::Shape::Text(_)))
            .count();
        assert!(
            (1..=3).contains(&text_shapes),
            "one ASCII row should batch into few text shapes, got {text_shapes}"
        );
    }

    #[test]
    fn word_and_row_selection_bounds() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(80).unwrap(),
            100,
        );
        parser.process(b"echo hello_world /tmp/a.txt 123\r\n");
        let screen = parser.screen();
        let (a, b) = word_bounds_at(screen, 0, 7).expect("word bounds");
        assert_eq!(selection_text(screen, a, b).as_deref(), Some("hello_world"));
        let (a, b) = word_bounds_at(screen, 0, 22).expect("path bounds");
        assert_eq!(selection_text(screen, a, b).as_deref(), Some("/tmp/a.txt"));
        assert!(
            word_bounds_at(screen, 0, 4).is_none(),
            "space is not a word"
        );
        let (a, b) = row_bounds_at(screen, 0, 0).expect("row bounds");
        assert_eq!(
            selection_text(screen, a, b).as_deref(),
            Some("echo hello_world /tmp/a.txt 123")
        );
    }

    #[test]
    fn editor_validates_profile() {
        let mut ed = EditorState::new();
        assert!(ed.to_profile().is_err(), "empty name must fail");

        ed.name = "web".into();
        assert!(ed.to_profile().is_err(), "missing host must fail");

        ed.host = "10.0.0.5".into();
        ed.user = "root".into();
        ed.port = "2222".into();
        let p = ed.to_profile().unwrap();
        assert_eq!(p.name, "web");
        assert_eq!(p.host, "10.0.0.5");
        assert_eq!(p.user, "root");
        assert_eq!(p.port, 2222);
        assert!(!p.local);

        // Local profile needs no host.
        let mut local = EditorState::new();
        local.name = "shell".into();
        local.local = true;
        let p = local.to_profile().unwrap();
        assert_eq!(p.host, "local");
        assert!(p.local);
    }

    fn profile(shell: Option<&str>, local: bool) -> Profile {
        Profile {
            name: "x".into(),
            host: if local {
                "local".into()
            } else {
                "10.0.0.5".into()
            },
            user: "ubuntu".into(),
            port: 22,
            key: None,
            password: None,
            command: None,
            shell: shell.map(str::to_string),
            local,
            env: Default::default(),
            environment: None,
            start_dir: None,
        }
    }

    #[test]
    fn shell_labels_match_design_examples() {
        assert_eq!(
            shell_label(&profile(Some("powershell"), true)),
            "PowerShell"
        );
        assert_eq!(shell_label(&profile(Some("pwsh"), true)), "PowerShell 7");
        assert_eq!(
            shell_label(&profile(Some("wsl -d Ubuntu"), true)),
            "WSL · Ubuntu"
        );
        assert_eq!(shell_label(&profile(Some("wsl"), true)), "WSL");
        assert_eq!(
            shell_label(&profile(Some("C:/Program Files/Git/bin/bash.exe"), true)),
            "Git Bash"
        );
        assert_eq!(shell_label(&profile(None, true)), "Command Prompt");
        assert_eq!(
            shell_label(&profile(Some("powershell"), false)),
            "SSH · ubuntu@10.0.0.5"
        );
    }

    #[test]
    fn fuzzy_palette_matching() {
        assert!(fuzzy_match("new local session", "loc"));
        assert!(fuzzy_match("new local session", "nls"));
        assert!(!fuzzy_match("new local session", "xyz"));
    }

    #[test]
    fn palette_lists_matching_commands_and_sessions() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-gui-test-{}.toml", std::process::id()));
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            vec![profile(Some("powershell"), true)],
            cfg,
            None,
            vec![Workspace {
                name: "proj".into(),
                sessions: vec!["x".into()],
            }],
            UiState::default(),
        );
        let all = app.palette_items("");
        assert!(all.iter().any(|i| i.label == "New local session"));
        assert!(all.iter().any(|i| i.label == "Hide sidebar"));
        // Voice is disabled by default: its palette entries stay hidden.
        assert!(!all.iter().any(|i| i.label == "Hide voice panel"));
        assert!(!all.iter().any(|i| i.label == "Stop speaking"));
        app.settings.voice_enabled = true;
        let all = app.palette_items("");
        assert!(
            all.iter()
                .any(|i| i.label == "Hide voice panel" || i.label == "Show voice panel")
        );
        assert!(all.iter().any(|i| i.label == "Stop speaking"));
        assert!(all.iter().any(|i| i.label == "Split pane side-by-side"));
        assert!(all.iter().any(|i| i.label == "Split pane stacked"));
        assert!(all.iter().any(|i| i.label == "Toggle pane zoom"));
        assert!(all.iter().any(|i| i.label == "Restore workspace"));
        assert!(all.iter().any(|i| i.label == "Open command history"));
        assert!(all.iter().any(|i| i.label == "Remote tmux sessions…"));
        assert!(all.iter().any(|i| i.label == "Open workspace: proj"));
        assert!(all.iter().any(|i| i.label == "Edit workspace: proj"));
        assert!(all.iter().any(|i| i.label == "Keyboard shortcuts"));
        assert!(
            all.iter()
                .any(|i| i.label.starts_with("Open saved session:"))
        );
        let loc = app.palette_items("loc");
        assert!(loc.iter().any(|i| i.label == "New local session"));
        assert!(
            loc.iter()
                .all(|i| fuzzy_match(&i.label.to_lowercase(), "loc"))
        );
    }

    fn local_spec(id: usize, name: &str) -> SessionSpec {
        SessionSpec {
            id,
            name: name.into(),
            kind: SessionKind::Direct(Profile {
                name: name.into(),
                host: "local".into(),
                user: "test".into(),
                port: 22,
                key: None,
                password: None,
                command: None,
                shell: None,
                local: true,
                env: Default::default(),
                environment: None,
                start_dir: None,
            }),
        }
    }

    fn fake_session(id: usize, name: &str) -> GuiSession {
        let (in_tx, _in_rx) = mpsc::unbounded_channel();
        let (resize_tx, _resize_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = mpsc::unbounded_channel();
        let parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1_000,
            term::QueryResponder::new(in_tx.clone()),
        );
        GuiSession {
            id,
            name: name.into(),
            target: SessionTarget::Profile(name.into()),
            status: "running".into(),
            detail: "Local · test".into(),
            parser,
            in_tx,
            resize_tx,
            close_tx,
            closed: false,
            scroll: 0,
            profile_idx: None,
            last_output: Instant::now(),
            spoken_seen: HashSet::new(),
            voice_primed: false,
            output_text: String::new(),
            output_version: 0,
            voice_output_at: None,
            osc: OscScanner::new(),
            shell_state: ShellState::default(),
            font_size: 15.0,
            keypad_app: false,
            keypad_pending_esc: false,
            attention: AttentionDetector::new(),
            attention_scanned_version: 0,
            attention_recheck_at: None,
        }
    }

    #[test]
    fn screenshot_crop_encodes_only_the_terminal_pane() {
        let image = egui::ColorImage::new([4, 4], Color32::from_rgb(12, 34, 56));
        let rect = Rect::from_min_max(Pos2::new(1.0, 1.0), Pos2::new(3.0, 3.0));
        let (png, width, height) = crop_pane_png(&image, rect, 1.0).unwrap();
        assert_eq!((width, height), (2, 2));

        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(&pixels[..4], &[12, 34, 56, 255]);
    }

    #[test]
    fn screenshot_event_returns_the_granted_active_pane_image() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-computer-use-screenshot-{}.toml",
            std::process::id()
        ));
        for extension in ["toml", "ai.json", "approvals.json", "history.toml"] {
            let _ = std::fs::remove_file(cfg.with_extension(extension));
        }
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.sessions.push(fake_session(1, "screenshot"));
        app.rebuild_session_index();
        app.active = Some(1);
        app.layout = Some(PaneLayout::leaf(1));
        let token = app.computer_use_grants.grant("1").unwrap();
        let (reply, result) = std::sync::mpsc::channel();
        let pane = PaneGeom {
            rect: Rect::from_min_max(Pos2::new(1.0, 1.0), Pos2::new(3.0, 3.0)),
            cell_w: 1.0,
            cell_h: 1.0,
            cols: 80,
            rows: 24,
        };
        app.pending_computer_use_capture = Some(PendingComputerUseCapture {
            session_id: 1,
            token,
            reply,
            started_at: Instant::now(),
            frame: Some(ComputerUseCaptureFrame {
                pane,
                pixels_per_point: 1.0,
                scroll: 0,
                output_version: 0,
            }),
        });
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Screenshot {
            viewport_id: egui::ViewportId::ROOT,
            image: std::sync::Arc::new(egui::ColorImage::new(
                [4, 4],
                Color32::from_rgb(12, 34, 56),
            )),
        });
        let ctx = egui::Context::default();
        let _ = ctx.run(input, |ctx| app.handle_computer_use_screenshot(ctx));
        match result
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap()
        {
            computer_use::Response::Screenshot(image) => {
                assert_eq!((image.width, image.height), (2, 2));
                assert!(image.png.starts_with(b"\x89PNG\r\n\x1a\n"));
            }
            computer_use::Response::Mouse => panic!("expected screenshot response"),
        }
        assert!(app.computer_use_captures.contains_key(&1));
        assert!(app.pending_computer_use_capture.is_none());

        for extension in ["toml", "ai.json", "approvals.json", "history.toml"] {
            let _ = std::fs::remove_file(cfg.with_extension(extension));
        }
    }

    #[test]
    fn computer_use_broker_requires_grant_fresh_capture_and_sgr_mode() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-computer-use-gui-{}.toml",
            std::process::id()
        ));
        for extension in ["toml", "ai.json", "approvals.json", "history.toml"] {
            let _ = std::fs::remove_file(cfg.with_extension(extension));
        }
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let mut session = fake_session(1, "computer-use");
        session.parser.process(b"\x1b[?1002h\x1b[?1006h");
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        session.in_tx = input_tx;
        app.sessions.push(session);
        app.rebuild_session_index();
        app.active = Some(1);
        app.layout = Some(PaneLayout::leaf(1));

        fn perform(
            app: &mut GuiApp,
            token: &str,
            operation: computer_use::Operation,
        ) -> Result<computer_use::Response, String> {
            let broker = app.computer_use_broker.clone();
            let token = token.to_string();
            let worker = std::thread::spawn(move || broker.perform(&token, operation));
            let request = app
                .computer_use_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            app.handle_computer_use_request(request);
            worker.join().unwrap()
        }

        let mouse = computer_use::Operation::Mouse(computer_use::MouseAction::Click {
            button: "left".into(),
            x: 20,
            y: 10,
        });
        assert!(perform(&mut app, "not-a-grant", mouse.clone()).is_err());
        assert!(input_rx.try_recv().is_err());

        let token = app.computer_use_grants.grant("1").unwrap();
        assert!(perform(&mut app, &token, mouse.clone()).is_err());
        assert!(input_rx.try_recv().is_err());

        app.computer_use_captures.insert(
            1,
            ComputerUseCapture {
                width: 800,
                height: 480,
                rows: 24,
                cols: 80,
                scroll: 0,
                output_version: 0,
            },
        );
        assert!(matches!(
            perform(&mut app, &token, mouse.clone()).unwrap(),
            computer_use::Response::Mouse
        ));
        let mut sent = Vec::new();
        while let Ok(bytes) = input_rx.try_recv() {
            sent.extend(bytes);
        }
        assert_eq!(sent, b"\x1b[<0;3;1M\x1b[<3;3;1m");

        app.sessions[0].scroll = 1;
        app.computer_use_captures.get_mut(&1).unwrap().scroll = 1;
        assert!(perform(&mut app, &token, mouse.clone()).is_err());
        assert!(input_rx.try_recv().is_err());
        app.sessions[0].scroll = 0;
        app.computer_use_captures.get_mut(&1).unwrap().scroll = 0;

        app.sessions[0].output_version += 1;
        assert!(perform(&mut app, &token, mouse).is_err());
        assert!(input_rx.try_recv().is_err());

        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(cfg.with_extension("ai.json"));
        let _ = std::fs::remove_file(cfg.with_extension("history.toml"));
    }

    #[test]
    fn built_in_ai_uses_the_granted_broker_and_never_leaks_ungranted_context() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::time::Duration;

        fn request_body(stream: &mut TcpStream) -> serde_json::Value {
            let mut data = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut body_start = None;
            let mut body_len = 0usize;
            loop {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "provider closed before sending the full request");
                data.extend_from_slice(&chunk[..read]);
                if body_start.is_none() {
                    if let Some(header_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&data[..header_end]);
                        body_len = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        body_start = Some(header_end + 4);
                    }
                }
                if body_start.is_some_and(|start| data.len() >= start + body_len) {
                    break;
                }
            }
            let start = body_start.unwrap();
            serde_json::from_slice(&data[start..start + body_len]).unwrap()
        }

        fn send_sse(stream: &mut TcpStream, body: &str) {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let secret = "unique-secret-terminal-output";
        let server_secret = secret.to_string();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let first_body = request_body(&mut first);
            assert!(!first_body.to_string().contains(&server_secret));
            assert!(first_body.get("tools").is_none());
            send_sse(
                &mut first,
                "data: {\"choices\":[{\"delta\":{\"content\":\"No terminal data\"}}]}\n\ndata: [DONE]\n\n",
            );

            let (mut second, _) = listener.accept().unwrap();
            let second_body = request_body(&mut second);
            assert!(second_body.to_string().contains(&server_secret));
            let tools = second_body["tools"].as_array().unwrap();
            assert!(
                tools
                    .iter()
                    .any(|tool| { tool["function"]["name"] == "deckterm_computer_use_screenshot" })
            );
            assert!(
                tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "deckterm_computer_use_mouse")
            );
            send_sse(
                &mut second,
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"capture_1\",\"function\":{\"name\":\"deckterm_computer_use_screenshot\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n",
            );

            let (mut third, _) = listener.accept().unwrap();
            let third_body = request_body(&mut third);
            let image_attached = third_body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"].as_array().is_some_and(|parts| {
                            parts.iter().any(|part| {
                                part["type"] == "image_url"
                                    && part["image_url"]["url"].as_str().is_some_and(|url| {
                                        url.starts_with("data:image/png;base64,")
                                    })
                            })
                        })
                });
            assert!(
                image_attached,
                "screenshot image missing from provider request"
            );
            send_sse(
                &mut third,
                "data: {\"choices\":[{\"delta\":{\"content\":\"Inspected the terminal\"}}]}\n\ndata: [DONE]\n\n",
            );
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-computer-use-ai-{}.toml",
            std::process::id()
        ));
        for extension in [
            "toml",
            "ai.json",
            "approvals.json",
            "history.toml",
            "monitor.json",
        ] {
            let _ = std::fs::remove_file(cfg.with_extension(extension));
        }
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.settings.ai.endpoint = format!("http://{address}/v1/chat/completions");
        app.settings.ai.model = "local-test-model".into();
        app.tools.ai_include_context = true;
        app.tools.ai_include_project = false;
        let mut session = fake_session(1, "ai-test");
        session.output_text = secret.into();
        session.output_version = 1;
        app.sessions.push(session);
        app.rebuild_session_index();
        app.active = Some(1);
        app.layout = Some(PaneLayout::leaf(1));

        app.ask_ai(Some("Ask without a terminal grant"));
        let first = app.tools.ai_rx.take().unwrap();
        first.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert!(
            app.tools
                .ai_error
                .as_deref()
                .is_some_and(|error| error.contains("grant"))
        );

        let token = app.computer_use_grants.grant("1").unwrap();
        app.ask_ai(Some("Inspect the terminal"));
        let request = app
            .computer_use_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(request.token, token);
        assert!(matches!(
            request.operation,
            computer_use::Operation::Screenshot
        ));
        assert_eq!(app.authorize_computer_use(&request.token).unwrap(), 1);
        request
            .reply
            .send(Ok(computer_use::Response::Screenshot(
                computer_use::Screenshot {
                    png: vec![137, 80, 78, 71],
                    width: 2,
                    height: 2,
                },
            )))
            .unwrap();
        let second = app.tools.ai_rx.take().unwrap();
        assert_eq!(
            second
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .content,
            "Inspected the terminal"
        );
        server.join().unwrap();
        assert!(
            app.tools
                .ai_history
                .iter()
                .all(|message| !message.content.contains(secret))
        );
        let saved_history = std::fs::read_to_string(cfg.with_extension("ai.json")).unwrap();
        assert!(!saved_history.contains(secret));
        assert!(!saved_history.contains("iVBORw"));

        for extension in [
            "toml",
            "ai.json",
            "approvals.json",
            "history.toml",
            "monitor.json",
        ] {
            let _ = std::fs::remove_file(cfg.with_extension(extension));
        }
    }

    #[test]
    fn session_index_and_background_output_repaint_policy() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-perfindex.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.sessions.push(fake_session(10, "visible"));
        app.sessions.push(fake_session(20, "background"));
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(10));
        app.active = Some(10);
        assert_eq!(app.session_pos(10), Some(0));
        assert_eq!(app.session_pos(20), Some(1));
        assert!(app.is_session_visible(10));
        assert!(!app.is_session_visible(20));

        app.out_tx
            .send((20, SessionMsg::Output(b"background line\r\n".to_vec())))
            .unwrap();
        assert!(
            !app.drain_messages(),
            "background output should wait for the regular poll cadence"
        );
        assert!(app.sessions[1].output_text.contains("background line"));
        assert_eq!(app.sessions[1].output_version, 1);

        app.out_tx
            .send((
                10,
                SessionMsg::Output(b"\x1b[31mvisible\x1b[0m\r\n".to_vec()),
            ))
            .unwrap();
        assert!(app.drain_messages(), "visible output repaints immediately");
        assert!(app.sessions[0].output_text.contains("visible"));
        assert!(!app.sessions[0].output_text.contains("\x1b"));

        // Reordering and closing keep id → index lookups accurate.
        app.reorder_tab(20, -1);
        assert_eq!(app.session_pos(20), Some(0));
        assert_eq!(app.session_pos(10), Some(1));
        app.close_session(10);
        assert_eq!(app.session_pos(10), None);
        assert_eq!(app.session_pos(20), Some(0));
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn output_drain_is_budgeted_without_dropping_messages() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-drain-budget.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let session_count = MAX_OUTPUT_MESSAGES_PER_FRAME + 1;
        app.sessions = (0..session_count)
            .map(|id| fake_session(id, &format!("session-{id}")))
            .collect();
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(session_count - 1));
        app.active = Some(session_count - 1);
        for session in &app.sessions {
            app.out_tx
                .send((
                    session.id,
                    SessionMsg::Output(format!("session-{}\n", session.id).into_bytes()),
                ))
                .unwrap();
        }

        assert!(app.drain_messages());
        assert_eq!(app.sessions[session_count - 1].output_version, 0);
        while app
            .sessions
            .iter()
            .any(|session| session.output_version == 0)
        {
            app.drain_messages();
        }
        assert!(
            app.sessions
                .iter()
                .all(|session| session.output_version == 1)
        );
        for session in &app.sessions {
            assert!(
                session
                    .output_text
                    .contains(&format!("session-{}", session.id))
            );
        }

        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    #[test]
    fn search_dialog_reuses_cached_hits_until_output_changes() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-searchcache.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let mut session = fake_session(1, "s");
        session.output_text.push_str("alpha\nneedle here\n");
        session.output_version = 7;
        app.sessions.push(session);
        app.rebuild_session_index();
        app.active = Some(1);
        app.tools.search_open = true;
        app.tools.search_query = "needle".into();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.show_search_dialog(ctx);
        });
        assert_eq!(app.tools.search_cache_hits.len(), 1);
        assert_eq!(app.tools.search_cache_version, 7);
        // Same output version (and query) must reuse the cache even if the
        // backing text is temporarily different.
        app.sessions[0].output_text.clear();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.show_search_dialog(ctx);
        });
        assert_eq!(
            app.tools.search_cache_hits.len(),
            1,
            "cache should be reused"
        );
        app.sessions[0].output_version += 1;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.show_search_dialog(ctx);
        });
        assert!(
            app.tools.search_cache_hits.is_empty(),
            "version invalidates cache"
        );
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn split_focus_zoom_and_layout_persistence() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-ws-test-{}-split.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            vec![local_spec(1, "ps"), local_spec(2, "ps2")],
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        assert_eq!(app.layout.as_ref().unwrap().ids(), vec![1]);
        assert_eq!(app.active, Some(1));
        // Focusing a background tab shows it in the focused pane; the
        // original session stays alive as a background tab.
        app.focus_session(2);
        assert_eq!(app.layout.as_ref().unwrap().ids(), vec![2]);
        assert_eq!(app.sessions.len(), 2);
        app.focus_session(1);
        assert_eq!(app.layout.as_ref().unwrap().ids(), vec![1]);
        // Single pane: zoom is a no-op.
        app.toggle_zoom();
        assert!(!app.zoomed);
        // Split side-by-side: new local shell in the second pane, focused.
        app.split_focused(SplitDir::Vertical);
        let ids = app.layout.as_ref().unwrap().ids();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], 1);
        assert_ne!(ids[1], 1);
        assert_eq!(app.active, Some(ids[1]));
        assert!(!app.zoomed);
        // Zoom with multiple panes toggles.
        app.toggle_zoom();
        assert!(app.zoomed);
        app.toggle_zoom();
        assert!(!app.zoomed);
        // Saved layout persisted in config.toml.
        let loaded = Config::load(&cfg).unwrap();
        let saved = loaded.layout.expect("layout saved");
        assert_eq!(saved.targets().len(), 2);
        assert_eq!(saved.targets()[0], SessionTarget::Profile("ps".into()));
        // Closing the split pane collapses back to one leaf.
        let new_id = ids[1];
        app.close_session(new_id);
        assert_eq!(app.layout.as_ref().unwrap().ids(), vec![1]);
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn restore_saved_layout_recreates_profile_and_local_sessions() {
        let mut ps_profile = profile(Some("powershell"), true);
        ps_profile.name = "ps".into();
        let saved = SavedLayout::Split {
            dir: SplitDir::Horizontal,
            ratio: 0.5,
            a: Box::new(SavedLayout::Leaf { name: "ps".into() }),
            b: Box::new(SavedLayout::Leaf {
                name: "local7".into(),
            }),
        };
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-ws-test-{}-restore.toml",
            std::process::id()
        ));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            vec![ps_profile],
            cfg,
            Some(saved),
            Vec::new(),
            UiState::default(),
        );
        let names: Vec<String> = app.sessions.iter().map(|s| s.name.clone()).collect();
        assert_eq!(names, vec!["ps".to_string(), "local7".to_string()]);
        let ids = app.layout.as_ref().unwrap().ids();
        assert_eq!(ids.len(), 2);
        assert_eq!(app.active, Some(ids[0]));

        // Unknown leaf collapses the split to the surviving session.
        let mut ps_profile = profile(Some("powershell"), true);
        ps_profile.name = "ps".into();
        let partial = SavedLayout::Split {
            dir: SplitDir::Vertical,
            ratio: 0.5,
            a: Box::new(SavedLayout::Leaf { name: "ps".into() }),
            b: Box::new(SavedLayout::Leaf {
                name: "missing".into(),
            }),
        };
        let cfg2 = std::env::temp_dir().join(format!(
            "deckterm-ws-test-{}-partial.toml",
            std::process::id()
        ));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app2 = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            vec![ps_profile],
            cfg2,
            Some(partial),
            Vec::new(),
            UiState::default(),
        );
        assert_eq!(app2.sessions.len(), 1);
        assert_eq!(app2.layout.as_ref().unwrap().ids().len(), 1);
    }

    #[test]
    fn history_records_persists_and_opens_command_center() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-history.toml",
            std::process::id()
        ));
        let hist = cfg.with_extension("history.toml");
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(&hist);
        let mut app = GuiApp::new(
            rt,
            vec![local_spec(1, "ps")],
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.record_history("echo hello".into(), "ps");
        app.record_history("cargo test".into(), "ps");
        app.apply_actions(vec![UiAction::OpenHistory]);
        assert!(app.history_ui.open);
        assert_eq!(app.history.entries().len(), 2);
        assert_eq!(app.history.entries()[0].command, "cargo test");
        // Persisted next to config.toml as <config>.history.toml.
        let loaded = CommandHistory::load(&hist);
        assert_eq!(loaded.entries().len(), 2);
        assert_eq!(loaded.entries()[0].command, "cargo test");
        // Toggle favorite survives reload.
        app.history.toggle_favorite_at(1);
        app.history.save(&hist).unwrap();
        assert!(CommandHistory::load(&hist).entries()[1].favorite);
        // Re-running a destructive command goes to the Approval Center instead
        // of being sent straight to the terminal.
        app.submit_voice_text("rm -rf /tmp/x".into());
        assert!(app.tools.approvals_open);
        assert_eq!(app.tools.approvals.len(), 1);
        assert_eq!(
            app.tools.approvals[0].command.as_deref(),
            Some("rm -rf /tmp/x")
        );
        // Denying removes it without sending; approving sends and removes.
        let id = app.tools.approvals[0].id;
        app.tools.approvals.retain(|r| r.id != id);
        app.submit_voice_text("rm -rf /tmp/y".into());
        assert_eq!(app.tools.approvals.len(), 1);
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(&hist);
    }

    #[test]
    fn workspace_editor_opens_all_sessions_and_persists() {
        let mut ps = profile(Some("powershell"), true);
        ps.name = "ps".into();
        let mut ps2 = profile(Some("powershell"), true);
        ps2.name = "ps2".into();
        let mut cmd = profile(None, true);
        cmd.name = "cmd".into();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-wsedit.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            vec![ps, ps2, cmd],
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.apply_actions(vec![UiAction::NewWorkspace]);
        let mut ed = app.workspace_editor.take().unwrap();
        ed.name = "Stock Analysis".into();
        ed.members = vec![
            SessionTarget::Profile("ps".into()),
            SessionTarget::Profile("ps2".into()),
        ];
        app.workspace_editor = Some(ed);
        let idx = app.apply_workspace_editor().unwrap();
        assert_eq!(idx, 0);
        assert_eq!(app.workspaces[0].name, "Stock Analysis");
        assert_eq!(
            app.workspaces[0].sessions,
            vec![
                SessionTarget::Profile("ps".into()),
                SessionTarget::Profile("ps2".into())
            ]
        );
        app.workspace_editor = None;
        // Persisted to config.toml.
        let loaded = Config::load(&cfg).unwrap();
        assert_eq!(loaded.workspaces.len(), 1);
        assert_eq!(
            loaded.workspaces[0].sessions,
            vec![
                SessionTarget::Profile("ps".into()),
                SessionTarget::Profile("ps2".into())
            ]
        );
        // Opening the workspace spawns both sessions in a split layout and
        // saves the layout too.
        app.open_workspace(0);
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(app.layout.as_ref().unwrap().ids().len(), 2);
        let reloaded = Config::load(&cfg).unwrap();
        let saved = reloaded.layout.expect("workspace layout saved");
        assert_eq!(
            saved.targets(),
            vec![
                SessionTarget::Profile("ps".into()),
                SessionTarget::Profile("ps2".into())
            ]
        );
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn workspace_opens_and_restores_distinct_tmux_targets() {
        let mut prod = profile(None, false);
        prod.name = "prod".into();
        prod.host = "127.0.0.1".into();
        prod.port = 1;
        let mut staging = prod.clone();
        staging.name = "staging".into();
        let profiles = vec![prod, staging];
        let api = SessionTarget::tmux("prod", "api");
        let worker = SessionTarget::tmux("prod", "worker");
        let staging_api = SessionTarget::tmux("staging", "api");
        let targets = vec![
            api.clone(),
            api.clone(),
            worker.clone(),
            staging_api.clone(),
        ];
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-tmux-workspace.toml",
            std::process::id()
        ));
        let backup = config::backup_path_for(&cfg);
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(&backup);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            profiles.clone(),
            cfg.clone(),
            None,
            vec![Workspace {
                name: "mixed".into(),
                sessions: targets,
            }],
            UiState::default(),
        );

        app.open_workspace(0);
        assert_eq!(app.sessions.len(), 3);
        assert_eq!(
            app.sessions
                .iter()
                .map(|s| s.target.clone())
                .collect::<Vec<_>>(),
            vec![api.clone(), worker.clone(), staging_api.clone()]
        );
        assert_eq!(
            app.sessions
                .iter()
                .map(|s| s.profile_idx)
                .collect::<Vec<_>>(),
            vec![Some(0), Some(0), Some(1)]
        );
        assert_eq!(app.layout.as_ref().unwrap().ids().len(), 3);

        let saved = Config::load(&cfg).unwrap();
        assert_eq!(
            saved.ui.tabs,
            vec![api.clone(), worker.clone(), staging_api.clone()]
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let restored = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            profiles,
            cfg.clone(),
            saved.layout.clone(),
            saved.workspaces.clone(),
            saved.ui.clone(),
        );
        assert_eq!(
            restored
                .sessions
                .iter()
                .map(|s| s.target.clone())
                .collect::<Vec<_>>(),
            vec![api, worker, staging_api]
        );
        assert_eq!(restored.layout.as_ref().unwrap().ids().len(), 3);
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(backup);
    }

    #[test]
    fn tmux_workspace_members_dedupe_by_profile_and_session_pair() {
        let mut members = vec![SessionTarget::Profile("prod".into())];
        append_workspace_targets(
            &mut members,
            [
                SessionTarget::tmux("prod", "api"),
                SessionTarget::tmux("prod", "api"),
                SessionTarget::tmux("staging", "api"),
            ],
        );
        assert_eq!(
            members,
            vec![
                SessionTarget::Profile("prod".into()),
                SessionTarget::tmux("prod", "api"),
                SessionTarget::tmux("staging", "api"),
            ]
        );
    }

    #[test]
    fn selection_and_shell_presets_work() {
        // Selection text extraction (end cell inclusive; trailing trimmed).
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(24).unwrap(),
            100,
        );
        parser.process(b"hello world\r\nsecond line");
        let screen = parser.screen();
        assert_eq!(
            selection_text(
                screen,
                CellPoint { row: 0, col: 0 },
                CellPoint { row: 0, col: 4 }
            )
            .as_deref(),
            Some("hello")
        );
        assert_eq!(
            selection_text(
                screen,
                CellPoint { row: 0, col: 6 },
                CellPoint { row: 1, col: 5 }
            )
            .as_deref(),
            Some("world\nsecond")
        );
        // Same-cell selection is empty.
        assert_eq!(
            selection_text(
                screen,
                CellPoint { row: 0, col: 2 },
                CellPoint { row: 0, col: 2 }
            ),
            None
        );
        // Reverse drag order is normalized.
        assert_eq!(
            selection_text(
                screen,
                CellPoint { row: 0, col: 4 },
                CellPoint { row: 0, col: 0 }
            )
            .as_deref(),
            Some("hello")
        );

        // Shell presets: cmd, bash, custom command line.
        let mut ed = EditorState::new();
        ed.name = "sh".into();
        ed.local = true;
        assert_eq!(ed.to_profile().unwrap().shell, Some("cmd".into()));
        ed.shell_preset = "bash".into();
        assert_eq!(ed.to_profile().unwrap().shell, Some("bash".into()));
        ed.name = "bash-git".into();
        ed.shell_preset = "custom".into();
        ed.shell = "C:/Program Files/Git/bin/bash.exe".into();
        let p = ed.to_profile().unwrap();
        assert_eq!(shell_label(&p), "Git Bash");
        assert_eq!(shell_preset_key(&p.shell.clone().unwrap()), "custom");
        let back = EditorState::from_profile(0, &p);
        assert_eq!(back.shell_preset, "custom");
        assert_eq!(back.shell, "C:/Program Files/Git/bin/bash.exe");
        assert_eq!(shell_preset_key(""), "cmd");
        assert_eq!(shell_preset_key("wsl -d Ubuntu"), "wsl");
    }

    #[test]
    fn runtime_state_saved_on_exit_and_restored_on_reopen() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-ws-test-{}-runtime.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let profiles: Vec<Profile> = ["ps", "ps2", "cmd"]
            .iter()
            .map(|name| {
                let mut p = profile(Some("powershell"), true);
                p.name = (*name).to_string();
                p
            })
            .collect();
        let specs = vec![
            local_spec(1, "ps"),
            local_spec(2, "ps2"),
            local_spec(3, "cmd"),
        ];
        let mut app = GuiApp::new(
            rt,
            specs,
            None,
            None,
            profiles.clone(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        // Split, then put ps2 in the second pane; cmd and local4 stay as
        // background tabs. Zoom + panel visibility are part of the state.
        app.split_focused(SplitDir::Vertical);
        app.focus_session(2);
        app.sidebar_open = false;
        app.voice.open = false;
        app.toggle_zoom();
        assert!(app.zoomed);
        // Simulated exit save.
        app.persist_profiles().unwrap();

        let loaded = Config::load(&cfg).unwrap();
        assert_eq!(
            loaded.ui.tabs,
            vec![
                SessionTarget::Profile("ps".into()),
                SessionTarget::Profile("ps2".into()),
                SessionTarget::Profile("cmd".into()),
                SessionTarget::Profile("local4".into())
            ]
        );
        assert_eq!(
            loaded.ui.active.as_ref(),
            Some(&SessionTarget::Profile("ps2".into()))
        );
        assert!(loaded.ui.zoomed);
        assert_eq!(loaded.ui.sidebar_open, Some(false));
        assert_eq!(loaded.ui.voice_open, Some(false));
        let saved_layout = loaded.layout.clone().expect("layout saved");
        assert_eq!(
            saved_layout.targets(),
            vec![
                SessionTarget::Profile("ps".into()),
                SessionTarget::Profile("ps2".into())
            ]
        );

        // Reopen with no CLI args: everything is restored.
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app2 = GuiApp::new(
            rt2,
            Vec::new(),
            None,
            None,
            profiles,
            cfg.clone(),
            Some(saved_layout),
            Vec::new(),
            loaded.ui.clone(),
        );
        let names: Vec<String> = app2.sessions.iter().map(|s| s.name.clone()).collect();
        assert_eq!(names, vec!["ps", "ps2", "cmd", "local4"]);
        let ids = app2.layout.as_ref().unwrap().ids();
        assert_eq!(ids.len(), 2);
        let active_name = app2
            .sessions
            .iter()
            .find(|s| Some(s.id) == app2.active)
            .map(|s| s.name.clone());
        assert_eq!(active_name.as_deref(), Some("ps2"));
        assert!(app2.zoomed);
        assert!(!app2.sidebar_open);
        assert!(!app2.voice.open);
        // Restored local4 reserves the generated id range.
        assert!(app2.next_id >= 5);
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn restore_resolves_tmux_attached_tab_names() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut ec2 = profile(None, false);
        ec2.name = "ec2".into();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-ws-test-{}-tmux-restore.toml",
            std::process::id()
        ));
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            vec![ec2],
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let legacy = SessionTarget::Profile("ec2:claude".into());
        let (target, kind, idx) = app.resolve_saved_session(&legacy).expect("resolves");
        assert_eq!(target, SessionTarget::tmux("ec2", "claude"));
        assert_eq!(idx, Some(0));
        let mut colon_profile = profile(None, false);
        colon_profile.name = "aws:prod".into();
        app.profiles.push(colon_profile);
        let old_colon_name = SessionTarget::Profile("aws:prod:worker".into());
        let (colon_target, _, colon_idx) = app
            .resolve_saved_session(&old_colon_name)
            .expect("legacy tmux identity supports colons in profile names");
        assert_eq!(colon_target, SessionTarget::tmux("aws:prod", "worker"));
        assert_eq!(colon_idx, Some(1));
        match kind {
            SessionKind::Direct(p) => {
                assert_eq!(p.command.as_deref(), Some("tmux new-session -A -s claude"));
                assert_eq!(p.name, "ec2");
            }
            _ => panic!("expected direct ssh session"),
        }
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn voice_shortcuts_are_reserved_from_the_terminal() {
        let none = egui::Modifiers::NONE;
        let ctrl_shift = egui::Modifiers::CTRL | egui::Modifiers::SHIFT;
        // F9 = push-to-talk, F1 = shortcuts, Ctrl+Shift+U = voice panel.
        assert!(is_reserved_shortcut(egui::Key::F9, none));
        assert!(is_reserved_shortcut(egui::Key::F1, none));
        assert!(is_reserved_shortcut(egui::Key::U, ctrl_shift));
        // Ctrl+Shift+V is paste (delivered as Event::Paste, not a key), and
        // plain Ctrl+V is not a reserved key shortcut either.
        assert!(!is_reserved_shortcut(egui::Key::V, ctrl_shift));
        assert!(!is_reserved_shortcut(egui::Key::V, egui::Modifiers::CTRL));
        assert!(!is_reserved_shortcut(egui::Key::F9, egui::Modifiers::SHIFT));
        // Pane layout shortcuts: Ctrl+Shift+D/E/R and Alt+Enter.
        assert!(is_reserved_shortcut(egui::Key::D, ctrl_shift));
        assert!(is_reserved_shortcut(egui::Key::E, ctrl_shift));
        assert!(is_reserved_shortcut(egui::Key::R, ctrl_shift));
        assert!(is_reserved_shortcut(egui::Key::Enter, egui::Modifiers::ALT));
        // Plain Ctrl+D (EOF), Ctrl+E, Ctrl+R still go to the terminal.
        assert!(!is_reserved_shortcut(egui::Key::D, egui::Modifiers::CTRL));
        assert!(!is_reserved_shortcut(egui::Key::E, egui::Modifiers::CTRL));
        assert!(!is_reserved_shortcut(egui::Key::R, egui::Modifiers::CTRL));
    }

    #[test]
    fn encodes_control_and_special_keys() {
        let none = egui::Modifiers::NONE;
        let ctrl = egui::Modifiers::CTRL;
        // Plain letters are delivered via Event::Text.
        assert!(encode_key(egui::Key::A, none, false).is_none());
        // Ctrl+C -> 0x03.
        assert_eq!(encode_key(egui::Key::C, ctrl, false), Some(vec![0x03]));
        assert_eq!(
            encode_key(egui::Key::Backspace, none, false),
            Some(vec![0x7f])
        );
        assert_eq!(encode_key(egui::Key::Enter, none, false), Some(vec![b'\r']));
        assert_eq!(
            encode_key(egui::Key::ArrowUp, none, true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key(egui::Key::ArrowUp, none, false),
            Some(b"\x1b[A".to_vec())
        );
    }

    #[test]
    fn output_capture_shell_markers_and_font_persist() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-tools.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            vec![local_spec(1, "ps")],
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let id = app.sessions[0].id;
        app.out_tx
            .send((
                id,
                SessionMsg::Output(
                    b"\x1b]7;file://host/work%20dir\x07\x1b]133;D;7\x07Error: boom\n".to_vec(),
                ),
            ))
            .unwrap();
        app.drain_messages();
        let s = &app.sessions[0];
        assert_eq!(s.shell_state.cwd.as_deref(), Some("/work dir"));
        assert_eq!(s.shell_state.last_exit, Some(7));
        assert!(s.output_text.contains("Error: boom"));
        let hits = search::search_lines(&s.output_text, "BOOM", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        // Per-pane font override persists in [ui].font_sizes.
        app.change_active_font(2.0);
        assert_eq!(app.sessions[0].font_size, 17.0);
        app.persist_profiles().unwrap();
        let loaded = Config::load(&cfg).unwrap();
        assert_eq!(loaded.ui.font_sizes.get("ps").copied(), Some(17.0));
        assert_eq!(loaded.settings.theme, AppTheme::Dark);
        // Palette exposes every new tool + template.
        app.settings.templates.push(CommandTemplate {
            name: "build".into(),
            command: "cargo build".into(),
        });
        let labels: Vec<String> = app.palette_items("").into_iter().map(|i| i.label).collect();
        for needle in [
            "Settings…",
            "Search terminal output…",
            "Remote files (SFTP)…",
            "Port forwarding (tunnels)…",
            "Remote monitoring…",
            "Agent manager…",
            "Approval Center (0)",
            "AI assistant…",
            "MCP tools…",
            "EC2 / SSM…",
            "Template: build",
            "Increase terminal font size",
        ] {
            assert!(
                labels.iter().any(|l| l == needle),
                "palette missing {needle}: {labels:?}"
            );
        }
        // Settings + tunnels round-trip through config.toml.
        app.settings.font_size = 18.0;
        app.settings.theme = AppTheme::Light;
        app.tunnels.push(TunnelConfig {
            name: "db".into(),
            profile: "prod".into(),
            listen_host: "127.0.0.1".into(),
            listen_port: 15432,
            kind: TunnelKind::Local {
                remote_host: "127.0.0.1".into(),
                remote_port: 5432,
            },
        });
        app.persist_profiles().unwrap();
        let loaded = Config::load(&cfg).unwrap();
        assert_eq!(loaded.settings.font_size, 18.0);
        assert_eq!(loaded.settings.theme, AppTheme::Light);
        assert_eq!(loaded.tunnels.len(), 1);
        assert_eq!(loaded.tunnels[0].name, "db");
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn approval_requests_deduplicate_and_all_tools_render() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-dialogs.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            vec![local_spec(1, "ps")],
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.push_approval("Agent x", "Do you want to proceed?".into(), None);
        app.push_approval("Agent x", "Do you want to proceed?".into(), None);
        app.push_approval(
            "Voice",
            "rm -rf /tmp/a".into(),
            Some("rm -rf /tmp/a".into()),
        );
        assert_eq!(app.tools.approvals.len(), 2);
        assert_eq!(
            app.tools.approvals[1].command.as_deref(),
            Some("rm -rf /tmp/a")
        );

        // Every tool dialog renders without panicking in a headless egui frame.
        app.tools.settings_open = true;
        app.tools.settings_draft = app.settings.clone();
        app.tools.search_open = true;
        app.tools.search_query = "Error".into();
        app.tools.files_open = true;
        app.tools.files_error = Some("not connected".into());
        app.tools.tunnels_open = true;
        app.tools.monitor_open = true;
        app.tools.monitor_metrics = Some(Metrics::default());
        app.tools.ec2_open = true;
        app.tools.ec2_error = Some("no aws cli".into());
        app.tools.sso_open = true;
        app.tools.sso_device = Some(aws_sso::DeviceAuth {
            client_id: "cid".into(),
            client_secret: "csec".into(),
            device_code: "dev".into(),
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://device.example/".into(),
            verification_uri_complete: None,
            interval_secs: 5,
            expires_at: u64::MAX,
            region: "ap-southeast-1".into(),
            start_url: "https://example.awsapps.com/start".into(),
        });
        app.tools.agents_open = true;
        app.tools.agent_error = Some("no ssh profile".into());
        app.tools.approvals_open = true;
        app.tools.ai_open = true;
        app.tools.ai_answer = Some("answer".into());
        app.tools.mcp_open = true;
        app.tools.mcp_output = "tool result".into();
        // Every Settings tab renders without panicking and the active tab is
        // remembered across frames.
        assert_eq!(SettingsTab::default(), SettingsTab::Appearance);
        for tab in SettingsTab::ALL {
            app.tools.settings_tab = tab;
            let tab_ctx = egui::Context::default();
            let _ = tab_ctx.run(egui::RawInput::default(), |ctx| {
                app.show_settings_dialog(ctx);
            });
            assert_eq!(app.tools.settings_tab, tab);
        }
        app.tools.settings_tab = SettingsTab::Appearance;
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.show_tool_dialogs(ctx);
        });
        let _ = std::fs::remove_file(&cfg);
    }
    #[test]
    fn approvals_persist_across_restart_and_history_is_kept() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-gui-approval-{}.toml", std::process::id()));
        for ext in ["toml", "approvals.json", "ai.json"] {
            let p = cfg.with_extension(ext);
            let _ = std::fs::remove_file(p);
        }
        unsafe {
            std::env::set_var("DECKTERM_MUX_TOKEN", "none");
        }
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("cmd".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.push_approval(
            "Voice",
            "run rm -rf /tmp/x".into(),
            Some("rm -rf /tmp/x".into()),
        );
        assert_eq!(app.tools.approvals.len(), 1);
        let id = app.tools.approvals[0].id;
        // Deny should resolve and record history.
        app.resolve_approval(id, false);
        assert!(app.tools.approvals.is_empty());
        assert_eq!(app.tools.approvals_history.len(), 1);
        assert!(!app.tools.approvals_history[0].approved);

        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app2 = GuiApp::new(
            rt2,
            Vec::new(),
            None,
            Some("cmd".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        assert_eq!(app2.tools.approvals_history.len(), 1);
        assert!(app2.tools.approvals.is_empty());
        for ext in ["toml", "approvals.json", "ai.json"] {
            let _ = std::fs::remove_file(cfg.with_extension(ext));
        }
    }

    #[test]
    fn export_log_search_jump_and_light_palette() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-gui-export-{}.toml", std::process::id()));
        for ext in ["toml", "approvals.json", "ai.json"] {
            let _ = std::fs::remove_file(cfg.with_extension(ext));
        }
        let export_dir =
            std::env::temp_dir().join(format!("deckterm-export-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&export_dir);
        std::fs::create_dir_all(&export_dir).unwrap();
        unsafe {
            std::env::set_var("DECKTERM_MUX_TOKEN", "none");
            std::env::set_var("DECKTERM_EXPORT_DIR", &export_dir);
        }
        let mut app = GuiApp::new(
            rt,
            vec![local_spec(1, "ps")],
            None,
            Some("cmd".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let id = app.sessions[0].id;
        let mut payload = String::new();
        for i in 0..80 {
            payload.push_str(&format!("line {i} mark{i}\r\n"));
        }
        app.out_tx
            .send((id, SessionMsg::Output(payload.into_bytes())))
            .unwrap();
        app.drain_messages();
        app.apply_actions(vec![UiAction::ExportSessionLog]);
        let files: Vec<_> = std::fs::read_dir(&export_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(files.len(), 1, "one exported log expected");
        let text = std::fs::read_to_string(files[0].path()).unwrap();
        assert!(
            text.contains("line 0") && text.contains("line 79"),
            "export content"
        );
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|(m, _)| m.contains("exported"))
        );

        // Search jump scrolls the terminal into scrollback.
        app.sessions[0].output_text.clear();
        for i in 0..100 {
            app.sessions[0]
                .output_text
                .push_str(&format!("row {i} needle\n"));
        }
        app.jump_to_output_line(10);
        assert!(
            app.sessions[0].scroll > 0,
            "scroll should move into scrollback"
        );
        assert!(app.sessions[0].parser.screen().scrollback() > 0);

        // Light theme changes custom-painted palette too.
        LIGHT_THEME.with(|c| c.set(false));
        let dark_bg = app_bg();
        LIGHT_THEME.with(|c| c.set(true));
        let light_bg = app_bg();
        LIGHT_THEME.with(|c| c.set(false));
        assert_ne!(dark_bg, light_bg);
        assert!(light_bg.r() > 200);

        let _ = std::fs::remove_dir_all(&export_dir);
        unsafe {
            std::env::remove_var("DECKTERM_EXPORT_DIR");
        }
        for ext in ["toml", "approvals.json", "ai.json"] {
            let _ = std::fs::remove_file(cfg.with_extension(ext));
        }
    }

    #[test]
    fn layout_presets_have_expected_panes_and_order() {
        let ids: Vec<usize> = (10..20).collect();
        for preset in LayoutPreset::ALL {
            let layout = preset.build(&ids[..preset.panes()]);
            assert_eq!(layout.ids(), ids[..preset.panes()], "{}", preset.label());
        }
    }

    #[test]
    fn copying_or_cutting_selection_clears_highlight_without_signaling_child() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-copy-selection.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (mut session, mut rx) = fake_session_with_input(1, "ps");
        session.parser.process(b"hello world");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(1));
        app.active = Some(1);
        let ctx = egui::Context::default();

        for event in [egui::Event::Copy, egui::Event::Cut] {
            app.selection = Some(Selection {
                session: 1,
                anchor: CellPoint { row: 0, col: 0 },
                head: CellPoint { row: 0, col: 4 },
            });
            let _ = ctx.run(
                egui::RawInput {
                    events: vec![event],
                    ..Default::default()
                },
                |ctx| app.handle_input(ctx),
            );
            assert!(
                app.selection.is_none(),
                "copy should clear the terminal highlight"
            );
            assert!(
                rx.try_recv().is_err(),
                "copy must not send an interrupt to the shell"
            );
        }

        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Copy],
                ..Default::default()
            },
            |ctx| app.handle_input(ctx),
        );
        assert_eq!(rx.try_recv().unwrap(), [0x03]);

        for ext in ["toml", "history.toml"] {
            let _ = std::fs::remove_file(config::state_path(&cfg, ext));
        }
    }

    #[test]
    fn vietnamese_ime_commit_reaches_terminal_and_history() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-gui-test-{}-ime.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            vec![local_spec(1, "ps")],
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        // Let the initial pending UI state settle, then feed an IME commit
        // (as delivered by egui-winit on Windows for Telex/VNI input) followed
        // by Enter. The composed text must be tracked as the typed command.
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| app.handle_input(ctx));
        let input = egui::RawInput {
            events: vec![
                egui::Event::Ime(egui::ImeEvent::Commit("xin chào".into())),
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.handle_input(ctx));
        assert!(
            app.history
                .entries()
                .iter()
                .any(|e| e.command == "xin chào"),
            "IME composed command should be recorded: {:?}",
            app.history.entries()
        );
        for ext in ["toml", "history.toml"] {
            let _ = std::fs::remove_file(config::state_path(&cfg, ext));
        }
    }

    #[test]
    fn smart_attention_handles_prompts_strong_events_focus_and_snooze() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-attention.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.settings.attention.debounce_ms = 50;
        app.settings.attention.quiet_ms = 100;
        let settle = || std::thread::sleep(Duration::from_millis(160));
        let id = 7;
        app.sessions.push(fake_session(id, "agent"));
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(id));
        app.active = Some(id);

        // Startup banner + prompt: never flagged, no user command yet.
        app.out_tx
            .send((
                id,
                SessionMsg::Output(b"PowerShell banner\r\nPS C:\\>".to_vec()),
            ))
            .unwrap();
        app.drain_messages();
        settle();
        assert!(!app.update_attention());
        assert!(!app.sessions[0].needs_attention());

        // Finishing a command in the focused terminal must NOT raise a badge.
        app.sessions[0].attention.on_user_input(Instant::now());
        app.out_tx
            .send((id, SessionMsg::Output(b"\r\ndone\r\nPS C:\\>".to_vec())))
            .unwrap();
        app.drain_messages();
        settle();
        assert!(!app.update_attention());
        assert!(!app.sessions[0].needs_attention());
        assert_eq!(app.sessions[0].attention_kind(), AttentionKind::None);

        // A background session: startup prompt ignored as well.
        let bg_id = 8;
        app.sessions.push(fake_session(bg_id, "agent-bg"));
        app.rebuild_session_index();
        app.out_tx
            .send((
                bg_id,
                SessionMsg::Output(b"PowerShell banner\r\nPS C:\\>".to_vec()),
            ))
            .unwrap();
        app.drain_messages();
        settle();
        assert!(!app.update_attention());
        assert!(!app.sessions[1].needs_attention());

        // Strong OSC 133 exit in a background session badges immediately.
        app.sessions[1].attention.on_user_input(Instant::now());
        app.out_tx
            .send((
                bg_id,
                SessionMsg::Output(b"working...\r\n\x1b]133;D;0\x07".to_vec()),
            ))
            .unwrap();
        app.drain_messages();
        assert!(app.sessions[1].needs_attention());
        assert_eq!(app.sessions[1].attention_kind(), AttentionKind::Finished);
        app.apply_actions(vec![UiAction::ClearAttention(bg_id)]);
        assert!(!app.sessions[1].needs_attention());

        // Prompt fallback in a background session badges after the quiet
        // window, and focusing the tab clears it.
        app.sessions[1].attention.on_user_input(Instant::now());
        app.out_tx
            .send((
                bg_id,
                SessionMsg::Output(b"echo hi\r\nhi\r\nPS C:\\>".to_vec()),
            ))
            .unwrap();
        app.drain_messages();
        settle();
        assert!(app.update_attention());
        assert_eq!(app.sessions[1].attention_kind(), AttentionKind::Finished);
        app.apply_actions(vec![UiAction::FocusTab(bg_id)]);
        assert!(!app.sessions[1].needs_attention());
        assert_eq!(app.active, Some(bg_id));
        app.apply_actions(vec![UiAction::FocusTab(id)]);

        // Approval prompt in the background is classified as Needs input, not
        // just Finished.
        app.sessions[1].attention.on_user_input(Instant::now());
        app.out_tx
            .send((
                bg_id,
                SessionMsg::Output(b"Deploying...\r\nDo you want to proceed? [y/N]".to_vec()),
            ))
            .unwrap();
        app.drain_messages();
        settle();
        assert!(app.update_attention());
        assert_eq!(app.sessions[1].attention_kind(), AttentionKind::InputNeeded);
        assert!(app.sessions[1].attention.reason().contains("proceed"));
        app.apply_actions(vec![UiAction::ClearAttention(bg_id)]);

        // Snooze suppresses notifications until the next user input.
        app.sessions[1].attention.on_user_input(Instant::now());
        app.out_tx
            .send((
                bg_id,
                SessionMsg::Output(b"Do you want to proceed? [y/N]".to_vec()),
            ))
            .unwrap();
        app.drain_messages();
        settle();
        assert!(app.update_attention());
        app.apply_actions(vec![UiAction::SnoozeAttention(bg_id)]);
        assert!(!app.sessions[1].needs_attention());
        assert!(app.sessions[1].attention.snoozed());
        app.out_tx
            .send((
                bg_id,
                SessionMsg::Output(b"more output\r\nDo you want to proceed? [y/N]".to_vec()),
            ))
            .unwrap();
        app.drain_messages();
        settle();
        assert!(!app.update_attention());
        assert!(!app.sessions[1].needs_attention());
        // New input clears snooze and a new completion can badge again.
        app.sessions[1].attention.on_user_input(Instant::now());
        app.out_tx
            .send((bg_id, SessionMsg::Output(b"\x1b]133;D;0\x07".to_vec())))
            .unwrap();
        app.drain_messages();
        assert!(app.sessions[1].needs_attention());
        app.apply_actions(vec![UiAction::ClearAttention(bg_id)]);

        // A closed background terminal raises attention and remains Exited.
        app.out_tx.send((bg_id, SessionMsg::Closed)).unwrap();
        app.drain_messages();
        assert!(app.sessions[1].closed);
        assert!(app.sessions[1].needs_attention());
        app.apply_actions(vec![UiAction::ClearAttention(bg_id)]);
        assert!(!app.sessions[1].needs_attention());
        assert!(app.sessions[1].closed);

        // Background errors surface as Error attention.
        app.out_tx
            .send((
                bg_id,
                SessionMsg::Status("error: connection refused".into()),
            ))
            .unwrap();
        app.drain_messages();
        assert_eq!(app.sessions[1].attention_kind(), AttentionKind::Error);
        app.apply_actions(vec![UiAction::ClearAttention(bg_id)]);

        // An error in the focused terminal must not badge.
        app.out_tx
            .send((id, SessionMsg::Status("error: local".into())))
            .unwrap();
        app.drain_messages();
        assert!(!app.sessions[0].needs_attention());

        for ext in ["toml", "history.toml"] {
            let _ = std::fs::remove_file(config::state_path(&cfg, ext));
        }
    }

    #[test]
    fn ai_tool_approval_decision_reaches_worker() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-toolapproval.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            vec![local_spec(1, "ps")],
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let id = app.push_approval(
            "AI / MCP tool",
            "AI wants to call MCP tool `echo`".into(),
            None,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        app.tools
            .pending_tool_actions
            .insert(id, PendingToolAction::AiTool(tx));
        app.resolve_approval(id, true);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Ok(true));
        assert!(app.tools.approvals.is_empty());
        assert_eq!(app.tools.approvals_history.last().unwrap().approved, true);
        for ext in ["toml", "approvals.json", "history.toml"] {
            let _ = std::fs::remove_file(config::state_path(&cfg, ext));
        }
    }

    #[test]
    fn groups_sessions_by_environment_user_defined_labels() {
        let mut a = profile(None, true);
        a.name = "prod-web".into();
        a.environment = Some("PROD".into());
        let mut b = profile(None, true);
        b.name = "sit-api".into();
        b.environment = Some("  SIT ".into());
        let mut c = profile(None, true);
        c.name = "scratch".into();
        let mut d = profile(None, true);
        d.name = "uat-api".into();
        d.environment = Some("UAT".into());
        let mut e = profile(None, true);
        e.name = "prod-db".into();
        e.environment = Some("PROD".into());
        let mut f = profile(None, true);
        f.name = "edge".into();
        f.environment = Some("Edge-Lab".into());
        let ps = vec![a, b, c, d, e, f];
        let groups = group_profiles_by_environment(&ps, |_| true);
        let names: Vec<Option<&str>> = groups.iter().map(|g| g.name.as_deref()).collect();
        assert_eq!(
            names,
            vec![
                Some("PROD"),
                Some("SIT"),
                Some("UAT"),
                Some("Edge-Lab"),
                None
            ]
        );
        assert_eq!(groups[0].indices, vec![0, 4]);
        assert_eq!(groups[4].indices, vec![2]);
        // Filtering drops empty groups and keeps only matching sessions.
        let filtered = group_profiles_by_environment(&ps, |p| p.name.contains("api"));
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name.as_deref(), Some("SIT"));
        assert_eq!(filtered[0].indices, vec![1]);
        // Well-known labels get intuitive colours; custom labels are stable.
        assert_eq!(env_color("PROD"), red_color());
        assert_eq!(env_color("UAT"), orange_color());
        assert_eq!(env_color("SIT"), env_color("SIT"));
        assert_eq!(env_color("Edge-Lab"), env_color("Edge-Lab"));
        assert_ne!(env_key(Some("PROD")), env_key(None));
    }

    #[test]
    fn duplicate_profile_editor_copies_settings_and_uses_unique_name() {
        let mut original = profile(Some("bash"), false);
        original.name = "prod".into();
        original.user = "deploy".into();
        original.port = 2222;
        original.key = Some(PathBuf::from("/keys/prod.pem"));
        original.password = Some("secret".into());
        original.command = Some("tmux".into());
        original.env.insert("APP_ENV".into(), "production".into());
        original.environment = Some("PROD".into());
        original.start_dir = Some("/srv/app".into());

        let mut profiles = vec![original.clone()];
        for name in ["prod (copy)", "prod (copy 2)"] {
            let mut occupied = profile(None, false);
            occupied.name = name.into();
            profiles.push(occupied);
        }

        let editor = EditorState::duplicate_from_profile(&original, &profiles);
        assert_eq!(editor.idx, None);
        assert_eq!(editor.name, "prod (copy 3)");
        let duplicate = editor.to_profile().unwrap();
        assert_eq!(duplicate.host, original.host);
        assert_eq!(duplicate.user, original.user);
        assert_eq!(duplicate.port, original.port);
        assert_eq!(duplicate.key, original.key);
        assert_eq!(duplicate.password, original.password);
        assert_eq!(duplicate.command, original.command);
        assert_eq!(duplicate.shell, original.shell);
        assert_eq!(duplicate.env, original.env);
        assert_eq!(duplicate.environment, original.environment);
        assert_eq!(duplicate.start_dir, original.start_dir);
    }

    #[test]
    fn editor_roundtrips_environment_and_start_dir() {
        let mut ed = EditorState::new();
        ed.name = "web".into();
        ed.host = "h".into();
        ed.environment = "  UAT ".into();
        ed.start_dir = " /srv/app ".into();
        let p = ed.to_profile().unwrap();
        assert_eq!(p.environment.as_deref(), Some("UAT"));
        assert_eq!(p.start_dir.as_deref(), Some("/srv/app"));
        let back = EditorState::from_profile(0, &p);
        assert_eq!(back.environment, "UAT");
        assert_eq!(back.start_dir, "/srv/app");
        ed.environment = "   ".into();
        ed.start_dir = String::new();
        let p = ed.to_profile().unwrap();
        assert!(p.environment.is_none());
        assert!(p.start_dir.is_none());

        // known_environments lists distinct labels in first-seen order.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-envs.toml",
            std::process::id()
        ));
        let mut a = profile(None, true);
        a.environment = Some("PROD".into());
        let mut b = profile(None, true);
        b.environment = Some("prod".into());
        let mut c = profile(None, true);
        c.environment = Some("SIT".into());
        let app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            vec![a, b, c],
            cfg,
            None,
            Vec::new(),
            UiState::default(),
        );
        assert_eq!(app.known_environments(), vec!["PROD", "SIT"]);
    }

    fn fake_session_with_input(
        id: usize,
        name: &str,
    ) -> (GuiSession, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (resize_tx, _resize_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = mpsc::unbounded_channel();
        let parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            1_000,
            term::QueryResponder::new(in_tx.clone()),
        );
        let session = GuiSession {
            id,
            name: name.into(),
            target: SessionTarget::Profile(name.into()),
            status: "running".into(),
            detail: "Local · test".into(),
            parser,
            in_tx,
            resize_tx,
            close_tx,
            closed: false,
            scroll: 0,
            profile_idx: None,
            last_output: Instant::now(),
            spoken_seen: HashSet::new(),
            voice_primed: false,
            output_text: String::new(),
            output_version: 0,
            voice_output_at: None,
            osc: OscScanner::new(),
            shell_state: ShellState::default(),
            font_size: 15.0,
            keypad_app: false,
            keypad_pending_esc: false,
            attention: AttentionDetector::new(),
            attention_scanned_version: 0,
            attention_recheck_at: None,
        };
        (session, in_rx)
    }

    #[test]
    fn gui_forwards_mouse_click_and_drag_to_sgr_session() {
        fn frame(app: &mut GuiApp, ctx: &egui::Context, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let _ = ctx.run(input, |ctx| {
                app.handle_shortcuts(ctx);
                app.handle_terminal_mouse(ctx);
                app.handle_input(ctx);
                app.show_tabs(ctx, &mut actions);
                app.show_status(ctx);
                app.show_sidebar(ctx, &mut actions);
                app.show_voice_panel(ctx, &mut actions);
                app.apply_actions(std::mem::take(&mut actions));
                app.pane_geoms.clear();
                let mut central_actions = Vec::new();
                app.show_terminal(ctx, &mut central_actions);
                app.apply_actions(central_actions);
            });
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-mouse-forward.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (mut session, mut rx) = fake_session_with_input(7, "mouse-app");
        session.parser.process(b"\x1b[?1002;1006h");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        let ctx = egui::Context::default();

        frame(&mut app, &ctx, Vec::new());
        let pane = app.pane_geoms[&7];
        let down = Pos2::new(
            pane.rect.left() + pane.cell_w * 2.5,
            pane.rect.top() + pane.cell_h * 3.5,
        );
        frame(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(down),
                egui::Event::PointerButton {
                    pos: down,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[<0;3;4M");
        let drag_pane = app.pane_geoms[&7];
        let drag = Pos2::new(
            drag_pane.rect.left() + drag_pane.cell_w * 4.5,
            drag_pane.rect.top() + drag_pane.cell_h * 4.5,
        );
        frame(&mut app, &ctx, vec![egui::Event::PointerMoved(drag)]);
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[<32;5;5M");
        frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos: drag,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[<3;5;5m");
        assert!(app.selection.is_none());

        let (mut local, mut local_rx) = fake_session_with_input(8, "plain-terminal");
        local.parser.process(b"hello world\r\n");
        app.sessions = vec![local];
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(8));
        app.active = Some(8);
        frame(&mut app, &ctx, Vec::new());
        let plain_pane = app.pane_geoms[&8];
        let plain_start = Pos2::new(
            plain_pane.rect.left() + plain_pane.cell_w * 0.5,
            plain_pane.rect.top() + plain_pane.cell_h * 0.5,
        );
        let plain_end = Pos2::new(
            plain_pane.rect.left() + plain_pane.cell_w * 3.5,
            plain_start.y,
        );
        frame(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(plain_start),
                egui::Event::PointerButton {
                    pos: plain_start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        frame(&mut app, &ctx, vec![egui::Event::PointerMoved(plain_end)]);
        frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos: plain_end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(app.selection_text().as_deref(), Some("hel"));
        assert!(local_rx.try_recv().is_err());

        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    #[test]
    fn dropped_file_pastes_path_without_enter() {
        fn frame(app: &mut GuiApp, ctx: &egui::Context, mut input: egui::RawInput) {
            input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0)));
            eframe::App::raw_input_hook(app, ctx, &mut input);
            let mut actions = Vec::new();
            let _ = ctx.run(input, |ctx| {
                app.handle_shortcuts(ctx);
                app.handle_terminal_mouse(ctx);
                app.handle_input(ctx);
                app.show_tabs(ctx, &mut actions);
                app.show_status(ctx);
                app.show_sidebar(ctx, &mut actions);
                app.show_voice_panel(ctx, &mut actions);
                app.apply_actions(std::mem::take(&mut actions));
                app.pane_geoms.clear();
                let mut central_actions = Vec::new();
                app.show_terminal(ctx, &mut central_actions);
                app.apply_actions(central_actions);
            });
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-file-drop.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (mut session, mut rx) = fake_session_with_input(7, "agent");
        session.parser.process(b"\x1b[?2004h");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        let ctx = egui::Context::default();
        frame(&mut app, &ctx, egui::RawInput::default());
        let pos = app.pane_geoms[&7].rect.center();

        frame(
            &mut app,
            &ctx,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(pos)],
                dropped_files: vec![egui::DroppedFile {
                    path: Some(std::path::PathBuf::from("/tmp/agent input.txt")),
                    name: "agent input.txt".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );

        assert_eq!(
            rx.try_recv().unwrap(),
            b"\x1b[200~/tmp/agent input.txt\x1b[201~"
        );
        assert!(rx.try_recv().is_err(), "file drop must not submit Enter");
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    #[test]
    fn mouse_wheel_is_forwarded_to_sgr_mouse_programs() {
        let (mut session, mut input_rx) = fake_session_with_input(1, "tmux");
        session.parser.process(b"\x1b[?1000;1006h");
        assert_ne!(
            session.parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::None
        );
        assert_eq!(
            session.parser.screen().mouse_protocol_encoding(),
            vt100::MouseProtocolEncoding::Sgr
        );

        let pane = PaneGeom {
            rect: Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(800.0, 480.0)),
            cell_w: 10.0,
            cell_h: 20.0,
            cols: 80,
            rows: 24,
        };
        let cell = pane.cell_at(Pos2::new(85.0, 109.0));
        assert_eq!(cell, CellPoint { row: 4, col: 7 });
        handle_mouse_wheel(&mut session, 1.0, cell);
        assert_eq!(input_rx.try_recv().unwrap(), b"\x1b[<64;8;5M");
        handle_mouse_wheel(&mut session, -1.0, cell);
        assert_eq!(input_rx.try_recv().unwrap(), b"\x1b[<65;8;5M");
        assert_eq!(session.scroll, 0);

        let (mut local, mut local_rx) = fake_session_with_input(2, "local");
        for _ in 0..32 {
            local.parser.process(b"line\r\n");
        }
        assert!(local.parser.screen().scrollback_len() > 0);
        handle_mouse_wheel(&mut local, 1.0, cell);
        assert_eq!(local.scroll, 3);
        assert!(local_rx.try_recv().is_err());
    }

    fn key_event(key: egui::Key) -> egui::RawInput {
        egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn enter_on_focused_new_tab_button_does_not_open_a_tab() {
        let ctx = egui::Context::default();
        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0));
        let mut button_rect = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = draw_new_tab_button(ui);
                    button_rect = Some(response.rect);
                    response.request_focus();
                });
            },
        );
        assert!(button_rect.is_some());

        let mut opens_tab = false;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![
                    egui::Event::Text("echo ready".into()),
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    opens_tab = new_tab_requested(&draw_new_tab_button(ui));
                });
            },
        );
        assert!(
            !opens_tab,
            "terminal Enter must not activate the New tab control"
        );
    }

    #[test]
    fn mouse_click_still_activates_new_tab_button() {
        let ctx = egui::Context::default();
        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0));
        let mut button_rect = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    button_rect = Some(draw_new_tab_button(ui).rect);
                });
            },
        );
        let pos = button_rect.expect("New button rendered").center();
        let mut opens_tab = false;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    opens_tab |= new_tab_requested(&draw_new_tab_button(ui));
                });
            },
        );
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    opens_tab |= new_tab_requested(&draw_new_tab_button(ui));
                });
            },
        );
        assert!(
            opens_tab,
            "pointer click must still activate the New tab control"
        );
    }

    #[test]
    fn ctrl_shift_n_still_opens_a_new_local_tab() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-new-tab-shortcut.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let ctx = egui::Context::default();
        let modifiers = egui::Modifiers::CTRL | egui::Modifiers::SHIFT;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                modifiers,
                events: vec![egui::Event::Key {
                    key: egui::Key::N,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            },
            |_| {},
        );
        app.handle_shortcuts(&ctx);
        assert_eq!(app.sessions.len(), 1);
        assert!(app.sessions[0].name.starts_with("local"));
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    #[test]
    fn tab_then_enter_keeps_an_agent_command_in_the_active_session() {
        fn frame(app: &mut GuiApp, ctx: &egui::Context, mut input: egui::RawInput) {
            input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0)));
            eframe::App::raw_input_hook(app, ctx, &mut input);
            let mut actions = Vec::new();
            let _ = ctx.run(input, |ctx| {
                app.handle_shortcuts(ctx);
                app.handle_input(ctx);
                app.show_tabs(ctx, &mut actions);
                app.show_status(ctx);
                app.show_sidebar(ctx, &mut actions);
                app.show_voice_panel(ctx, &mut actions);
                app.apply_actions(std::mem::take(&mut actions));
                app.pane_geoms.clear();
                let mut central_actions = Vec::new();
                app.show_terminal(ctx, &mut central_actions);
                app.apply_actions(central_actions);
            });
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-tab-enter-session.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            vec![profile(Some("pwsh"), true)],
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, mut rx) = fake_session_with_input(7, "agent");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.record_history("git status".into(), "agent");
        app.typing.type_text("git st");
        let ctx = egui::Context::default();

        frame(&mut app, &ctx, egui::RawInput::default());
        let mut tab_input = key_event(egui::Key::Tab);
        tab_input
            .events
            .push(egui::Event::PointerMoved(Pos2::new(20.0, 20.0)));
        frame(&mut app, &ctx, tab_input);
        assert!(ctx.memory(|m| m.focused().is_none()));
        frame(&mut app, &ctx, key_event(egui::Key::Enter));

        assert_eq!(
            app.sessions.len(),
            1,
            "Tab then Enter must not spawn a session"
        );
        assert_eq!(app.active, Some(7));
        assert_eq!(rx.try_recv().unwrap(), b"atus");
        assert_eq!(rx.try_recv().unwrap(), b"\r");
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    #[test]
    fn shift_enter_inserts_line_and_plain_enter_submits_in_active_session() {
        fn frame(app: &mut GuiApp, ctx: &egui::Context, mut input: egui::RawInput) {
            input.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0)));
            eframe::App::raw_input_hook(app, ctx, &mut input);
            let mut actions = Vec::new();
            let _ = ctx.run(input, |ctx| {
                app.handle_shortcuts(ctx);
                app.handle_input(ctx);
                app.show_tabs(ctx, &mut actions);
                app.show_status(ctx);
                app.show_sidebar(ctx, &mut actions);
                app.show_voice_panel(ctx, &mut actions);
                app.apply_actions(std::mem::take(&mut actions));
                app.pane_geoms.clear();
                let mut central_actions = Vec::new();
                app.show_terminal(ctx, &mut central_actions);
                app.apply_actions(central_actions);
            });
        }

        let shift_enter = egui::RawInput {
            modifiers: egui::Modifiers::SHIFT,
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::SHIFT,
            }],
            ..Default::default()
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-shift-enter.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, mut rx) = fake_session_with_input(7, "agent");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.typing.type_text("prompt line one");
        let ctx = egui::Context::default();

        frame(&mut app, &ctx, egui::RawInput::default());
        frame(&mut app, &ctx, shift_enter);
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[13;2u");
        assert!(app.history.entries().is_empty());
        frame(&mut app, &ctx, key_event(egui::Key::Enter));
        assert_eq!(rx.try_recv().unwrap(), b"\r");
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.active, Some(7));

        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    #[test]
    fn inline_suggestion_accepts_with_tab_english_and_vietnamese() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-suggest.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, mut rx) = fake_session_with_input(7, "ps");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);

        // Older command from the active session; newer one from another one.
        app.record_history("git status".into(), "ps");
        app.record_history("git commit -m test".into(), "other");
        app.record_history("xin chào bạn".into(), "ps");
        app.record_history("ls -la".into(), "ps");

        // "git st" prefers the active session's command even though another
        // session ran a newer "git …" command.
        app.typing.type_text("git st");
        assert_eq!(app.active_suggestion().as_deref(), Some("atus"));

        // Tab fills the suggestion through the real input pipeline.
        let ctx = egui::Context::default();
        let _ = ctx.run(key_event(egui::Key::Tab), |_| {});
        app.handle_input(&ctx);
        assert_eq!(app.typing.trusted_prefix(), Some("git status"));
        assert_eq!(rx.try_recv().unwrap(), b"atus");

        // Enter records the completed command for this session.
        let _ = ctx.run(key_event(egui::Key::Enter), |_| {});
        app.handle_input(&ctx);
        assert_eq!(rx.try_recv().unwrap(), b"\r");
        assert_eq!(app.history.entries()[0].command, "git status");
        assert_eq!(app.history.entries()[0].session, "ps");

        // Vietnamese suggestion with diacritics via Event::Text + Tab.
        let text_input = egui::RawInput {
            events: vec![egui::Event::Text("xin ch".into())],
            ..Default::default()
        };
        let _ = ctx.run(text_input, |_| {});
        app.handle_input(&ctx);
        assert_eq!(rx.try_recv().unwrap(), "xin ch".as_bytes());
        assert_eq!(app.active_suggestion().as_deref(), Some("ào bạn"));
        let _ = ctx.run(key_event(egui::Key::Tab), |_| {});
        app.handle_input(&ctx);
        assert_eq!(rx.try_recv().unwrap(), "ào bạn".as_bytes());
        assert_eq!(app.typing.trusted_prefix(), Some("xin chào bạn"));

        // Unknown prefix: no suggestion, Tab passes through to the shell and
        // marks the line dirty so no suggestion is offered afterwards.
        app.typing.reset();
        app.typing.type_text("zzz");
        assert!(app.active_suggestion().is_none());
        let _ = ctx.run(key_event(egui::Key::Tab), |_| {});
        app.handle_input(&ctx);
        assert_eq!(rx.try_recv().unwrap(), b"\t");
        assert!(app.typing.trusted_prefix().is_none());

        // Full-screen TUIs suppress suggestions.
        app.typing.reset();
        app.typing.type_text("git st");
        app.sessions[0].parser.process(b"\x1b[?1049h");
        assert!(app.active_suggestion().is_none());
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    fn text_shapes_contain(shapes: &[egui::epaint::ClippedShape], needle: &str) -> bool {
        fn scan(shape: &egui::Shape, needle: &str) -> bool {
            match shape {
                egui::Shape::Text(t) => t.galley.text().contains(needle),
                egui::Shape::Vec(v) => v.iter().any(|s| scan(s, needle)),
                _ => false,
            }
        }
        shapes.iter().any(|cs| scan(&cs.shape, needle))
    }

    #[test]
    fn pane_paints_ghost_suggestion_and_tab_fills_it() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-ghost.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, mut rx) = fake_session_with_input(7, "suggest-demo");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.record_history("echo xin chào".into(), "suggest-demo");

        app.typing.type_text("echo x");
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let screen = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 640.0),
            )),
            ..Default::default()
        };
        let mut actions = Vec::new();
        let out = ctx.run(screen(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.draw_pane(ui, ui.max_rect(), 7, true, false, &mut actions);
            });
        });
        assert!(
            text_shapes_contain(&out.shapes, "in chào"),
            "ghost suggestion should be painted after the cursor"
        );

        // Tab fills the suggestion through the input pipeline, and the ghost
        // disappears from the next painted frame.
        let _ = ctx.run(key_event(egui::Key::Tab), |_| {});
        app.handle_input(&ctx);
        assert_eq!(rx.try_recv().unwrap(), "in chào".as_bytes());
        assert_eq!(app.typing.trusted_prefix(), Some("echo xin chào"));
        assert!(app.active_suggestion().is_none());
        let out = ctx.run(screen(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.draw_pane(ui, ui.max_rect(), 7, true, false, &mut actions);
            });
        });
        assert!(!text_shapes_contain(&out.shapes, "in chào"));
        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    /// Run with `cargo test --release --lib gui::tests::perf_long_session_many_tabs -- --ignored --nocapture`.
    /// Prints timings for the real message-drain, tab-strip and pane-render paths.
    #[test]
    #[ignore = "manual performance benchmark"]
    fn perf_long_session_many_tabs() {
        use std::fmt::Write as _;

        fn input() -> egui::RawInput {
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 900.0))),
                ..Default::default()
            }
        }

        fn median_micros(samples: &mut [u128]) -> u128 {
            samples.sort_unstable();
            samples[samples.len() / 2]
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-perf-{}-{}.toml",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );

        // Measure the exact GUI output path with a full search buffer per
        // session; 128 KiB triggers the production batched trim path.
        let output = vec![b'x'; 128 * 1024];
        let retained = "x".repeat(search::MAX_SEARCH_TEXT);

        let (in_tx, _in_rx) = mpsc::unbounded_channel();
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            10_000,
            term::QueryResponder::new(in_tx),
        );
        for _ in 0..5 {
            parser.process(&output);
        }
        let mut samples = Vec::with_capacity(31);
        for _ in 0..31 {
            let start = Instant::now();
            parser.process(&output);
            samples.push(start.elapsed().as_micros());
        }
        println!(
            "parser_process input_KiB={} median_us={}",
            output.len() / 1024,
            median_micros(&mut samples),
        );

        let mut captured = retained.clone();
        let mut samples = Vec::with_capacity(31);
        for _ in 0..31 {
            let start = Instant::now();
            search::push_terminal_output(&mut captured, &output);
            samples.push(start.elapsed().as_micros());
        }
        println!(
            "search_capture input_KiB={} retained_KiB={} median_us={}",
            output.len() / 1024,
            captured.len() / 1024,
            median_micros(&mut samples),
        );

        let mut osc = OscScanner::new();
        let mut samples = Vec::with_capacity(31);
        for _ in 0..31 {
            let start = Instant::now();
            let events = osc.feed(&output);
            std::hint::black_box(events.len());
            samples.push(start.elapsed().as_micros());
        }
        println!(
            "osc_scan input_KiB={} median_us={}",
            output.len() / 1024,
            median_micros(&mut samples),
        );

        for chunk_kib in [8, 32, 128] {
            let chunk = vec![b'x'; chunk_kib * 1024];
            for count in [1, 16, 64] {
                app.sessions = (0..count)
                    .map(|id| {
                        let mut session = fake_session(id, &format!("session-{id}"));
                        session.output_text = retained.clone();
                        session
                    })
                    .collect();
                app.rebuild_session_index();
                app.layout = Some(PaneLayout::leaf(0));
                app.active = Some(0);
                for session in &app.sessions {
                    app.out_tx
                        .send((session.id, SessionMsg::Output(chunk.clone())))
                        .unwrap();
                }
                let total_started = Instant::now();
                let mut max_frame = Duration::ZERO;
                let mut frames = 0;
                while app
                    .sessions
                    .iter()
                    .any(|session| session.output_version == 0)
                {
                    let frame_started = Instant::now();
                    let repainted = app.drain_messages();
                    let frame = frame_started.elapsed();
                    if app
                        .sessions
                        .iter()
                        .any(|session| session.output_version == 0)
                    {
                        assert!(repainted, "pending output should schedule another frame");
                    }
                    max_frame = max_frame.max(frame);
                    frames += 1;
                }
                let total = total_started.elapsed();
                println!(
                    "drain_messages sessions={count:>2} chunk_KiB={chunk_kib:>3} frames={frames:>2} max_frame_ms={:.3} total_ms={:.3}",
                    max_frame.as_secs_f64() * 1000.0,
                    total.as_secs_f64() * 1000.0,
                );
            }
        }

        // Measure actual tab-strip layout/painting as the number of open
        // sessions grows. The widget path currently visits every tab.
        let ctx = egui::Context::default();
        let mut actions = Vec::new();
        for count in [1, 16, 64, 256] {
            app.sessions = (0..count)
                .map(|id| fake_session(id, &format!("agent-session-{id}")))
                .collect();
            app.rebuild_session_index();
            app.active = Some(0);
            for _ in 0..5 {
                let _ = ctx.run(input(), |ctx| app.show_tabs(ctx, &mut actions));
            }
            let mut samples = Vec::with_capacity(31);
            for _ in 0..31 {
                let start = Instant::now();
                let frame = ctx.run(input(), |ctx| app.show_tabs(ctx, &mut actions));
                std::hint::black_box(frame.shapes.len());
                samples.push(start.elapsed().as_micros());
            }
            println!(
                "show_tabs sessions={count:>3} median_frame_us={}",
                median_micros(&mut samples),
            );
        }

        // Compare an empty pane to a 10,000-line terminal history. This
        // isolates whether fixed-grid painting grows with retained scrollback.
        let mut long_output = String::with_capacity(2 * 1024 * 1024);
        for line in 0..10_000 {
            let color = 16 + line % 216;
            writeln!(
                long_output,
                "\x1b[38;5;{color}m{line:05} assistant generated output line with useful context and details\x1b[0m"
            )
            .unwrap();
        }
        for (id, name, full_history) in [(0, "empty", false), (1, "long", true)] {
            let mut session = fake_session(id, name);
            if full_history {
                session.parser = vt100::Parser::new_with_callbacks(
                    NonZeroU16::new(24).unwrap(),
                    NonZeroU16::new(80).unwrap(),
                    10_000,
                    term::QueryResponder::new(session.in_tx.clone()),
                );
                session.parser.process(long_output.as_bytes());
                assert!(session.parser.screen().scrollback_len() >= 9_000);
            }
            app.sessions = vec![session];
            app.rebuild_session_index();
            app.active = Some(id);
            app.layout = Some(PaneLayout::leaf(id));
            for _ in 0..5 {
                let _ = ctx.run(input(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        app.draw_pane(ui, ui.max_rect(), id, true, false, &mut actions);
                    });
                });
            }
            let mut samples = Vec::with_capacity(31);
            for _ in 0..31 {
                let start = Instant::now();
                let frame = ctx.run(input(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        app.draw_pane(ui, ui.max_rect(), id, true, false, &mut actions);
                    });
                });
                std::hint::black_box(frame.shapes.len());
                samples.push(start.elapsed().as_micros());
            }
            println!(
                "draw_pane history_lines={} median_frame_us={}",
                if full_history { 10_000 } else { 0 },
                median_micros(&mut samples),
            );
        }

        let _ = std::fs::remove_file(&cfg);
        let _ = std::fs::remove_file(config::state_path(&cfg, "history.toml"));
    }

    #[test]
    fn explorer_editor_edits_text_and_scrolls_long_files() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-explorer-editor-{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let profiles = vec![Profile {
            name: "prod-1".into(),
            host: "127.0.0.1".into(),
            user: "ubuntu".into(),
            port: 1,
            key: None,
            password: Some("x".into()),
            command: None,
            shell: None,
            local: false,
            env: Default::default(),
            environment: None,
            start_dir: None,
        }];
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            profiles,
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, _rx) = fake_session_with_input(7, "explorer-editor");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.explorer.open = true;
        app.explorer.profile = Some(0);
        app.explorer.root = ".".into();
        app.explorer.expanded.insert(".".into());
        app.explorer.tabs.push(EditorTab::editing(
            "src/main.rs".into(),
            "main.rs".into(),
            "abcdef".into(),
        ));
        app.explorer.active = Some(0);

        let ctx = egui::Context::default();
        install_fonts(&ctx);
        configure_style(&ctx, AppTheme::Dark);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0));
        let frame_time = std::cell::Cell::new(0.0f64);
        let base_input = |events: Vec<egui::Event>| {
            frame_time.set(frame_time.get() + 1.0 / 60.0);
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                time: Some(frame_time.get()),
                focused: true,
                ..Default::default()
            }
        };
        let run = |app: &mut GuiApp, ctx: &egui::Context, events: Vec<egui::Event>| {
            let _ = ctx.run(base_input(events), |ctx| {
                // Mirror the real update() ordering of input handling and panels.
                app.poll_tools();
                app.handle_shortcuts(ctx);
                app.handle_terminal_mouse(ctx);
                app.handle_input(ctx);
                let mut actions: Vec<UiAction> = Vec::new();
                app.show_tabs(ctx, &mut actions);
                app.show_status(ctx);
                app.show_sidebar(ctx, &mut actions);
                app.show_voice_panel(ctx, &mut actions);
                app.show_explorer_panel(ctx);
                app.show_explorer_editor(ctx);
                app.apply_actions(actions);
                let mut central: Vec<UiAction> = Vec::new();
                app.pane_geoms.clear();
                app.show_terminal(ctx, &mut central);
                app.apply_actions(central);
                app.enable_terminal_ime(ctx);
            });
        };

        // Frame 1: draw the editor (right dock ~540 wide → click around x=750).
        run(&mut app, &ctx, vec![]);
        let click_pos = egui::pos2(750.0, 300.0);
        run(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run(&mut app, &ctx, vec![]);
        assert!(
            ctx.memory(|m| m.focused()).is_some(),
            "clicking the editor must focus the TextEdit"
        );

        let mk_key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        };
        // Move caret to the end of the text, then Backspace deletes one char.
        run(&mut app, &ctx, vec![mk_key(egui::Key::End)]);
        run(&mut app, &ctx, vec![mk_key(egui::Key::Backspace)]);
        assert_eq!(
            app.explorer.tabs[0].text.len(),
            5,
            "Backspace must delete one char"
        );
        // Move caret to the start, then Delete removes the first char.
        run(&mut app, &ctx, vec![mk_key(egui::Key::Home)]);
        run(&mut app, &ctx, vec![mk_key(egui::Key::Delete)]);
        assert_eq!(
            app.explorer.tabs[0].text.len(),
            4,
            "Delete must delete one char"
        );

        // Regression: a long file must scroll so the caret (which starts at
        // the end) stays visible. Without a ScrollArea the TextEdit grew to
        // the full galley height (~3400 px for 200 lines), the caret sat far
        // outside the visible panel, and Delete appeared to do nothing.
        let long: String = (1..=200).map(|i| format!("line {i}\n")).collect();
        app.explorer.tabs.push(EditorTab::editing(
            "big.txt".into(),
            "big.txt".into(),
            long.clone(),
        ));
        app.explorer.active = Some(1);
        // Let egui settle the new tab's widget rects before clicking into it.
        run(&mut app, &ctx, vec![]);
        // Focus the editor with a click, then jump the caret to the end of
        // the 200-line file (Cmd+Down).
        run(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run(&mut app, &ctx, vec![]);
        fn scan_shapes(shapes: &[egui::epaint::Shape], caret_y: &mut Option<f32>) {
            for shape in shapes {
                match shape {
                    // egui paints the text caret as a thin vertical line segment.
                    egui::epaint::Shape::LineSegment { points, .. } => {
                        let (a, b) = (points[0], points[1]);
                        if (a.x - b.x).abs() < 0.5
                            && (a.y - b.y).abs() >= 8.0
                            && (a.y - b.y).abs() <= 30.0
                            && a.x > 400.0
                        {
                            *caret_y = Some(a.y.min(b.y));
                        }
                    }
                    egui::epaint::Shape::Vec(v) => scan_shapes(v, caret_y),
                    _ => {}
                }
            }
        }
        let cmd_down = egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                command: true,
                ..Default::default()
            },
        };
        run(&mut app, &ctx, vec![cmd_down]);
        // Let the scroll animation settle, tracking the painted caret each frame.
        let mut caret_y = None;
        for _ in 0..40 {
            let full = ctx.run(base_input(vec![]), |ctx| {
                app.show_explorer_editor(ctx);
            });
            for clipped in &full.shapes {
                scan_shapes(std::slice::from_ref(&clipped.shape), &mut caret_y);
            }
        }
        let y = caret_y.expect("caret must be painted for the focused editor");
        assert!(
            (0.0..=640.0).contains(&y),
            "caret at the end of a long file must be scrolled into view, got y={y}"
        );
        // The caret is at the end of the file: Backspace deletes the last char.
        let before = app.explorer.tabs[1].text.len();
        run(&mut app, &ctx, vec![mk_key(egui::Key::Backspace)]);
        assert_eq!(
            app.explorer.tabs[1].text.len(),
            before - 1,
            "caret must be editable at the end of the long file"
        );
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn old_files_dialog_editor_delete_edits_text() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-old-files-editor-{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, _rx) = fake_session_with_input(7, "old-editor");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.tools.files_open = true;
        app.tools.files_editor = Some(("/tmp/x.txt".into(), "abcdef".into()));

        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0));
        let run = |app: &mut GuiApp, ctx: &egui::Context, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.show_files_dialog(ctx),
            );
        };
        run(&mut app, &ctx, vec![]);
        let click_pos = egui::pos2(500.0, 250.0);
        run(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run(&mut app, &ctx, vec![]);
        println!("old dialog focused: {:?}", ctx.memory(|m| m.focused()));
        let mk_key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        };
        run(&mut app, &ctx, vec![mk_key(egui::Key::Home)]);
        run(&mut app, &ctx, vec![mk_key(egui::Key::Delete)]);
        let t = app.tools.files_editor.as_ref().map(|(_, t)| t.clone());
        println!("old dialog text after Home+Delete: {t:?}");
        assert_eq!(
            t.as_deref(),
            Some("bcdef"),
            "old dialog Delete must delete a char"
        );
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn explorer_modal_and_filter_delete_edit_text() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-explorer-modal-{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let profiles = vec![Profile {
            name: "prod-1".into(),
            host: "127.0.0.1".into(),
            user: "ubuntu".into(),
            port: 1,
            key: None,
            password: Some("x".into()),
            command: None,
            shell: None,
            local: false,
            env: Default::default(),
            environment: None,
            start_dir: None,
        }];
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            profiles,
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, _rx) = fake_session_with_input(7, "modal");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.explorer.open = true;
        app.explorer.profile = Some(0);
        app.explorer.root = ".".into();
        app.explorer.expanded.insert(".".into());
        app.explorer.filter = "abc".into();
        app.explorer.modal = Some(ExplorerModal::Rename {
            path: "src/main.rs".into(),
            name: "abcdef".into(),
        });

        let ctx = egui::Context::default();
        install_fonts(&ctx);
        configure_style(&ctx, AppTheme::Dark);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0));
        let run = |app: &mut GuiApp, ctx: &egui::Context, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.show_explorer_panel(ctx),
            );
        };
        run(&mut app, &ctx, vec![]);
        run(&mut app, &ctx, vec![]);
        let mk_key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        };
        run(&mut app, &ctx, vec![mk_key(egui::Key::Home)]);
        run(&mut app, &ctx, vec![mk_key(egui::Key::Delete)]);
        let name = match &app.explorer.modal {
            Some(ExplorerModal::Rename { name, .. }) => name.clone(),
            _ => panic!("modal closed"),
        };
        println!("modal name after Home+Delete: {name:?}");
        assert_eq!(name, "bcdef", "modal Delete must delete a char");
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn clipboard_shortcuts_cover_text_fields_and_terminal() {
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let clip = || Some("clip".to_string());

        // Text field focused (editor/filter/modal): Ctrl+C/X/V work like Cmd.
        assert!(matches!(
            translate_clipboard_event(&key(egui::Key::C, ctrl), true, true, &clip),
            Some(egui::Event::Copy)
        ));
        assert!(matches!(
            translate_clipboard_event(&key(egui::Key::X, ctrl), true, true, &clip),
            Some(egui::Event::Cut)
        ));
        assert!(matches!(
            translate_clipboard_event(&key(egui::Key::V, ctrl), true, true, &clip),
            Some(egui::Event::Paste(text)) if text == "clip"
        ));
        // Empty clipboard: the key is left alone instead of pasting nothing.
        assert!(
            translate_clipboard_event(&key(egui::Key::V, ctrl), true, true, &|| None).is_none()
        );

        // Terminal focused: plain Ctrl+C stays SIGINT, Ctrl+Shift+C/X/V copy/paste.
        assert!(translate_clipboard_event(&key(egui::Key::C, ctrl), false, true, &clip).is_none());
        assert!(matches!(
            translate_clipboard_event(&key(egui::Key::C, ctrl_shift), false, true, &clip),
            Some(egui::Event::Copy)
        ));
        assert!(matches!(
            translate_clipboard_event(&key(egui::Key::V, ctrl_shift), false, true, &clip),
            Some(egui::Event::Paste(_))
        ));
        // No active terminal: Ctrl+Shift+C is not a clipboard shortcut.
        assert!(
            translate_clipboard_event(&key(egui::Key::C, ctrl_shift), false, false, &clip)
                .is_none()
        );

        // raw_input_hook rewrites the event stream in place: with the editor
        // focused, Ctrl+C becomes Event::Copy before egui sees it.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-clip-hook-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, _rx) = fake_session_with_input(7, "clip");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0));
        // Focus the editor text field.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.text_edit_singleline(&mut app.filter);
                    resp.request_focus();
                });
            },
        );
        assert!(ctx.memory(|m| m.focused()).is_some());
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![key(egui::Key::C, ctrl), key(egui::Key::A, ctrl)],
            ..Default::default()
        };
        eframe::App::raw_input_hook(&mut app, &ctx, &mut raw);
        assert!(
            matches!(raw.events[0], egui::Event::Copy),
            "Ctrl+C in a focused text field must become Event::Copy, got {:?}",
            raw.events[0]
        );
        assert!(
            matches!(
                raw.events[1],
                egui::Event::Key {
                    key: egui::Key::A,
                    ..
                }
            ),
            "unrelated Ctrl shortcuts must pass through"
        );
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn explorer_editor_copy_paste_and_drag_selection() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-editor-cp-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, _rx) = fake_session_with_input(7, "editor-cp");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.explorer.open = true;
        app.explorer.tabs.push(EditorTab::editing(
            "src/main.rs".into(),
            "main.rs".into(),
            "hello world".into(),
        ));
        app.explorer.active = Some(0);

        let ctx = egui::Context::default();
        install_fonts(&ctx);
        configure_style(&ctx, AppTheme::Dark);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0));
        let frame_time = std::cell::Cell::new(0.0f64);
        let base_input = |events: Vec<egui::Event>| {
            frame_time.set(frame_time.get() + 1.0 / 60.0);
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                time: Some(frame_time.get()),
                focused: true,
                ..Default::default()
            }
        };
        let run = |app: &mut GuiApp, ctx: &egui::Context, events: Vec<egui::Event>| {
            ctx.run(base_input(events), |ctx| {
                app.handle_input(ctx);
                let mut actions: Vec<UiAction> = Vec::new();
                app.show_tabs(ctx, &mut actions);
                app.show_status(ctx);
                app.show_sidebar(ctx, &mut actions);
                app.show_explorer_panel(ctx);
                app.show_explorer_editor(ctx);
                app.apply_actions(actions);
                let mut central: Vec<UiAction> = Vec::new();
                app.pane_geoms.clear();
                app.show_terminal(ctx, &mut central);
                app.apply_actions(central);
            })
        };

        // Focus the editor with a click.
        run(&mut app, &ctx, vec![]);
        let click_pos = egui::pos2(750.0, 300.0);
        run(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run(&mut app, &ctx, vec![]);
        assert!(
            ctx.memory(|m| m.focused()).is_some(),
            "editor must be focused"
        );

        // Drag-select part of the first line ("hello world" starts after the
        // line-number gutter, x≈508, y≈186).
        let y = 186.0;
        run(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(egui::pos2(512.0, y)),
                egui::Event::PointerButton {
                    pos: egui::pos2(512.0, y),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run(
            &mut app,
            &ctx,
            vec![egui::Event::PointerMoved(egui::pos2(550.0, y))],
        );
        run(
            &mut app,
            &ctx,
            vec![egui::Event::PointerMoved(egui::pos2(585.0, y))],
        );
        run(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos: egui::pos2(585.0, y),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        let out = run(&mut app, &ctx, vec![egui::Event::Copy]);
        let copied = out.platform_output.copied_text.clone();
        assert!(
            !copied.is_empty() && "hello world".contains(&copied),
            "drag selection must be copyable, got {copied:?}"
        );

        // Select all (Cmd+A) + copy, then paste replaces the selection.
        let cmd = egui::Modifiers {
            command: true,
            mac_cmd: true,
            ..Default::default()
        };
        run(
            &mut app,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: cmd,
            }],
        );
        let out = run(&mut app, &ctx, vec![egui::Event::Copy]);
        assert_eq!(out.platform_output.copied_text, "hello world");
        run(&mut app, &ctx, vec![egui::Event::Paste("PASTED".into())]);
        assert_eq!(app.explorer.tabs[0].text, "PASTED");
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn find_matches_cover_case_unicode_and_byte_offsets() {
        let text = "alpha Beta alpha\nALPHA beta";
        let m = compute_matches(text, "alpha", false);
        assert_eq!(m.len(), 3, "case-insensitive: {m:?}");
        assert_eq!(&text[m[0].start_byte..m[0].end_byte], "alpha");
        assert_eq!(&text[m[2].start_byte..m[2].end_byte], "ALPHA");
        let cs = compute_matches(text, "alpha", true);
        assert_eq!(cs.len(), 2, "case-sensitive: {cs:?}");
        // Vietnamese query: char offsets differ from byte offsets.
        let vi = "xin chào thế giới, chào bạn";
        let m = compute_matches(vi, "chào", false);
        assert_eq!(m.len(), 2);
        assert_eq!(&vi[m[1].start_byte..m[1].end_byte], "chào");
        assert!(m[1].start_char < m[1].start_byte, "multi-byte chars");
        assert!(compute_matches(text, "", false).is_empty());
    }

    #[test]
    fn hex_dump_formats_offsets_hex_and_ascii() {
        let bytes = b"Hello, world!\x00\x01\xff";
        let dump = hex_dump(bytes, 0x100);
        let lines: Vec<&str> = dump.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "18 bytes fit one 16-byte row? no: 2 rows -> {lines:?}"
        );
        let _ = lines;
        let dump = hex_dump(b"Hi\x00", 0);
        assert!(dump.starts_with("00000000  48 69 00 "), "{dump:?}");
        assert!(dump.trim_end().ends_with("Hi."), "{dump:?}");
        let dump = hex_dump(b"AB", 0x10);
        assert!(dump.starts_with("00000010  41 42 "), "{dump:?}");
    }

    #[test]
    fn syntax_highlight_job_splits_sections_and_marks_find_matches() {
        let text = "fn main() {\n    let x = 1;\n}\n";
        let font = egui::FontId::monospace(12.0);
        let job = build_layout_job(text, "src/main.rs", &font, &[], None)
            .expect("rust file must highlight");
        assert_eq!(job.text, text);
        assert!(job.sections.len() > 1, "multiple syntax spans");
        // Sections must be sorted and cover the whole text.
        let mut pos = 0;
        for sec in &job.sections {
            assert_eq!(sec.byte_range.start, pos, "sections must be contiguous");
            pos = sec.byte_range.end;
        }
        assert_eq!(pos, text.len());
        let colors: std::collections::HashSet<[u8; 4]> = job
            .sections
            .iter()
            .map(|s| s.format.color.to_array())
            .collect();
        assert!(
            colors.len() > 1,
            "keywords/identifiers must get distinct colors"
        );

        // A find match paints a background over its byte range.
        let matches = compute_matches(text, "main", false);
        let job = build_layout_job(text, "src/main.rs", &font, &matches, Some(0)).unwrap();
        let highlighted: Vec<_> = job
            .sections
            .iter()
            .filter(|s| s.format.background != Color32::TRANSPARENT)
            .collect();
        assert!(!highlighted.is_empty(), "match background missing");
        let covered: usize = highlighted.iter().map(|s| s.byte_range.len()).sum();
        assert_eq!(covered, "main".len());

        // Plain text / unknown extension falls back to None (no highlighting).
        assert!(build_layout_job(text, "notes.unknownext", &font, &[], None).is_none());
    }

    #[test]
    fn explorer_editor_find_bar_recomputes_matches_and_advances() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg =
            std::env::temp_dir().join(format!("deckterm-editor-find-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, _rx) = fake_session_with_input(7, "editor-find");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.explorer.open = true;
        app.explorer.tabs.push(EditorTab::editing(
            "src/main.rs".into(),
            "main.rs".into(),
            "alpha beta alpha\ngamma ALPHA".into(),
        ));
        app.explorer.active = Some(0);
        {
            let f = &mut app.explorer.tabs[0].find;
            f.open = true;
            f.query = "alpha".into();
            f.dirty = true;
            f.focus_query = true;
        }
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        configure_style(&ctx, AppTheme::Dark);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0));
        let frame_time = std::cell::Cell::new(0.0f64);
        let run = |app: &mut GuiApp, ctx: &egui::Context, events: Vec<egui::Event>| {
            frame_time.set(frame_time.get() + 1.0 / 60.0);
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    time: Some(frame_time.get()),
                    focused: true,
                    ..Default::default()
                },
                |ctx| {
                    app.handle_input(ctx);
                    let mut actions: Vec<UiAction> = Vec::new();
                    app.show_tabs(ctx, &mut actions);
                    app.show_status(ctx);
                    app.show_sidebar(ctx, &mut actions);
                    app.show_explorer_panel(ctx);
                    app.show_explorer_editor(ctx);
                    app.apply_actions(actions);
                },
            )
        };
        run(&mut app, &ctx, vec![]);
        run(&mut app, &ctx, vec![]);
        let tab = &app.explorer.tabs[0];
        assert_eq!(tab.find.matches.len(), 3, "case-insensitive matches");
        assert_eq!(tab.find.current, 0);
        // The query box got focus; Enter advances to the next match.
        assert!(
            ctx.memory(|m| m.focused()).is_some(),
            "find query must be focused"
        );
        run(
            &mut app,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert_eq!(app.explorer.tabs[0].find.current, 1, "Enter -> next match");
        // Toggle case-sensitive: matches shrink to the exact-case ones.
        app.explorer.tabs[0].find.case_sensitive = true;
        app.explorer.tabs[0].find.dirty = true;
        run(&mut app, &ctx, vec![]);
        assert_eq!(app.explorer.tabs[0].find.matches.len(), 2);
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn explorer_viewer_messages_switch_to_hex_and_render_read_only() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!("deckterm-viewer-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (session, _rx) = fake_session_with_input(7, "viewer");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        app.explorer.open = true;

        // 1. A small file that turns out binary opens as a hex tab.
        app.explorer.tabs.push(EditorTab::pending(
            "bin.dat".into(),
            "bin.dat".into(),
            TabView::Edit,
            0,
        ));
        app.explorer.active = Some(0);
        app.explorer
            .tx
            .send(ExplorerMsg::OpenedBinary {
                path: "bin.dat".into(),
                total: 4,
                data: b"Hi\x00".to_vec(),
            })
            .unwrap();
        app.poll_explorer();
        assert_eq!(app.explorer.tabs[0].view, TabView::Hex);
        assert!(!app.explorer.tabs[0].loading);
        assert_eq!(app.explorer.tabs[0].page_bytes, b"Hi\x00");
        assert_eq!(app.explorer.tabs[0].total_size, 4);

        // 2. A large file whose first page is binary switches from the text
        //    viewer to hex; a text page stays in the read-only text viewer.
        app.explorer.tabs.push(EditorTab::pending(
            "big.bin".into(),
            "big.bin".into(),
            TabView::LargeText,
            50 * 1024 * 1024,
        ));
        app.explorer.tabs.push(EditorTab::pending(
            "big.log".into(),
            "big.log".into(),
            TabView::LargeText,
            50 * 1024 * 1024,
        ));
        app.explorer
            .tx
            .send(ExplorerMsg::PageLoaded {
                path: "big.bin".into(),
                offset: 0,
                total: 50 * 1024 * 1024,
                data: vec![0u8, 1, 2, 3],
            })
            .unwrap();
        app.explorer
            .tx
            .send(ExplorerMsg::PageLoaded {
                path: "big.log".into(),
                offset: 0,
                total: 50 * 1024 * 1024,
                data: b"line one\nline two\n".to_vec(),
            })
            .unwrap();
        app.poll_explorer();
        assert_eq!(app.explorer.tabs[1].view, TabView::Hex);
        assert_eq!(app.explorer.tabs[2].view, TabView::LargeText);
        assert_eq!(app.explorer.tabs[2].page_bytes, b"line one\nline two\n");

        // 3. Every view renders without panicking (hex, large text, edit with
        //    highlight + gutter + find bar).
        app.explorer.tabs.push(EditorTab::editing(
            "src/main.rs".into(),
            "main.rs".into(),
            "fn main() {}\n".into(),
        ));
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        configure_style(&ctx, AppTheme::Dark);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0));
        for idx in 0..4 {
            app.explorer.active = Some(idx);
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.show_explorer_editor(ctx),
            );
        }
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn explorer_root_normalizes_and_persists_per_profile() {
        assert_eq!(normalize_remote_root(""), ".");
        assert_eq!(normalize_remote_root("~"), ".");
        assert_eq!(normalize_remote_root("~/"), ".");
        assert_eq!(normalize_remote_root("~/workspace"), "workspace");
        assert_eq!(
            normalize_remote_root(" /home/truongnq3/workspace/ "),
            "/home/truongnq3/workspace"
        );
        assert_eq!(
            normalize_remote_root("/home/truongnq3//workspace/../workspace/"),
            "/home/truongnq3/workspace"
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-explorer-root-{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let profiles = vec![Profile {
            name: "prod-1".into(),
            host: "127.0.0.1".into(),
            user: "ubuntu".into(),
            port: 1,
            key: None,
            password: Some("x".into()),
            command: None,
            shell: None,
            local: false,
            env: Default::default(),
            environment: None,
            start_dir: Some("/srv/app".into()),
        }];
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            Some("bash".into()),
            profiles.clone(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        app.explorer.profile = Some(0);
        // Precedence: no saved root -> profile start_dir -> ".".
        assert_eq!(app.explorer_root_for(&profiles[0]), "/srv/app");

        // Setting the root updates state and persists it for the profile.
        app.explorer_set_root(" /home/truongnq3/workspace ".into());
        assert_eq!(app.explorer.root, "/home/truongnq3/workspace");
        assert_eq!(app.explorer.root_input, "/home/truongnq3/workspace");
        assert!(app.explorer.expanded.contains("/home/truongnq3/workspace"));
        assert_eq!(
            app.explorer_root_for(&profiles[0]),
            "/home/truongnq3/workspace",
            "saved root wins over start_dir"
        );
        let saved = Config::load(&cfg).expect("config reload");
        assert_eq!(
            saved.ui.explorer_roots.get("prod-1").map(String::as_str),
            Some("/home/truongnq3/workspace")
        );

        // "~" resets to the remote home (".").
        app.explorer_set_root("~".into());
        assert_eq!(app.explorer.root, ".");
        assert_eq!(app.explorer.root_input, "~");
        assert_eq!(app.explorer_root_for(&profiles[0]), ".");

        // A fresh app with the persisted UiState restores the saved root.
        app.explorer_set_root("/home/truongnq3/workspace".into());
        let ui = UiState {
            explorer_roots: app.explorer.roots.clone(),
            ..Default::default()
        };
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut app2 = GuiApp::new(
            rt2,
            Vec::new(),
            None,
            Some("bash".into()),
            profiles.clone(),
            cfg.clone(),
            None,
            Vec::new(),
            ui,
        );
        app2.explorer.profile = Some(0);
        assert_eq!(
            app2.explorer_root_for(&profiles[0]),
            "/home/truongnq3/workspace"
        );
        // Persisting the restored state must not wipe the saved root.
        app2.persist_quiet();
        let saved = Config::load(&cfg).expect("config reload after restart");
        assert_eq!(
            saved.ui.explorer_roots.get("prod-1").map(String::as_str),
            Some("/home/truongnq3/workspace"),
            "restored root must survive the next persist"
        );
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn shift_drag_selects_locally_when_app_reports_mouse() {
        // tmux with `mouse on` (or vim / full-screen TUIs) enables SGR mouse
        // reporting; Shift+drag must bypass forwarding and select text locally
        // so it lands on the clipboard.
        fn frame(
            app: &mut GuiApp,
            ctx: &egui::Context,
            events: Vec<egui::Event>,
            shift: bool,
        ) -> egui::FullOutput {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
                modifiers: egui::Modifiers {
                    shift,
                    ..Default::default()
                },
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| {
                app.handle_terminal_mouse(ctx);
                app.handle_input(ctx);
                let mut actions = Vec::new();
                app.show_tabs(ctx, &mut actions);
                app.show_status(ctx);
                app.show_sidebar(ctx, &mut actions);
                app.apply_actions(std::mem::take(&mut actions));
                app.pane_geoms.clear();
                let mut central_actions = Vec::new();
                app.show_terminal(ctx, &mut central_actions);
                app.apply_actions(central_actions);
            })
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-shift-select.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let (mut session, mut rx) = fake_session_with_input(7, "tmux-mouse");
        session.parser.process(b"hello world");
        session.parser.process(b"\x1b[?1002;1006h");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        let ctx = egui::Context::default();

        frame(&mut app, &ctx, Vec::new(), false);
        let pane = app.pane_geoms[&7];
        let start = Pos2::new(
            pane.rect.left() + pane.cell_w * 0.5,
            pane.rect.top() + pane.cell_h * 0.5,
        );
        let end = Pos2::new(pane.rect.left() + pane.cell_w * 4.5, start.y);
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        frame(
            &mut app,
            &ctx,
            vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: shift,
                },
            ],
            true,
        );
        frame(&mut app, &ctx, vec![egui::Event::PointerMoved(end)], true);
        let out = frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerButton {
                pos: end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: shift,
            }],
            true,
        );
        assert!(
            rx.try_recv().is_err(),
            "shift+drag must not forward mouse reports to the app"
        );
        let copied = out.platform_output.copied_text.clone();
        assert!(
            copied.contains("hell") || copied.contains("hello"),
            "shift+drag must copy the selected terminal text, got {copied:?}"
        );
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn bracketed_paste_keeps_newlines_and_plain_paste_uses_cr() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}-bracketed-paste.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        // Bracketed paste enabled (tmux enables it for the outer terminal).
        let (mut session, mut rx) = fake_session_with_input(7, "tmux");
        session.parser.process(b"\x1b[?2004h");
        app.sessions.push(session);
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(7));
        app.active = Some(7);
        let ctx = egui::Context::default();
        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Paste("line1\nline2".into())],
                ..Default::default()
            },
            |ctx| app.handle_input(ctx),
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            b"\x1b[200~line1\nline2\x1b[201~",
            "bracketed paste must keep '\\n' (tmux/TUI paste one block)"
        );

        // Without bracketed paste: newlines become CR (shell executes lines).
        let (mut plain, mut plain_rx) = fake_session_with_input(8, "plain");
        app.sessions = vec![plain];
        app.rebuild_session_index();
        app.layout = Some(PaneLayout::leaf(8));
        app.active = Some(8);
        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Paste("one\r\ntwo".into())],
                ..Default::default()
            },
            |ctx| app.handle_input(ctx),
        );
        assert_eq!(plain_rx.try_recv().unwrap(), b"one\rtwo");
        let _ = std::fs::remove_file(&cfg);
    }

    #[test]
    fn osc52_clipboard_write_reaches_os_clipboard() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cfg = std::env::temp_dir().join(format!("deckterm-osc52-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        let mut app = GuiApp::new(
            rt,
            Vec::new(),
            None,
            None,
            Vec::new(),
            cfg.clone(),
            None,
            Vec::new(),
            UiState::default(),
        );
        let ctx = egui::Context::default();
        // Simulate a session callback delivering an OSC 52 clipboard write.
        app.clipboard_tx.send("copied from tmux".into()).unwrap();
        let out = ctx.run(egui::RawInput::default(), |ctx| app.poll_clipboard(ctx));
        assert_eq!(out.platform_output.copied_text, "copied from tmux");
        assert!(app.notice.is_some());
        let _ = std::fs::remove_file(&cfg);
    }
}
