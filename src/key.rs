//! Translate crossterm key events into the byte sequences a remote PTY
//! expects (xterm-style, honouring application cursor/keypad modes).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};

/// Terminal modes that change how keys must be encoded.
///
/// (Application *keypad* mode affects only the numeric keypad, which crossterm
/// does not report distinctly on Windows, so it is intentionally not tracked.)
#[derive(Clone, Copy, Debug, Default)]
pub struct TermModes {
    pub application_cursor: bool,
}

impl TermModes {
    pub fn from_screen(screen: &vt100::Screen) -> Self {
        Self {
            application_cursor: screen.application_cursor(),
        }
    }
}

/// xterm CSI modifier parameter: 1 = none, +1 shift, +2 alt, +4 ctrl.
fn mod_param(mods: KeyModifiers) -> u8 {
    let mut p = 1u8;
    if mods.contains(KeyModifiers::SHIFT) {
        p += 1;
    }
    if mods.contains(KeyModifiers::ALT) {
        p += 2;
    }
    if mods.contains(KeyModifiers::CONTROL) {
        p += 4;
    }
    p
}

fn fn_key(n: u8, mods: KeyModifiers) -> Vec<u8> {
    let code: u8 = match n {
        1..=4 => n,
        5 => 15,
        6 => 17,
        7 => 18,
        8 => 19,
        9 => 20,
        10 => 21,
        11 => 23,
        12 => 24,
        _ => return Vec::new(),
    };
    let m = mod_param(mods);
    if m == 1 {
        match n {
            1..=4 => vec![0x1b, b'O', b'P' + n - 1],
            _ => format!("\x1b[{code}~").into_bytes(),
        }
    } else {
        format!("\x1b[{code};{m}~").into_bytes()
    }
}

/// Encode a key press as bytes to send to the remote shell/program.
/// Returns `None` for keys that have no terminal encoding.
pub fn encode_key(ev: &KeyEvent, modes: TermModes) -> Option<Vec<u8>> {
    let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
    let alt = ev.modifiers.contains(KeyModifiers::ALT);
    let shift = ev.modifiers.contains(KeyModifiers::SHIFT);

    let mut out: Vec<u8> = Vec::new();
    if alt {
        out.push(0x1b);
    }

    match ev.code {
        KeyCode::Char(c) => {
            if ctrl {
                // Control character: mask off the upper bits of the ASCII code.
                out.push((c.to_ascii_lowercase() as u8) & 0x1f);
            } else {
                out.extend_from_slice(c.to_string().as_bytes());
            }
        }
        KeyCode::Null => out.push(0x00),
        // CSI-u lets a TUI distinguish Shift+Enter from the Enter submit key.
        KeyCode::Enter if shift && !ctrl && !alt => {
            out.extend_from_slice(b"\x1b[13;2u");
        }
        KeyCode::Enter => out.push(b'\r'),
        KeyCode::Backspace => out.push(0x7f),
        KeyCode::Tab => {
            if shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Left => out.extend_from_slice(if modes.application_cursor {
            b"\x1bOD"
        } else {
            b"\x1b[D"
        }),
        KeyCode::Right => out.extend_from_slice(if modes.application_cursor {
            b"\x1bOC"
        } else {
            b"\x1b[C"
        }),
        KeyCode::Up => out.extend_from_slice(if modes.application_cursor {
            b"\x1bOA"
        } else {
            b"\x1b[A"
        }),
        KeyCode::Down => out.extend_from_slice(if modes.application_cursor {
            b"\x1bOB"
        } else {
            b"\x1b[B"
        }),
        KeyCode::Home => out.extend_from_slice(if modes.application_cursor {
            b"\x1bOH"
        } else {
            b"\x1b[H"
        }),
        KeyCode::End => out.extend_from_slice(if modes.application_cursor {
            b"\x1bOF"
        } else {
            b"\x1b[F"
        }),
        KeyCode::Delete => out.extend_from_slice(b"\x1b[3~"),
        KeyCode::Insert => out.extend_from_slice(b"\x1b[2~"),
        KeyCode::PageUp => out.extend_from_slice(b"\x1b[5~"),
        KeyCode::PageDown => out.extend_from_slice(b"\x1b[6~"),
        KeyCode::F(n) => {
            if n == 0 {
                return None;
            }
            out.extend_from_slice(&fn_key(n, ev.modifiers));
        }
        _ => return None,
    }

    Some(out)
}

/// Encode a mouse event in SGR encoding (`ESC[<b;x;yM` on press, `m` on
/// release) — the format tmux, vim, and Claude/Codex TUIs request via
/// `?1006h`. Returns `None` for events with no mouse encoding.
pub fn encode_mouse_sgr(ev: &MouseEvent) -> Option<Vec<u8>> {
    use crossterm::event::{MouseButton, MouseEventKind};

    let b: u16 = match ev.kind {
        MouseEventKind::Down(btn) => match btn {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        },
        MouseEventKind::Up(_) => 3,
        MouseEventKind::ScrollUp => 64,
        MouseEventKind::ScrollDown => 65,
        MouseEventKind::ScrollLeft => 66,
        MouseEventKind::ScrollRight => 67,
        MouseEventKind::Drag(btn) => {
            let button = match btn {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
            };
            button + 32
        }
        MouseEventKind::Moved => 35,
    };
    let b =
        b + if ev.modifiers.contains(KeyModifiers::SHIFT) {
            4
        } else {
            0
        } + if ev.modifiers.contains(KeyModifiers::ALT) {
            8
        } else {
            0
        } + if ev.modifiers.contains(KeyModifiers::CONTROL) {
            16
        } else {
            0
        };

    let x = ev.column.saturating_add(1);
    let y = ev.row.saturating_add(1);
    let terminator = if matches!(ev.kind, MouseEventKind::Up(_)) {
        'm'
    } else {
        'M'
    };
    Some(format!("\x1b[<{b};{x};{y}{terminator}").into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState, MouseButton, MouseEventKind};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn mouse(kind: MouseEventKind) -> MouseEvent {
        MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn mouse_sgr_encoding() {
        assert_eq!(
            encode_mouse_sgr(&mouse(MouseEventKind::Down(MouseButton::Left))).unwrap(),
            b"\x1b[<0;1;1M"
        );
        assert_eq!(
            encode_mouse_sgr(&mouse(MouseEventKind::Down(MouseButton::Right))).unwrap(),
            b"\x1b[<2;1;1M"
        );
        assert_eq!(
            encode_mouse_sgr(&mouse(MouseEventKind::Up(MouseButton::Left))).unwrap(),
            b"\x1b[<3;1;1m"
        );
        assert_eq!(
            encode_mouse_sgr(&mouse(MouseEventKind::ScrollUp)).unwrap(),
            b"\x1b[<64;1;1M"
        );
        assert_eq!(
            encode_mouse_sgr(&mouse(MouseEventKind::Drag(MouseButton::Left))).unwrap(),
            b"\x1b[<32;1;1M"
        );
        assert_eq!(
            encode_mouse_sgr(&mouse(MouseEventKind::Moved)).unwrap(),
            b"\x1b[<35;1;1M"
        );
    }

    #[test]
    fn key_encoding_basics() {
        let modes = TermModes::default();
        assert_eq!(
            encode_key(&key(KeyCode::Char('a'), KeyModifiers::NONE), modes).unwrap(),
            b"a"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Enter, KeyModifiers::NONE), modes).unwrap(),
            b"\r"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL), modes).unwrap(),
            b"\x03"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Left, KeyModifiers::NONE), modes).unwrap(),
            b"\x1b[D"
        );
    }

    #[test]
    fn shift_enter_uses_csi_u() {
        assert_eq!(
            encode_key(
                &key(KeyCode::Enter, KeyModifiers::SHIFT),
                TermModes::default()
            )
            .unwrap(),
            b"\x1b[13;2u"
        );
    }
}
