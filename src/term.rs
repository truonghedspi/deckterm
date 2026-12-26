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
}

impl QueryResponder {
    pub fn new(tx: mpsc::UnboundedSender<Vec<u8>>) -> Self {
        Self { tx }
    }

    fn reply(&self, bytes: Vec<u8>) {
        let _ = self.tx.send(bytes);
    }
}

impl vt100::Callbacks for QueryResponder {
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
