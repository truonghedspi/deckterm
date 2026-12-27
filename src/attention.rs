//! Smart background-terminal attention detection.
//!
//! The old detector used a single "quiet for 700 ms" timer, which marked
//! thinking agents and half-finished output as needing review. This module
//! builds explicit evidence instead:
//!
//! * strong signals: OSC 133 `D` (command exit), OSC 9/777/99 notifications,
//!   terminal bell, approval/question prompts, closed/error state;
//! * medium signals: a real shell prompt on the cursor row, outside the
//!   alternate screen and after a short quiet period;
//! * weak signals (silence alone) never raise an action badge.
//!
//! A focused terminal is never marked while the user is looking at it, and a
//! command that finishes while focused is acknowledged so switching tabs later
//! does not produce a stale badge. A command that is still running when the
//! user switches away can still raise a badge when it finishes.

use std::time::{Duration, Instant};

use crate::settings::AttentionSettings;
use crate::shell_integration::ShellEvent;

/// Severity ordering is intentional: a later, stronger signal can upgrade a
/// lighter one (for example a bell followed by an approval prompt).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AttentionKind {
    None,
    Finished,
    Error,
    InputNeeded,
}

impl AttentionKind {
    pub fn has_badge(self) -> bool {
        self != AttentionKind::None
    }

    pub fn is_urgent(self) -> bool {
        matches!(self, AttentionKind::InputNeeded | AttentionKind::Error)
    }

    pub fn label(self) -> &'static str {
        match self {
            AttentionKind::None => "",
            AttentionKind::Finished => "Finished",
            AttentionKind::Error => "Error",
            AttentionKind::InputNeeded => "Needs input",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionSource {
    Osc133,
    Notification,
    Bell,
    Prompt,
    InputPattern,
    Closed,
    Error,
    Agent,
}

impl AttentionSource {
    pub fn label(self) -> &'static str {
        match self {
            AttentionSource::Osc133 => "shell integration",
            AttentionSource::Notification => "terminal notification",
            AttentionSource::Bell => "terminal bell",
            AttentionSource::Prompt => "shell prompt",
            AttentionSource::InputPattern => "prompt pattern",
            AttentionSource::Closed => "session closed",
            AttentionSource::Error => "session error",
            AttentionSource::Agent => "agent transcript",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionSignal {
    pub kind: AttentionKind,
    pub source: AttentionSource,
    pub reason: String,
    pub strong: bool,
}

/// Plain-text snapshot of the visible terminal screen used by the detector.
/// Taking a snapshot at scan time avoids retaining a full copy of every output
/// chunk for every background session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScreenSnapshot {
    pub alternate_screen: bool,
    pub cursor_visible: bool,
    pub cursor_at_end: bool,
    pub cursor_line: String,
    /// Last non-empty visible lines, oldest first (at most 12).
    pub tail: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanOutcome {
    pub fired: Option<AttentionSignal>,
    /// The screen matched but the quiet/debounce window has not elapsed yet;
    /// the caller should scan again shortly without waiting for new output.
    pub pending: bool,
}

/// Snapshot the visible screen. Restores the caller's scrollback offset so a
/// background scan never disturbs the rendered viewport.
pub fn snapshot_screen(screen: &mut vt100::Screen) -> ScreenSnapshot {
    let saved = screen.scrollback();
    if saved != 0 {
        screen.set_scrollback(0);
    }
    let (rows, cols) = screen.size();
    let h = rows.get() as usize;
    let width = cols.get();
    let lines: Vec<String> = screen.rows(0, width).collect();
    let alternate_screen = screen.alternate_screen();
    let cursor_visible = !screen.hide_cursor();
    let (crow, ccol) = screen.cursor_position();
    if saved != 0 {
        screen.set_scrollback(saved);
    }
    let cursor_line = lines.get(crow as usize).cloned().unwrap_or_default();
    let trimmed_len = cursor_line.trim_end().chars().count();
    let cursor_at_end = (ccol as usize) >= trimmed_len;
    let tail = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(12)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    ScreenSnapshot {
        alternate_screen,
        cursor_visible: cursor_visible && (crow as usize) < h,
        cursor_at_end,
        cursor_line,
        tail,
    }
}

/// Built-in approval/question/confirmation patterns. Kept deliberately
/// specific to avoid marking ordinary questions or compiler output.
const INPUT_PATTERNS: &[&str] = &[
    "do you want to",
    "would you like",
    "allow this",
    "approve this",
    "requires approval",
    "approval required",
    "permission required",
    "permission requested",
    "proceed?",
    "continue?",
    "run this command",
    "execute this command",
    "confirm?",
    "please confirm",
    "are you sure",
    "(y/n)",
    "[y/n]",
    "(yes/no)",
    "[yes/no]",
    "yes/no",
    "press enter to continue",
    "press any key to continue",
    "press enter to confirm",
    "enter to confirm",
    "password:",
    "enter passphrase",
    "enter password",
    "passphrase for",
    "input required",
    "needs your input",
    "awaiting input",
    "awaiting approval",
    "waiting for approval",
    "waiting for input",
    "waiting for your",
    "waiting for response",
    "select an option",
    "choose an option",
    "❯ 1. yes",
    "> 1. yes",
    "type your answer",
    "enter your response",
    "hit enter to",
];

/// Detect an approval/question prompt in recent terminal lines. Returns a
/// short, human-readable reason for the badge tooltip.
pub fn detect_input_needed(lines: &[String], custom: &[String]) -> Option<String> {
    let recent: Vec<&String> = lines
        .iter()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(10)
        .collect();
    if recent.is_empty() {
        return None;
    }
    // User-configured patterns first (they are explicit intent).
    for pat in custom {
        let p = pat.trim().to_lowercase();
        if p.is_empty() {
            continue;
        }
        for line in &recent {
            if line.to_lowercase().contains(&p) {
                return Some(format!("Matched custom pattern: \"{}\"", pat.trim()));
            }
        }
    }
    for line in recent {
        let trimmed = line.trim();
        let low = trimmed.to_lowercase();
        let option_line =
            low.starts_with("1. yes") || low.starts_with("1) yes") || low.starts_with("1. y");
        if option_line {
            return Some(format!("Waiting for a choice: \"{}\"", excerpt(trimmed)));
        }
        if let Some(pat) = INPUT_PATTERNS.iter().find(|p| low.contains(**p)) {
            return Some(format!("Detected \"{}\": \"{}\"", pat, excerpt(trimmed)));
        }
    }
    None
}

fn excerpt(line: &str) -> String {
    const MAX: usize = 100;
    if line.chars().count() <= MAX {
        return line.to_string();
    }
    let mut s: String = line.chars().take(MAX).collect();
    s.push('…');
    s
}

/// Is this line a recognizable shell prompt waiting for the next command?
pub fn is_shell_prompt(line: &str) -> bool {
    let s = line.trim_end();
    if s.is_empty() || s.chars().count() > 500 {
        return false;
    }
    // PowerShell (`PS C:\Users\me>`) and custom PS prompts.
    if s.starts_with("PS") && s.ends_with('>') {
        return true;
    }
    // Windows cmd (`C:\Users\me>`).
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && s.ends_with('>')
        && s.matches('>').count() == 1
    {
        return true;
    }
    // POSIX bash/zsh prompts.
    if s.ends_with('$')
        && (s.contains('@')
            || s.starts_with("~/")
            || s.starts_with('/')
            || s.starts_with('[')
            || s.starts_with('(')
            || s.starts_with("bash-")
            || s.starts_with("sh-"))
    {
        return true;
    }
    if s.ends_with('#') && (s.contains('@') || s.starts_with("root@") || s.starts_with('[')) {
        return true;
    }
    if s.ends_with('%') && (s.contains('@') || s.starts_with('~') || s.starts_with('[')) {
        return true;
    }
    // Fish / starship / p10k glyph prompts.
    if matches!(s.chars().last(), Some('❯') | Some('λ') | Some('»')) {
        return true;
    }
    if s.ends_with('>')
        && (s.starts_with('~') || s.starts_with('/') || s.eq(">") || s.contains(" ~"))
    {
        return true;
    }
    false
}

/// Classify a screen snapshot into InputNeeded / Finished.
pub fn classify_screen(snap: &ScreenSnapshot, cfg: &AttentionSettings) -> Option<AttentionSignal> {
    if let Some(reason) = detect_input_needed(&snap.tail, &cfg.custom_input_patterns) {
        return Some(AttentionSignal {
            kind: AttentionKind::InputNeeded,
            source: AttentionSource::InputPattern,
            reason,
            strong: true,
        });
    }
    // Prompt heuristics are only safe on the normal screen with a visible
    // cursor at the end of the prompt line. Full-screen TUIs (vim, htop,
    // Claude/Codex alternate-screen UIs) must not be treated as "done" from
    // prompt shapes alone — their strong/input patterns above still work.
    if snap.alternate_screen || !snap.cursor_visible || !snap.cursor_at_end {
        return None;
    }
    let cursor = snap.cursor_line.trim_end();
    let last = snap.tail.last().map(|l| l.trim_end()).unwrap_or("");
    if !cursor.is_empty() && cursor == last && is_shell_prompt(cursor) {
        return Some(AttentionSignal {
            kind: AttentionKind::Finished,
            source: AttentionSource::Prompt,
            reason: format!("Shell prompt returned: \"{}\"", excerpt(cursor)),
            strong: false,
        });
    }
    None
}

/// Classify a terminal notification's text (OSC 9 / 777 / 99, BEL fallback).
pub fn classify_notification(text: &str) -> AttentionSignal {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return AttentionSignal {
            kind: AttentionKind::Finished,
            source: AttentionSource::Notification,
            reason: "Terminal notification".into(),
            strong: true,
        };
    }
    if let Some(reason) = detect_input_needed(&[trimmed.to_string()], &[]) {
        return AttentionSignal {
            kind: AttentionKind::InputNeeded,
            source: AttentionSource::Notification,
            reason,
            strong: true,
        };
    }
    let low = trimmed.to_lowercase();
    let errorish = ["failed", "error", "aborted", "crashed", "denied"];
    if errorish.iter().any(|w| low.contains(w)) {
        return AttentionSignal {
            kind: AttentionKind::Error,
            source: AttentionSource::Notification,
            reason: format!("Notification: \"{}\"", excerpt(trimmed)),
            strong: true,
        };
    }
    AttentionSignal {
        kind: AttentionKind::Finished,
        source: AttentionSource::Notification,
        reason: format!("Notification: \"{}\"", excerpt(trimmed)),
        strong: true,
    }
}

/// Parse the latest attention-relevant event from Claude Code / Codex JSONL
/// transcripts. Callers can feed the newest transcript tail (the dead-simple
/// tail command in `agent::usage_from_logs` is suitable).
pub fn parse_agent_jsonl_attention(text: &str) -> Option<AttentionSignal> {
    for line in text.lines().rev().take(20) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let kind_strings = [
            v.get("type").and_then(|x| x.as_str()),
            v.get("subtype").and_then(|x| x.as_str()),
            v.pointer("/payload/type").and_then(|x| x.as_str()),
            v.pointer("/payload/event").and_then(|x| x.as_str()),
        ];
        let any_kind = |needle: &str| kind_strings.iter().flatten().any(|k| *k == needle);
        // Codex / Claude approval and user-input requests.
        for needle in [
            "permission_request",
            "approval_request",
            "exec_approval_request",
            "apply_patch_approval_request",
            "request_user_input",
            "needs_input",
        ] {
            if any_kind(needle) {
                return Some(AttentionSignal {
                    kind: AttentionKind::InputNeeded,
                    source: AttentionSource::Agent,
                    reason: format!("Agent transcript: {needle}"),
                    strong: true,
                });
            }
        }
        // Claude Code result line.
        if any_kind("result") {
            let failed = v.get("is_error").and_then(|x| x.as_bool()).unwrap_or(false);
            return Some(AttentionSignal {
                kind: if failed {
                    AttentionKind::Error
                } else {
                    AttentionKind::Finished
                },
                source: AttentionSource::Agent,
                reason: if failed {
                    "Agent turn failed".into()
                } else {
                    "Agent turn complete".into()
                },
                strong: true,
            });
        }
        // Codex turn completion / abort.
        for needle in [
            "task_complete",
            "turn_complete",
            "agent_turn_complete",
            "turn_done",
        ] {
            if any_kind(needle) {
                return Some(AttentionSignal {
                    kind: AttentionKind::Finished,
                    source: AttentionSource::Agent,
                    reason: format!("Agent transcript: {needle}"),
                    strong: true,
                });
            }
        }
        if any_kind("turn_aborted") || any_kind("error") {
            return Some(AttentionSignal {
                kind: AttentionKind::Error,
                source: AttentionSource::Agent,
                reason: "Agent turn aborted/error".into(),
                strong: true,
            });
        }
        // A message asking a confirmation/approval question in its text.
        let message_text = v
            .get("message")
            .map(|m| m.to_string())
            .or_else(|| v.get("payload").map(|p| p.to_string()))
            .unwrap_or_default();
        if !message_text.is_empty() {
            if let Some(reason) = detect_input_needed(&[message_text], &[]) {
                return Some(AttentionSignal {
                    kind: AttentionKind::InputNeeded,
                    source: AttentionSource::Agent,
                    reason,
                    strong: true,
                });
            }
        }
        // Only the latest parseable event drives state; older lines in a
        // transcript are history and may contain stale questions.
        return None;
    }
    None
}

/// Per-session attention state machine. Pure Rust and time-injectable so the
/// debounce/hysteresis rules can be unit-tested without sleeping.
#[derive(Debug, Clone)]
pub struct AttentionDetector {
    kind: AttentionKind,
    source: Option<AttentionSource>,
    reason: String,
    changed_at: Option<Instant>,
    user_has_input: bool,
    command_seq: u64,
    acknowledged_seq: Option<u64>,
    command_started: Option<Instant>,
    last_output: Option<Instant>,
    last_output_focused: bool,
    snoozed: bool,
}

impl Default for AttentionDetector {
    fn default() -> Self {
        Self {
            kind: AttentionKind::None,
            source: None,
            reason: String::new(),
            changed_at: None,
            user_has_input: false,
            command_seq: 0,
            acknowledged_seq: None,
            command_started: None,
            last_output: None,
            last_output_focused: false,
            snoozed: false,
        }
    }
}

impl AttentionDetector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn kind(&self) -> AttentionKind {
        self.kind
    }

    pub fn has_attention(&self) -> bool {
        self.kind.has_badge()
    }

    pub fn source(&self) -> Option<AttentionSource> {
        self.source
    }

    pub fn source_label(&self) -> &'static str {
        self.source.map(AttentionSource::label).unwrap_or("")
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub fn changed_at(&self) -> Option<Instant> {
        self.changed_at
    }

    pub fn last_output(&self) -> Option<Instant> {
        self.last_output
    }

    pub fn snoozed(&self) -> bool {
        self.snoozed
    }

    pub fn user_has_input(&self) -> bool {
        self.user_has_input
    }

    pub fn command_seq(&self) -> u64 {
        self.command_seq
    }

    pub fn acknowledged_seq(&self) -> Option<u64> {
        self.acknowledged_seq
    }

    fn current_generation_unacked(&self) -> bool {
        self.acknowledged_seq
            .map_or(true, |acked| self.command_seq > acked)
    }

    /// A command that can report "finished" must have been initiated by the
    /// user (so shell startup banners never badge).
    fn can_fire_finished(&self) -> bool {
        self.user_has_input && self.current_generation_unacked()
    }

    fn clear_display(&mut self) {
        self.kind = AttentionKind::None;
        self.source = None;
        self.reason.clear();
    }

    /// User submitted input/command (Enter, clipboard send, voice send).
    pub fn on_user_input(&mut self, now: Instant) {
        self.command_seq = self.command_seq.saturating_add(1).max(1);
        self.user_has_input = true;
        self.command_started = Some(now);
        self.acknowledged_seq = None;
        self.snoozed = false;
        self.clear_display();
        self.changed_at = Some(now);
        // Do not scan until the command actually produces output.
        self.last_output = None;
        self.last_output_focused = false;
    }

    /// Acknowledge an existing badge without suppressing a still-running
    /// command when the user switches away later.
    pub fn on_focus(&mut self) {
        if self.kind.has_badge() {
            self.acknowledged_seq = Some(self.command_seq);
        }
        self.clear_display();
    }

    /// Click badge / click pane to clear an attention state.
    pub fn acknowledge(&mut self) {
        if self.kind.has_badge() {
            self.acknowledged_seq = Some(self.command_seq);
        }
        self.clear_display();
    }

    /// Mute this session until the next user input.
    pub fn snooze(&mut self) {
        self.snoozed = true;
        self.acknowledged_seq = Some(self.command_seq);
        self.clear_display();
    }

    fn upgrade(&mut self, signal: AttentionSignal, now: Instant) -> Option<AttentionSignal> {
        if signal.kind == AttentionKind::None {
            return None;
        }
        if self.kind == AttentionKind::None || signal.kind > self.kind {
            self.kind = signal.kind;
            self.source = Some(signal.source);
            self.reason = signal.reason.clone();
            self.changed_at = Some(now);
            return Some(signal);
        }
        None
    }

    /// Feed output bytes' metadata plus OSC/notification events collected from
    /// them. Screen-based heuristics are evaluated separately by `on_screen`.
    pub fn on_output(
        &mut self,
        now: Instant,
        events: &[ShellEvent],
        focused: bool,
        min_command_ms: u64,
    ) -> Option<AttentionSignal> {
        self.last_output = Some(now);
        self.last_output_focused = focused;
        if focused {
            if self.has_attention() {
                self.on_focus();
            }
            // The active terminal must never show a badge. A completed command
            // observed while focused is acknowledged so switching tabs later
            // does not raise a stale badge. A still-running command stays
            // unacknowledged until it finishes in the background.
            for ev in events {
                match ev {
                    ShellEvent::Exit(_) => {
                        if self.user_has_input {
                            self.acknowledged_seq = Some(self.command_seq);
                        }
                        self.clear_display();
                    }
                    ShellEvent::Notification(text) => {
                        let sig = classify_notification(text);
                        if sig.kind != AttentionKind::InputNeeded {
                            if self.user_has_input {
                                self.acknowledged_seq = Some(self.command_seq);
                            }
                            self.clear_display();
                        }
                    }
                    ShellEvent::Bell => {}
                    ShellEvent::Cwd(_) | ShellEvent::Phase(_) => {}
                }
            }
            return None;
        }
        if self.snoozed {
            return None;
        }
        let mut fired: Option<AttentionSignal> = None;
        for ev in events {
            let signal = match ev {
                ShellEvent::Exit(code) => {
                    if !self.can_fire_finished() {
                        continue;
                    }
                    let elapsed = self
                        .command_started
                        .map(|t| now.saturating_duration_since(t))
                        .unwrap_or_default();
                    if elapsed < Duration::from_millis(min_command_ms) {
                        // Fast background completions can be muted via config.
                        // Acknowledge the generation so the later prompt scan
                        // does not re-surface the same short command.
                        self.acknowledged_seq = Some(self.command_seq);
                        continue;
                    }
                    if *code == 0 {
                        AttentionSignal {
                            kind: AttentionKind::Finished,
                            source: AttentionSource::Osc133,
                            reason: "Command exited with code 0".into(),
                            strong: true,
                        }
                    } else {
                        AttentionSignal {
                            kind: AttentionKind::Error,
                            source: AttentionSource::Osc133,
                            reason: format!("Command exited with code {code}"),
                            strong: true,
                        }
                    }
                }
                ShellEvent::Notification(text) => {
                    let sig = classify_notification(text);
                    let allowed = if sig.kind == AttentionKind::InputNeeded {
                        self.current_generation_unacked()
                    } else {
                        self.can_fire_finished()
                    };
                    if !allowed {
                        continue;
                    }
                    sig
                }
                ShellEvent::Bell => {
                    if !self.can_fire_finished() {
                        continue;
                    }
                    AttentionSignal {
                        kind: AttentionKind::Finished,
                        source: AttentionSource::Bell,
                        reason: "Terminal bell".into(),
                        strong: true,
                    }
                }
                ShellEvent::Cwd(_) | ShellEvent::Phase(_) => continue,
            };
            if let Some(sig) = self.upgrade(signal, now) {
                fired = Some(sig);
            }
        }
        fired
    }

    /// Evaluate a screen snapshot after a quiet period. `min_command_ms` is
    /// supplied by the caller on strong OSC events through `on_output`; the
    /// prompt fallback uses only the debounce/quiet thresholds.
    pub fn on_screen(
        &mut self,
        now: Instant,
        cfg: &AttentionSettings,
        snap: &ScreenSnapshot,
    ) -> ScanOutcome {
        let Some(sig) = classify_screen(snap, cfg) else {
            return ScanOutcome::default();
        };
        if self.snoozed {
            return ScanOutcome::default();
        }
        let Some(last) = self.last_output else {
            return ScanOutcome::default();
        };
        let quiet = now.saturating_duration_since(last);
        let debounce = Duration::from_millis(cfg.debounce_ms.clamp(50, 2_000));
        let quiet_window = Duration::from_millis(cfg.quiet_ms.clamp(100, 5_000));
        match sig.kind {
            AttentionKind::InputNeeded => {
                if !self.current_generation_unacked() {
                    return ScanOutcome::default();
                }
                if quiet < debounce {
                    return ScanOutcome {
                        fired: None,
                        pending: true,
                    };
                }
                let fired = self.upgrade(sig, now);
                ScanOutcome {
                    fired,
                    pending: false,
                }
            }
            AttentionKind::Finished => {
                if !self.can_fire_finished() {
                    return ScanOutcome::default();
                }
                // A command observed finishing while focused was already seen
                // by the user: acknowledge it instead of raising a badge when
                // they later switch tabs.
                if self.last_output_focused {
                    self.acknowledged_seq = Some(self.command_seq);
                    self.clear_display();
                    return ScanOutcome::default();
                }
                if quiet < quiet_window {
                    return ScanOutcome {
                        fired: None,
                        pending: true,
                    };
                }
                let fired = self.upgrade(sig, now);
                ScanOutcome {
                    fired,
                    pending: false,
                }
            }
            _ => ScanOutcome::default(),
        }
    }

    /// Force a status-based signal (session error / closed).
    pub fn force(
        &mut self,
        now: Instant,
        signal: AttentionSignal,
        focused: bool,
    ) -> Option<AttentionSignal> {
        if focused {
            self.clear_display();
            return None;
        }
        if self.snoozed {
            return None;
        }
        self.upgrade(signal, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(prompt: &str, alt: bool) -> ScreenSnapshot {
        ScreenSnapshot {
            alternate_screen: alt,
            cursor_visible: true,
            cursor_at_end: true,
            cursor_line: prompt.into(),
            tail: vec!["some output".into(), prompt.into()],
        }
    }

    #[test]
    fn shell_prompt_patterns_are_specific() {
        for p in [
            "PS C:\\Users\\Loren>",
            "PS>",
            "C:\\Users\\me>",
            "ubuntu@host:~/proj$",
            "root@host:/#",
            "[me@host proj]$",
            "~/proj ❯",
            "~/proj>",
        ] {
            assert!(is_shell_prompt(p), "expected prompt: {p}");
        }
        for p in [
            "build finished",
            "error: failed to compile",
            "cost is $",
            "some text ending >",
            "checked 3 files",
        ] {
            assert!(!is_shell_prompt(p), "unexpected prompt: {p}");
        }
    }

    #[test]
    fn detects_input_prompts_custom_and_alt_screen() {
        let cfg = AttentionSettings::default();
        let s = snap("Do you want to proceed? [y/N]", false);
        let sig = classify_screen(&s, &cfg).unwrap();
        assert_eq!(sig.kind, AttentionKind::InputNeeded);

        let alt = snap("Allow this tool to run? ❯ 1. Yes", true);
        let sig = classify_screen(&alt, &cfg).unwrap();
        assert_eq!(sig.kind, AttentionKind::InputNeeded);

        let mut custom = cfg.clone();
        custom.custom_input_patterns = vec!["run migration?".into()];
        let s = snap("run migration?", false);
        assert_eq!(
            classify_screen(&s, &custom).unwrap().kind,
            AttentionKind::InputNeeded
        );

        // Prompt heuristic is disabled on alternate screens.
        let alt_prompt = snap("PS C:\\Users\\Loren>", true);
        assert!(classify_screen(&alt_prompt, &cfg).is_none());
        // Cursor must be at the end of the prompt line.
        let mut mid = snap("PS C:\\Users\\Loren>", false);
        mid.cursor_at_end = false;
        assert!(classify_screen(&mid, &cfg).is_none());
        // Cursor hidden (spinner/TUI) disables prompt heuristic.
        let mut hidden = snap("PS C:\\Users\\Loren>", false);
        hidden.cursor_visible = false;
        assert!(classify_screen(&hidden, &cfg).is_none());
    }

    #[test]
    fn startup_banner_never_raises_finished_and_focused_finish_is_acked() {
        let cfg = AttentionSettings::default();
        let mut d = AttentionDetector::new();
        let now = Instant::now();
        d.on_output(now, &[], false, 0);
        let s = snap("PS C:\\Users\\Loren>", false);
        let out = d.on_screen(now + Duration::from_secs(1), &cfg, &s);
        assert!(out.fired.is_none());
        assert!(!d.has_attention());

        // Background command finished after quiet window.
        d.on_user_input(now);
        d.on_output(now, &[], false, 0);
        let mut out = d.on_screen(now + Duration::from_millis(200), &cfg, &s);
        assert!(out.pending);
        assert!(out.fired.is_none());
        out = d.on_screen(now + Duration::from_millis(600), &cfg, &s);
        assert_eq!(out.fired.unwrap().kind, AttentionKind::Finished);
        assert_eq!(d.kind(), AttentionKind::Finished);

        // Focus a completed badge: it clears and does not return on blur.
        d.on_focus();
        assert!(!d.has_attention());
        assert!(
            d.on_screen(now + Duration::from_secs(1), &cfg, &s)
                .fired
                .is_none()
        );

        // A command whose last output happened while focused is acknowledged.
        d.on_user_input(now);
        d.on_output(now, &[], true, 0);
        assert!(
            !d.on_screen(now + Duration::from_secs(1), &cfg, &s)
                .fired
                .is_some()
        );
        assert!(!d.has_attention());

        // A command started while focused, then finishing in the background,
        // still badges: the last output was in the background.
        d.on_user_input(now);
        d.on_output(now, &[], true, 0); // echoed command while focused
        d.on_output(now + Duration::from_millis(50), &[], false, 0); // finishing output
        assert!(
            !d.on_screen(now + Duration::from_millis(100), &cfg, &s)
                .fired
                .is_some()
        );
        let out = d.on_screen(now + Duration::from_secs(1), &cfg, &s);
        assert_eq!(out.fired.unwrap().kind, AttentionKind::Finished);
    }

    #[test]
    fn strong_events_override_and_snooze_waits_for_new_input() {
        let mut d = AttentionDetector::new();
        let now = Instant::now();
        d.on_user_input(now);
        // Bell says finished, then a notification with approval upgrades it.
        let first = d.on_output(now, &[ShellEvent::Bell], false, 0).unwrap();
        assert_eq!(first.kind, AttentionKind::Finished);
        let second = d
            .on_output(
                now + Duration::from_millis(10),
                &[ShellEvent::Notification("Do you want to proceed?".into())],
                false,
                0,
            )
            .unwrap();
        assert_eq!(second.kind, AttentionKind::InputNeeded);
        assert_eq!(d.kind(), AttentionKind::InputNeeded);

        d.snooze();
        assert!(d.snoozed());
        assert!(!d.has_attention());
        assert!(
            d.on_output(
                now + Duration::from_millis(20),
                &[ShellEvent::Bell],
                false,
                0
            )
            .is_none()
        );
        // New input clears snooze and can badge again.
        d.on_user_input(now + Duration::from_millis(30));
        assert!(!d.snoozed());
        assert_eq!(
            d.on_output(
                now + Duration::from_millis(40),
                &[ShellEvent::Exit(0)],
                false,
                0
            )
            .unwrap()
            .kind,
            AttentionKind::Finished
        );
        // Focus while a command is still running does not acknowledge it:
        // after switching away, completion can still badge.
        d.on_user_input(now);
        d.on_output(now, &[], true, 0); // echo in focused pane
        d.on_focus();
        d.on_output(now + Duration::from_millis(20), &[], false, 0);
        assert_eq!(
            d.on_output(
                now + Duration::from_millis(30),
                &[ShellEvent::Exit(0)],
                false,
                0
            )
            .unwrap()
            .kind,
            AttentionKind::Finished
        );
    }

    #[test]
    fn fast_osc_completion_can_be_suppressed_by_min_duration() {
        let cfg = AttentionSettings::default();
        let mut d = AttentionDetector::new();
        let now = Instant::now();
        d.on_user_input(now);
        // 10 ms exit with a 500 ms minimum is muted, and the generation is
        // acknowledged so the prompt fallback does not resurface it.
        assert!(
            d.on_output(
                now + Duration::from_millis(10),
                &[ShellEvent::Exit(0)],
                false,
                500
            )
            .is_none()
        );
        assert!(!d.has_attention());
        let s = snap("PS C:\\Users\\Loren>", false);
        assert!(
            !d.on_screen(now + Duration::from_secs(1), &cfg, &s)
                .fired
                .is_some()
        );
        // A slower command with the same minimum still notifies.
        d.on_user_input(now);
        assert_eq!(
            d.on_output(
                now + Duration::from_millis(600),
                &[ShellEvent::Exit(0)],
                false,
                500
            )
            .unwrap()
            .kind,
            AttentionKind::Finished
        );
    }

    #[test]
    fn notification_and_agent_jsonl_classification() {
        assert_eq!(
            classify_notification("build finished").kind,
            AttentionKind::Finished
        );
        assert_eq!(
            classify_notification("Permission required: run bash").kind,
            AttentionKind::InputNeeded
        );
        assert_eq!(
            classify_notification("build failed").kind,
            AttentionKind::Error
        );

        let claude_done = r#"{"type":"result","subtype":"success","is_error":false}"#;
        assert_eq!(
            parse_agent_jsonl_attention(claude_done).unwrap().kind,
            AttentionKind::Finished
        );
        let claude_perm = r#"{"type":"assistant","message":{"content":"Do you want to proceed?"}}"#;
        assert_eq!(
            parse_agent_jsonl_attention(claude_perm).unwrap().kind,
            AttentionKind::InputNeeded
        );
        let codex_approval = r#"{"type":"event_msg","payload":{"type":"exec_approval_request"}}"#;
        assert_eq!(
            parse_agent_jsonl_attention(codex_approval).unwrap().kind,
            AttentionKind::InputNeeded
        );
        let codex_done = r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#;
        assert_eq!(
            parse_agent_jsonl_attention(codex_done).unwrap().kind,
            AttentionKind::Finished
        );
        // A normal mid-turn assistant message without a prompt/question is not
        // classified as finished.
        let assistant_mid = r#"{"type":"assistant","message":{"content":"working on it"}}"#;
        assert!(parse_agent_jsonl_attention(assistant_mid).is_none());
    }

    #[test]
    fn screen_snapshot_reads_prompt_and_alternate_screen() {
        use std::num::NonZeroU16;
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(6).unwrap(),
            NonZeroU16::new(40).unwrap(),
            100,
        );
        parser.process(b"output\r\nPS C:\\Users\\Loren>");
        let s = snapshot_screen(parser.screen_mut());
        assert!(!s.alternate_screen);
        assert!(s.cursor_visible);
        assert!(s.cursor_at_end);
        assert!(s.cursor_line.contains("PS C:\\Users\\Loren>"));
        assert!(is_shell_prompt(&s.cursor_line));
        // Enter alternate screen: prompt heuristic must stop.
        parser.process(b"\x1b[?1049h");
        let s = snapshot_screen(parser.screen_mut());
        assert!(s.alternate_screen);
    }
}
