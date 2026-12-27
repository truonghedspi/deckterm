//! Shell integration markers: OSC 133 (prompt/command/exit code) and OSC 7
//! (current working directory) emitted by bash/zsh/fish/PowerShell prompts.
//!
//! The scanner consumes raw PTY bytes incrementally (sequences may be split
//! across reads) and reports updates without retaining terminal output.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellPhase {
    Prompt,
    Command,
    Output,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellState {
    pub cwd: Option<String>,
    pub phase: Option<ShellPhase>,
    pub last_exit: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEvent {
    Cwd(String),
    Phase(ShellPhase),
    Exit(i32),
    /// Desktop notification via OSC 9 / 777 / 99.
    Notification(String),
    /// Terminal bell outside an OSC sequence.
    Bell,
}

#[derive(Debug, Default)]
pub struct OscScanner {
    /// Partial OSC payload: after ESC ] until BEL / ST.
    pending: Option<Vec<u8>>,
    saw_esc: bool,
    saw_bel: bool,
}

impl OscScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a raw output chunk; returns any shell-integration events in it.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<ShellEvent> {
        let mut events = Vec::new();
        for &b in bytes {
            if let Some(buf) = &mut self.pending {
                if b == 0x07 {
                    self.finish(&mut events);
                    continue;
                }
                if self.saw_esc {
                    self.saw_esc = false;
                    if b == b'\\' {
                        self.finish(&mut events);
                        continue;
                    }
                    buf.push(0x1b);
                }
                if b == 0x1b {
                    // Possible ST terminator (`ESC \`) or OSC restart.
                    self.saw_esc = true;
                } else {
                    // Include ESC as OSC-embedded data terminator handling:
                    // simple enough to push non-ESC bytes.
                    buf.push(b);
                    if buf.len() > 4096 {
                        self.pending = None; // malformed/huge OSC: drop
                    }
                }
            } else if b == 0x1b {
                // Look ahead needs state; mark candidate inside `saw_bel` field.
                self.saw_bel = true;
            } else if self.saw_bel {
                if b == b']' {
                    self.pending = Some(Vec::new());
                    self.saw_esc = false;
                }
                self.saw_bel = false;
            } else if b == 0x07 {
                events.push(ShellEvent::Bell);
            }
        }
        events
    }

    fn finish(&mut self, events: &mut Vec<ShellEvent>) {
        if let Some(buf) = self.pending.take() {
            let text = String::from_utf8_lossy(&buf);
            if let Some(ev) = parse_osc(&text) {
                events.push(ev);
            }
        }
        self.saw_esc = false;
    }
}

/// Parse the payload of an OSC sequence (without the `ESC ]` and terminator).
pub fn parse_osc(payload: &str) -> Option<ShellEvent> {
    if let Some(rest) = payload.strip_prefix("133;") {
        let code = rest.chars().next()?;
        return match code {
            'A' | 'B' => Some(ShellEvent::Phase(if code == 'A' {
                ShellPhase::Prompt
            } else {
                ShellPhase::Command
            })),
            'C' => Some(ShellEvent::Phase(ShellPhase::Output)),
            'D' => {
                // `133;D` or `133;D;<exit-status>`
                let code = rest
                    .split(';')
                    .nth(1)
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .unwrap_or(0);
                Some(ShellEvent::Exit(code))
            }
            _ => None,
        };
    }
    if let Some(rest) = payload.strip_prefix("7;") {
        // `OSC 7 ; file://hostname/path` (path may be percent-encoded).
        let url = rest.trim();
        if let Some(path) = url.strip_prefix("file://") {
            let after_host = path.find('/').map(|i| &path[i..]).unwrap_or("/");
            return Some(ShellEvent::Cwd(percent_decode(after_host)));
        }
        if let Some(path) = url.strip_prefix("file:") {
            if path.starts_with('/') {
                return Some(ShellEvent::Cwd(percent_decode(path)));
            }
        }
    }
    // ConEmu / Windows Terminal / iTerm style desktop notification.
    // OSC 9;4;... is a Windows Terminal progress report, not a notification.
    if let Some(rest) = payload.strip_prefix("9;") {
        if !rest.starts_with("4;") {
            let text = rest.trim();
            if !text.is_empty() {
                return Some(ShellEvent::Notification(text.to_string()));
            }
        }
    }
    // rxvt-unicode: OSC 777 ; notify ; title ; body
    if let Some(rest) = payload.strip_prefix("777;") {
        let parts: Vec<&str> = rest.splitn(3, ';').collect();
        let text = if parts.first() == Some(&"notify") {
            match parts.as_slice() {
                [_, title, body] if !title.trim().is_empty() && !body.trim().is_empty() => {
                    format!("{}: {}", title.trim(), body.trim())
                }
                [_, title, body] => {
                    let t = title.trim();
                    let b = body.trim();
                    if !b.is_empty() { b } else { t }.to_string()
                }
                [_, body] => body.trim().to_string(),
                _ => String::new(),
            }
        } else {
            rest.trim().to_string()
        };
        if !text.is_empty() {
            return Some(ShellEvent::Notification(text));
        }
    }
    // Kitty notifications: OSC 99 ; payload (metadata is optional).
    if let Some(rest) = payload.strip_prefix("99;") {
        let text = rest.trim();
        if !text.is_empty() {
            return Some(ShellEvent::Notification(text.to_string()));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl ShellState {
    pub fn apply(&mut self, event: &ShellEvent) {
        match event {
            ShellEvent::Cwd(p) => self.cwd = Some(p.clone()),
            ShellEvent::Phase(p) => self.phase = Some(*p),
            ShellEvent::Exit(code) => self.last_exit = Some(*code),
            ShellEvent::Notification(_) | ShellEvent::Bell => {}
        }
    }

    /// Human label for the status bar, e.g. `~/proj · exit 0`.
    pub fn status_suffix(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(c) = &self.cwd {
            parts.push(c.clone());
        }
        if let Some(code) = self.last_exit {
            if code != 0 {
                parts.push(format!("exit {code}"));
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" · "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_osc_133_and_7() {
        assert_eq!(
            parse_osc("133;A"),
            Some(ShellEvent::Phase(ShellPhase::Prompt))
        );
        assert_eq!(
            parse_osc("133;C"),
            Some(ShellEvent::Phase(ShellPhase::Output))
        );
        assert_eq!(parse_osc("133;D;7"), Some(ShellEvent::Exit(7)));
        assert_eq!(parse_osc("133;D"), Some(ShellEvent::Exit(0)));
        assert_eq!(
            parse_osc("7;file://host/home/me/my%20proj"),
            Some(ShellEvent::Cwd("/home/me/my proj".into()))
        );
        assert_eq!(parse_osc("0;window title"), None);
        assert_eq!(
            parse_osc("9;Build finished"),
            Some(ShellEvent::Notification("Build finished".into()))
        );
        assert_eq!(parse_osc("9;4;1;50"), None);
        assert_eq!(
            parse_osc("777;notify;Agent;Do you want to proceed?"),
            Some(ShellEvent::Notification(
                "Agent: Do you want to proceed?".into()
            ))
        );
        assert_eq!(
            parse_osc("99;Approval required"),
            Some(ShellEvent::Notification("Approval required".into()))
        );
    }

    #[test]
    fn scanner_handles_split_and_bel_or_st_terminators() {
        let mut sc = OscScanner::new();
        let bytes = b"\x1b]7;file://h/tmp%20x\x07hello\x1b]133;A\x1b\\run\x1b]133;D;2\x07";
        let events = sc.feed(bytes);
        assert_eq!(
            events,
            vec![
                ShellEvent::Cwd("/tmp x".into()),
                ShellEvent::Phase(ShellPhase::Prompt),
                ShellEvent::Exit(2),
            ]
        );
        // Split the sequence across calls.
        let mut sc = OscScanner::new();
        assert!(sc.feed(b"\x1b]133;").is_empty());
        assert_eq!(sc.feed(b"D;13\x1b\\"), vec![ShellEvent::Exit(13)]);
    }

    #[test]
    fn bell_outside_osc_is_reported_and_osc_bel_terminator_is_not() {
        let mut sc = OscScanner::new();
        assert_eq!(
            sc.feed(b"hello\x07\x1b]133;D;0\x07world\x07"),
            vec![ShellEvent::Bell, ShellEvent::Exit(0), ShellEvent::Bell,]
        );
    }

    #[test]
    fn state_applies_events() {
        let mut st = ShellState::default();
        st.apply(&ShellEvent::Cwd("/work".into()));
        st.apply(&ShellEvent::Exit(0));
        assert_eq!(st.status_suffix().as_deref(), Some("/work"));
        st.apply(&ShellEvent::Exit(1));
        assert_eq!(st.status_suffix().as_deref(), Some("/work · exit 1"));
    }
}
