//! Voice mode: local Windows TTS (SAPI), speech-to-text (System.Speech
//! dictation), and the response processor that turns raw terminal output into
//! speakable summaries.
//!
//! Everything runs on the desktop (no EC2/cloud dependency): SAPI for TTS,
//! the built-in Windows desktop recognizer for dictation. Code, diffs, stack
//! traces and shell prompts are filtered out before anything is spoken.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

/// How much of an agent's response is read aloud.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadingMode {
    Off,
    Summary,
    Full,
}

impl ReadingMode {
    pub fn all() -> [ReadingMode; 3] {
        [ReadingMode::Off, ReadingMode::Summary, ReadingMode::Full]
    }

    pub fn label(self) -> &'static str {
        match self {
            ReadingMode::Off => "Off",
            ReadingMode::Summary => "Summary",
            ReadingMode::Full => "Full",
        }
    }
}

// ---- response processor ----------------------------------------------------

/// Remove ANSI escape sequences and non-printable control characters.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: parameter bytes then final byte 0x40..=0x7e.
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') | Some('P') | Some('^') | Some('_') => {
                    chars.next();
                    // OSC/string sequence: ends with BEL or ST (ESC \).
                    while let Some(n) = chars.next() {
                        if n == '\u{7}' {
                            break;
                        }
                        if n == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some('(') | Some(')') | Some('#') => {
                    chars.next();
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\r' {
            // Drop carriage returns; keep newlines/tabs.
        } else if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn is_noise_line(t: &str) -> bool {
    if t.is_empty() {
        return true;
    }
    // Shell prompts, banners and path lines.
    if t.starts_with("PS ")
        || t.starts_with("Microsoft Windows [")
        || t.starts_with("Copyright (C)")
        || t.starts_with(">>>")
        || t.starts_with("❯")
        || t.starts_with("$ ")
        || t.starts_with("λ ")
    {
        return true;
    }
    // Drive paths like "C:\Users\..." or "/home/...".
    let mut it = t.chars();
    if let (Some(first), Some(':')) = (it.next(), it.next()) {
        if first.is_ascii_alphabetic() && matches!(it.next(), Some('\\') | Some('/')) {
            return true;
        }
    }
    if t.starts_with('/') || t.starts_with("~/") {
        return true;
    }
    // Diff / patch markers and bullets.
    if t.starts_with("diff --git")
        || t.starts_with("@@")
        || t.starts_with("+++")
        || t.starts_with("---")
        || t.starts_with('+')
        || t.starts_with('-')
    {
        return true;
    }
    // Stack trace / traceback / log noise.
    if (t.starts_with("at ") && t.contains('('))
        || t.starts_with("Traceback ")
        || t.starts_with("File \"")
        || t.starts_with("note: run with `RUST_BACKTRACE")
        || t.starts_with("npm ERR!")
        || t.starts_with("npm WARN")
    {
        return true;
    }
    // Box drawing / separators.
    if t.chars()
        .all(|c| "─│┌┐└┘├┤┬┴┼═║╔╗╚╝╠╣╦╩╬-–—_=* ".contains(c))
    {
        return true;
    }
    // Code-ish lines: too many punctuation symbols relative to length.
    let len = t.chars().count() as f32;
    let code = t
        .chars()
        .filter(|c| "{}[]();=<>|&$#`~^\\".contains(*c))
        .count() as f32;
    if len > 0.0 && code / len > 0.12 {
        return true;
    }
    // Paths / bare identifiers with no spaces.
    if !t.contains(' ') && t.chars().count() > 28 && (t.contains('/') || t.contains('\\')) {
        return true;
    }
    // Too long to read comfortably, or no real words.
    if t.chars().count() > 260 {
        return true;
    }
    if t.chars().filter(|c| c.is_alphabetic()).count() < 2 {
        return true;
    }
    false
}

fn prose_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fence: Option<char> = None;
    for raw in strip_ansi(text).lines() {
        let t = raw.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            let ch = t.chars().next().unwrap();
            if fence == Some(ch) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(ch);
            }
            continue;
        }
        if fence.is_some() || is_noise_line(t) {
            continue;
        }
        let cleaned: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
        let cleaned = cleaned
            .trim_start_matches(|c: char| matches!(c, '#' | '>' | '*' | '`') || c.is_whitespace())
            .trim_end_matches('`')
            .replace('`', "");
        if cleaned.chars().filter(|c| c.is_alphabetic()).count() >= 2 {
            out.push(cleaned);
        }
    }
    out
}

const SUMMARY_KEYWORDS: &[&str] = &[
    "completed",
    "complete",
    "done",
    "finished",
    "passed",
    "failed",
    "failure",
    "error",
    "warning",
    "success",
    "ready",
    "approval",
    "approve",
    "permission",
    "waiting",
    "needs",
    "blocked",
    "tests",
    "summary",
    "started",
    "listening",
];

/// Filter raw terminal/agent output down to text worth reading aloud.
/// `Summary` keeps only status/result lines (or the first+last line when no
/// keywords appear); `Full` keeps all prose but still drops code, diffs,
/// stack traces, prompts and logs.
pub fn clean_for_speech(text: &str, mode: ReadingMode) -> String {
    if mode == ReadingMode::Off {
        return String::new();
    }
    let lines = prose_lines(text);
    if lines.is_empty() {
        return String::new();
    }
    let selected: Vec<String> = match mode {
        ReadingMode::Off => Vec::new(),
        ReadingMode::Full => lines.clone(),
        ReadingMode::Summary => {
            if lines.len() <= 3 {
                lines.clone()
            } else {
                let mut picks: Vec<String> = Vec::new();
                for l in &lines {
                    let low = l.to_lowercase();
                    if SUMMARY_KEYWORDS.iter().any(|k| low.contains(k)) && !picks.contains(l) {
                        picks.push(l.clone());
                        if picks.len() >= 3 {
                            break;
                        }
                    }
                }
                if picks.is_empty() {
                    picks.push(lines[0].clone());
                    picks.push(lines[lines.len() - 1].clone());
                }
                picks
            }
        }
    };
    let max_chars = if mode == ReadingMode::Summary {
        360
    } else {
        1500
    };
    let mut joined = String::new();
    for line in &selected {
        if !joined.is_empty() {
            let ends_punct = joined
                .chars()
                .last()
                .is_some_and(|c| matches!(c, '.' | '!' | '?' | ':' | ';'));
            if !ends_punct {
                joined.push('.');
            }
            joined.push(' ');
        }
        joined.push_str(line);
    }
    let out = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = if out.chars().count() > max_chars {
        let mut cut = String::new();
        for w in out.split_whitespace() {
            if cut.chars().count() + w.chars().count() + 1 > max_chars {
                break;
            }
            if !cut.is_empty() {
                cut.push(' ');
            }
            cut.push_str(w);
        }
        cut
    } else {
        out
    };
    if !out.is_empty()
        && !out
            .chars()
            .last()
            .is_some_and(|c| matches!(c, '.' | '!' | '?' | ':'))
    {
        out.push('.');
    }
    out
}

fn line_hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Mark every non-empty line currently on the terminal screen as already
/// considered, so it is never spoken later.
pub fn prime_seen(screen: &str, seen: &mut HashSet<u64>) {
    for line in screen.lines() {
        let t = line.trim();
        if !t.is_empty() {
            seen.insert(line_hash(t));
        }
    }
}

/// Diff the current terminal screen against lines already seen; return the
/// speakable text for new lines (if any). Every current line is marked seen.
pub fn speakable_new_output(
    screen: &str,
    seen: &mut HashSet<u64>,
    mode: ReadingMode,
) -> Option<String> {
    let mut new_lines: Vec<&str> = Vec::new();
    for line in screen.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if seen.insert(line_hash(t)) {
            new_lines.push(t);
        }
    }
    if new_lines.is_empty() {
        return None;
    }
    let text = new_lines.join("\n");
    let speech = clean_for_speech(&text, mode);
    if speech.trim().is_empty() {
        None
    } else {
        Some(speech)
    }
}

/// Approval / input requests should jump the speech queue.
pub fn is_priority_speech(text: &str) -> bool {
    let l = text.to_lowercase();
    [
        "approval",
        "approve",
        "permission",
        "waiting for",
        "needs your",
        "needs input",
        "enter your",
        "confirm",
        "allow",
        "?",
    ]
    .iter()
    .any(|k| l.contains(k))
}

/// Commands that must be confirmed before a voice/transcript send.
pub fn needs_confirmation(command: &str) -> bool {
    let l = command.trim().to_lowercase();
    const PATTERNS: &[&str] = &[
        "rm -rf",
        "rm -fr",
        "rm -r ",
        "sudo rm",
        "git push --force",
        "git push -f",
        "git reset --hard",
        "terraform destroy",
        "drop table",
        "drop database",
        "mkfs",
        "diskpart",
        "format c:",
        "shutdown",
        "reboot",
        "del /s",
        "del /f",
        "rd /s",
        "remove-item -recurse",
        "takeown",
        "chmod -r 777",
    ];
    if PATTERNS.iter().any(|p| l.contains(p)) {
        return true;
    }
    l.starts_with("rm ") && (l.contains(" -r") || l.contains(" -f"))
}

// ---- text-to-speech (Windows SAPI) -----------------------------------------

const SAPI_SPEAK_SCRIPT: &str = "Add-Type -AssemblyName System.Speech; \
$ErrorActionPreference='Stop'; \
$text=[Console]::In.ReadToEnd(); \
if ($text.Trim()) { \
$s=New-Object System.Speech.Synthesis.SpeechSynthesizer; \
if ($env:DECKTERM_VOICE) { try { $s.SelectVoice($env:DECKTERM_VOICE) } catch {} }; \
if ($env:DECKTERM_RATE) { try { $s.Rate=[int]$env:DECKTERM_RATE } catch {} }; \
try { $s.Speak($text) } finally { $s.Dispose() } }";

struct TtsItem {
    text: String,
    voice: String,
    rate: i32,
    priority: bool,
}

enum TtsCmd {
    Speak(TtsItem),
    Stop,
}

/// Background speech queue: speaks one utterance at a time through local
/// Windows SAPI, supports priority items, interruption and stop.
#[derive(Clone)]
pub struct TtsService {
    tx: mpsc::Sender<TtsCmd>,
    speaking: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    current: Arc<Mutex<Option<String>>>,
}

impl TtsService {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<TtsCmd>();
        let speaking = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicUsize::new(0));
        let current: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let sp = speaking.clone();
        let pe = pending.clone();
        let cu = current.clone();
        thread::spawn(move || tts_worker(rx, sp, pe, cu));
        Self {
            tx,
            speaking,
            pending,
            current,
        }
    }

    pub fn speak(&self, text: impl Into<String>, priority: bool, voice: &str, rate: i32) {
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        let item = TtsItem {
            text,
            voice: voice.to_string(),
            rate,
            priority,
        };
        if self.tx.send(TtsCmd::Speak(item)).is_err() {
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Drop everything queued and cut off the current utterance.
    pub fn stop(&self) {
        let _ = self.tx.send(TtsCmd::Stop);
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking.load(Ordering::SeqCst)
    }

    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    pub fn current(&self) -> Option<String> {
        self.current.lock().ok().and_then(|g| g.clone())
    }
}

fn spawn_speak(item: &TtsItem) -> std::io::Result<Child> {
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        SAPI_SPEAK_SCRIPT,
    ]);
    if !item.voice.is_empty() {
        cmd.env("DECKTERM_VOICE", &item.voice);
    }
    cmd.env("DECKTERM_RATE", item.rate.to_string());
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let text = item.text.clone();
        // Write on a helper thread so a dead/slow child can never block the
        // speech worker.
        thread::spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
            let _ = stdin.flush();
        });
    }
    Ok(child)
}

fn tts_worker(
    rx: mpsc::Receiver<TtsCmd>,
    speaking: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    current: Arc<Mutex<Option<String>>>,
) {
    let mut queue: VecDeque<TtsItem> = VecDeque::new();
    let mut child: Option<Child> = None;
    loop {
        loop {
            match rx.try_recv() {
                Ok(TtsCmd::Speak(item)) => {
                    if item.priority {
                        queue.push_front(item);
                    } else {
                        queue.push_back(item);
                    }
                }
                Ok(TtsCmd::Stop) => {
                    queue.clear();
                    pending.store(0, Ordering::SeqCst);
                    if let Some(mut c) = child.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    speaking.store(false, Ordering::SeqCst);
                    if let Ok(mut g) = current.lock() {
                        *g = None;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(mut c) = child.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    return;
                }
            }
        }
        if let Some(c) = child.as_mut() {
            let finished = match c.try_wait() {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(_) => {
                    let _ = c.kill();
                    let _ = c.wait();
                    true
                }
            };
            if finished {
                child = None;
                speaking.store(false, Ordering::SeqCst);
                if let Ok(mut g) = current.lock() {
                    *g = None;
                }
            }
        }
        if child.is_none() {
            if let Some(item) = queue.pop_front() {
                pending.fetch_sub(1, Ordering::SeqCst);
                if let Ok(c) = spawn_speak(&item) {
                    speaking.store(true, Ordering::SeqCst);
                    if let Ok(mut g) = current.lock() {
                        *g = Some(item.text);
                    }
                    child = Some(c);
                }
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
}

/// Names of the installed SAPI voices (empty if none / PowerShell missing).
pub fn list_voices() -> Vec<String> {
    const SCRIPT: &str = "Add-Type -AssemblyName System.Speech; \
$s=New-Object System.Speech.Synthesis.SpeechSynthesizer; \
foreach ($v in $s.GetInstalledVoices()) { [Console]::Out.WriteLine($v.VoiceInfo.Name) }";
    match Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            SCRIPT,
        ])
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Render `text` to a WAV file through local SAPI. Used for engine smoke
/// tests and offline export; normal playback goes through `TtsService`.
pub fn synthesize_to_wav(text: &str, path: &Path, voice: &str, rate: i32) -> Result<(), String> {
    const SCRIPT: &str = "Add-Type -AssemblyName System.Speech; \
$ErrorActionPreference='Stop'; \
$out=$env:DECKTERM_WAV; \
$text=[Console]::In.ReadToEnd(); \
$s=New-Object System.Speech.Synthesis.SpeechSynthesizer; \
if ($env:DECKTERM_VOICE) { try { $s.SelectVoice($env:DECKTERM_VOICE) } catch {} }; \
if ($env:DECKTERM_RATE) { try { $s.Rate=[int]$env:DECKTERM_RATE } catch {} }; \
$s.SetOutputToWaveFile($out); \
$s.Speak($text); \
$s.SetOutputToNull(); \
$s.Dispose()";
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        SCRIPT,
    ])
    .env("DECKTERM_WAV", path)
    .env("DECKTERM_RATE", rate.to_string())
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    if !voice.is_empty() {
        cmd.env("DECKTERM_VOICE", voice);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(())
}

// ---- speech-to-text (Windows System.Speech dictation) ----------------------

const STT_SCRIPT: &str = "$ErrorActionPreference='Stop'; \
[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; \
try { \
Add-Type -AssemblyName System.Speech; \
$rec=New-Object System.Speech.Recognition.SpeechRecognitionEngine; \
$rec.LoadGrammar((New-Object System.Speech.Recognition.DictationGrammar)); \
$wav=$env:DECKTERM_STT_WAV; \
if ($wav) { \
$rec.SetInputToWaveFile($wav); \
[Console]::Out.WriteLine('READY'); [Console]::Out.Flush(); \
while ($true) { \
$r=$rec.Recognize(); \
if ($r -eq $null) { break }; \
$t=$r.Text.Trim(); if ($t) { [Console]::Out.WriteLine($t); [Console]::Out.Flush() } \
} \
} else { \
try { $rec.SetInputToDefaultAudioDevice() } catch { \
[Console]::Out.WriteLine('ERROR:No microphone detected. Connect or enable an audio input device (Windows Settings -> System -> Sound -> Input), then click Start listening again.'); \
[Console]::Out.Flush(); exit 1 \
}; \
[Console]::Out.WriteLine('READY'); [Console]::Out.Flush(); \
while ($true) { \
$r=$rec.Recognize(); \
if ($r -ne $null) { $t=$r.Text.Trim(); if ($t) { [Console]::Out.WriteLine($t); [Console]::Out.Flush() } } \
} \
} \
} catch { \
[Console]::Out.WriteLine('ERROR:' + $_.Exception.Message); [Console]::Out.Flush(); exit 1 \
}";

/// Map raw System.Speech errors to actionable UI text. In particular a
/// machine with no enabled/connected capture endpoint throws
/// `Cannot find the requested data item` from SetInputToDefaultAudioDevice.
pub fn friendly_stt_error(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    if lower.contains("setinputtodefaultaudiodevice")
        || lower.contains("cannot find the requested data item")
        || lower.contains("no audio")
        || lower.contains("no microphone")
    {
        "No microphone detected. Connect or enable an audio input device \
         (Windows Settings -> System -> Sound -> Input), then try again."
            .to_string()
    } else if trimmed.is_empty() {
        "Speech recognition failed to start.".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone)]
pub enum SttEvent {
    /// Recognizer loaded and listening on the default microphone.
    Ready,
    /// One final recognized phrase.
    Transcript(String),
    /// Engine failed to start (e.g. no microphone).
    Error(String),
    /// Recognizer process exited.
    Ended,
}

/// A running dictation process. Dropping it stops the recognizer.
pub struct SttSession {
    child: Child,
    pub rx: mpsc::Receiver<SttEvent>,
}

impl SttSession {
    /// Start live dictation from the default microphone.
    pub fn start() -> Result<Self, String> {
        Self::start_inner(None)
    }

    /// Run dictation over a WAV file instead of a microphone (E2E tests and
    /// offline transcription). Ends with `SttEvent::Ended` after the file.
    pub fn start_from_wav(path: &std::path::Path) -> Result<Self, String> {
        Self::start_inner(Some(path))
    }

    fn start_inner(wav: Option<&std::path::Path>) -> Result<Self, String> {
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            STT_SCRIPT,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        if let Some(wav) = wav {
            cmd.env("DECKTERM_STT_WAV", wav);
        } else {
            cmd.env_remove("DECKTERM_STT_WAV");
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start dictation engine: {e}"))?;
        let stdout = child.stdout.take().ok_or("no stdout pipe")?;
        let mut stderr = child.stderr.take().ok_or("no stderr pipe")?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let err_thread = thread::spawn(move || {
                let mut s = String::new();
                let _ = stderr.read_to_string(&mut s);
                s
            });
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let mut ready = false;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let t = line.trim();
                        if t.is_empty() {
                            continue;
                        }
                        if t == "READY" {
                            ready = true;
                            let _ = tx.send(SttEvent::Ready);
                        } else if let Some(msg) = t.strip_prefix("ERROR:") {
                            let _ = tx.send(SttEvent::Error(friendly_stt_error(msg)));
                        } else if !ready && t.starts_with("Exception") {
                            let _ = tx.send(SttEvent::Error(friendly_stt_error(t)));
                        } else {
                            let _ = tx.send(SttEvent::Transcript(t.to_string()));
                        }
                    }
                    Err(_) => break,
                }
            }
            let err = err_thread.join().unwrap_or_default();
            if !err.trim().is_empty() {
                let _ = tx.send(SttEvent::Error(err.trim().to_string()));
            }
            let _ = tx.send(SttEvent::Ended);
        });
        Ok(Self { child, rx })
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for SttSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_sequences() {
        let s = "\x1b[31mred\x1b[0m text \x1b]0;title\x07done\x07";
        assert_eq!(strip_ansi(s), "red text done");
        // OSC terminated by ST (ESC \) as well.
        assert_eq!(strip_ansi("a\x1b]8;;http://x\x1b\\b"), "ab");
    }

    #[test]
    fn full_mode_keeps_prose_and_drops_code_diffs_logs() {
        let output = "\
I have completed the implementation.\n\
\n\
Files changed:\n\
- UserService.java\n\
- UserController.java\n\
\n\
```rust\n\
fn main() { println!(\"hello\"); }\n\
```\n\
diff --git a/x b/x\n\
@@ -1,2 +1,2 @@\n\
+added line\n\
at Foo.bar(Foo.java:10)\n\
PS C:\\Users\\Loren> npm test\n\
All 24 tests passed.\n\
Build failed with error 1.\n";
        let speech = clean_for_speech(output, ReadingMode::Full);
        assert!(speech.contains("completed the implementation"), "{speech}");
        assert!(speech.contains("All 24 tests passed"), "{speech}");
        assert!(!speech.contains("UserService"), "{speech}");
        assert!(!speech.contains("println"), "{speech}");
        assert!(!speech.contains("added line"), "{speech}");
        assert!(!speech.contains("Foo.java"), "{speech}");
        assert!(!speech.contains("PS C:"), "{speech}");
    }

    #[test]
    fn summary_mode_reads_status_lines_only() {
        let output = "\
Working on the refactor now.\n\
Let me inspect the repository structure first.\n\
Reading configuration files.\n\
Updating the service layer.\n\
All 24 tests passed.\n\
Implementation completed successfully.\n";
        let speech = clean_for_speech(output, ReadingMode::Summary);
        assert!(speech.contains("All 24 tests passed"), "{speech}");
        assert!(
            speech.contains("Implementation completed successfully"),
            "{speech}"
        );
        assert!(!speech.contains("repository structure"), "{speech}");
        assert!(speech.chars().count() <= 361, "summary too long: {speech}");
    }

    #[test]
    fn off_mode_speaks_nothing() {
        assert!(clean_for_speech("All tests passed.", ReadingMode::Off).is_empty());
    }

    #[test]
    fn new_screen_lines_are_said_once() {
        let mut seen = HashSet::new();
        prime_seen("Windows PowerShell\nPS C:\\Users\\Loren>", &mut seen);
        let screen =
            "Windows PowerShell\nPS C:\\Users\\Loren>\nImplementation completed successfully.";
        let speech = speakable_new_output(screen, &mut seen, ReadingMode::Summary).unwrap();
        assert_eq!(speech, "Implementation completed successfully.");
        // Same screen again: nothing new.
        assert!(speakable_new_output(screen, &mut seen, ReadingMode::Summary).is_none());
        // Prompt-only change is filtered.
        let screen2 = "Windows PowerShell\nPS C:\\Users\\Loren> echo hi\nTask completed.";
        let speech2 = speakable_new_output(screen2, &mut seen, ReadingMode::Summary).unwrap();
        assert_eq!(speech2, "Task completed.");
    }

    #[test]
    fn priority_and_destructive_checks() {
        assert!(is_priority_speech("Claude needs your approval to run rm."));
        assert!(is_priority_speech("Do you want to continue?"));
        assert!(!is_priority_speech("All tests passed."));

        assert!(needs_confirmation("rm -rf /tmp/foo"));
        assert!(needs_confirmation("git push --force origin main"));
        assert!(needs_confirmation("terraform destroy"));
        assert!(needs_confirmation("sudo rm important.txt"));
        assert!(!needs_confirmation("ls -la"));
        assert!(!needs_confirmation("git status"));
        assert!(!needs_confirmation(
            "Review the latest changes and run unit tests"
        ));
    }

    #[test]
    fn friendly_stt_errors_are_actionable() {
        let raw = "Exception calling \"SetInputToDefaultAudioDevice\" with \"0\" argument(s): \"Cannot find the requested data item, such as a data key or value.\"";
        let msg = friendly_stt_error(raw);
        assert!(msg.contains("No microphone detected"), "got: {msg}");
        assert!(msg.contains("Windows Settings"), "got: {msg}");
        assert_eq!(
            friendly_stt_error("Something else broke"),
            "Something else broke"
        );
        assert!(!friendly_stt_error("").is_empty());
    }

    /// Real E2E of the dictation pipeline without a microphone: synthesize
    /// English speech with SAPI TTS to WAV, then run the actual System.Speech
    /// dictation process over that WAV and collect transcripts.
    #[test]
    #[cfg(windows)]
    fn wav_dictation_pipeline_e2e() {
        let wav = std::env::temp_dir().join(format!("deckterm-stt-e2e-{}.wav", std::process::id()));
        let _ = std::fs::remove_file(&wav);
        synthesize_to_wav(
            "hello world this is a test of the speech recognition system",
            &wav,
            "",
            0,
        )
        .unwrap();

        let session = SttSession::start_from_wav(&wav).expect("start wav dictation");
        let mut ready = false;
        let mut transcripts: Vec<String> = Vec::new();
        let mut ended = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        while !ended && std::time::Instant::now() < deadline {
            match session
                .rx
                .recv_timeout(std::time::Duration::from_millis(200))
            {
                Ok(SttEvent::Ready) => ready = true,
                Ok(SttEvent::Transcript(t)) => transcripts.push(t),
                Ok(SttEvent::Error(e)) => panic!("dictation failed: {e}"),
                Ok(SttEvent::Ended) => ended = true,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(session);
        let _ = std::fs::remove_file(&wav);
        assert!(ready, "recognizer never became ready");
        assert!(ended, "wav dictation did not finish in time");
        let joined = transcripts.join(" ").to_lowercase();
        assert!(
            joined.contains("hello") && joined.contains("test"),
            "unexpected transcript: {joined:?}"
        );
    }

    #[test]
    fn sapi_renders_wav() {
        let path =
            std::env::temp_dir().join(format!("deckterm-voice-test-{}.wav", std::process::id()));
        let _ = std::fs::remove_file(&path);
        synthesize_to_wav("TermFlow voice check.", &path, "", 0).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert!(meta.len() > 1_000, "wav too small: {}", meta.len());
        let _ = std::fs::remove_file(&path);
    }
}
