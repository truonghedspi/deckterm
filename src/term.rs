//! Draw a vt100 screen into a ratatui buffer.
//!
//! vt100 0.18 decodes UTF-8 and folds combining marks into a single cell
//! (`Cell::contents()` may be a multi-char string like `"e\u{301}"`), which is
//! exactly what Vietnamese text needs. We forward the full string so the host
//! terminal performs the visual combination.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use tokio::sync::mpsc;
use vt100::Screen;

fn map_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Answers VT queries that `vt100` doesn't handle on its own.
///
/// ConPTY sends `ESC[6n` (report cursor position) during its startup
/// handshake and *waits* for a `ESC[row;colR` reply before the shell prints
/// its prompt or echoes input — without this, a local session looks frozen.
/// Remote programs (vim, tmux, Claude/Codex TUIs) send the same queries, so
/// the responder is wired for every session.
pub struct QueryResponder {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Sink for OSC 52 clipboard writes from remote apps (tmux copy-mode,
    /// neovim, …). The GUI drains it and copies to the OS clipboard.
    clipboard: Option<mpsc::UnboundedSender<String>>,
}

impl QueryResponder {
    pub fn new(tx: mpsc::UnboundedSender<Vec<u8>>) -> Self {
        Self {
            tx,
            clipboard: None,
        }
    }

    /// Like [`Self::new`], plus OSC 52 clipboard support: remote clipboard
    /// writes go to `clipboard`, and paste requests are answered from the OS
    /// clipboard.
    pub fn with_clipboard(
        tx: mpsc::UnboundedSender<Vec<u8>>,
        clipboard: mpsc::UnboundedSender<String>,
    ) -> Self {
        Self {
            tx,
            clipboard: Some(clipboard),
        }
    }

    fn reply(&self, bytes: Vec<u8>) {
        let _ = self.tx.send(bytes);
    }
}

/// Encode an OSC 52 clipboard reply (`ESC ] 52 ; <ty> ; <base64> BEL`).
fn osc52_reply(ty: &[u8], text: &str) -> Vec<u8> {
    use base64::Engine;
    let selector: &[u8] = if ty.is_empty() { b"c" } else { ty };
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let mut out = Vec::with_capacity(8 + selector.len() + b64.len());
    out.extend_from_slice(b"\x1b]52;");
    out.extend_from_slice(selector);
    out.push(b';');
    out.extend_from_slice(b64.as_bytes());
    out.push(0x07);
    out
}

fn decode_osc52(data: &[u8]) -> Option<String> {
    use base64::Engine;
    let cleaned: Vec<u8> = data
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let engine = base64::engine::general_purpose::STANDARD;
    let bytes = engine
        .decode(&cleaned)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&cleaned))
        .ok()?;
    String::from_utf8(bytes).ok()
}

impl vt100::Callbacks for QueryResponder {
    /// OSC 52: remote app asks to put text on the system clipboard (tmux
    /// copy-mode with `set-clipboard on`, neovim yank, …).
    fn copy_to_clipboard(&mut self, _screen: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        let Some(tx) = &self.clipboard else {
            return;
        };
        if let Some(text) = decode_osc52(data) {
            let _ = tx.send(text);
        }
    }

    /// OSC 52 paste query: remote app asks for the clipboard contents; reply
    /// with the OSC 52 sequence carrying the OS clipboard as base64.
    fn paste_from_clipboard(&mut self, _screen: &mut vt100::Screen, ty: &[u8]) {
        let Some(text) = read_system_clipboard() else {
            return;
        };
        self.reply(osc52_reply(ty, &text));
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        match (i1, c) {
            // CSI 6 n  — report cursor position (ConPTY handshake + vim/tmux).
            // CSI 5 n  — device status report ("ready, no malfunction").
            (None, 'n') => {
                let op = params.first().and_then(|p| p.first().copied());
                match op {
                    Some(6) => {
                        let (row, col) = screen.cursor_position();
                        self.reply(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
                    }
                    Some(5) => self.reply(b"\x1b[0n".to_vec()),
                    _ => {}
                }
            }
            // CSI c  — primary device attributes (report VT102-class).
            (None, 'c') => self.reply(b"\x1b[?6c".to_vec()),
            // CSI > c — secondary device attributes (no extensions).
            (Some(b'>'), 'c') => self.reply(b"\x1b[>0;0;0c".to_vec()),
            _ => {}
        }
    }
}

/// Read the OS clipboard text (used for OSC 52 paste queries).
fn read_system_clipboard() -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    static CLIPBOARD: OnceLock<Mutex<Option<arboard::Clipboard>>> = OnceLock::new();
    let slot = CLIPBOARD.get_or_init(|| Mutex::new(arboard::Clipboard::new().ok()));
    let mut guard = slot.lock().ok()?;
    guard.as_mut()?.get_text().ok()
}

/// Render the (possibly scrolled) screen into `buf` at `area`, top-left aligned.
pub fn draw_screen(buf: &mut Buffer, area: Rect, screen: &Screen) {
    let (rows, cols) = screen.size();
    let rows = rows.get();
    let cols = cols.get();

    for y in 0..rows.min(area.height) {
        for x in 0..cols.min(area.width) {
            let Some(cell) = screen.cell(y, x) else {
                continue;
            };
            // The cell to the right of a double-width glyph is a placeholder.
            if cell.is_wide_continuation() {
                continue;
            }

            let mut fg = map_color(cell.fgcolor());
            let mut bg = map_color(cell.bgcolor());
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
            }

            let mut style = Style::new().fg(fg).bg(bg);
            if cell.bold() {
                style = style.add_modifier(Modifier::BOLD);
            }
            if cell.dim() {
                style = style.add_modifier(Modifier::DIM);
            }
            if cell.italic() {
                style = style.add_modifier(Modifier::ITALIC);
            }
            if cell.underline() {
                style = style.add_modifier(Modifier::UNDERLINED);
            }

            let sym = cell.contents();
            let sym = if sym.is_empty() { " " } else { sym };
            buf[(area.x + x, area.y + y)]
                .set_symbol(sym)
                .set_style(style);
        }
    }
}

/// Collect the full terminal buffer (scrollback + visible screen) as lines,
/// oldest first. `set_scrollback` moves the view, so this walks it in
/// non-overlapping windows and restores the caller's scroll offset.
pub fn all_lines(screen: &mut Screen) -> Vec<String> {
    let (rows, cols) = screen.size();
    let h = rows.get() as usize;
    let width = cols.get();
    let total = screen.scrollback_len();
    let saved = screen.scrollback();

    let mut out = Vec::with_capacity(total + h);
    // Scrollback rows [0, total), oldest first.
    let mut c = 0usize;
    while c < total {
        screen.set_scrollback(total - c);
        let take = (total - c).min(h);
        out.extend(screen.rows(0, width).take(take));
        c += take;
    }
    // Visible screen rows [total, total + h).
    screen.set_scrollback(0);
    out.extend(screen.rows(0, width));

    screen.set_scrollback(saved);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    #[test]
    fn all_lines_covers_scrollback_plus_screen() {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(3).unwrap(),
            NonZeroU16::new(10).unwrap(),
            100,
        );
        for i in 0..8 {
            parser.process(format!("line{i}\r\n").as_bytes());
        }

        let lines = all_lines(parser.screen_mut());
        // 8 content lines oldest-first, then the trailing empty row.
        assert_eq!(lines.len(), 9);
        for (i, l) in lines.iter().take(8).enumerate() {
            assert!(l.contains(&format!("line{i}")), "index {i} got {l:?}");
        }
        assert!(lines[8].trim().is_empty());
        // Restored the live view.
        assert_eq!(parser.screen().scrollback(), 0);
    }
}

#[cfg(test)]
mod osc52_tests {
    use super::*;

    #[test]
    fn osc52_copy_and_paste_roundtrip() {
        // Encode/decode helpers (Vietnamese text is multi-byte UTF-8).
        let reply = osc52_reply(b"c", "xin chào");
        assert!(reply.starts_with(b"\x1b]52;c;"));
        assert!(reply.ends_with(&[0x07]));
        let b64 = &reply[7..reply.len() - 1];
        assert_eq!(decode_osc52(b64).as_deref(), Some("xin chào"));

        // OSC 52 write through the parser reaches the clipboard sink.
        let (in_tx, _in_rx) = mpsc::unbounded_channel();
        let (clip_tx, mut clip_rx) = mpsc::unbounded_channel();
        let mut parser = vt100::Parser::new_with_callbacks(
            std::num::NonZeroU16::new(24).unwrap(),
            std::num::NonZeroU16::new(80).unwrap(),
            10,
            QueryResponder::with_clipboard(in_tx, clip_tx),
        );
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode("tmux copy ✓");
        parser.process(format!("\x1b]52;c;{b64}\x07").as_bytes());
        assert_eq!(clip_rx.try_recv().unwrap(), "tmux copy ✓");
    }
}
