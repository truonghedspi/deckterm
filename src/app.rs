//! Application state, event loop, and rendering.

use std::num::NonZeroU16;
use std::path::PathBuf;

use anyhow::Result;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use tokio::sync::mpsc;
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

use crate::config::{Config, Profile};
use crate::key::{self, TermModes};
use crate::layout::{Layout, layout_rects, remove_leaf, replace_leaf, split_leaf, swap_leaf};
use crate::ssh;
use crate::term;
use crate::view;

const SCROLLBACK: usize = 10_000;

/// Messages a session task sends back to the UI.
pub enum SessionMsg {
    Output(Vec<u8>),
    Status(String),
    Closed,
}

struct Session {
    id: usize,
    name: String,
    status: String,
    parser: vt100::Parser<term::QueryResponder>,
    in_tx: mpsc::UnboundedSender<Vec<u8>>,
    resize_tx: mpsc::UnboundedSender<(u32, u32)>,
    /// Explicitly kill this session (used by the mux proxy to distinguish a
    /// tab close from a UI detach).
    close_tx: mpsc::UnboundedSender<()>,
    /// Scrollback offset: 0 = live view, N = N lines scrolled up.
    scroll: usize,
    closed: bool,
}

/// Incremental scrollback search state.
struct Search {
    query: String,
    /// Combined line indices (oldest-first) that match `query`.
    matches: Vec<usize>,
    /// Index into `matches`; `usize::MAX` = nothing selected yet.
    current: usize,
}

impl Search {
    fn new() -> Self {
        Self {
            query: String::new(),
            matches: Vec::new(),
            current: usize::MAX,
        }
    }
}

/// Is `(col, row)` inside `r`?
fn in_rect(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.right() && row >= r.y && row < r.bottom()
}

/// Clickable buttons in the profile editor dialog.
#[derive(Clone, Copy)]
enum EditorBtn {
    Save,
    Delete,
    Open,
    Cancel,
}

/// Working copy of a saved-session profile edited in the session manager.
struct ProfileEditor {
    /// Index into `App::profiles` when editing; `None` for a new profile.
    idx: Option<usize>,
    name: String,
    host: String,
    user: String,
    port: String,
    key: String,
    password: String,
    command: String,
    shell: String,
    local: bool,
    /// Focused field (0..=7 text fields, 8 = the `local` checkbox).
    field: usize,
    error: Option<String>,
}

const EDITOR_FIELDS: usize = 9;

impl ProfileEditor {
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
            local: false,
            field: 0,
            error: None,
        }
    }

    fn from_profile(idx: Option<usize>, p: &Profile) -> Self {
        Self {
            idx,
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
            local: p.local,
            field: 0,
            error: None,
        }
    }

    fn text(&self, i: usize) -> &String {
        match i {
            0 => &self.name,
            1 => &self.host,
            2 => &self.user,
            3 => &self.port,
            4 => &self.key,
            5 => &self.password,
            6 => &self.command,
            7 => &self.shell,
            _ => &self.name,
        }
    }

    fn text_mut(&mut self, i: usize) -> &mut String {
        match i {
            0 => &mut self.name,
            1 => &mut self.host,
            2 => &mut self.user,
            3 => &mut self.port,
            4 => &mut self.key,
            5 => &mut self.password,
            6 => &mut self.command,
            7 => &mut self.shell,
            _ => &mut self.name,
        }
    }

    fn to_profile(&self) -> std::result::Result<Profile, String> {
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
        Ok(Profile {
            name,
            host,
            user,
            port,
            key: opt(&self.key).map(PathBuf::from),
            password: opt(&self.password),
            command: opt(&self.command),
            shell: opt(&self.shell),
            local: self.local,
            env: Default::default(),
            environment: None,
            start_dir: None,
        })
    }
}

fn search_matches(lines: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let q = query.to_lowercase();
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.to_lowercase().contains(&q))
        .map(|(i, _)| i)
        .collect()
}

/// A syntax-highlighted file opened for viewing.
struct Viewer {
    path: String,
    lang: String,
    lines: Vec<view::ViewLine>,
    bg: Color,
    scroll: usize,
    error: Option<String>,
}

/// Where a session's bytes come from.
pub enum SessionKind {
    /// Owned by this process: a local PTY or SSH connection.
    Direct(Profile),
    /// Proxied to a mux daemon.
    Mux,
}

/// A session to open at startup.
pub struct SessionSpec {
    pub id: usize,
    pub name: String,
    pub kind: SessionKind,
}

pub struct App {
    sessions: Vec<Session>,
    /// Session id of the focused pane (input goes here).
    focus: usize,
    /// Tiling layout over session ids; every visible pane is a leaf.
    layout: Layout,
    /// Zoom target: when set, that session fills the screen alone.
    zoom: Option<usize>,
    /// Mux daemon address; when set, sessions proxy to it instead of running
    /// locally.
    mux_addr: Option<String>,
    /// Local shell for new tabs/splits (from `--shell` or a `local` profile).
    default_shell: Option<String>,
    /// Monotonic id for the next spawned session (ids are stable across
    /// closes, so a session task's messages always find their Session).
    next_id: usize,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
    input_tx: mpsc::UnboundedSender<Event>,
    input_rx: mpsc::UnboundedReceiver<Event>,
    out_rx: mpsc::UnboundedReceiver<(usize, SessionMsg)>,
    out_done: bool,
    leader: bool,
    show_help: bool,
    search: Option<Search>,
    open_prompt: Option<String>,
    viewer: Option<Viewer>,
    quitting: bool,
    last_area: Option<Rect>,
    /// All saved session profiles (shown in the sidebar, edited in the dialog).
    profiles: Vec<Profile>,
    /// Where `profiles` is persisted (config.toml).
    cfg_path: PathBuf,
    /// Whether the saved-sessions sidebar is visible.
    sidebar: bool,
    /// Sidebar row name rects (profile index, rect).
    sidebar_rows: Vec<(usize, Rect)>,
    /// Sidebar per-row `e` (edit) rects.
    sidebar_edit: Vec<(usize, Rect)>,
    /// Sidebar per-row `×` (delete) rects.
    sidebar_del: Vec<(usize, Rect)>,
    /// Sidebar `[+ New]` button rect.
    sidebar_new: Option<Rect>,
    /// Profile editor dialog state.
    editor: Option<ProfileEditor>,
    /// Editor footer button rects.
    editor_buttons: Vec<(EditorBtn, Rect)>,
    /// Editor field row rects (field index, rect) for click-to-focus.
    editor_fields: Vec<(usize, Rect)>,
    /// Clickable [sidebar] toggle button rect in the status bar.
    sidebar_toggle_rect: Option<Rect>,
    /// Last rendered pane rects (click-to-focus).
    pane_rects: Vec<(usize, Rect)>,
    /// Last rendered session-tab rects in the status bar (click-to-focus).
    tab_rects: Vec<(usize, Rect)>,
    /// Clickable [+ new] button rect in the status bar (new saved session).
    new_btn_rect: Option<Rect>,
}

impl App {
    pub fn new(
        specs: Vec<SessionSpec>,
        mux_addr: Option<String>,
        default_shell: Option<String>,
        profiles: Vec<Profile>,
        cfg_path: PathBuf,
    ) -> Self {
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (out_tx, out_rx) = mpsc::unbounded_channel();

        let mut sessions = Vec::with_capacity(specs.len());
        for spec in specs {
            sessions.push(Self::make_session(spec, &out_tx, mux_addr.as_deref()));
        }
        let next_id = sessions.iter().map(|s| s.id).max().map_or(0, |m| m + 1);
        let layout = sessions
            .first()
            .map_or(Layout::leaf(0), |s| Layout::leaf(s.id));
        let focus = sessions.first().map_or(0, |s| s.id);

        Self {
            sessions,
            focus,
            layout,
            zoom: None,
            mux_addr,
            default_shell,
            next_id,
            out_tx,
            input_tx,
            input_rx,
            out_rx,
            out_done: false,
            leader: false,
            show_help: false,
            search: None,
            open_prompt: None,
            viewer: None,
            quitting: false,
            last_area: None,
            profiles,
            cfg_path,
            sidebar: true,
            sidebar_rows: Vec::new(),
            sidebar_edit: Vec::new(),
            sidebar_del: Vec::new(),
            sidebar_new: None,
            editor: None,
            editor_buttons: Vec::new(),
            editor_fields: Vec::new(),
            sidebar_toggle_rect: None,
            pane_rects: Vec::new(),
            tab_rects: Vec::new(),
            new_btn_rect: None,
        }
    }

    /// Build one session, spawning its SSH/PTY task. `out_tx` is cloned into
    /// the task so it can report output/status/close back to the UI.
    fn make_session(
        spec: SessionSpec,
        out_tx: &mpsc::UnboundedSender<(usize, SessionMsg)>,
        mux_addr: Option<&str>,
    ) -> Session {
        let SessionSpec { id, name, kind } = spec;
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (resize_tx, resize_rx) = mpsc::unbounded_channel();
        let (close_tx, close_rx) = mpsc::unbounded_channel();
        let parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            SCROLLBACK,
            term::QueryResponder::new(in_tx.clone()),
        );
        match kind {
            SessionKind::Direct(p) => {
                if p.local {
                    tokio::spawn(crate::pty::run(
                        id,
                        p.shell.clone(),
                        out_tx.clone(),
                        in_rx,
                        resize_rx,
                    ));
                } else {
                    tokio::spawn(ssh::run(p, id, out_tx.clone(), in_rx, resize_rx));
                }
            }
            SessionKind::Mux => {
                let addr = mux_addr.unwrap_or_default().to_string();
                tokio::spawn(crate::mux::proxy_run(
                    id,
                    addr,
                    out_tx.clone(),
                    in_rx,
                    resize_rx,
                    close_rx,
                ));
            }
        }
        Session {
            id,
            name,
            status: "starting".into(),
            parser,
            in_tx,
            resize_tx,
            close_tx,
            scroll: 0,
            closed: false,
        }
    }

    fn local_profile(&self, id: usize) -> Profile {
        Profile {
            name: format!("local{id}"),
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

    /// Spawn a session's task and append it to `sessions`; returns its id.
    fn push_session(&mut self, spec: SessionSpec) -> usize {
        let id = spec.id;
        self.next_id = self.next_id.max(id + 1);
        let session = Self::make_session(spec, &self.out_tx, self.mux_addr.as_deref());
        self.sessions.push(session);
        id
    }

    /// Open a fresh local shell tab (leader `c`).
    fn spawn_local(&mut self) {
        let id = self.next_id;
        let name = format!("local{id}");
        let kind = if self.mux_addr.is_some() {
            SessionKind::Mux
        } else {
            SessionKind::Direct(self.local_profile(id))
        };
        let id = self.push_session(SessionSpec { id, name, kind });
        self.switch_focus(id);
    }

    /// Split the focused pane and put a fresh local shell beside it
    /// (leader `s` side-by-side, `v` stacked).
    fn split_focused(&mut self, horizontal: bool) {
        let id = self.next_id;
        let name = format!("local{id}");
        let kind = if self.mux_addr.is_some() {
            SessionKind::Mux
        } else {
            SessionKind::Direct(self.local_profile(id))
        };
        let new_id = self.push_session(SessionSpec { id, name, kind });
        self.layout = split_leaf(&self.layout, self.focus, new_id, horizontal);
        self.focus = new_id;
    }

    /// Focus a different session, swapping/replacing in the layout so no
    /// session is ever visible in two panes at once.
    fn switch_focus(&mut self, target: usize) {
        if target == self.focus {
            return;
        }
        self.layout = if self.layout.contains(target) {
            swap_leaf(&self.layout, self.focus, target)
        } else {
            replace_leaf(&self.layout, self.focus, target)
        };
        self.focus = target;
    }

    fn focus_next_pane(&mut self) {
        let ids = self.layout.ids();
        if ids.is_empty() {
            return;
        }
        let pos = ids.iter().position(|&x| x == self.focus).unwrap_or(0);
        self.focus = ids[(pos + 1) % ids.len()];
    }

    fn toggle_zoom(&mut self) {
        self.zoom = if self.zoom == Some(self.focus) {
            None
        } else {
            Some(self.focus)
        };
    }

    fn focus_idx(&self) -> usize {
        self.sessions
            .iter()
            .position(|s| s.id == self.focus)
            .unwrap_or(0)
    }

    fn session_by_id(&self, id: usize) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    fn session_by_id_mut(&mut self, id: usize) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    pub async fn run(
        terminal: &mut DefaultTerminal,
        specs: Vec<SessionSpec>,
        mux_addr: Option<String>,
        default_shell: Option<String>,
        profiles: Vec<Profile>,
        cfg_path: PathBuf,
    ) -> Result<()> {
        let mut app = Self::new(specs, mux_addr, default_shell, profiles, cfg_path);

        // Blocking crossterm reader on its own thread.
        let input_tx = app.input_tx.clone();
        std::thread::spawn(move || {
            while let Ok(ev) = event::read() {
                if input_tx.send(ev).is_err() {
                    break;
                }
            }
        });

        app.event_loop(terminal).await
    }

    async fn event_loop(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let mut needs_draw = true;
        while !self.quitting {
            if needs_draw {
                terminal.draw(|f| self.render(f))?;
                needs_draw = false;
            }
            tokio::select! {
                Some(ev) = self.input_rx.recv() => {
                    self.on_event(ev);
                    needs_draw = true;
                }
                msg = self.out_rx.recv(), if !self.out_done => {
                    match msg {
                        Some((id, m)) => {
                            self.on_session_msg(id, m);
                            needs_draw = true;
                        }
                        None => self.out_done = true,
                    }
                }
            }
        }
        Ok(())
    }

    // ---- events ------------------------------------------------------------

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind == KeyEventKind::Press => self.on_key(k),
            Event::Paste(text) => {
                if self.open_prompt.is_some() {
                    if let Some(buf) = self.open_prompt.as_mut() {
                        buf.push_str(&text);
                    }
                } else {
                    self.on_paste(&text);
                }
            }
            Event::Mouse(m) => self.on_mouse(m),
            // Resize is picked up during the next render pass.
            _ => {}
        }
    }

    fn on_key(&mut self, k: KeyEvent) {
        // Immediate quit, doesn't steal Ctrl-Q from remote programs.
        if k.modifiers.contains(KeyModifiers::CONTROL)
            && k.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(k.code, KeyCode::Char('q') | KeyCode::Char('Q'))
        {
            self.quitting = true;
            return;
        }

        // Session-manager dialog swallows input until dismissed.
        if self.editor.is_some() {
            self.on_editor_key(k);
            return;
        }

        // Help overlay swallows input until dismissed.
        if self.show_help {
            self.show_help = false;
            return;
        }

        // Incremental search swallows input until dismissed.
        if self.search.is_some() {
            self.on_search_key(k);
            return;
        }

        // File-open prompt swallows input.
        if self.open_prompt.is_some() {
            self.on_open_key(k);
            return;
        }

        // File viewer swallows input.
        if self.viewer.is_some() {
            self.on_viewer_key(k);
            return;
        }

        // Leader key: Ctrl-\ toggles command mode.
        if k.modifiers == KeyModifiers::CONTROL && k.code == KeyCode::Char('\\') {
            self.leader = !self.leader;
            return;
        }

        if self.leader {
            self.on_leader(k);
            return;
        }

        // Local scrollback with Shift+PageUp/Down and Shift+Up/Down.
        if k.modifiers.contains(KeyModifiers::SHIFT) {
            match k.code {
                KeyCode::PageUp => {
                    self.scroll_focused(20);
                    return;
                }
                KeyCode::PageDown => {
                    self.scroll_focused(-20);
                    return;
                }
                KeyCode::Up => {
                    self.scroll_focused(1);
                    return;
                }
                KeyCode::Down => {
                    self.scroll_focused(-1);
                    return;
                }
                _ => {}
            }
        }

        let Some(session) = self.session_by_id_mut(self.focus) else {
            return;
        };
        if session.closed {
            return;
        }
        let modes = TermModes::from_screen(session.parser.screen());
        if let Some(bytes) = key::encode_key(&k, modes) {
            let _ = session.in_tx.send(bytes);
            session.scroll = 0; // any input returns to the live view
        }
    }

    fn on_leader(&mut self, k: KeyEvent) {
        let mut handled = true;
        match k.code {
            KeyCode::Char('q') => self.quitting = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('/') => self.search = Some(Search::new()),
            KeyCode::Char('o') => self.open_prompt = Some(String::new()),
            KeyCode::Char('c') => self.spawn_local(),
            KeyCode::Char('s') => self.split_focused(false),
            KeyCode::Char('v') => self.split_focused(true),
            KeyCode::Char('z') => self.toggle_zoom(),
            KeyCode::Tab => self.focus_next_pane(),
            KeyCode::Char('n') | KeyCode::Right => self.focus_next(),
            KeyCode::Char('p') | KeyCode::Left => self.focus_prev(),
            KeyCode::Char('m') => self.sidebar = !self.sidebar,
            KeyCode::Char('d') => self.close_focused(),
            KeyCode::Char(c) if c.is_ascii_digit() => {
                let i = (c as u8 - b'0') as usize;
                if i >= 1 && i <= self.sessions.len() {
                    let target = self.sessions[i - 1].id;
                    self.switch_focus(target);
                }
            }
            KeyCode::Esc => {}
            _ => handled = false,
        }
        if handled {
            self.leader = false;
        }
    }

    fn on_search_key(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => self.search = None,
            KeyCode::Enter | KeyCode::Down => self.search_jump(1),
            KeyCode::Up => self.search_jump(-1),
            KeyCode::Backspace => {
                let changed = self
                    .search
                    .as_mut()
                    .map_or(false, |s| s.query.pop().is_some());
                if changed {
                    self.refresh_search();
                    self.search_jump(0);
                }
            }
            KeyCode::Char(c) => {
                if let Some(s) = self.search.as_mut() {
                    s.query.push(c);
                }
                self.refresh_search();
                self.search_jump(0);
            }
            _ => {}
        }
    }

    fn refresh_search(&mut self) {
        let query = match self.search.as_ref() {
            Some(s) => s.query.clone(),
            None => return,
        };
        let Some(session) = self.session_by_id_mut(self.focus) else {
            return;
        };
        let lines = term::all_lines(session.parser.screen_mut());
        let matches = search_matches(&lines, &query);
        if let Some(s) = self.search.as_mut() {
            s.matches = matches;
            s.current = usize::MAX;
        }
    }

    fn search_jump(&mut self, step: isize) {
        let (line, current) = {
            let s = match self.search.as_ref() {
                Some(s) if !s.matches.is_empty() => s,
                _ => return,
            };
            let n = s.matches.len();
            let current = if s.current == usize::MAX {
                if step >= 0 { 0 } else { n - 1 }
            } else {
                (s.current as isize + step).rem_euclid(n as isize) as usize
            };
            (s.matches[current], current)
        };
        if let Some(s) = self.search.as_mut() {
            s.current = current;
        }
        let Some(session) = self.session_by_id_mut(self.focus) else {
            return;
        };
        let (rows, _) = session.parser.screen().size();
        let h = rows.get() as usize;
        let total = session.parser.screen().scrollback_len();
        let above = h / 3;
        let off =
            (total as isize - line as isize + above as isize).clamp(0, total as isize) as usize;
        session.scroll = off;
    }

    fn on_open_key(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => self.open_prompt = None,
            KeyCode::Enter => {
                let path = self.open_prompt.take().unwrap_or_default();
                self.open_viewer(path);
            }
            KeyCode::Backspace => {
                if let Some(buf) = self.open_prompt.as_mut() {
                    buf.pop();
                }
            }
            KeyCode::Char(c) => {
                if let Some(buf) = self.open_prompt.as_mut() {
                    buf.push(c);
                }
            }
            _ => {}
        }
    }

    fn open_viewer(&mut self, path: String) {
        match std::fs::read_to_string(&path) {
            Ok(contents) => {
                let hl = view::highlight(&path, &contents);
                self.viewer = Some(Viewer {
                    path,
                    lang: hl.lang,
                    lines: hl.lines,
                    bg: hl.bg,
                    scroll: 0,
                    error: None,
                });
            }
            Err(e) => {
                self.viewer = Some(Viewer {
                    path: path.clone(),
                    lang: String::new(),
                    lines: Vec::new(),
                    bg: Color::Black,
                    scroll: 0,
                    error: Some(format!("cannot open {path}: {e}")),
                });
            }
        }
    }

    fn on_viewer_key(&mut self, k: KeyEvent) {
        let page = self.viewer_page();
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => self.viewer = None,
            KeyCode::Up | KeyCode::Char('k') => self.viewer_scroll(-1),
            KeyCode::Down | KeyCode::Char('j') => self.viewer_scroll(1),
            KeyCode::PageUp => self.viewer_scroll(-(page as isize)),
            KeyCode::PageDown => self.viewer_scroll(page as isize),
            KeyCode::Home | KeyCode::Char('g') => {
                if let Some(v) = self.viewer.as_mut() {
                    v.scroll = 0;
                }
            }
            KeyCode::End | KeyCode::Char('G') => {
                if let Some(v) = self.viewer.as_mut() {
                    v.scroll = v.lines.len().saturating_sub(page);
                }
            }
            _ => {}
        }
    }

    fn viewer_page(&self) -> usize {
        self.last_area
            .map(|a| a.height.saturating_sub(3).max(1) as usize)
            .unwrap_or(10)
    }

    fn viewer_scroll(&mut self, delta: isize) {
        let page = self.viewer_page();
        let Some(v) = self.viewer.as_mut() else {
            return;
        };
        let max = v.lines.len().saturating_sub(page);
        if delta < 0 {
            v.scroll = v.scroll.saturating_sub((-delta) as usize);
        } else {
            v.scroll = v.scroll.saturating_add(delta as usize).min(max);
        }
    }

    fn on_paste(&mut self, text: &str) {
        let Some(session) = self.session_by_id_mut(self.focus) else {
            return;
        };
        if session.closed {
            return;
        }
        let bracketed = session.parser.screen().bracketed_paste();
        let mut bytes = Vec::with_capacity(text.len() + 12);
        if bracketed {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(text.as_bytes());
        if bracketed {
            bytes.extend_from_slice(b"\x1b[201~");
        }
        let _ = session.in_tx.send(bytes);
        session.scroll = 0;
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        // The session-manager dialog captures the mouse.
        if self.editor.is_some() {
            self.on_editor_mouse(m);
            return;
        }

        if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            // Status-bar [sidebar] toggle and [+ new] (new saved session).
            if let Some(r) = self.sidebar_toggle_rect {
                if in_rect(r, m.column, m.row) {
                    self.sidebar = !self.sidebar;
                    return;
                }
            }
            if let Some(r) = self.new_btn_rect {
                if in_rect(r, m.column, m.row) {
                    self.editor = Some(ProfileEditor::new());
                    return;
                }
            }
            // Sidebar: new / open / edit / delete saved profiles.
            if let Some(r) = self.sidebar_new {
                if in_rect(r, m.column, m.row) {
                    self.editor = Some(ProfileEditor::new());
                    return;
                }
            }
            if let Some(i) = self
                .sidebar_edit
                .iter()
                .find(|(_, r)| in_rect(*r, m.column, m.row))
                .map(|(i, _)| *i)
            {
                if let Some(p) = self.profiles.get(i).cloned() {
                    self.editor = Some(ProfileEditor::from_profile(Some(i), &p));
                }
                return;
            }
            if let Some(i) = self
                .sidebar_del
                .iter()
                .find(|(_, r)| in_rect(*r, m.column, m.row))
                .map(|(i, _)| *i)
            {
                self.delete_profile(i);
                return;
            }
            if let Some(i) = self
                .sidebar_rows
                .iter()
                .find(|(_, r)| in_rect(*r, m.column, m.row))
                .map(|(i, _)| *i)
            {
                self.open_profile(i);
                return;
            }
            // Status-bar session tabs are always clickable (even when a
            // remote app enabled mouse reporting).
            if let Some(id) = self
                .tab_rects
                .iter()
                .find(|(_, r)| in_rect(*r, m.column, m.row))
                .map(|(id, _)| *id)
            {
                self.switch_focus(id);
                return;
            }
        }

        // Forward to the focused session's app when it has SGR mouse reporting
        // enabled (tmux/vim/Claude-Codex TUIs request this via `?1006h`).
        let forward = match self.session_by_id(self.focus) {
            Some(session) => {
                let screen = session.parser.screen();
                screen.mouse_protocol_mode() != MouseProtocolMode::None
                    && screen.mouse_protocol_encoding() == MouseProtocolEncoding::Sgr
            }
            None => return,
        };

        if forward {
            if let Some(session) = self.session_by_id(self.focus) {
                if let Some(bytes) = key::encode_mouse_sgr(&m) {
                    let _ = session.in_tx.send(bytes);
                }
            }
            return;
        }

        // Click a pane to focus it (only when not forwarding to a remote app,
        // and no full-screen viewer covering the panes).
        if self.viewer.is_none() && matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            if let Some(id) = self
                .pane_rects
                .iter()
                .find(|(_, r)| in_rect(*r, m.column, m.row))
                .map(|(id, _)| *id)
            {
                if id != self.focus {
                    self.switch_focus(id);
                }
                return;
            }
        }

        match m.kind {
            MouseEventKind::ScrollUp => self.scroll_focused(3),
            MouseEventKind::ScrollDown => self.scroll_focused(-3),
            _ => {}
        }
    }

    fn scroll_focused(&mut self, delta: i32) {
        let Some(session) = self.session_by_id_mut(self.focus) else {
            return;
        };
        let max = session.parser.screen().scrollback_len();
        if delta > 0 {
            session.scroll = session.scroll.saturating_add(delta as usize).min(max);
        } else {
            session.scroll = session.scroll.saturating_sub((-delta) as usize);
        }
    }

    fn focus_next(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let idx = self.focus_idx();
        let target = self.sessions[(idx + 1) % self.sessions.len()].id;
        self.switch_focus(target);
    }

    fn focus_prev(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let idx = self.focus_idx();
        let target = self.sessions[(idx + self.sessions.len() - 1) % self.sessions.len()].id;
        self.switch_focus(target);
    }

    fn close_focused(&mut self) {
        self.close_session(self.focus);
    }

    /// Close the session with `id` (kills its SSH/child and drops its pane).
    fn close_session(&mut self, id: usize) {
        if !self.sessions.iter().any(|s| s.id == id) {
            return;
        }
        if let Some(session) = self.sessions.iter_mut().find(|s| s.id == id) {
            let _ = session.close_tx.send(());
        }
        // Dropping the Session closes its in_tx/resize_tx senders, which makes
        // the session task's recv() return None and shut the connection down.
        self.sessions.retain(|s| s.id != id);
        self.layout = match remove_leaf(&self.layout, id) {
            Some(l) => l,
            None => match self.sessions.first() {
                Some(s) => Layout::leaf(s.id),
                None => Layout::leaf(0),
            },
        };
        if self.zoom == Some(id) {
            self.zoom = None;
        }
        if self.sessions.is_empty() {
            self.quitting = true;
            return;
        }
        self.focus = self
            .layout
            .ids()
            .into_iter()
            .next()
            .unwrap_or(self.sessions[0].id);
    }

    // ---- session manager (sidebar + profile editor) -----------------------

    /// Spawn (or focus) the session for saved profile `idx`.
    fn open_profile(&mut self, idx: usize) {
        let Some(p) = self.profiles.get(idx).cloned() else {
            return;
        };
        // Already open and running: just focus it.
        if let Some(s) = self.sessions.iter().find(|s| s.name == p.name && !s.closed) {
            let id = s.id;
            self.switch_focus(id);
            return;
        }
        let id = self.next_id;
        let name = p.name.clone();
        let kind = SessionKind::Direct(p);
        let id = self.push_session(SessionSpec { id, name, kind });
        self.switch_focus(id);
    }

    /// Delete saved profile `idx` and persist the config.
    fn delete_profile(&mut self, idx: usize) {
        if idx < self.profiles.len() {
            self.profiles.remove(idx);
            let _ = self.persist_profiles();
        }
    }

    fn persist_profiles(&mut self) -> std::result::Result<(), String> {
        // Keep GUI layout + runtime state + workspaces stored in the same file.
        let mut cfg = Config::load(&self.cfg_path).unwrap_or_default();
        cfg.profiles = self.profiles.clone();
        cfg.save(&self.cfg_path).map_err(|e| format!("{e:#}"))
    }

    /// Validate + apply the editor contents to `profiles` and persist.
    fn apply_editor(&mut self) -> std::result::Result<usize, String> {
        let Some(ed) = self.editor.as_ref() else {
            return Err("no editor".into());
        };
        let mut prof = ed.to_profile()?;
        let idx = match ed.idx {
            Some(i) if i < self.profiles.len() => {
                // Editor does not edit env vars; keep any configured on the profile.
                prof.env = self.profiles[i].env.clone();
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

    fn on_editor_key(&mut self, k: KeyEvent) {
        let Some(ed) = self.editor.as_mut() else {
            return;
        };
        match k.code {
            KeyCode::Esc => self.editor = None,
            KeyCode::Up => ed.field = (ed.field + EDITOR_FIELDS - 1) % EDITOR_FIELDS,
            KeyCode::Down | KeyCode::Tab => ed.field = (ed.field + 1) % EDITOR_FIELDS,
            KeyCode::BackTab => ed.field = (ed.field + EDITOR_FIELDS - 1) % EDITOR_FIELDS,
            KeyCode::Enter => {
                if ed.field == EDITOR_FIELDS - 1 {
                    ed.local = !ed.local;
                } else {
                    ed.field = (ed.field + 1) % EDITOR_FIELDS;
                }
            }
            KeyCode::Backspace => {
                if ed.field < 8 {
                    ed.text_mut(ed.field).pop();
                }
            }
            KeyCode::Char(' ') if ed.field == EDITOR_FIELDS - 1 => {
                ed.local = !ed.local;
            }
            KeyCode::Char(c) if ed.field < 8 && !k.modifiers.contains(KeyModifiers::CONTROL) => {
                ed.text_mut(ed.field).push(c);
            }
            _ => {}
        }
    }

    fn on_editor_mouse(&mut self, m: MouseEvent) {
        if !matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            return;
        }
        let hit = self
            .editor_buttons
            .iter()
            .find(|(_, r)| in_rect(*r, m.column, m.row))
            .map(|(b, _)| *b);
        if let Some(btn) = hit {
            self.apply_editor_btn(btn);
            return;
        }
        // Click a field row to focus it.
        if let Some(i) = self
            .editor_fields
            .iter()
            .find(|(_, r)| in_rect(*r, m.column, m.row))
            .map(|(i, _)| *i)
        {
            if let Some(ed) = self.editor.as_mut() {
                ed.field = i;
            }
        }
    }

    fn apply_editor_btn(&mut self, btn: EditorBtn) {
        match btn {
            EditorBtn::Cancel => self.editor = None,
            EditorBtn::Save => match self.apply_editor() {
                Ok(_) => self.editor = None,
                Err(e) => {
                    if let Some(ed) = self.editor.as_mut() {
                        ed.error = Some(e);
                    }
                }
            },
            EditorBtn::Delete => {
                if let Some(idx) = self.editor.as_ref().and_then(|e| e.idx) {
                    self.delete_profile(idx);
                }
                self.editor = None;
            }
            EditorBtn::Open => match self.apply_editor() {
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

    // ---- session messages --------------------------------------------------

    fn on_session_msg(&mut self, id: usize, msg: SessionMsg) {
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == id) else {
            return;
        };
        match msg {
            SessionMsg::Output(data) => {
                let prev = session.parser.screen().scrollback_len();
                session.parser.process(&data);
                let now = session.parser.screen().scrollback_len();
                // Keep the same history anchored when scrolled up.
                if session.scroll > 0 {
                    session.scroll = session.scroll.saturating_add(now - prev).min(now);
                }
            }
            SessionMsg::Status(status) => session.status = status,
            SessionMsg::Closed => {
                session.closed = true;
                session.status = "closed".into();
            }
        }
    }

    // ---- rendering ---------------------------------------------------------

    fn render(&mut self, f: &mut Frame) {
        let area = f.area();
        let pane_h = area.height.saturating_sub(1);
        let sbw = self.sidebar_width(area);
        let term_area = Rect::new(area.x + sbw, area.y, area.width.saturating_sub(sbw), pane_h);
        if self.last_area != Some(term_area) {
            self.apply_resize(term_area);
            self.last_area = Some(term_area);
        }
        let status_area = Rect::new(
            area.x,
            area.y + pane_h,
            area.width,
            if area.height > 0 { 1 } else { 0 },
        );

        if sbw > 0 {
            self.render_sidebar(f, Rect::new(area.x, area.y, sbw, pane_h));
        }
        if self.viewer.is_some() {
            self.render_viewer(f, term_area);
        } else {
            self.render_panes(f, term_area);
        }

        self.render_status(f, status_area);

        if self.editor.is_some() {
            self.render_editor(f);
        }

        if self.show_help {
            self.render_help(f);
        }
    }

    fn sidebar_width(&self, area: Rect) -> u16 {
        if self.sidebar && area.width >= 40 {
            28
        } else {
            0
        }
    }

    /// Draw every visible pane (or just the zoomed session), and place the
    /// cursor in the focused pane.
    fn render_panes(&mut self, f: &mut Frame, term_area: Rect) {
        let rects: Vec<(usize, Rect)> = match self.zoom {
            Some(id) => vec![(id, term_area)],
            None => layout_rects(&self.layout, term_area),
        };

        for (id, rect) in &rects {
            if let Some(session) = self.session_by_id_mut(*id) {
                session.parser.screen_mut().set_scrollback(session.scroll);
            }
            if let Some(session) = self.session_by_id(*id) {
                let screen = session.parser.screen();
                term::draw_screen(f.buffer_mut(), *rect, screen);
                if session.closed {
                    let msg = format!("— {} closed —", session.name);
                    let cx = rect
                        .x
                        .saturating_add(rect.width.saturating_sub(msg.chars().count() as u16) / 2);
                    let cy = rect.y.saturating_add(rect.height / 2);
                    f.buffer_mut().set_string(
                        cx,
                        cy,
                        &msg,
                        Style::new()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::BOLD),
                    );
                }
            }
        }

        if let Some((_, rect)) = rects.iter().find(|(id, _)| *id == self.focus) {
            if let Some(session) = self.session_by_id(self.focus) {
                let screen = session.parser.screen();
                if !screen.hide_cursor() {
                    let (row, col) = screen.cursor_position();
                    let cx = rect.x + col.min(rect.width.saturating_sub(1));
                    let cy = rect.y + row.min(rect.height.saturating_sub(1));
                    f.set_cursor_position((cx, cy));
                }
            }
        }
        self.pane_rects = rects;
    }

    fn render_status(&mut self, f: &mut Frame, area: Rect) {
        let buf = f.buffer_mut();

        self.tab_rects.clear();
        // [sidebar] toggle + [+ new] (new saved session) buttons.
        let side_btn = " [sidebar] ";
        let sw = side_btn.chars().count() as u16;
        let mut x = area.x;
        if sw <= area.width {
            let side_style = if self.sidebar {
                Style::new()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new()
                    .fg(Color::Black)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD)
            };
            buf.set_string(area.x, area.y, side_btn, side_style);
            self.sidebar_toggle_rect = Some(Rect::new(area.x, area.y, sw, 1));
            x = area.x + sw;
        } else {
            self.sidebar_toggle_rect = None;
        }
        let new_btn = " [+ new] ";
        let nb_w = new_btn.chars().count() as u16;
        if x + nb_w <= area.right() {
            let nb_style = Style::new()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD);
            buf.set_string(x, area.y, new_btn, nb_style);
            self.new_btn_rect = Some(Rect::new(x, area.y, nb_w, 1));
            x += nb_w;
        } else {
            self.new_btn_rect = None;
        }
        let tabs: Vec<(usize, String)> = self
            .sessions
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id, format!(" {}:{} ", i + 1, s.name)))
            .collect();
        for (id, label) in &tabs {
            let style = if *id == self.focus {
                Style::new()
                    .fg(Color::Black)
                    .bg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::DarkGray)
            };
            let lw = label.chars().count() as u16;
            if x + lw <= area.right() {
                buf.set_string(x, area.y, label, style);
                self.tab_rects.push((*id, Rect::new(x, area.y, lw, 1)));
                x += lw;
            }
        }

        let info = if let Some(buf) = &self.open_prompt {
            format!(" open: {buf} ")
        } else if self.viewer.is_some() {
            " [Esc/q] close  [j/k] scroll  [PgUp/PgDn] page  [g/G] top/bottom ".to_string()
        } else if let Some(search) = &self.search {
            let count = if search.matches.is_empty() {
                "0".to_string()
            } else {
                let cur = if search.current == usize::MAX {
                    0
                } else {
                    search.current + 1
                };
                format!("{}/{}", cur.min(search.matches.len()), search.matches.len())
            };
            format!(" /{} [{}] ", search.query, count)
        } else if self.leader {
            " [/]search [o]pen [c]new [s/v]split [z]oom [Tab]pane [m]sidebar [d]close [n/p]ext/prev [q]uit "
                .to_string()
        } else if let Some(s) = self.session_by_id(self.focus) {
            let pos = if s.scroll > 0 {
                format!("\u{2191}{}", s.scroll) // ↑N
            } else {
                "live".to_string()
            };
            let mut info = format!(" {} | {} | {} ", s.name, s.status, pos);
            let panes = self.layout.ids().len();
            if self.zoom.is_some() {
                info.push_str("| zoom ");
            } else if panes > 1 {
                info.push_str(&format!("| {panes} panes "));
            }
            info.push_str("| Ctrl-\\ ?: help · m: sidebar ");
            info
        } else {
            " no sessions ".to_string()
        };

        let right_x = area
            .right()
            .saturating_sub(info.chars().count() as u16)
            .max(area.x);
        if right_x > x {
            buf.set_string(right_x, area.y, &info, Style::new().fg(Color::DarkGray));
        }
    }

    fn render_viewer(&self, f: &mut Frame, area: Rect) {
        let Some(v) = &self.viewer else {
            return;
        };
        let title = if v.lang.is_empty() {
            format!(" {} ", v.path)
        } else {
            format!(" {} ({}) ", v.path, v.lang)
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(Color::Cyan))
            .title(title)
            .style(Style::new().bg(v.bg));
        let inner = block.inner(area);
        f.render_widget(block, area);

        if let Some(err) = &v.error {
            f.buffer_mut()
                .set_string(inner.x, inner.y, err, Style::new().fg(Color::Red).bg(v.bg));
            return;
        }

        let page = inner.height as usize;
        let start = v.scroll.min(v.lines.len().saturating_sub(page));
        let mut y = inner.y;
        for line in v.lines.iter().skip(start).take(page) {
            let mut x = inner.x;
            for (text, style) in &line.spans {
                let avail = inner.width.saturating_sub(x - inner.x) as usize;
                if avail == 0 {
                    break;
                }
                let shown: String = text.chars().take(avail).collect();
                if shown.is_empty() {
                    continue;
                }
                f.buffer_mut().set_string(x, y, &shown, *style);
                x += shown.chars().count() as u16;
            }
            y += 1;
        }
    }

    fn render_help(&self, f: &mut Frame) {
        let area = f.area();

        let key = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
        let header = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);
        let desc = Style::new().fg(Color::White);

        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::styled("deckterm keys", header));
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled("Ctrl-Shift-Q", key),
            Span::styled("   quit immediately", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Ctrl-\\", key),
            Span::styled("        leader (command mode)", desc),
        ]));
        lines.push(Line::default());
        lines.push(Line::styled("leader keys", header));
        lines.push(Line::from(vec![
            Span::styled("/ o c ?", key),
            Span::styled("   search, open, new shell, help", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("s v", key),
            Span::styled("     split side-by-side / stacked", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("z Tab", key),
            Span::styled("  zoom / next pane", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("n p 1-9", key),
            Span::styled("  next, prev, jump session", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("m", key),
            Span::styled("      sessions panel (focus/new/close)", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("d q Esc", key),
            Span::styled("  close pane, quit, cancel", desc),
        ]));
        lines.push(Line::default());
        lines.push(Line::styled("search", header));
        lines.push(Line::from(vec![
            Span::styled("type to search", key),
            Span::styled("  Enter/↓ next  ↑ prev  Esc exit", desc),
        ]));
        lines.push(Line::default());
        lines.push(Line::styled("file viewer (leader o)", header));
        lines.push(Line::from(vec![
            Span::styled("j/k ↑/↓", key),
            Span::styled("  scroll   ", desc),
            Span::styled("PgUp/PgDn", key),
            Span::styled("  page   ", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("g/G", key),
            Span::styled("  top/bottom   ", desc),
            Span::styled("Esc/q", key),
            Span::styled("  close", desc),
        ]));
        lines.push(Line::default());
        lines.push(Line::styled("scrolling", header));
        lines.push(Line::from(vec![
            Span::styled("Shift-PageUp/Down", key),
            Span::styled("  scroll history", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Shift-Up/Down", key),
            Span::styled("      scroll one line", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("mouse wheel", key),
            Span::styled("          scroll (no mouse app)", desc),
        ]));
        lines.push(Line::from(vec![
            Span::styled("mouse click", key),
            Span::styled("          focus tab / pane; pick in panel", desc),
        ]));
        lines.push(Line::default());
        lines.push(Line::from(vec![Span::styled(
            "All other keys go to the shell.",
            desc,
        )]));
        lines.push(Line::from(vec![Span::styled(
            "Press any key to close.",
            desc,
        )]));

        let nlines = lines.len() as u16;
        let paragraph = Paragraph::new(ratatui::text::Text::from(lines))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(header)
                    .style(Style::new().bg(Color::Black)),
            )
            .style(desc);

        let w = 46u16.min(area.width);
        let h = nlines.saturating_add(2).min(area.height);
        let x = area.x + area.width.saturating_sub(w) / 2;
        let y = area.y + area.height.saturating_sub(h) / 2;
        let rect = Rect::new(x, y, w, h);

        f.render_widget(Clear, rect);
        f.render_widget(paragraph, rect);
    }

    /// Left sidebar: saved session profiles. Click a name to open it, `e` to
    /// edit, `×` to delete, `[+ New]` to create.
    fn render_sidebar(&mut self, f: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let buf = f.buffer_mut();
        buf.set_string(
            area.x,
            area.y,
            " Sessions",
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        );
        let new_btn = " [+ New] ";
        let nw = new_btn.chars().count() as u16;
        let nx = area.right().saturating_sub(nw);
        if nx > area.x {
            buf.set_string(
                nx,
                area.y,
                new_btn,
                Style::new()
                    .fg(Color::Black)
                    .bg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            );
            self.sidebar_new = Some(Rect::new(nx, area.y, nw, 1));
        } else {
            self.sidebar_new = None;
        }
        if area.y + 1 < area.bottom() {
            buf.set_string(
                area.x,
                area.y + 1,
                "-".repeat(area.width as usize),
                Style::new().fg(Color::DarkGray),
            );
        }

        // Snapshot rows before mutating the hit-rect vectors.
        let rows: Vec<(usize, String, bool)> = self
            .profiles
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let open = self.sessions.iter().any(|s| s.name == p.name && !s.closed);
                (i, p.name.clone(), open)
            })
            .collect();

        self.sidebar_rows.clear();
        self.sidebar_edit.clear();
        self.sidebar_del.clear();
        let mut y = area.y + 2;
        let del_x = area.right().saturating_sub(3);
        let ed_x = del_x.saturating_sub(3);
        let avail = ed_x.saturating_sub(area.x) as usize;
        for (i, name, open) in rows {
            if y >= area.bottom() {
                break;
            }
            let marker = if open { "\u{25CF}" } else { "\u{25CB}" };
            let label = format!(" {marker} {name}");
            let shown: String = label.chars().take(avail).collect();
            let style = if open {
                Style::new().fg(Color::Green)
            } else {
                Style::new().fg(Color::White)
            };
            buf.set_string(area.x, y, &shown, style);
            buf.set_string(
                ed_x,
                y,
                " e ",
                Style::new().fg(Color::Black).bg(Color::Cyan),
            );
            buf.set_string(
                del_x,
                y,
                " \u{00D7} ",
                Style::new().fg(Color::White).bg(Color::Red),
            );
            self.sidebar_rows
                .push((i, Rect::new(area.x, y, avail as u16, 1)));
            self.sidebar_edit.push((i, Rect::new(ed_x, y, 3, 1)));
            self.sidebar_del.push((i, Rect::new(del_x, y, 3, 1)));
            y += 1;
        }
    }

    /// Session-manager dialog: create/edit a saved profile.
    fn render_editor(&mut self, f: &mut Frame) {
        let (idx, field, err, values, local) = {
            let Some(ed) = self.editor.as_ref() else {
                return;
            };
            let values: Vec<String> = (0..8).map(|i| ed.text(i).clone()).collect();
            (ed.idx, ed.field, ed.error.clone(), values, ed.local)
        };
        let area = f.area();
        let w = 66u16.min(area.width);
        let h = 15u16.min(area.height);
        let x = area.x + area.width.saturating_sub(w) / 2;
        let y = area.y + area.height.saturating_sub(h) / 2;
        let rect = Rect::new(x, y, w, h);

        let title = if idx.is_some() {
            " Edit session "
        } else {
            " New session "
        };
        let labels = [
            "Name", "Host", "User", "Port", "Key", "Password", "Command", "Shell",
        ];
        let hi = Style::new()
            .fg(Color::Black)
            .bg(Color::LightCyan)
            .add_modifier(Modifier::BOLD);
        let normal = Style::new().fg(Color::White);
        let mut lines: Vec<Line> = Vec::new();
        for (i, lab) in labels.iter().enumerate() {
            let focused = field == i;
            let marker = if focused { ">" } else { " " };
            let line = format!(" {} {:<9} {:<44}", marker, lab, values[i]);
            lines.push(Line::styled(line, if focused { hi } else { normal }));
        }
        let local_focused = field == 8;
        let check = if local { "[x]" } else { "[ ]" };
        let lline = format!(
            " {} {:<9} {}  (Space to toggle)",
            if local_focused { ">" } else { " " },
            "Local",
            check
        );
        lines.push(Line::styled(lline, if local_focused { hi } else { normal }));
        if let Some(e) = err {
            lines.push(Line::styled(
                format!(" error: {e}"),
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD))
            .title(title)
            .style(Style::new().bg(Color::Black));
        let inner = block.inner(rect);
        f.render_widget(Clear, rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(ratatui::text::Text::from(lines)), inner);

        let buf = f.buffer_mut();
        self.editor_buttons.clear();
        self.editor_fields.clear();
        for i in 0..EDITOR_FIELDS {
            let y = inner.y.saturating_add(i as u16);
            if y < inner.bottom() {
                self.editor_fields
                    .push((i, Rect::new(inner.x, y, inner.width, 1)));
            }
        }
        let btn_y = inner.bottom().saturating_sub(1);
        let btn_style = Style::new()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        let items: Vec<(&str, EditorBtn)> = if idx.is_some() {
            vec![
                (" Save ", EditorBtn::Save),
                (" Delete ", EditorBtn::Delete),
                (" Open ", EditorBtn::Open),
                (" Cancel ", EditorBtn::Cancel),
            ]
        } else {
            vec![
                (" Save ", EditorBtn::Save),
                (" Open ", EditorBtn::Open),
                (" Cancel ", EditorBtn::Cancel),
            ]
        };
        let mut bx = inner.x;
        for (label, btn) in items {
            let bw = label.chars().count() as u16;
            if bx + bw > inner.right() {
                break;
            }
            buf.set_string(bx, btn_y, label, btn_style);
            self.editor_buttons.push((btn, Rect::new(bx, btn_y, bw, 1)));
            bx += bw + 1;
        }
    }

    fn apply_resize(&mut self, term_area: Rect) {
        let rects: Vec<(usize, Rect)> = match self.zoom {
            Some(id) => vec![(id, term_area)],
            None => layout_rects(&self.layout, term_area),
        };
        for (id, rect) in rects {
            if let Some(session) = self.session_by_id_mut(id) {
                let cols = rect.width.max(1) as u32;
                let rows = rect.height.max(1) as u32;
                let nrows = NonZeroU16::new(rows as u16).unwrap_or(NonZeroU16::MIN);
                let ncols = NonZeroU16::new(cols as u16).unwrap_or(NonZeroU16::MIN);
                session.parser.set_size(nrows, ncols);
                let _ = session.resize_tx.send((cols, rows));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn click(app: &mut App, r: Rect) {
        app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn local_profile(name: &str) -> Profile {
        Profile {
            name: name.to_string(),
            host: "local".into(),
            user: "u".into(),
            port: 22,
            key: None,
            password: None,
            command: None,
            shell: None,
            local: true,
            env: Default::default(),
            environment: None,
            start_dir: None,
        }
    }

    fn tmp_cfg(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("deckterm-test-{name}-{}.toml", std::process::id()))
    }

    fn screen_text(term: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn in_rect_bounds() {
        let r = Rect::new(2, 3, 4, 2);
        assert!(in_rect(r, 2, 3));
        assert!(in_rect(r, 5, 4));
        assert!(!in_rect(r, 6, 3));
        assert!(!in_rect(r, 2, 5));
        assert!(!in_rect(r, 1, 3));
    }

    #[tokio::test]
    async fn sidebar_lists_profiles_and_opens_clicked_session() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let cfg = tmp_cfg("sidebar");
        let _ = std::fs::remove_file(&cfg);
        let profiles = vec![local_profile("alpha"), local_profile("beta")];
        let mut app = App::new(Vec::new(), None, None, profiles, cfg.clone());

        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| app.render(f)).unwrap();
        let text = screen_text(&term);
        assert!(text.contains("Sessions"), "sidebar missing:\n{text}");
        assert!(text.contains("alpha"), "profiles missing:\n{text}");
        assert!(text.contains("beta"), "profiles missing:\n{text}");

        // Click the "alpha" row -> opens a session named alpha.
        let rect = app
            .sidebar_rows
            .iter()
            .find(|(i, _)| *i == 0)
            .map(|(_, r)| *r)
            .expect("alpha row rendered");
        click(&mut app, rect);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].name, "alpha");

        let _ = std::fs::remove_file(&cfg);
    }

    #[tokio::test]
    async fn editor_creates_profile_and_persists_config() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let cfg = tmp_cfg("editor");
        let _ = std::fs::remove_file(&cfg);
        let mut app = App::new(Vec::new(), None, None, Vec::new(), cfg.clone());
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|f| app.render(f)).unwrap();

        // Click [+ new] in the status bar -> new-session dialog opens.
        let new_rect = app.new_btn_rect.expect("[+ new] button rendered");
        click(&mut app, new_rect);
        assert!(app.editor.is_some());

        // Type name (field 0), then host (field 1).
        for ch in "myserver".chars() {
            app.on_editor_key(key(KeyCode::Char(ch)));
        }
        app.on_editor_key(key(KeyCode::Down));
        for ch in "10.0.0.5".chars() {
            app.on_editor_key(key(KeyCode::Char(ch)));
        }

        // Click Save.
        term.draw(|f| app.render(f)).unwrap();
        let save_rect = app
            .editor_buttons
            .iter()
            .find(|(b, _)| matches!(b, EditorBtn::Save))
            .map(|(_, r)| *r)
            .expect("Save button rendered");
        click(&mut app, save_rect);

        assert!(app.editor.is_none());
        assert_eq!(app.profiles.len(), 1);
        assert_eq!(app.profiles[0].name, "myserver");
        assert_eq!(app.profiles[0].host, "10.0.0.5");

        // Persisted to disk.
        let saved = std::fs::read_to_string(&cfg).unwrap();
        assert!(saved.contains("myserver"), "config: {saved}");
        assert!(saved.contains("10.0.0.5"), "config: {saved}");

        let _ = std::fs::remove_file(&cfg);
    }
}
