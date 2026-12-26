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

use crate::app::{SessionKind, SessionMsg, SessionSpec};
use crate::config::{Config, Profile, UiState, Workspace};
use crate::history::{self, CommandHistory, LineTracker};
use crate::tmux;
use crate::voice::{self, ReadingMode, SttEvent, SttSession, TtsService};
use crate::workspace::{self, PaneLayout, SavedLayout, SplitDir};
use crate::{mux, pty, ssh, term};

const SCROLLBACK: usize = 10_000;
const FONT_SIZE: f32 = 15.0;
/// Terminal foreground / background (#101722 per the design system).
const FG: Color32 = Color32::from_rgb(0xe6, 0xed, 0xf3);
const BG: Color32 = Color32::from_rgb(0x10, 0x17, 0x22);

// TermFlow design system palette (dark-first).
const ACCENT: Color32 = Color32::from_rgb(0x39, 0x78, 0xdf);
const APP_BG: Color32 = Color32::from_rgb(0x0d, 0x11, 0x17);
const PANEL_BG: Color32 = Color32::from_rgb(0x13, 0x1a, 0x24);
const CARD_BG: Color32 = Color32::from_rgb(0x15, 0x1e, 0x2b);
const BORDER: Color32 = Color32::from_rgb(0x1f, 0x29, 0x37);
const ROW_HOVER: Color32 = Color32::from_rgb(0x1a, 0x24, 0x32);
const ROW_ACTIVE: Color32 = Color32::from_rgb(0x1c, 0x2c, 0x45);
const TEXT: Color32 = Color32::from_rgb(0xe6, 0xed, 0xf3);
const TEXT_DIM: Color32 = Color32::from_rgb(0x8b, 0x98, 0xaa);
const TEXT_FAINT: Color32 = Color32::from_rgb(0x5b, 0x67, 0x78);
const GREEN: Color32 = Color32::from_rgb(0x34, 0xd3, 0x99);
const ORANGE: Color32 = Color32::from_rgb(0xfb, 0xbf, 0x24);
const RED: Color32 = Color32::from_rgb(0xf8, 0x71, 0x71);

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

fn idx_to_color(i: u8) -> Color32 {
    if (i as usize) < 16 {
        let (r, g, b) = ANSI16[i as usize];
        Color32::from_rgb(r, g, b)
    } else if i < 232 {
        let n = (i - 16) as usize;
        let steps = [0u8, 95, 135, 175, 215, 255];
        Color32::from_rgb(
            steps[n / 36],
            steps[(n / 6) % 6],
            steps[n % 6],
        )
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

fn cell_colors(cell: &vt100::Cell) -> (Color32, Color32) {
    let mut fg = resolve_color(cell.fgcolor(), FG);
    let mut bg = resolve_color(cell.bgcolor(), BG);
    if cell.inverse() {
        std::mem::swap(&mut fg, &mut bg);
    }
    (fg, bg)
}

struct GuiSession {
    id: usize,
    name: String,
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
}

/// Voice mode UI + engines: local TTS queue, dictation session, response
/// reader settings, transcript and destructive-command confirmation.
struct VoiceUi {
    open: bool,
    auto_read: bool,
    mode: ReadingMode,
    transcript: String,
    auto_send: bool,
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

/// Working copy of a workspace (project grouping) in the editor dialog.
struct WorkspaceEditor {
    idx: Option<usize>,
    name: String,
    /// One flag per saved profile (selected = session in the workspace).
    selected: Vec<bool>,
    error: Option<String>,
}

impl WorkspaceEditor {
    fn new(profile_count: usize) -> Self {
        Self {
            idx: None,
            name: String::new(),
            selected: vec![false; profile_count],
            error: None,
        }
    }

    fn from_workspace(idx: usize, ws: &Workspace, profiles: &[Profile]) -> Self {
        Self {
            idx: Some(idx),
            name: ws.name.clone(),
            selected: profiles
                .iter()
                .map(|p| ws.sessions.iter().any(|n| n == &p.name))
                .collect(),
            error: None,
        }
    }
}

/// Remote tmux manager dialog state (SSH profiles only).
struct TmuxUi {
    open: bool,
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
    fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(voice::list_voices());
        });
        Self {
            open: true,
            auto_read: true,
            mode: ReadingMode::Summary,
            transcript: String::new(),
            auto_send: true,
            listening: false,
            stt: None,
            stt_error: None,
            tts: TtsService::start(),
            voices: Vec::new(),
            voices_rx: Some(rx),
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
    error: Option<String>,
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
            error: None,
        }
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
        })
    }
}

#[derive(Clone, Copy)]
enum UiAction {
    OpenProfile(usize),
    EditProfile(usize),
    DeleteProfile(usize),
    NewProfile,
    NewTab,
    FocusTab(usize),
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
}

fn status_color(status: &str, error: bool) -> Color32 {
    if error {
        RED
    } else if status == "running" {
        GREEN
    } else if status == "closed" {
        Color32::from_rgb(0x8b, 0x98, 0xaa)
    } else {
        ORANGE
    }
}

/// Map a session status to the TermFlow lifecycle badge (text + color, so
/// state is never conveyed by color alone).
fn status_badge(status: &str, closed: bool) -> (String, Color32) {
    if closed || status == "closed" {
        ("Exited".to_string(), TEXT_DIM)
    } else if status.starts_with("error") {
        ("Error".to_string(), RED)
    } else if status == "running" {
        ("Running".to_string(), GREEN)
    } else {
        ("Starting".to_string(), ORANGE)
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
    let Some(sh) = p
        .shell
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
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
    ctx.set_fonts(fonts);
}

/// Force a dark, compact theme regardless of the OS light/dark setting.
fn configure_style(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = APP_BG;
    visuals.window_fill = CARD_BG;
    visuals.extreme_bg_color = APP_BG;
    visuals.faint_bg_color = ROW_HOVER;
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::from_rgb(0xf0, 0xf6, 0xff));
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.rounding = egui::Rounding::same(8.0);
    visuals.widgets.hovered.rounding = egui::Rounding::same(8.0);
    visuals.widgets.active.rounding = egui::Rounding::same(8.0);
    visuals.widgets.open.rounding = egui::Rounding::same(8.0);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x1a, 0x24, 0x32);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x22, 0x2d, 0x3e);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x2a, 0x37, 0x4b);
    ctx.set_visuals(visuals);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 6.0);
        s.spacing.button_padding = Vec2::new(10.0, 5.0);
        s.spacing.window_margin = egui::Margin::same(14.0);
    });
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

pub struct GuiApp {
    rt: tokio::runtime::Runtime,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
    out_rx: mpsc::UnboundedReceiver<(usize, SessionMsg)>,
    sessions: Vec<GuiSession>,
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
    /// Remote tmux session manager dialog.
    tmux_ui: TmuxUi,
    /// Terminal mouse text selection (drag to select, auto-copy on release).
    selection: Option<Selection>,
    /// Last drawn geometry per pane for hit testing text selection.
    pane_geoms: HashMap<usize, PaneGeom>,
    /// Keyboard shortcuts help overlay (F1).
    shortcuts_open: bool,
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
        let history_path = cfg_path.with_extension("history.toml");
        let history = CommandHistory::load(&history_path);
        let mut app = Self {
            rt,
            out_tx,
            out_rx,
            sessions: Vec::new(),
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
            voice: VoiceUi::new(),
            layout: None,
            zoomed: false,
            history,
            history_path,
            history_ui: HistoryUi::new(),
            typing: LineTracker::default(),
            workspaces,
            workspace_editor: None,
            tmux_ui: TmuxUi::new(),
            selection: None,
            pane_geoms: HashMap::new(),
            shortcuts_open: false,
        };
        app.voice.open = ui_state.voice_open.unwrap_or(true);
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
                ui_state.active.as_deref(),
                ui_state.zoomed,
            );
        }
        app
    }

    /// Focus a session: if it is already displayed in a pane, focus that pane;
    /// otherwise show it in the focused pane (replacing the session there while
    /// keeping the replaced session alive as a background tab).
    fn focus_session(&mut self, id: usize) {
        if !self.sessions.iter().any(|s| s.id == id) {
            return;
        }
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
    fn resolve_saved_session(&mut self, name: &str) -> Option<(SessionKind, Option<usize>)> {
        if let Some(idx) = self.profiles.iter().position(|p| p.name == name) {
            let p = self.profiles[idx].clone();
            return Some((SessionKind::Direct(p), Some(idx)));
        }
        if let Some((prefix, tmux_name)) = name.split_once(':') {
            if let Some(idx) = self.profiles.iter().position(|p| p.name == prefix) {
                let p = self.profiles[idx].clone();
                if let Ok(attached) = tmux::attach_profile(&p, tmux_name) {
                    return Some((SessionKind::Direct(attached), Some(idx)));
                }
            }
        }
        // Local shell sessions are named "local" / "local<id>".
        let is_local = name == "local"
            || name
                .strip_prefix("local")
                .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()));
        if is_local {
            // Keep generated local names unique after a restore.
            if let Some(n) = name.strip_prefix("local").and_then(|s| s.parse::<usize>().ok()) {
                self.next_id = self.next_id.max(n + 1);
            }
            let profile = self.local_profile(name.to_string());
            let kind = if self.mux_addr.is_some() {
                SessionKind::Mux
            } else {
                SessionKind::Direct(profile)
            };
            return Some((kind, None));
        }
        None
    }

    /// Recreate all saved sessions (tabs + layout leaves) and apply the saved
    /// layout tree, focused session, and zoom state.
    fn restore_state(
        &mut self,
        saved: Option<&SavedLayout>,
        tabs: &[String],
        active: Option<&str>,
        zoomed: bool,
    ) {
        let mut names: Vec<String> = Vec::new();
        for n in tabs {
            if !n.is_empty() && !names.contains(n) {
                names.push(n.clone());
            }
        }
        if let Some(saved) = saved {
            for n in saved.names() {
                if !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        let mut by_name: HashMap<String, usize> = HashMap::new();
        let mut spawned: Vec<usize> = Vec::new();
        for name in names {
            if let Some(s) = self.sessions.iter().find(|s| s.name == name) {
                by_name.insert(name, s.id);
                continue;
            }
            if let Some((kind, profile_idx)) = self.resolve_saved_session(&name) {
                let id = self.next_id;
                self.push_session(id, name.clone(), kind, profile_idx);
                by_name.insert(name, id);
                spawned.push(id);
            }
        }
        let active_id = active.and_then(|n| by_name.get(n).copied());
        let mut layout =
            saved.and_then(|sl| PaneLayout::from_saved(sl, |n| by_name.get(n).copied()));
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
            cfg.ui.active.as_deref(),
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
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (resize_tx, resize_rx) = mpsc::unbounded_channel();
        let (close_tx, close_rx) = mpsc::unbounded_channel();
        let parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            SCROLLBACK,
            term::QueryResponder::new(in_tx.clone()),
        );
        let detail = match &kind {
            SessionKind::Direct(p) => shell_label(p),
            SessionKind::Mux => "Mux session".to_string(),
        };
        match kind {
            SessionKind::Direct(p) => {
                if p.local {
                    self.rt.spawn(pty::run(
                        id,
                        p.shell.clone(),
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
        self.sessions.push(GuiSession {
            id,
            name,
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
        }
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

    fn close_session(&mut self, id: usize) {
        if let Some(s) = self.sessions.iter().find(|s| s.id == id) {
            let _ = s.close_tx.send(());
        }
        if self.selection.is_some_and(|sel| sel.session == id) {
            self.selection = None;
        }
        self.pane_geoms.remove(&id);
        self.sessions.retain(|s| s.id != id);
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

    fn persist_profiles(&mut self) -> Result<(), String> {
        let layout = self.layout.as_ref().map(|l| {
            let names: HashMap<usize, String> =
                self.sessions.iter().map(|s| (s.id, s.name.clone())).collect();
            l.to_saved(&names)
        });
        let tabs: Vec<String> = self.sessions.iter().map(|s| s.name.clone()).collect();
        let active = self
            .active
            .and_then(|id| self.sessions.iter().find(|s| s.id == id))
            .map(|s| s.name.clone());
        let ui = UiState {
            sidebar_open: Some(self.sidebar_open),
            voice_open: Some(self.voice.open),
            tabs,
            active,
            zoomed: self.zoomed,
        };
        let cfg = Config {
            ui,
            profiles: self.profiles.clone(),
            layout,
            workspaces: self.workspaces.clone(),
        };
        cfg.save(&self.cfg_path).map_err(|e| format!("{e:#}"))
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
        let mut ids: Vec<usize> = Vec::new();
        for name in &ws.sessions {
            if let Some(s) = self.sessions.iter().find(|s| s.name == *name && !s.closed) {
                if !ids.contains(&s.id) {
                    ids.push(s.id);
                }
                continue;
            }
            if let Some(pi) = self.profiles.iter().position(|p| p.name == *name) {
                let p = self.profiles[pi].clone();
                let id = self.next_id;
                self.push_session(id, p.name.clone(), SessionKind::Direct(p), Some(pi));
                ids.push(id);
            }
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
        let sessions: Vec<String> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(i, _)| ed.selected.get(*i).copied().unwrap_or(false))
            .map(|(_, p)| p.name.clone())
            .collect();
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
        let Some(profile) = self.profiles.get(pi).cloned() else {
            return;
        };
        match tmux::attach_profile(&profile, name) {
            Ok(p) => {
                let id = self.next_id;
                let sname = format!("{}:{}", profile.name, name);
                self.push_session(id, sname, SessionKind::Direct(p), Some(pi));
                self.focus_session(id);
                self.tmux_ui.open = false;
            }
            Err(e) => self.tmux_ui.error = Some(e),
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
        let ed = self.editor.as_ref().ok_or_else(|| "no editor".to_string())?;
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

    fn drain_messages(&mut self) {
        while let Ok((id, msg)) = self.out_rx.try_recv() {
            let Some(s) = self.sessions.iter_mut().find(|s| s.id == id) else {
                continue;
            };
            match msg {
                SessionMsg::Output(bytes) => {
                    s.parser.process(&bytes);
                    s.last_output = Instant::now();
                }
                SessionMsg::Status(st) => s.status = st,
                SessionMsg::Closed => s.closed = true,
            }
        }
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
            || self.tmux_ui.confirm_kill.is_some();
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
                restore: ctrl && shift && i.key_pressed(egui::Key::R),
                zoom: alt && !ctrl && !shift && i.key_pressed(egui::Key::Enter),
                select,
            }
        });
        if sc.open_palette {
            self.palette = Some(PaletteState::open());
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
        if sc.toggle_voice {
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
            if let Some(pos) = self
                .sessions
                .iter()
                .position(|s| Some(s.id) == self.active)
            {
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
        let sections: [(&str, &[(&str, &str)]); 4] = [
            (
                "Sessions & workspaces",
                &[
                    ("Ctrl+Shift+N / Ctrl+Shift+T", "New local shell session (tab)"),
                    ("Ctrl+Shift+W", "Close focused session"),
                    ("Ctrl+Tab / Ctrl+Shift+Tab", "Next / previous session"),
                    ("Ctrl+1 … Ctrl+9", "Jump to session position"),
                    ("Ctrl+B", "Show / hide sidebar"),
                    ("Ctrl+Shift+H", "Command history (Command Center)"),
                    ("Ctrl+Shift+R", "Restore saved layout & sessions"),
                    ("Ctrl+K", "Command palette"),
                ],
            ),
            (
                "Panes",
                &[
                    ("Ctrl+Shift+D", "Split focused pane side-by-side"),
                    ("Ctrl+Shift+E", "Split focused pane stacked"),
                    ("Alt+Enter", "Zoom / unzoom focused pane"),
                    ("Click pane / V H Z ×", "Focus pane / pane toolbar (split, zoom, close)"),
                    ("Drag divider", "Resize panes (layout saved automatically)"),
                ],
            ),
            (
                "Terminal & clipboard",
                &[
                    ("Drag mouse", "Select text — copies to clipboard on release"),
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
                ],
            ),
            (
                "Voice & help",
                &[
                    ("F9 (hold)", "Push-to-talk dictation → active terminal"),
                    ("Ctrl+Shift+U", "Toggle Voice panel (auto-read, reading mode)"),
                    ("Click [sessions] / tabs", "Open the sessions panel / focus a tab"),
                    ("F1", "Toggle this shortcuts panel"),
                    ("Esc", "Close this panel or any dialog"),
                ],
            ),
        ];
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
                    .color(TEXT_DIM),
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
                                    .color(ACCENT),
                            );
                            egui::Grid::new(title)
                                .num_columns(2)
                                .spacing([18.0, 5.0])
                                .show(ui, |ui| {
                                    for (keys, desc) in rows {
                                        ui.label(
                                            RichText::new(*keys)
                                                .size(11.5)
                                                .monospace()
                                                .color(TEXT),
                                        );
                                        ui.label(
                                            RichText::new(*desc)
                                                .size(11.5)
                                                .color(TEXT_DIM),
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
                                .fill(ACCENT)
                                .rounding(6.0),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                    ui.label(
                        RichText::new("Toggle with F1 · Esc closes")
                            .size(10.5)
                            .color(TEXT_FAINT),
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
        let s = self.sessions.iter().find(|s| s.id == sel.session)?;
        selection_text(s.parser.screen(), sel.anchor, sel.head)
    }

    /// Handle mouse drag selection in terminal panes: press anchors, drag
    /// extends, release auto-copies the selected text to the clipboard.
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
        {
            return;
        }
        let (pos, down, pressed, released) = ctx.input(|i| {
            (
                i.pointer.interact_pos(),
                i.pointer.primary_down(),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
            )
        });
        if pressed {
            let hit = pos.and_then(|p| {
                self.pane_geoms
                    .iter()
                    .find(|(_, g)| g.rect.contains(p))
                    .map(|(&id, &g)| (id, g.cell_at(p)))
            });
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
                    ctx.copy_text(text);
                }
            }
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        if self.editor.is_some()
            || self.confirm_delete.is_some()
            || self.voice.confirm_send.is_some()
            || self.palette.is_some()
            || self.history_ui.open
            || self.workspace_editor.is_some()
            || self.tmux_ui.open
            || self.tmux_ui.confirm_kill.is_some()
            || self.shortcuts_open
            || ctx.memory(|m| m.focused().is_some())
        {
            return;
        }
        let Some(id) = self.active else {
            return;
        };
        let Some((app_cursor, bracketed_paste)) = self
            .sessions
            .iter()
            .find(|s| s.id == id)
            .map(|s| {
                (
                    s.parser.screen().application_cursor(),
                    s.parser.screen().bracketed_paste(),
                )
            })
        else {
            return;
        };
        let events = ctx.input(|i| i.events.clone());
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
                // Ctrl+C / Ctrl+Shift+C / Ctrl+Insert. Copy when a selection
                // exists, otherwise behave like the terminal (SIGINT).
                egui::Event::Copy => {
                    if let Some(text) = self.selection_text() {
                        ctx.copy_text(text);
                    } else {
                        self.typing.reset();
                        bytes.extend_from_slice(&[0x03]);
                    }
                }
                // Ctrl+X: copy selection if any, otherwise ^X to the child.
                egui::Event::Cut => {
                    if let Some(text) = self.selection_text() {
                        ctx.copy_text(text);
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
                    let payload = normalized.replace('\n', "\r");
                    if bracketed_paste {
                        bytes.extend_from_slice(b"\x1b[200~");
                        bytes.extend_from_slice(payload.as_bytes());
                        bytes.extend_from_slice(b"\x1b[201~");
                    } else {
                        bytes.extend_from_slice(payload.as_bytes());
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if is_reserved_shortcut(key, modifiers) {
                        continue;
                    }
                    match key {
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
                        egui::Key::Tab
                        | egui::Key::ArrowLeft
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
            let session_name = self
                .sessions
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.name.clone())
                .unwrap_or_default();
            for cmd in new_commands {
                self.record_history(cmd, &session_name);
            }
        }
        if bytes.is_empty() {
            return;
        }
        self.selection = None;
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == id) {
            s.scroll = 0;
            s.parser.screen_mut().set_scrollback(0);
            let _ = s.in_tx.send(bytes);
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
                UiAction::DeleteProfile(i) => self.confirm_delete = Some(i),
                UiAction::NewProfile => self.editor = Some(EditorState::new()),
                UiAction::NewTab => self.new_local(),
                UiAction::FocusTab(id) => self.focus_session(id),
                UiAction::CloseTab(id) => self.close_session(id),
                UiAction::ToggleSidebar => {
                    self.sidebar_open = !self.sidebar_open;
                    self.persist_quiet();
                }
                UiAction::OpenPalette => self.palette = Some(PaletteState::open()),
                UiAction::ToggleVoice => {
                    self.voice.open = !self.voice.open;
                    self.persist_quiet();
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
                    self.workspace_editor = Some(WorkspaceEditor::new(self.profiles.len()));
                }
                UiAction::EditWorkspace(idx) => {
                    if let Some(ws) = self.workspaces.get(idx).cloned() {
                        self.workspace_editor = Some(WorkspaceEditor::from_workspace(
                            idx,
                            &ws,
                            &self.profiles,
                        ));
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
            }
        }
    }

    // ---- voice mode --------------------------------------------------------

    fn start_listening(&mut self) {
        if self.voice.listening {
            return;
        }
        self.voice.stt_error = None;
        match SttSession::start() {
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
            self.voice.confirm_send = Some(t);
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
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == id) {
            s.scroll = 0;
            s.parser.screen_mut().set_scrollback(0);
            let _ = s.in_tx.send(bytes);
        }
    }

    /// Per-frame voice pipeline: voice list, dictation events, push-to-talk
    /// (F9), and automatic reading of new terminal output once it goes quiet.
    fn process_voice(&mut self, ctx: &egui::Context) {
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
                    if !self.voice.transcript.is_empty()
                        && !self.voice.transcript.ends_with(' ')
                    {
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
            if let Some(id) = active {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == id) {
                    let screen = s.parser.screen().contents();
                    if !screen.trim().is_empty() {
                        voice::prime_seen(&screen, &mut s.spoken_seen);
                        s.voice_primed = true;
                    }
                }
            }
        }

        // Auto-read: speak new lines of the active session after output has
        // been idle for a moment.
        let mode = self.voice.mode;
        let muted = self.voice.muted;
        let auto_read = self.voice.auto_read;
        if auto_read && mode != ReadingMode::Off {
            let speech = if let Some(id) = active {
                if let Some(s) = self.sessions.iter_mut().find(|s| s.id == id) {
                    let screen = s.parser.screen().contents();
                    if !s.voice_primed {
                        // Prime on the first non-empty screen so the shell
                        // banner / startup output is never read aloud.
                        if !screen.trim().is_empty() {
                            voice::prime_seen(&screen, &mut s.spoken_seen);
                            s.voice_primed = true;
                        }
                        None
                    } else if !s.closed
                        && s.last_output.elapsed() >= Duration::from_millis(700)
                    {
                        voice::speakable_new_output(&screen, &mut s.spoken_seen, mode)
                    } else {
                        None
                    }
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
                    self.voice.tts.speak(text.clone(), priority, &voice_name, self.voice.rate);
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
        push("New saved session…".into(), String::new(), UiAction::NewProfile);
        push(
            format!("{} sidebar", if self.sidebar_open { "Hide" } else { "Show" }),
            "Ctrl+B".into(),
            UiAction::ToggleSidebar,
        );
        push(
            format!("{} voice panel", if self.voice.open { "Hide" } else { "Show" }),
            "Ctrl+Shift+U".into(),
            UiAction::ToggleVoice,
        );
        push("Stop speaking".into(), String::new(), UiAction::StopSpeaking);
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
            push(format!("Close {}", s.name), String::new(), UiAction::CloseTab(s.id));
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
        let profiles = self.profiles.clone();
        let workspaces = self.workspaces.clone();
        let open: Vec<bool> = profiles
            .iter()
            .enumerate()
            .map(|(i, _)| {
                self.sessions
                    .iter()
                    .any(|s| s.profile_idx == Some(i) && !s.closed)
            })
            .collect();
        let active_prof: Vec<bool> = profiles
            .iter()
            .enumerate()
            .map(|(i, _)| {
                self.sessions
                    .iter()
                    .any(|s| s.profile_idx == Some(i) && Some(s.id) == self.active)
            })
            .collect();
        let query = self.filter.trim().to_lowercase();
        let sidebar_open = self.sidebar_open;
        let active_count = self.sessions.iter().filter(|s| !s.closed).count();
        egui::SidePanel::left("session_sidebar")
            .resizable(true)
            .default_width(252.0)
            .min_width(200.0)
            .max_width(380.0)
            .frame(
                egui::Frame::none()
                    .fill(PANEL_BG)
                    .inner_margin(egui::Margin::symmetric(12.0, 12.0)),
            )
            .show_animated(ctx, sidebar_open, |ui| {
                // Brand header.
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("deckterm")
                                .size(17.0)
                                .strong()
                                .color(TEXT),
                        );
                        ui.label(
                            RichText::new("v0.1 · terminal workspace")
                                .size(10.5)
                                .color(TEXT_FAINT),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Collapse")
                                        .size(10.5)
                                        .color(TEXT_DIM),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Hide sidebar (Ctrl+B)")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleSidebar);
                        }
                    });
                });
                ui.add_space(10.0);

                // Command/search row: filter sessions or open the palette.
                ui.horizontal(|ui| {
                    let palette_btn_w = 56.0;
                    let w = (ui.available_width() - palette_btn_w - 8.0).max(80.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.filter)
                            .hint_text("Search sessions…")
                            .desired_width(w),
                    );
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Ctrl K").size(10.5).color(TEXT_DIM),
                            )
                            .fill(CARD_BG)
                            .rounding(6.0),
                        )
                        .on_hover_text("Command palette (Ctrl+K)")
                        .clicked()
                    {
                        actions.push(UiAction::OpenPalette);
                    }
                });
                ui.add_space(8.0);

                // New session button.
                if ui
                    .add_sized(
                        [ui.available_width(), 30.0],
                        egui::Button::new(RichText::new("+ New session").strong())
                            .fill(ACCENT)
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
                    if ui
                        .add_sized(
                            [w, 26.0],
                            egui::Button::new(
                                RichText::new("History").size(11.5).color(TEXT),
                            )
                            .fill(CARD_BG)
                            .rounding(6.0),
                        )
                        .on_hover_text("Command history (Ctrl+Shift+H)")
                        .clicked()
                    {
                        actions.push(UiAction::OpenHistory);
                    }
                    if ui
                        .add_sized(
                            [w, 26.0],
                            egui::Button::new(
                                RichText::new("Remote tmux").size(11.5).color(TEXT),
                            )
                            .fill(CARD_BG)
                            .rounding(6.0),
                        )
                        .on_hover_text("List/attach/kill tmux sessions on an SSH host")
                        .clicked()
                    {
                        actions.push(UiAction::OpenTmux);
                    }
                });
                ui.add_space(10.0);

                // Workspaces (project groupings).
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("WORKSPACES")
                            .size(10.5)
                            .strong()
                            .color(TEXT_FAINT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("+ Workspace")
                                        .size(10.5)
                                        .color(TEXT_DIM),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Group saved sessions into a project")
                            .clicked()
                        {
                            actions.push(UiAction::NewWorkspace);
                        }
                    });
                });
                ui.add_space(2.0);
                for (i, ws) in workspaces.iter().enumerate() {
                    draw_workspace_row(ui, ws, i, actions);
                }
                if workspaces.is_empty() {
                    ui.label(
                        RichText::new("Group sessions into a project workspace.")
                            .size(10.5)
                            .color(TEXT_FAINT),
                    );
                }
                ui.add_space(10.0);

                // Section header: SESSIONS + active count.
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("SESSIONS")
                            .size(10.5)
                            .strong()
                            .color(TEXT_FAINT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{active_count} Active"))
                                .size(10.5)
                                .color(TEXT_FAINT),
                        );
                    });
                });
                ui.add_space(4.0);

                let matches = |p: &Profile| {
                    query.is_empty()
                        || p.name.to_lowercase().contains(&query)
                        || p.host.to_lowercase().contains(&query)
                        || p.user.to_lowercase().contains(&query)
                        || shell_label(p).to_lowercase().contains(&query)
                };
                let shown = profiles.iter().filter(|p| matches(p)).count();

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if profiles.is_empty() {
                            ui.add_space(12.0);
                            ui.label(RichText::new("No saved sessions yet.").color(TEXT_DIM));
                            ui.label(
                                RichText::new("Click “+ New session” to create one.")
                                    .color(TEXT_FAINT)
                                    .size(12.0),
                            );
                        }
                        for (i, p) in profiles.iter().enumerate() {
                            if !matches(p) {
                                continue;
                            }
                            draw_session_row(
                                ui,
                                p,
                                open.get(i).copied().unwrap_or(false),
                                active_prof.get(i).copied().unwrap_or(false),
                                i,
                                actions,
                            );
                        }
                        if !profiles.is_empty() && shown == 0 {
                            ui.add_space(12.0);
                            ui.label(RichText::new("No matches.").color(TEXT_DIM));
                        }
                    });

                // Machine footer.
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("LOCAL MACHINE · WINDOWS")
                            .size(10.0)
                            .strong()
                            .color(TEXT_FAINT),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("Click to open · Edit · × delete")
                            .size(10.5)
                            .color(TEXT_FAINT),
                    );
                });
            });
    }

    fn show_tabs(&mut self, ctx: &egui::Context, actions: &mut Vec<UiAction>) {
        let tabs: Vec<(usize, String, bool, bool, bool, bool)> = self
            .sessions
            .iter()
            .map(|s| {
                (
                    s.id,
                    s.name.clone(),
                    Some(s.id) == self.active,
                    s.closed,
                    s.status.starts_with("error"),
                    s.status == "running",
                )
            })
            .collect();
        let open_count = self.sessions.iter().filter(|s| !s.closed).count();
        let sidebar_open = self.sidebar_open;
        let voice_open = self.voice.open;
        let voice_busy = self.voice.listening || self.voice.tts.is_speaking();
        egui::TopBottomPanel::top("tabs_bar")
            .frame(
                egui::Frame::none()
                    .fill(APP_BG)
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                // Row 1: workspace title + command palette entry point.
                ui.horizontal(|ui| {
                    if !sidebar_open
                        && ui
                            .add(
                                egui::Button::new(RichText::new("Sessions").size(11.5))
                                    .rounding(6.0),
                            )
                            .on_hover_text("Show sidebar (Ctrl+B)")
                            .clicked()
                    {
                        actions.push(UiAction::ToggleSidebar);
                    }
                    ui.label(
                        RichText::new("Local machine")
                            .size(15.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new(format!("· {open_count} active"))
                            .size(12.0)
                            .color(TEXT_DIM),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Search  Ctrl K")
                                        .size(11.5)
                                        .color(TEXT_DIM),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Command palette (Ctrl+K)")
                            .clicked()
                        {
                            actions.push(UiAction::OpenPalette);
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Shortcuts  F1")
                                        .size(11.5)
                                        .color(TEXT_DIM),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Keyboard shortcuts (F1)")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleShortcuts);
                        }
                        let voice_label = if voice_busy {
                            "● Voice  F9"
                        } else {
                            "Voice  F9"
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(voice_label).size(11.5).color(
                                        if voice_open { Color32::WHITE } else { TEXT_DIM },
                                    ),
                                )
                                .fill(if voice_open {
                                    ACCENT
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .rounding(14.0),
                            )
                            .on_hover_text(
                                "Voice panel (Ctrl+Shift+U) · hold F9 to talk · auto-read responses",
                            )
                            .clicked()
                        {
                            actions.push(UiAction::ToggleVoice);
                        }
                    });
                });
                ui.add_space(6.0);
                // Row 2: session chips.
                egui::ScrollArea::horizontal().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (id, name, selected, closed, error, running) in &tabs {
                            let (dot, color) = if *closed {
                                ("×", TEXT_DIM)
                            } else if *error {
                                ("●", RED)
                            } else if *running {
                                ("●", if *selected { Color32::WHITE } else { GREEN })
                            } else {
                                ("●", ORANGE)
                            };
                            let label = RichText::new(format!("{dot} {name}")).color(color);
                            let fill = if *selected { ACCENT } else { CARD_BG };
                            if ui
                                .add(
                                    egui::Button::new(label)
                                        .fill(fill)
                                        .rounding(14.0),
                                )
                                .clicked()
                            {
                                actions.push(UiAction::FocusTab(*id));
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("×")
                                            .color(Color32::from_rgb(0x9a, 0xa2, 0xb0)),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text("Close session (Ctrl+Shift+W)")
                                .clicked()
                            {
                                actions.push(UiAction::CloseTab(*id));
                            }
                            ui.add_space(6.0);
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("+ New").size(11.5).color(TEXT_DIM),
                                )
                                .frame(false),
                            )
                            .on_hover_text("New local shell (Ctrl+Shift+N)")
                            .clicked()
                        {
                            actions.push(UiAction::NewTab);
                        }
                    });
                });
            });
    }

    fn show_status(&mut self, ctx: &egui::Context) {
        let info = self.records_active_info();
        let open_count = self.sessions.iter().filter(|s| !s.closed).count();
        let detail = self
            .active
            .and_then(|id| self.sessions.iter().find(|s| s.id == id))
            .map(|s| s.detail.clone())
            .unwrap_or_else(|| "Local".into());
        let (cols, rows) = (self.last_cols, self.last_rows);
        let voice_state: Option<(String, Color32)> = if self.voice.listening {
            Some(("● Listening".into(), ACCENT))
        } else if self.voice.tts.is_speaking() {
            Some(("● Speaking".into(), GREEN))
        } else if self.voice.muted {
            Some(("● Voice muted".into(), ORANGE))
        } else {
            None
        };
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::none()
                    .fill(PANEL_BG)
                    .inner_margin(egui::Margin::symmetric(12.0, 5.0)),
            )
            .show(ctx, |ui| {
                let compact = ui.available_width() < 560.0;
                ui.horizontal(|ui| {
                    match info {
                        Some((name, status, scroll, error)) => {
                            let color = status_color(&status, error);
                            let (badge, _) = status_badge(&status, false);
                            let dot_pos = ui.cursor().left_center() + Vec2::new(4.0, 0.0);
                            ui.painter().circle_filled(dot_pos, 3.5, color);
                            ui.add_space(12.0);
                            if !compact {
                                ui.label(
                                    RichText::new(format!("Local · {detail} · Windows"))
                                        .size(11.5)
                                        .color(TEXT_DIM),
                                );
                                ui.label(RichText::new("·").size(11.5).color(TEXT_FAINT));
                            }
                            ui.label(RichText::new(name).strong().size(11.5).color(TEXT));
                            ui.label(
                                RichText::new(format!("· {badge}"))
                                    .size(11.5)
                                    .color(color),
                            );
                            if scroll > 0 && !compact {
                                ui.label(
                                    RichText::new(format!(
                                        "· scrollback +{scroll} (type to return)"
                                    ))
                                    .size(11.5)
                                    .color(ORANGE),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format!("UTF-8 · {cols}×{rows}"))
                                            .size(11.0)
                                            .color(TEXT_FAINT),
                                    );
                                    if let Some((label, color)) = &voice_state {
                                        ui.label(
                                            RichText::new(label).size(11.0).color(*color),
                                        );
                                    }
                                    if !compact {
                                        ui.label(
                                            RichText::new(format!(
                                                "Sessions: {open_count} · Ready"
                                            ))
                                            .size(11.0)
                                            .color(TEXT_DIM),
                                        );
                                    }
                                },
                            );
                        }
                        None => {
                            ui.label(
                                RichText::new("No active session")
                                    .size(11.5)
                                    .color(TEXT_DIM),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format!("UTF-8 · {cols}×{rows}"))
                                            .size(11.0)
                                            .color(TEXT_FAINT),
                                    );
                                    if let Some((label, color)) = &voice_state {
                                        ui.label(
                                            RichText::new(label).size(11.0).color(*color),
                                        );
                                    }
                                },
                            );
                        }
                    }
                });
            });
    }

    fn records_active_info(&self) -> Option<(String, String, usize, bool)> {
        let id = self.active?;
        let s = self.sessions.iter().find(|s| s.id == id)?;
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
            .frame(egui::Frame::none().fill(BG))
            .show(ctx, |ui| {
                let full = ui.available_rect_before_wrap();
                let Some(layout) = self.layout.clone() else {
                    ui.vertical_centered(|ui| {
                        ui.add_space((full.height() * 0.26).max(40.0));
                        ui.label(
                            RichText::new("No session open")
                                .size(22.0)
                                .strong()
                                .color(TEXT),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Pick a saved session from the sidebar, or open the command palette with Ctrl+K.",
                            )
                            .size(13.0)
                            .color(TEXT_DIM),
                        );
                        ui.add_space(18.0);
                        if ui
                            .add_sized(
                                [210.0, 34.0],
                                egui::Button::new(RichText::new("Open local shell").strong())
                                    .fill(ACCENT)
                                    .rounding(8.0),
                            )
                            .clicked()
                        {
                            actions.push(UiAction::NewTab);
                        }
                        ui.add_space(8.0);
                        if ui
                            .add_sized([210.0, 30.0], egui::Button::new("New saved session"))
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
                        if hovered { ACCENT } else { BORDER },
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
        let Some(idx) = self.sessions.iter().position(|s| s.id == id) else {
            return;
        };
        let (name, stat, closed, detail) = {
            let s = &self.sessions[idx];
            (s.name.clone(), s.status.clone(), s.closed, s.detail.clone())
        };
        let painter_all = ui.painter_at(full);
        painter_all.rect_filled(full, 0.0, BG);
        let header_h = if full.height() > 80.0 { 34.0 } else { 0.0 };
        let rect = if header_h > 0.0 {
            let header = Rect::from_min_size(full.min, Vec2::new(full.width(), header_h));
            painter_all.rect_filled(header, 0.0, CARD_BG);
            painter_all.line_segment(
                [
                    Pos2::new(header.left(), header.bottom() - 0.5),
                    Pos2::new(header.right(), header.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, BORDER),
            );
            let title = format!("{:02} · {name}", idx + 1);
            let galley = painter_all.layout_job(egui::text::LayoutJob::simple_singleline(
                title,
                FontId::proportional(13.0),
                TEXT,
            ));
            let title_pos =
                Pos2::new(header.left() + 12.0, header.center().y - galley.size().y * 0.5);
            let title_w = galley.size().x;
            painter_all.galley(title_pos, galley, TEXT);
            let (badge_text, badge_color) = status_badge(&stat, closed);
            let badge_rect = Rect::from_min_size(
                Pos2::new(title_pos.x + title_w + 10.0, header.center().y - 9.0),
                Vec2::new(76.0, 18.0),
            );
            painter_all.rect(
                badge_rect,
                9.0,
                badge_color.gamma_multiply(0.16),
                Stroke::new(1.0_f32, badge_color.gamma_multiply(0.55)),
            );
            painter_all.circle_filled(
                Pos2::new(badge_rect.left() + 10.0, badge_rect.center().y),
                3.0,
                badge_color,
            );
            painter_all.text(
                Pos2::new(badge_rect.left() + 18.0, badge_rect.center().y),
                Align2::LEFT_CENTER,
                &badge_text,
                FontId::proportional(10.0),
                badge_color,
            );

            // Per-pane toolbar (split / zoom / close).
            let btn_w = 22.0;
            let btn_h = 20.0;
            let gap = 4.0;
            let mut bx = header.right() - 8.0 - btn_w;
            let by = header.center().y - btn_h * 0.5;
            let defs: [(&str, &str, UiAction); 4] = [
                (
                    "×",
                    "Close session (Ctrl+Shift+W)",
                    UiAction::CloseTab(id),
                ),
                (
                    "Z",
                    "Toggle pane zoom (Alt+Enter)",
                    UiAction::ZoomPane(id),
                ),
                (
                    "H",
                    "Split stacked (Ctrl+Shift+E)",
                    UiAction::SplitPane(id, SplitDir::Horizontal),
                ),
                (
                    "V",
                    "Split side-by-side (Ctrl+Shift+D)",
                    UiAction::SplitPane(id, SplitDir::Vertical),
                ),
            ];
            let mut buttons_left = header.right() - 8.0;
            for (label, tip, act) in defs {
                let r = Rect::from_min_size(Pos2::new(bx, by), Vec2::new(btn_w, btn_h));
                buttons_left = r.left();
                let resp = ui
                    .interact(
                        r,
                        ui.id().with(("pane_btn", id, label)),
                        egui::Sense::click(),
                    )
                    .on_hover_text(tip);
                let hov = resp.hovered();
                if hov {
                    painter_all.rect(r, 4.0, ROW_HOVER, Stroke::new(1.0_f32, BORDER));
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                painter_all.text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    label,
                    FontId::proportional(11.0),
                    if hov { Color32::WHITE } else { TEXT_DIM },
                );
                if resp.clicked() {
                    actions.push(act);
                }
                bx -= btn_w + gap;
            }
            let info_right = buttons_left - 10.0;
            if info_right - header.left() > 300.0 {
                let info = if zoomed {
                    format!("● Local · {detail} · zoomed")
                } else {
                    format!("● Local · {detail}")
                };
                painter_all.text(
                    Pos2::new(info_right, header.center().y),
                    Align2::RIGHT_CENTER,
                    info,
                    FontId::proportional(11.0),
                    TEXT_DIM,
                );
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
            i.pointer.primary_pressed()
                && i.pointer
                    .hover_pos()
                    .is_some_and(|p| rect.contains(p))
        });
        if clicked_here {
            if !focused {
                actions.push(UiAction::FocusPane(id));
            }
            ui.ctx().memory_mut(|m| m.stop_text_input());
        }
        let font = FontId::monospace(FONT_SIZE);
        let (cw, ch) = ui
            .ctx()
            .fonts(|f| (f.glyph_width(&font, ' '), f.row_height(&font)));
        let cell_w = cw.max(1.0);
        let cell_h = ch.max(1.0);
        let cols = ((rect.width() / cell_w).floor() as i64).clamp(1, 1000) as u16;
        let rows = ((rect.height() / cell_h).floor() as i64).clamp(1, 1000) as u16;
        if focused {
            self.last_cols = cols;
            self.last_rows = rows;
        }
        self.pane_geoms.insert(
            id,
            PaneGeom {
                rect,
                cell_w,
                cell_h,
                cols,
                rows,
            },
        );
        let hovered = ui.input(|i| {
            i.pointer
                .hover_pos()
                .is_some_and(|p| rect.contains(p))
        });
        let wheel = ui.input(|i| i.raw_scroll_delta.y);

        let Some(s) = self.sessions.iter_mut().find(|s| s.id == id) else {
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
            let max = s.parser.screen().scrollback_len();
            if wheel > 0.0 {
                s.scroll = (s.scroll + 3).min(max);
            } else {
                s.scroll = s.scroll.saturating_sub(3);
            }
        }
        let max = s.parser.screen().scrollback_len();
        if s.scroll > max {
            s.scroll = max;
        }
        s.parser.screen_mut().set_scrollback(s.scroll);

        draw_screen(&painter, rect, s.parser.screen(), &font, cell_w, cell_h, s.scroll == 0);
        if let Some(sel) = self.selection {
            if sel.session == id {
                paint_selection(&painter, rect, cell_w, cell_h, sel);
            }
        }

        if s.closed {
            painter.rect_filled(
                rect,
                0.0,
                Color32::from_rgba_unmultiplied(0, 0, 0, 150),
            );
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
        let border_col = if focused { ACCENT } else { BORDER };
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
                        });
                    if let Some(e) = &ed.error {
                        ui.colored_label(Color32::from_rgb(255, 100, 100), format!("Error: {e}"));
                    }
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Save").strong())
                                    .fill(ACCENT)
                                    .rounding(6.0),
                            )
                            .clicked()
                        {
                            action = Some(EditorAction::Save);
                        }
                        if ui.button("Save & Open").clicked() {
                            action = Some(EditorAction::SaveOpen);
                        }
                        if ed.idx.is_some()
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Delete").color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                                    .rounding(6.0),
                                )
                                .clicked()
                        {
                            action = Some(EditorAction::Delete);
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui.button("Cancel").clicked() {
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
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Delete")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                            .rounding(6.0),
                        )
                        .clicked()
                    {
                        act = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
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

    /// Voice panel (right side): push-to-talk, transcript, TTS settings and
    /// speech queue status.
    fn show_voice_panel(&mut self, ctx: &egui::Context, actions: &mut Vec<UiAction>) {
        let open = self.voice.open;
        let target = self
            .active
            .and_then(|id| self.sessions.iter().find(|s| s.id == id))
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
                    .fill(PANEL_BG)
                    .inner_margin(egui::Margin::symmetric(12.0, 12.0)),
            )
            .show_animated(ctx, open, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Voice").size(17.0).strong().color(TEXT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Close").size(10.5).color(TEXT_DIM),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Hide voice panel (Ctrl+Shift+U)")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleVoice);
                        }
                    });
                });
                ui.label(
                    RichText::new("TermFlow Voice · local SAPI / System.Speech")
                        .size(10.5)
                        .color(TEXT_FAINT),
                );
                ui.add_space(6.0);

                let (status, color) = if self.voice.listening {
                    ("● Listening…", ACCENT)
                } else if self.voice.tts.is_speaking() {
                    ("● Speaking…", GREEN)
                } else if self.voice.muted {
                    ("● Paused (muted)", ORANGE)
                } else {
                    ("● Ready", GREEN)
                };
                ui.label(RichText::new(status).size(12.0).color(color));
                ui.label(
                    RichText::new(format!("Target: {target}"))
                        .size(11.0)
                        .color(TEXT_DIM),
                );
                ui.add_space(8.0);

                // Push to talk.
                if self.voice.listening {
                    if ui
                        .add_sized(
                            [ui.available_width(), 32.0],
                            egui::Button::new(RichText::new("■ Stop listening").strong())
                                .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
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
                            .color(TEXT_DIM),
                    );
                } else if ui
                    .add_sized(
                        [ui.available_width(), 32.0],
                        egui::Button::new(RichText::new("Start listening  (hold F9)").strong())
                            .fill(ACCENT)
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
                                        .color(RED),
                                )
                                .wrap(),
                            );
                        });
                }
                ui.add_space(8.0);

                // Transcript.
                ui.label(
                    RichText::new("VOICE TRANSCRIPT")
                        .size(10.5)
                        .strong()
                        .color(TEXT_FAINT),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut self.voice.transcript)
                        .hint_text("Say something, or type a prompt/command here…")
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Send to terminal").strong())
                                .fill(ACCENT)
                                .rounding(6.0),
                        )
                        .clicked()
                    {
                        send_req = true;
                    }
                    if ui.button("Clear").clicked() {
                        self.voice.transcript.clear();
                    }
                });
                ui.checkbox(&mut self.voice.auto_send, "Auto-send recognized speech");
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                // Speech output settings.
                ui.label(
                    RichText::new("SPEECH OUTPUT")
                        .size(10.5)
                        .strong()
                        .color(TEXT_FAINT),
                );
                ui.checkbox(&mut self.voice.auto_read, "Auto-read responses (active session)");
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Reading mode").size(11.5).color(TEXT_DIM));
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
                    ui.label(RichText::new("Voice").size(11.5).color(TEXT_DIM));
                    let selected = if self.voice.selected_voice.is_empty() {
                        "System default".to_string()
                    } else {
                        self.voice.selected_voice.clone()
                    };
                    egui::ComboBox::from_id_salt("voice_select")
                        .selected_text(selected)
                        .width(190.0)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    self.voice.selected_voice.is_empty(),
                                    "System default",
                                )
                                .clicked()
                            {
                                self.voice.selected_voice.clear();
                            }
                            for v in &self.voice.voices {
                                if ui
                                    .selectable_label(self.voice.selected_voice == *v, v)
                                    .clicked()
                                {
                                    self.voice.selected_voice = v.clone();
                                }
                            }
                        });
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Speed").size(11.5).color(TEXT_DIM));
                    ui.add(egui::Slider::new(&mut self.voice.rate, -5..=5));
                });
                ui.horizontal(|ui| {
                    if ui.button("Test voice").clicked() {
                        test_req = true;
                    }
                    if ui.button("Stop speaking").clicked() {
                        stop_speech_req = true;
                    }
                });
                ui.checkbox(&mut self.voice.muted, "Mute / pause automatic speech");

                let pending = self.voice.tts.pending();
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Speech queue: {pending} pending"))
                        .size(11.0)
                        .color(TEXT_DIM),
                );
                if let Some(cur) = self.voice.tts.current() {
                    ui.label(
                        RichText::new(format!("Speaking: {}", truncate_chars(&cur, 90)))
                            .size(11.0)
                            .color(GREEN),
                    );
                }
                if let Some(last) = &self.voice.last_spoken {
                    ui.label(
                        RichText::new(format!("Last read: {}", truncate_chars(last, 110)))
                            .size(10.5)
                            .color(TEXT_FAINT),
                    );
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "F9 hold = push to talk · code/diffs/logs are skipped · approval requests jump the queue",
                    )
                    .size(10.0)
                    .color(TEXT_FAINT),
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
                "TermFlow voice test. Ready.",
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
                        .color(ORANGE),
                );
                ui.add_space(4.0);
                ui.label(RichText::new(&text).monospace().color(TEXT));
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Confirm before sending it to the active terminal.")
                        .size(11.5)
                        .color(TEXT_DIM),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Run command")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                            .rounding(6.0),
                        )
                        .clicked()
                    {
                        act = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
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
                        .fill(CARD_BG)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .rounding(10.0)
                        .inner_margin(egui::Margin::same(12.0))
                        .show(ui, |ui| {
                            ui.set_width(620.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Command History")
                                        .size(15.0)
                                        .strong()
                                        .color(TEXT),
                                );
                                ui.label(
                                    RichText::new(format!("{} entries", rows.len()))
                                        .size(11.0)
                                        .color(TEXT_FAINT),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("Clear")
                                                        .size(11.0)
                                                        .color(TEXT_DIM),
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
                                .color(TEXT_FAINT),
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
                                            .color(TEXT_DIM),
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
        {
            let ed = self.workspace_editor.as_mut().unwrap();
            let title = if ed.idx.is_some() {
                "Edit workspace"
            } else {
                "New workspace"
            };
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .default_width(430.0)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("Project name");
                    ui.add(
                        egui::TextEdit::singleline(&mut ed.name)
                            .hint_text("e.g. Stock Analysis")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("SESSIONS (opened together as a split layout)")
                            .size(10.5)
                            .strong()
                            .color(TEXT_FAINT),
                    );
                    if ed.selected.len() != profiles.len() {
                        ed.selected.resize(profiles.len(), false);
                    }
                    egui::ScrollArea::vertical()
                        .max_height(200.0)
                        .show(ui, |ui| {
                            if profiles.is_empty() {
                                ui.label(
                                    RichText::new(
                                        "No saved sessions yet — create one first.",
                                    )
                                    .size(11.5)
                                    .color(TEXT_DIM),
                                );
                            }
                            for (i, p) in profiles.iter().enumerate() {
                                ui.checkbox(
                                    &mut ed.selected[i],
                                    format!("{} · {}", p.name, shell_label(p)),
                                );
                            }
                        });
                    if let Some(e) = &ed.error {
                        ui.colored_label(RED, format!("Error: {e}"));
                    }
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Save").strong())
                                    .fill(ACCENT)
                                    .rounding(6.0),
                            )
                            .clicked()
                        {
                            action = Some(EditorAction::Save);
                        }
                        if ui.button("Save & Open").clicked() {
                            action = Some(EditorAction::SaveOpen);
                        }
                        if ed.idx.is_some()
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Delete").color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(0x9b, 0x2c, 0x2c))
                                    .rounding(6.0),
                                )
                                .clicked()
                        {
                            action = Some(EditorAction::Delete);
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui.button("Cancel").clicked() {
                                    action = Some(EditorAction::Cancel);
                                }
                            },
                        );
                    });
                });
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
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.tmux_ui.open = false;
            return;
        }
        let ssh_profiles: Vec<(usize, String, String)> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.local)
            .map(|(i, p)| (i, p.name.clone(), format!("{}@{}:{}", p.user, p.host, p.port)))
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
                        .color(TEXT_FAINT),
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
                        if ui.button("Refresh").clicked() {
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
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Create").strong())
                                    .fill(ACCENT)
                                    .rounding(6.0),
                            )
                            .clicked()
                        {
                            create_req = true;
                        }
                        if tui.loading {
                            ui.spinner();
                            ui.label(RichText::new("working…").size(11.0).color(TEXT_DIM));
                        }
                    });
                    if let Some(err) = &tui.error {
                        ui.add_space(4.0);
                        ui.colored_label(RED, format!("tmux: {err}"));
                    }
                    ui.add_space(6.0);
                    ui.separator();
                    if tui.sessions.is_empty() && !tui.loading && tui.error.is_none() {
                        ui.label(
                            RichText::new("No tmux sessions reported.").size(12.0).color(TEXT_DIM),
                        );
                    }
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for s in &tui.sessions {
                                ui.horizontal(|ui| {
                                    let attached = if s.attached { " · attached" } else { "" };
                                    ui.label(
                                        RichText::new(&s.name).monospace().size(12.5).color(TEXT),
                                    );
                                    ui.label(
                                        RichText::new(format!("{} window(s){attached}", s.windows))
                                            .size(10.5)
                                            .color(TEXT_DIM),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Kill")
                                                            .size(11.0)
                                                            .color(RED),
                                                    )
                                                    .frame(false),
                                                )
                                                .on_hover_text("tmux kill-session")
                                                .clicked()
                                            {
                                                kill_req = Some(s.name.clone());
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Attach")
                                                            .strong()
                                                            .size(11.0),
                                                    )
                                                    .fill(ACCENT)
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
                            .color(TEXT_FAINT),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Close").clicked() {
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
                    if ui.button("Cancel").clicked() {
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
                    .fill(CARD_BG)
                    .stroke(Stroke::new(1.0_f32, BORDER))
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
                                .on_hover_text(
                                    "Esc to close · ↑/↓ to navigate · Enter to run",
                                );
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
                                            .color(TEXT_DIM),
                                    );
                                }
                                for (i, it) in items.iter().enumerate() {
                                    let selected = i == sel;
                                    let frame = egui::Frame::none()
                                        .fill(if selected {
                                            ROW_ACTIVE
                                        } else {
                                            Color32::TRANSPARENT
                                        })
                                        .rounding(6.0)
                                        .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new(&it.label).size(13.0).color(
                                                        if selected {
                                                            Color32::WHITE
                                                        } else {
                                                            Color32::from_rgb(0xc9, 0xd3, 0xdf)
                                                        },
                                                    ),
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
                                                                    .color(TEXT_FAINT),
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
                                        ui.ctx()
                                            .set_cursor_icon(egui::CursorIcon::PointingHand);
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
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages();
        // Keep output responsive while any session is live.
        if self.sessions.iter().any(|s| !s.closed) {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        // Keep timers (push-to-talk release, dictation, speech) responsive even
        // when no session is live.
        if self.voice.listening {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.voice.ptt_release_at.is_some() || self.voice.tts.is_speaking() {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
        if self.tmux_ui.loading {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        self.poll_tmux();
        self.process_voice(ctx);
        self.handle_shortcuts(ctx);
        self.handle_terminal_mouse(ctx);
        self.handle_input(ctx);

        let mut actions: Vec<UiAction> = Vec::new();
        self.show_sidebar(ctx, &mut actions);
        self.show_voice_panel(ctx, &mut actions);
        self.show_tabs(ctx, &mut actions);
        self.show_status(ctx);
        self.apply_actions(actions);
        let mut central_actions: Vec<UiAction> = Vec::new();
        // Only currently visible panes may receive pointer selection; stale
        // rects from background tabs must not win hit testing.
        self.pane_geoms.clear();
        self.show_terminal(ctx, &mut central_actions);
        self.apply_actions(central_actions);
        self.show_editor(ctx);
        self.show_confirm_delete(ctx);
        self.show_confirm_send(ctx);
        self.show_palette(ctx);
        self.show_history(ctx);
        self.show_workspace_editor(ctx);
        self.show_tmux_dialog(ctx);
        self.show_confirm_tmux_kill(ctx);
        self.show_shortcuts(ctx);
    }

    /// Save the running state (open tabs, layout, focus, panels) when the app
    /// exits; the next launch restores it.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist_quiet();
    }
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
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Paint the translucent highlight of a terminal selection.
fn paint_selection(
    painter: &egui::Painter,
    rect: Rect,
    cell_w: f32,
    cell_h: f32,
    sel: Selection,
) {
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

    // Backgrounds: coalesce horizontal runs that share a background color.
    for y in 0..rows {
        let y_px = origin.y + y as f32 * cell_h;
        if y_px >= rect.bottom() {
            break;
        }
        let mut x = 0u16;
        while x < cols {
            let x_px = origin.x + x as f32 * cell_w;
            if x_px >= rect.right() {
                break;
            }
            let Some(cell) = screen.cell(y, x) else {
                x += 1;
                continue;
            };
            let (_, bg) = cell_colors(cell);
            if bg == BG {
                x += 1;
                continue;
            }
            let start = x;
            let mut end = x + 1;
            while end < cols {
                match screen.cell(y, end) {
                    Some(c2) if cell_colors(c2).1 == bg => end += 1,
                    _ => break,
                }
            }
            let r = Rect::from_min_size(
                Pos2::new(origin.x + start as f32 * cell_w, y_px),
                Vec2::new((end - start) as f32 * cell_w, cell_h),
            );
            painter.rect_filled(r, 0.0, bg);
            x = end;
        }
    }

    // Glyphs, cell by cell (empty/space cells only contribute background).
    for y in 0..rows {
        let y_px = origin.y + y as f32 * cell_h;
        if y_px >= rect.bottom() {
            break;
        }
        for x in 0..cols {
            let x_px = origin.x + x as f32 * cell_w;
            if x_px >= rect.right() {
                break;
            }
            let Some(cell) = screen.cell(y, x) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let contents = cell.contents();
            if contents.is_empty() || contents == " " {
                continue;
            }
            let (fg, _) = cell_colors(cell);
            let color = if cell.dim() {
                fg.gamma_multiply(0.6)
            } else {
                fg
            };
            let pos = Pos2::new(x_px, y_px + cell_h * 0.5);
            painter.text(pos, Align2::LEFT_CENTER, contents, font.clone(), color);
            if cell.bold() {
                painter.text(
                    Pos2::new(x_px + 0.6, pos.y),
                    Align2::LEFT_CENTER,
                    contents,
                    font.clone(),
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
    }

    // Cursor (only in live view, never while scrolled into scrollback).
    let (crow, ccol) = screen.cursor_position();
    if live_view && !screen.hide_cursor() && crow < rows && ccol < cols {
        let cr = Rect::from_min_size(
            Pos2::new(origin.x + ccol as f32 * cell_w, origin.y + crow as f32 * cell_h),
            Vec2::new(cell_w, cell_h),
        );
        painter.rect_filled(cr, 0.0, Color32::from_rgba_unmultiplied(0xe6, 0xed, 0xf3, 150));
    }
}

/// One saved-session row in the sidebar: status dot, name, subtitle (host or
/// local shell), and Edit / × action buttons.
fn draw_session_row(
    ui: &mut egui::Ui,
    p: &Profile,
    is_open: bool,
    is_active: bool,
    idx: usize,
    actions: &mut Vec<UiAction>,
) {
    let row_h = 46.0;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), egui::Sense::click());
    let row_hovered = ui.rect_contains_pointer(rect);
    if is_active {
        ui.painter().rect_filled(rect, 6.0, ROW_ACTIVE);
        let bar = Rect::from_min_size(
            Pos2::new(rect.left(), rect.top() + 7.0),
            Vec2::new(3.0, row_h - 14.0),
        );
        ui.painter().rect_filled(bar, 1.5, ACCENT);
    } else if row_hovered {
        ui.painter().rect_filled(rect, 6.0, ROW_HOVER);
    }

    let dot = Pos2::new(rect.left() + 15.0, rect.center().y);
    let dot_color = if is_open {
        GREEN
    } else {
        Color32::from_rgb(0x5c, 0x63, 0x70)
    };
    ui.painter().circle_filled(dot, 4.0, dot_color);

    let text_left = rect.left() + 28.0;
    let btn_area = 66.0;
    let max_chars = (((rect.right() - btn_area - text_left) / 7.6).floor() as usize).max(4);
    let name = truncate_chars(&p.name, max_chars);
    let name_color = if is_active {
        Color32::from_rgb(0xf5, 0xf8, 0xff)
    } else {
        Color32::from_rgb(0xd8, 0xdd, 0xe6)
    };
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 15.0),
        Align2::LEFT_CENTER,
        &name,
        FontId::proportional(13.5),
        name_color,
    );

    let sub = shell_label(p);
    let max_sub = (((rect.right() - btn_area - text_left) / 6.3).floor() as usize).max(4);
    let sub = truncate_chars(&sub, max_sub);
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 32.0),
        Align2::LEFT_CENTER,
        &sub,
        FontId::proportional(10.5),
        TEXT_DIM,
    );

    let by = rect.center().y - 10.0;
    let del_rect = Rect::from_min_size(
        Pos2::new(rect.right() - 24.0, by),
        Vec2::new(22.0, 20.0),
    );
    let edit_rect = Rect::from_min_size(
        Pos2::new(rect.right() - 58.0, by),
        Vec2::new(33.0, 20.0),
    );
    let mut del_clicked = false;
    let mut edit_clicked = false;
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        let del = ui
            .put(
                del_rect,
                egui::Button::new(
                    RichText::new("×")
                        .size(15.0)
                        .color(Color32::from_rgb(0xd0, 0xd6, 0xe0)),
                )
                .frame(false),
            )
            .on_hover_text("Delete saved session");
        let edit = ui
            .put(
                edit_rect,
                egui::Button::new(
                    RichText::new("Edit")
                        .size(10.5)
                        .color(Color32::from_rgb(0xd0, 0xd6, 0xe0)),
                )
                .frame(false),
            )
            .on_hover_text("Edit saved session");
        del_clicked = del.clicked();
        edit_clicked = edit.clicked();
    });

    if del_clicked {
        actions.push(UiAction::DeleteProfile(idx));
    } else if edit_clicked {
        actions.push(UiAction::EditProfile(idx));
    } else if resp.clicked() {
        actions.push(UiAction::OpenProfile(idx));
    }
    ui.add_space(2.0);
}

/// One workspace row in the sidebar: name, session-count subtitle, Edit / ×.
fn draw_workspace_row(
    ui: &mut egui::Ui,
    ws: &Workspace,
    idx: usize,
    actions: &mut Vec<UiAction>,
) {
    let row_h = 40.0;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), egui::Sense::click());
    let hovered = ui.rect_contains_pointer(rect);
    if hovered {
        ui.painter().rect_filled(rect, 6.0, ROW_HOVER);
    }
    let text_left = rect.left() + 10.0;
    let btn_area = 62.0;
    let max_chars = (((rect.right() - btn_area - text_left) / 7.2).floor() as usize).max(4);
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 13.0),
        Align2::LEFT_CENTER,
        truncate_chars(&ws.name, max_chars),
        FontId::proportional(12.5),
        Color32::from_rgb(0xd8, 0xdd, 0xe6),
    );
    let sub = if ws.sessions.is_empty() {
        "no sessions".to_string()
    } else {
        format!("{} sessions · {}", ws.sessions.len(), ws.sessions.join(", "))
    };
    let max_sub = (((rect.right() - btn_area - text_left) / 6.0).floor() as usize).max(4);
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 28.0),
        Align2::LEFT_CENTER,
        truncate_chars(&sub, max_sub),
        FontId::proportional(10.0),
        TEXT_DIM,
    );
    let by = rect.center().y - 10.0;
    let del_rect = Rect::from_min_size(Pos2::new(rect.right() - 24.0, by), Vec2::new(22.0, 20.0));
    let edit_rect =
        Rect::from_min_size(Pos2::new(rect.right() - 56.0, by), Vec2::new(30.0, 20.0));
    let mut del_clicked = false;
    let mut edit_clicked = false;
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        let del = ui
            .put(
                del_rect,
                egui::Button::new(
                    RichText::new("×")
                        .size(15.0)
                        .color(Color32::from_rgb(0xd0, 0xd6, 0xe0)),
                )
                .frame(false),
            )
            .on_hover_text("Delete workspace");
        let edit = ui
            .put(
                edit_rect,
                egui::Button::new(
                    RichText::new("Edit")
                        .size(10.0)
                        .color(Color32::from_rgb(0xd0, 0xd6, 0xe0)),
                )
                .frame(false),
            )
            .on_hover_text("Edit workspace");
        del_clicked = del.clicked();
        edit_clicked = edit.clicked();
    });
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
        ui.painter().rect_filled(rect, 6.0, ROW_ACTIVE);
    } else if hovered {
        ui.painter().rect_filled(rect, 6.0, ROW_HOVER);
    }
    let text_left = rect.left() + 34.0;
    let right_btn = 24.0;
    let max_cmd = (((rect.right() - right_btn - text_left) / 7.3).floor() as usize).max(8);
    ui.painter().text(
        Pos2::new(text_left, rect.top() + 13.0),
        Align2::LEFT_CENTER,
        truncate_chars(&row.command.replace('\n', " "), max_cmd),
        FontId::monospace(11.5),
        if selected {
            Color32::WHITE
        } else {
            Color32::from_rgb(0xc9, 0xd3, 0xdf)
        },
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
        TEXT_FAINT,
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
                        .color(if row.favorite { ORANGE } else { TEXT_FAINT }),
                )
                .frame(false),
            )
            .on_hover_text("Toggle favorite");
        let del = ui
            .put(
                del_rect,
                egui::Button::new(RichText::new("×").size(14.0).color(TEXT_DIM)).frame(false),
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
        K::T | K::N | K::W | K::D | K::E | K::R | K::H | K::U => mods.shift,
        K::Num1 | K::Num2 | K::Num3 | K::Num4 | K::Num5 | K::Num6 | K::Num7 | K::Num8
        | K::Num9 => !mods.shift,
        _ => false,
    }
}

/// Encode an egui key press as the byte sequence a terminal child expects.
/// Printable characters without Ctrl are delivered through `Event::Text`
/// instead, so they return `None` here.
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
        K::A | K::B | K::C | K::D | K::E | K::F | K::G | K::H | K::I | K::J | K::K | K::L
        | K::M | K::N | K::O | K::P | K::Q | K::R | K::S | K::T | K::U | K::V | K::W
        | K::X | K::Y | K::Z => {
            if !ctrl {
                return None;
            }
            let name = format!("{key:?}");
            let b = *name.as_bytes().first()?;
            out.push(b.to_ascii_lowercase() & 0x1f);
        }
        K::Num0 | K::Num1 | K::Num2 | K::Num3 | K::Num4 | K::Num5 | K::Num6 | K::Num7
        | K::Num8 | K::Num9 => {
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
            configure_style(&cc.egui_ctx);
            let app = GuiApp::new(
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
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_cube_and_grayscale() {
        // 16 = black cube corner, 231 = white cube corner, 232/255 gray ends.
        assert_eq!(idx_to_color(16), Color32::from_rgb(0, 0, 0));
        assert_eq!(idx_to_color(231), Color32::from_rgb(255, 255, 255));
        assert_eq!(idx_to_color(232), Color32::from_rgb(8, 8, 8));
        assert_eq!(idx_to_color(255), Color32::from_rgb(238, 238, 238));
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
            host: if local { "local".into() } else { "10.0.0.5".into() },
            user: "ubuntu".into(),
            port: 22,
            key: None,
            password: None,
            command: None,
            shell: shell.map(str::to_string),
            local,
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
        let cfg = std::env::temp_dir().join(format!(
            "deckterm-gui-test-{}.toml",
            std::process::id()
        ));
        let app = GuiApp::new(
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
        assert!(all.iter().any(|i| i.label == "Hide voice panel"));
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
        assert!(all
            .iter()
            .any(|i| i.label.starts_with("Open saved session:")));
        let loc = app.palette_items("loc");
        assert!(loc.iter().any(|i| i.label == "New local session"));
        assert!(loc
            .iter()
            .all(|i| fuzzy_match(&i.label.to_lowercase(), "loc")));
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
            }),
        }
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
        assert_eq!(saved.names().len(), 2);
        assert_eq!(saved.names()[0], "ps");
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
            a: Box::new(SavedLayout::Leaf {
                name: "ps".into(),
            }),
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
            a: Box::new(SavedLayout::Leaf {
                name: "ps".into(),
            }),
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
        // Re-running a destructive command asks for confirmation instead of
        // sending it straight to the terminal.
        app.submit_voice_text("rm -rf /tmp/x".into());
        assert_eq!(app.voice.confirm_send.as_deref(), Some("rm -rf /tmp/x"));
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
        ed.selected = vec![true, true, false];
        app.workspace_editor = Some(ed);
        let idx = app.apply_workspace_editor().unwrap();
        assert_eq!(idx, 0);
        assert_eq!(app.workspaces[0].name, "Stock Analysis");
        assert_eq!(app.workspaces[0].sessions, vec!["ps", "ps2"]);
        app.workspace_editor = None;
        // Persisted to config.toml.
        let loaded = Config::load(&cfg).unwrap();
        assert_eq!(loaded.workspaces.len(), 1);
        assert_eq!(loaded.workspaces[0].sessions, vec!["ps", "ps2"]);
        // Opening the workspace spawns both sessions in a split layout and
        // saves the layout too.
        app.open_workspace(0);
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(app.layout.as_ref().unwrap().ids().len(), 2);
        let reloaded = Config::load(&cfg).unwrap();
        let saved = reloaded.layout.expect("workspace layout saved");
        assert_eq!(saved.names(), vec!["ps", "ps2"]);
        let _ = std::fs::remove_file(&cfg);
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
        assert_eq!(loaded.ui.tabs, vec!["ps", "ps2", "cmd", "local4"]);
        assert_eq!(loaded.ui.active.as_deref(), Some("ps2"));
        assert!(loaded.ui.zoomed);
        assert_eq!(loaded.ui.sidebar_open, Some(false));
        assert_eq!(loaded.ui.voice_open, Some(false));
        let saved_layout = loaded.layout.clone().expect("layout saved");
        assert_eq!(saved_layout.names(), vec!["ps", "ps2"]);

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
        let (kind, idx) = app.resolve_saved_session("ec2:claude").expect("resolves");
        assert_eq!(idx, Some(0));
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
        assert!(is_reserved_shortcut(
            egui::Key::Enter,
            egui::Modifiers::ALT
        ));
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
        assert_eq!(encode_key(egui::Key::Backspace, none, false), Some(vec![0x7f]));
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
}
