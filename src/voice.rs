//! Voice mode: local Windows TTS (SAPI), speech-to-text (System.Speech
//! dictation), and the response processor that turns raw terminal output into
//! speakable summaries.
//!
//! Everything runs on the desktop (no EC2/cloud dependency): SAPI for TTS,
//! the built-in Windows desktop recognizer for dictation. Code, diffs, stack
//! traces and shell prompts are filtered out before anything is spoken.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use crate::process::hidden_command;
use std::time::{Duration, Instant};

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
    // Diff / patch markers. Bulleted prose ("- ý chính") stays speakable,
    // while bare filename bullets ("- UserService.java") stay silent.
    if (t.starts_with("- ") || t.starts_with("+ ")) && !t[2..].trim().contains(' ') {
        return true;
    }
    if t.starts_with("diff --git")
        || t.starts_with("@@")
        || t.starts_with("+++")
        || t.starts_with("---")
        || ((t.starts_with('+') || t.starts_with('-'))
            && !t.starts_with("+ ")
            && !t.starts_with("- "))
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
    // Vietnamese status/result phrases.
    "hoàn thành",
    "hoàn tất",
    "thất bại",
    "thành công",
    "cảnh báo",
    "kết quả",
    "kiểm thử",
    "bài kiểm tra",
    "phê duyệt",
    "chờ duyệt",
    "cần bạn",
    "sẵn sàng",
    "tổng kết",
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
        // Vietnamese approval / input prompts.
        "xác nhận",
        "phê duyệt",
        "cho phép",
        "chờ duyệt",
        "cần bạn",
        "nhập",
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

// ---- bilingual speech planning (English + Vietnamese) -----------------------

const TTS_CHUNK_CHARS: usize = 280;
const DEFAULT_EN_VOICE: &str = "en-US-AriaNeural";
const DEFAULT_VI_VOICE: &str = "vi-VN-HoaiMyNeural";
const EDGE_AUDIO_FORMAT: &str = "audio-24khz-48kbitrate-mono-mp3";

/// Curated neural voices exposed in the Voice panel. Empty selection means
/// automatic bilingual routing (English voice + Vietnamese voice per chunk).
#[derive(Debug, Clone, Copy)]
pub struct VoiceOption {
    pub id: &'static str,
    pub label: &'static str,
}

pub const NEURAL_VOICES: &[VoiceOption] = &[
    VoiceOption {
        id: "neural:en-US-AriaNeural",
        label: "English · Aria (neural, female)",
    },
    VoiceOption {
        id: "neural:en-US-GuyNeural",
        label: "English · Guy (neural, male)",
    },
    VoiceOption {
        id: "neural:vi-VN-HoaiMyNeural",
        label: "Tiếng Việt · Hoài My (neural, nữ)",
    },
    VoiceOption {
        id: "neural:vi-VN-NamMinhNeural",
        label: "Tiếng Việt · Nam Minh (neural, nam)",
    },
];

pub const AUTO_VOICE_LABEL: &str = "Auto · English + Tiếng Việt (neural)";

/// Human-readable label for a stored voice preference.
pub fn voice_label(id: &str) -> String {
    let id = id.trim();
    if id.is_empty() {
        AUTO_VOICE_LABEL.to_string()
    } else if let Some(v) = NEURAL_VOICES.iter().find(|v| v.id == id) {
        v.label.to_string()
    } else {
        format!("Local · {id}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpeechLang {
    English,
    Vietnamese,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpeechChunk {
    text: String,
    lang: SpeechLang,
}

#[derive(Debug, Clone)]
enum VoicePlan {
    Auto { en: String, vi: String },
    Neural { short: String },
    Sapi { name: String },
}

fn resolve_voice_plan(setting: &str) -> VoicePlan {
    let s = setting.trim();
    if s.is_empty() {
        VoicePlan::Auto {
            en: DEFAULT_EN_VOICE.to_string(),
            vi: DEFAULT_VI_VOICE.to_string(),
        }
    } else if let Some(short) = s.strip_prefix("neural:") {
        let short = short.trim();
        VoicePlan::Neural {
            short: short.to_string(),
        }
    } else {
        VoicePlan::Sapi {
            name: s.to_string(),
        }
    }
}

fn edge_voice_full_name(short: &str) -> String {
    if short.starts_with("Microsoft ") {
        return short.to_string();
    }
    let parts: Vec<&str> = short.splitn(3, '-').collect();
    if parts.len() == 3 {
        format!(
            "Microsoft Server Speech Text to Speech Voice ({}-{}, {})",
            parts[0], parts[1], parts[2]
        )
    } else {
        short.to_string()
    }
}

fn is_vietnamese_char(c: char) -> bool {
    const VI: &str = "ăâđêôơưàáảãạằắẳẵặầấẩẫậèéẻẽẹềếểễệìíỉĩịòóỏõọồốổỗộờớởỡợùúủũụừứửữựỳýỷỹỵ";
    VI.contains(c)
}

fn has_vietnamese_diacritics(text: &str) -> bool {
    text.chars().any(|c| {
        let lower = c.to_lowercase().next().unwrap_or(c);
        is_vietnamese_char(lower)
    })
}

const VI_WORDS_NO_DIACRITICS: &[&str] = &[
    "khong", "duoc", "cua", "cho", "voi", "trong", "nay", "khi", "de", "mot", "cac", "nhung",
    "tren", "duoi", "hay", "can", "lam", "kiem", "tra", "thanh", "cong", "loi", "xong", "hoan",
    "tap", "du", "lien", "nguoi", "dung", "se", "da", "dang", "bi", "boi", "theo", "sau", "truoc",
    "moi", "mo", "dong", "tiep", "tuc", "thu", "lai", "xem", "bao", "cao", "ket", "qua", "chay",
    "nghiem", "sua", "xay", "khoi", "may", "chu", "thich", "hop", "nghia", "thong", "tin", "thoi",
    "gian", "ngay", "gio", "phut", "giay", "nhan", "vien", "khach", "hang", "don", "toan", "hoa",
    "ngu", "canh", "yeu", "cau", "chap", "duyet", "bat", "dau", "ket", "thuc", "phep", "hoi",
    "dap", "an", "mat", "khoa", "hinh", "cai", "dat", "xoa", "tao", "them", "cap", "nhat", "hien",
    "thi", "luu", "doc", "ghi", "truong", "trinh", "an", "tep", "muc", "danh", "sach", "san",
    "pham", "pha", "thoai", "ban", "toi", "cung", "van", "nen", "chi", "nhieu", "it", "rat",
];

fn detect_language(text: &str) -> SpeechLang {
    if has_vietnamese_diacritics(text) {
        return SpeechLang::Vietnamese;
    }
    let mut total = 0usize;
    let mut vi_hits = 0usize;
    for tok in text.split(|c: char| !c.is_alphanumeric()) {
        if tok.is_empty() {
            continue;
        }
        total += 1;
        let low = tok.to_lowercase();
        if VI_WORDS_NO_DIACRITICS.contains(&low.as_str()) {
            vi_hits += 1;
        }
    }
    if vi_hits >= 2 && vi_hits * 5 >= total {
        SpeechLang::Vietnamese
    } else {
        SpeechLang::English
    }
}

/// Strip lightweight markdown/URLs and keep only characters that read well.
fn clean_inline_markdown(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '[' {
            if let Some(close_rel) = chars[i + 1..].iter().position(|&x| x == ']') {
                let close = i + 1 + close_rel;
                if close + 1 < chars.len() && chars[close + 1] == '(' {
                    if let Some(paren_rel) = chars[close + 2..].iter().position(|&x| x == ')') {
                        let paren = close + 2 + paren_rel;
                        let label: String = chars[i + 1..close].iter().collect();
                        out.push_str(&clean_inline_markdown(&label));
                        i = paren + 1;
                        continue;
                    }
                }
            }
        }
        if (c == 'h' || c == 'H') && i + 7 < chars.len() {
            let rest: String = chars[i..chars.len().min(i + 8)].iter().collect();
            if rest.starts_with("http://") || rest.starts_with("https://") {
                while i < chars.len() && !chars[i].is_whitespace() {
                    i += 1;
                }
                continue;
            }
        }
        match c {
            '*' | '`' | '~' => {}
            '|' | '_' => out.push(' '),
            '>' if out.trim().is_empty() => {}
            _ => {
                let keep = c.is_alphanumeric()
                    || c.is_whitespace()
                    || ".,!?;:'\"()-–—%&+@/…".contains(c)
                    || is_vietnamese_char(c.to_lowercase().next().unwrap_or(c));
                if keep {
                    out.push(c);
                }
            }
        }
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Turn terminal-ish prose into clean, sentence-like speech text.
fn normalize_for_speech(text: &str) -> String {
    let mut joined = String::with_capacity(text.len());
    for raw in text.lines() {
        let mut line = raw.trim().to_string();
        if line.is_empty() {
            continue;
        }
        while line.starts_with('#') || line.starts_with('>') {
            line = line.trim_start_matches(['#', '>']).trim_start().to_string();
        }
        if line.starts_with("- ") || line.starts_with("+ ") || line.starts_with("* ") {
            line = line[2..].trim_start().to_string();
        }
        let cleaned = clean_inline_markdown(&line);
        if cleaned.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            let ends = joined
                .chars()
                .last()
                .is_some_and(|c| matches!(c, '.' | '!' | '?' | ':' | ';' | '…'));
            if ends {
                joined.push(' ');
            } else {
                joined.push_str(". ");
            }
        }
        joined.push_str(&cleaned);
    }
    joined
}

fn split_sentences(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '.' | '!' | '?' | '…' | ';' | ':') {
            let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
            let next_digit = i + 1 < chars.len() && chars[i + 1].is_ascii_digit();
            if prev_digit && next_digit {
                i += 1;
                continue;
            }
            let mut end = i + 1;
            while end < chars.len() && matches!(chars[end], '.' | '!' | '?' | '…') {
                end += 1;
            }
            let next_ok = end >= chars.len()
                || chars[end].is_whitespace()
                || matches!(chars[end], '"' | '\'' | ')' | ']');
            if next_ok {
                let sentence: String = chars[start..end].iter().collect();
                let sentence = sentence.trim().to_string();
                if !sentence.is_empty() {
                    out.push(sentence);
                }
                start = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    if start < chars.len() {
        let tail: String = chars[start..].iter().collect();
        let tail = tail.trim().to_string();
        if !tail.is_empty() {
            out.push(tail);
        }
    }
    out
}

fn split_long_sentence(sentence: &str, max_chars: usize) -> Vec<String> {
    if sentence.chars().count() <= max_chars {
        return vec![sentence.to_string()];
    }
    let mut out = Vec::new();
    let mut rest = sentence.to_string();
    while rest.chars().count() > max_chars {
        let chars: Vec<char> = rest.chars().collect();
        let mut cut = max_chars;
        for j in (max_chars / 2..max_chars).rev() {
            if chars[j - 1].is_whitespace() || matches!(chars[j - 1], ',' | ';' | ':') {
                cut = j;
                break;
            }
        }
        let head: String = chars[..cut].iter().collect();
        let tail: String = chars[cut..].iter().collect();
        let head = head.trim().to_string();
        if !head.is_empty() {
            out.push(head);
        }
        rest = tail.trim_start().to_string();
    }
    if !rest.trim().is_empty() {
        out.push(rest.trim().to_string());
    }
    out
}

/// Split prose into bounded chunks tagged English or Vietnamese so each
/// sentence is spoken by the matching neural voice.
fn split_bilingual_chunks(text: &str, max_chars: usize) -> Vec<SpeechChunk> {
    let max_chars = max_chars.max(60);
    let normalized = normalize_for_speech(text);
    let mut chunks: Vec<SpeechChunk> = Vec::new();
    for sentence in split_sentences(&normalized) {
        let lang = detect_language(&sentence);
        for part in split_long_sentence(&sentence, max_chars) {
            if part.trim().is_empty() {
                continue;
            }
            if let Some(last) = chunks.last_mut()
                && last.lang == lang
                && last.text.chars().count() + 1 + part.chars().count() <= max_chars
            {
                last.text.push(' ');
                last.text.push_str(&part);
            } else {
                chunks.push(SpeechChunk { text: part, lang });
            }
        }
    }
    chunks
}

// ---- text-to-speech (Windows SAPI + neural bilingual voices) ----------------

const SAPI_SPEAK_SCRIPT: &str = "Add-Type -AssemblyName System.Speech; \
$ErrorActionPreference='Stop'; \
$text=[Console]::In.ReadToEnd(); \
if ($text.Trim()) { \
$s=New-Object System.Speech.Synthesis.SpeechSynthesizer; \
if ($env:DECKTERM_VOICE) { try { $s.SelectVoice($env:DECKTERM_VOICE) } catch {} }; \
if ($env:DECKTERM_RATE) { try { $s.Rate=[int]$env:DECKTERM_RATE } catch {} }; \
try { $s.Speak($text) } finally { $s.Dispose() } }";

#[derive(Debug, Clone)]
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

/// Background speech queue: neural bilingual TTS (English + Vietnamese)
/// with automatic per-chunk language routing, priority, interruption and a
/// local Windows SAPI fallback when the network or neural voices are absent.
#[derive(Clone)]
pub struct TtsService {
    tx: mpsc::Sender<TtsCmd>,
    speaking: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    current: Arc<Mutex<Option<String>>>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl TtsService {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<TtsCmd>();
        let speaking = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicUsize::new(0));
        let current: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let sp = speaking.clone();
        let pe = pending.clone();
        let cu = current.clone();
        let le = last_error.clone();
        thread::spawn(move || tts_worker(rx, sp, pe, cu, le));
        Self {
            tx,
            speaking,
            pending,
            current,
            last_error,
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

    /// Last speech-output failure (for example neural TTS offline and no
    /// matching local voice). Cleared when the next utterance succeeds.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }
}

fn set_tts_error(slot: &Arc<Mutex<Option<String>>>, msg: Option<String>) {
    if let Ok(mut g) = slot.lock() {
        *g = msg;
    }
}

fn spawn_speak(item: &TtsItem, voice: &str) -> std::io::Result<Child> {
    let mut cmd = hidden_command("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        SAPI_SPEAK_SCRIPT,
    ]);
    if !voice.is_empty() {
        cmd.env("DECKTERM_VOICE", voice);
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

struct PlaybackChild {
    child: Child,
    files: Vec<PathBuf>,
    dir: Option<PathBuf>,
}

impl PlaybackChild {
    fn new(child: Child, files: Vec<PathBuf>, dir: Option<PathBuf>) -> Self {
        Self { child, files, dir }
    }

    /// Returns `Some(success)` once the audio process exits.
    fn poll(&mut self) -> Option<bool> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.success()),
            Ok(None) => None,
            Err(_) => {
                let _ = self.child.kill();
                let _ = self.child.wait();
                Some(false)
            }
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for PlaybackChild {
    fn drop(&mut self) {
        self.kill();
        for f in &self.files {
            let _ = fs::remove_file(f);
        }
        if let Some(dir) = &self.dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

const PLAY_AUDIO_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class DecktermMci {
    [DllImport("winmm.dll", CharSet = CharSet.Unicode)]
    public static extern int mciSendString(string cmd, System.Text.StringBuilder ret, int retLen, IntPtr hwnd);
}
'@
$alias = 'deckterm'
$files = $env:DECKTERM_TTS_FILES -split '\|'
foreach ($f in $files) {
    if (-not $f) { continue }
    $kind = if ([IO.Path]::GetExtension($f).ToLowerInvariant() -eq '.wav') { 'waveaudio' } else { 'mpegvideo' }
    $rc = [DecktermMci]::mciSendString("open `"$f`" type $kind alias $alias", $null, 0, [IntPtr]::Zero)
    if ($rc -ne 0) { exit 2 }
    try {
        $rc = [DecktermMci]::mciSendString("play $alias wait", $null, 0, [IntPtr]::Zero)
        if ($rc -ne 0) { exit 3 }
    } finally {
        $null = [DecktermMci]::mciSendString("close $alias", $null, 0, [IntPtr]::Zero)
    }
}
"#;

fn spawn_audio_playback(files: &[PathBuf]) -> std::io::Result<Child> {
    let joined = files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("|");
    let mut cmd = hidden_command("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        PLAY_AUDIO_SCRIPT,
    ]);
    cmd.env("DECKTERM_TTS_FILES", joined);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
}

fn list_sapi_voice_details() -> Vec<(String, String)> {
    const SCRIPT: &str = "Add-Type -AssemblyName System.Speech; \
$s=New-Object System.Speech.Synthesis.SpeechSynthesizer; \
foreach ($v in $s.GetInstalledVoices()) { [Console]::Out.WriteLine($v.VoiceInfo.Name + '|' + $v.VoiceInfo.Culture.Name) }";
    match hidden_command("powershell")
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
            .filter_map(|line| {
                let (name, locale) = line.trim().split_once('|')?;
                Some((name.trim().to_string(), locale.trim().to_string()))
            })
            .filter(|(name, _)| !name.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn pick_sapi_voice(details: &[(String, String)], lang: SpeechLang) -> Option<String> {
    let prefix = if lang == SpeechLang::Vietnamese {
        "vi"
    } else {
        "en"
    };
    details
        .iter()
        .find(|(_, locale)| locale.to_lowercase().starts_with(prefix))
        .map(|(name, _)| name.clone())
}

fn synthesize_sapi_fallback(
    chunks: &[SpeechChunk],
    rate: i32,
    dir: &Path,
    details: &[(String, String)],
) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::with_capacity(chunks.len());
    for (idx, chunk) in chunks.iter().enumerate() {
        let Some(voice) = pick_sapi_voice(details, chunk.lang) else {
            let lang_name = if chunk.lang == SpeechLang::Vietnamese {
                "Vietnamese"
            } else {
                "English"
            };
            return Err(format!(
                "No local {lang_name} Windows speech voice is installed. Connect to the internet for neural voices, or add the {lang_name} speech pack in Windows Settings."
            ));
        };
        let path = dir.join(format!("chunk-{idx:02}.wav"));
        synthesize_to_wav(&chunk.text, &path, &voice, rate)
            .map_err(|e| format!("Local speech synthesis failed: {e}"))?;
        files.push(path);
    }
    Ok(files)
}

struct SynthesisJob {
    rx: mpsc::Receiver<Result<Vec<PathBuf>, String>>,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    item: TtsItem,
    chunks: Vec<SpeechChunk>,
    dir: PathBuf,
}

fn synthesize_neural_chunks(
    item: &TtsItem,
    chunks: &[SpeechChunk],
    plan: &VoicePlan,
    cancel: &AtomicBool,
    dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    use msedge_tts::tts::SpeechConfig;
    use msedge_tts::tts::client::connect;
    if matches!(plan, VoicePlan::Sapi { .. }) {
        return Err("internal error: SAPI plan reached neural engine".into());
    }
    let rate = (item.rate.clamp(-5, 5)) * 10;
    let mut files = Vec::with_capacity(chunks.len());
    for (idx, chunk) in chunks.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            return Err("stopped".into());
        }
        let short = match plan {
            VoicePlan::Auto { en, vi } => {
                if chunk.lang == SpeechLang::Vietnamese {
                    vi.as_str()
                } else {
                    en.as_str()
                }
            }
            VoicePlan::Neural { short } => short.as_str(),
            VoicePlan::Sapi { .. } => unreachable!(),
        };
        let config = SpeechConfig {
            voice_name: edge_voice_full_name(short),
            audio_format: EDGE_AUDIO_FORMAT.to_string(),
            pitch: 0,
            rate,
            volume: 0,
        };
        let lang_name = if chunk.lang == SpeechLang::Vietnamese {
            "Vietnamese"
        } else {
            "English"
        };
        // A fresh read-aloud connection per chunk is more reliable than
        // reusing one across voices/SSML turns; transient resets get retried.
        let mut audio = None;
        let mut last_err = String::new();
        for attempt in 0..3u64 {
            if cancel.load(Ordering::SeqCst) {
                return Err("stopped".into());
            }
            match connect().and_then(|mut client| client.synthesize(&chunk.text, &config)) {
                Ok(a) if !a.audio_bytes.is_empty() => {
                    audio = Some(a);
                    break;
                }
                Ok(_) => last_err = "Neural voice returned no audio".to_string(),
                Err(e) => last_err = e.to_string(),
            }
            thread::sleep(Duration::from_millis(350 * (attempt + 1) * (attempt + 1)));
        }
        let Some(audio) = audio else {
            return Err(format!(
                "Neural voice synthesis failed ({lang_name} chunk {}:{}): {last_err}",
                idx + 1,
                chunks.len()
            ));
        };
        let path = dir.join(format!("chunk-{idx:02}.mp3"));
        fs::write(&path, &audio.audio_bytes)
            .map_err(|e| format!("Cannot write voice cache: {e}"))?;
        files.push(path);
    }
    Ok(files)
}

static TTS_SEQ: AtomicUsize = AtomicUsize::new(0);

fn new_tts_dir() -> PathBuf {
    let n = TTS_SEQ.fetch_add(1, Ordering::SeqCst);
    env::temp_dir()
        .join("deckterm-tts")
        .join(format!("{}-{n}", std::process::id()))
}

fn tts_worker(
    rx: mpsc::Receiver<TtsCmd>,
    speaking: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    current: Arc<Mutex<Option<String>>>,
    last_error: Arc<Mutex<Option<String>>>,
) {
    use std::sync::mpsc::TryRecvError;
    let mut queue: VecDeque<TtsItem> = VecDeque::new();
    let mut playback: Option<PlaybackChild> = None;
    let mut synth: Option<SynthesisJob> = None;
    let mut sapi_details: Option<Vec<(String, String)>> = None;
    loop {
        // Drain commands first so Stop is always responsive.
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
                    if let Some(mut p) = playback.take() {
                        p.kill();
                    }
                    if let Some(job) = synth.take() {
                        job.cancel.store(true, Ordering::SeqCst);
                        let _ = fs::remove_dir_all(&job.dir);
                    }
                    speaking.store(false, Ordering::SeqCst);
                    if let Ok(mut g) = current.lock() {
                        *g = None;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if let Some(mut p) = playback.take() {
                        p.kill();
                    }
                    if let Some(job) = synth.take() {
                        job.cancel.store(true, Ordering::SeqCst);
                        let _ = fs::remove_dir_all(&job.dir);
                    }
                    return;
                }
            }
        }

        // Poll the in-flight network synthesis job.
        let mut synth_outcome: Option<Result<Vec<PathBuf>, String>> = None;
        let mut timed_out = false;
        if let Some(job) = &synth {
            match job.rx.try_recv() {
                Ok(result) => synth_outcome = Some(result),
                Err(TryRecvError::Empty) => {
                    if job.deadline.elapsed() >= Duration::from_secs(20) {
                        timed_out = true;
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    synth_outcome = Some(Err("Neural voice worker stopped unexpectedly".into()));
                }
            }
        }
        if timed_out {
            if let Some(job) = synth.take() {
                job.cancel.store(true, Ordering::SeqCst);
                let _ = fs::remove_dir_all(&job.dir);
                set_tts_error(
                    &last_error,
                    Some(
                        "Voice synthesis timed out. Check your internet connection or use a local Windows voice.".into(),
                    ),
                );
                speaking.store(false, Ordering::SeqCst);
                if let Ok(mut g) = current.lock() {
                    *g = None;
                }
            }
        } else if let Some(outcome) = synth_outcome {
            if let Some(job) = synth.take() {
                if job.cancel.load(Ordering::SeqCst) {
                    let _ = fs::remove_dir_all(&job.dir);
                } else {
                    match outcome {
                        Ok(files) if !files.is_empty() => match spawn_audio_playback(&files) {
                            Ok(child) => {
                                playback = Some(PlaybackChild::new(child, files, Some(job.dir)));
                                speaking.store(true, Ordering::SeqCst);
                                if let Ok(mut g) = current.lock() {
                                    *g = Some(job.item.text);
                                }
                                set_tts_error(&last_error, None);
                            }
                            Err(e) => {
                                let _ = fs::remove_dir_all(&job.dir);
                                set_tts_error(
                                    &last_error,
                                    Some(format!("Audio playback failed: {e}")),
                                );
                                speaking.store(false, Ordering::SeqCst);
                                if let Ok(mut g) = current.lock() {
                                    *g = None;
                                }
                            }
                        },
                        other => {
                            let neural_err = match other {
                                Ok(_) => "Neural voice returned no audio".to_string(),
                                Err(e) => e,
                            };
                            let _ = fs::remove_dir_all(&job.dir);
                            let _ = fs::create_dir_all(&job.dir);
                            let details = sapi_details
                                .get_or_insert_with(list_sapi_voice_details)
                                .clone();
                            let fallback = synthesize_sapi_fallback(
                                &job.chunks,
                                job.item.rate,
                                &job.dir,
                                &details,
                            );
                            let mut fallback_error: Option<String> = None;
                            match fallback {
                                Ok(files) if !files.is_empty() => {
                                    match spawn_audio_playback(&files) {
                                        Ok(child) => {
                                            playback = Some(PlaybackChild::new(
                                                child,
                                                files,
                                                Some(job.dir),
                                            ));
                                            speaking.store(true, Ordering::SeqCst);
                                            if let Ok(mut g) = current.lock() {
                                                *g = Some(job.item.text);
                                            }
                                            set_tts_error(&last_error, None);
                                        }
                                        Err(e) => {
                                            let _ = fs::remove_dir_all(&job.dir);
                                            fallback_error =
                                                Some(format!("Audio playback failed: {e}"));
                                        }
                                    }
                                }
                                Ok(_) => {
                                    let _ = fs::remove_dir_all(&job.dir);
                                    fallback_error = Some("Local speech produced no audio".into());
                                }
                                Err(e) => {
                                    let _ = fs::remove_dir_all(&job.dir);
                                    fallback_error = Some(e);
                                }
                            }
                            if let Some(err) = fallback_error {
                                set_tts_error(
                                    &last_error,
                                    Some(format!("{err} (neural voice: {neural_err})")),
                                );
                                speaking.store(false, Ordering::SeqCst);
                                if let Ok(mut g) = current.lock() {
                                    *g = None;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Poll the current audio playback process.
        if let Some(p) = playback.as_mut() {
            if let Some(ok) = p.poll() {
                playback = None;
                speaking.store(false, Ordering::SeqCst);
                if let Ok(mut g) = current.lock() {
                    *g = None;
                }
                if !ok {
                    set_tts_error(
                        &last_error,
                        Some(
                            "Audio playback failed. Check the default Windows audio output device."
                                .into(),
                        ),
                    );
                }
            }
        }

        // Start the next queued utterance when idle.
        if playback.is_none() && synth.is_none() {
            if let Some(item) = queue.pop_front() {
                pending.fetch_sub(1, Ordering::SeqCst);
                let plan = resolve_voice_plan(&item.voice);
                match plan {
                    VoicePlan::Sapi { name } => match spawn_speak(&item, &name) {
                        Ok(child) => {
                            playback = Some(PlaybackChild::new(child, Vec::new(), None));
                            speaking.store(true, Ordering::SeqCst);
                            if let Ok(mut g) = current.lock() {
                                *g = Some(item.text);
                            }
                            set_tts_error(&last_error, None);
                        }
                        Err(e) => {
                            set_tts_error(
                                &last_error,
                                Some(format!("Local speech failed to start: {e}")),
                            );
                        }
                    },
                    _ => {
                        let chunks = split_bilingual_chunks(&item.text, TTS_CHUNK_CHARS);
                        if chunks.is_empty() {
                            continue;
                        }
                        let dir = new_tts_dir();
                        let _ = fs::remove_dir_all(&dir);
                        if let Err(e) = fs::create_dir_all(&dir) {
                            set_tts_error(
                                &last_error,
                                Some(format!("Cannot create voice cache: {e}")),
                            );
                            continue;
                        }
                        let cancel = Arc::new(AtomicBool::new(false));
                        let (stx, srx) = mpsc::channel();
                        let thread_item = item.clone();
                        let thread_chunks = chunks.clone();
                        let thread_plan = plan.clone();
                        let thread_dir = dir.clone();
                        let thread_cancel = cancel.clone();
                        thread::spawn(move || {
                            let result = synthesize_neural_chunks(
                                &thread_item,
                                &thread_chunks,
                                &thread_plan,
                                &thread_cancel,
                                &thread_dir,
                            );
                            let _ = stx.send(result);
                        });
                        speaking.store(true, Ordering::SeqCst);
                        if let Ok(mut g) = current.lock() {
                            *g = Some(item.text.clone());
                        }
                        set_tts_error(&last_error, None);
                        synth = Some(SynthesisJob {
                            rx: srx,
                            cancel,
                            deadline: Instant::now() + Duration::from_secs(20),
                            item,
                            chunks,
                            dir,
                        });
                    }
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
    match hidden_command("powershell")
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
    let mut cmd = hidden_command("powershell");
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

// ---- noise-suppressed live dictation (Windows microphone + RNNoise) --------

const MIC_SAMPLE_RATE: u32 = 48_000;
const MIC_FRAME: usize = 480;
const MIC_PRE_ROLL_FRAMES: usize = 30;
const MIC_SILENCE_END_FRAMES: usize = 45;
const MIC_MIN_SPEECH_FRAMES: usize = 8;
const MIC_MAX_SEGMENT_FRAMES: usize = 1500;

/// Stateful linear resampler from the device rate to 48 kHz.
#[cfg(windows)]
struct StreamResampler {
    ratio: f64,
    next_t: f64,
    prev: f32,
}

#[cfg(windows)]
impl StreamResampler {
    fn new(input_rate: u32) -> Self {
        Self {
            ratio: input_rate as f64 / MIC_SAMPLE_RATE as f64,
            next_t: 0.0,
            prev: 0.0,
        }
    }

    fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() {
            return Vec::new();
        }
        if (self.ratio - 1.0).abs() < 1e-9 {
            return input.to_vec();
        }
        let len = input.len();
        let sample_at = |idx: isize| -> f32 {
            if idx < 0 {
                self.prev
            } else {
                input.get(idx as usize).copied().unwrap_or(self.prev)
            }
        };
        let mut out = Vec::with_capacity(((len as f64) / self.ratio).ceil() as usize + 1);
        let limit = len as f64 - 1.0;
        while self.next_t < limit {
            let idx = self.next_t.floor() as isize;
            let frac = (self.next_t - idx as f64) as f32;
            let a = sample_at(idx);
            let b = sample_at(idx + 1);
            out.push(a + (b - a) * frac);
            self.next_t += self.ratio;
        }
        self.next_t -= len as f64;
        if let Some(&last) = input.last() {
            self.prev = last;
        }
        out
    }
}

/// Per-frame pipeline: resample to 48 kHz, denoise with RNNoise, detect
/// speech with hysteresis and emit complete utterances to the recognizer.
#[cfg(windows)]
struct SpeechProcessor {
    resampler: StreamResampler,
    denoiser: Box<nnnoiseless::DenoiseState<'static>>,
    pending: Vec<f32>,
    segment_tx: mpsc::Sender<Vec<i16>>,
    pre_roll: VecDeque<i16>,
    segment: Vec<i16>,
    speaking: bool,
    speech_frames: usize,
    silence_frames: usize,
    frames_seen: usize,
}

#[cfg(windows)]
impl SpeechProcessor {
    fn new(segment_tx: mpsc::Sender<Vec<i16>>, input_rate: u32) -> Self {
        Self {
            resampler: StreamResampler::new(input_rate),
            denoiser: nnnoiseless::DenoiseState::new(),
            pending: Vec::with_capacity(MIC_FRAME * 4),
            segment_tx,
            pre_roll: VecDeque::with_capacity(MIC_FRAME * MIC_PRE_ROLL_FRAMES),
            segment: Vec::with_capacity(MIC_FRAME * 150),
            speaking: false,
            speech_frames: 0,
            silence_frames: 0,
            frames_seen: 0,
        }
    }

    fn push_mono_block(&mut self, mono: &[f32]) {
        let resampled = self.resampler.process(mono);
        self.pending
            .extend(resampled.into_iter().map(|s| s * 32767.0));
        while self.pending.len() >= MIC_FRAME {
            let frame: Vec<f32> = self.pending.drain(..MIC_FRAME).collect();
            self.process_frame(&frame);
        }
    }

    fn process_frame(&mut self, frame: &[f32]) {
        let mut out = [0.0f32; MIC_FRAME];
        let vad_prob = self.denoiser.process_frame(&mut out, frame);
        self.frames_seen += 1;
        if self.frames_seen <= 10 {
            // RNNoise needs ~100 ms to settle on the background profile.
            return;
        }
        let rms = (out.iter().map(|v| v * v).sum::<f32>() / MIC_FRAME as f32).sqrt();
        // RNNoise's speech probability is the primary gate; a high-energy
        // signal can still pass when the model gives it moderate confidence.
        let active = vad_prob > 0.45 || (vad_prob > 0.20 && rms > 600.0);
        let pcm: Vec<i16> = out
            .iter()
            .map(|v| v.round().clamp(-32768.0, 32767.0) as i16)
            .collect();

        if active {
            if !self.speaking {
                self.speaking = true;
                self.speech_frames = 0;
                self.silence_frames = 0;
                self.segment.clear();
                self.segment.extend(self.pre_roll.drain(..));
            }
            self.speech_frames += 1;
            self.silence_frames = 0;
            self.segment.extend_from_slice(&pcm);
            if self.segment.len() >= MIC_FRAME * MIC_MAX_SEGMENT_FRAMES {
                self.finish_segment();
            }
        } else if self.speaking {
            self.silence_frames += 1;
            self.segment.extend_from_slice(&pcm);
            if self.silence_frames >= MIC_SILENCE_END_FRAMES {
                self.finish_segment();
            }
        } else {
            self.pre_roll.extend(pcm);
            let max_len = MIC_FRAME * MIC_PRE_ROLL_FRAMES;
            while self.pre_roll.len() > max_len {
                self.pre_roll.pop_front();
            }
        }
    }

    fn finish_segment(&mut self) {
        if self.speech_frames >= MIC_MIN_SPEECH_FRAMES && !self.segment.is_empty() {
            let data = std::mem::take(&mut self.segment);
            let _ = self.segment_tx.send(data);
        } else {
            self.segment.clear();
        }
        self.speaking = false;
        self.speech_frames = 0;
        self.silence_frames = 0;
        self.pre_roll.clear();
    }
}

fn write_wav_48k_mono_i16(path: &Path, samples: &[i16]) -> std::io::Result<()> {
    let data_len = (samples.len() * 2) as u32;
    let mut buf = Vec::with_capacity(44 + samples.len() * 2);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&MIC_SAMPLE_RATE.to_le_bytes());
    buf.extend_from_slice(&(MIC_SAMPLE_RATE * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, buf)
}

#[cfg(windows)]
fn build_input_stream_for_format<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    mut processor: SpeechProcessor,
    error_tx: mpsc::Sender<SttEvent>,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    use cpal::Sample;
    use cpal::traits::DeviceTrait;
    let channels = channels.max(1);
    device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                let mut mono = Vec::with_capacity(data.len() / channels);
                for frame in data.chunks(channels) {
                    if frame.is_empty() {
                        continue;
                    }
                    let mut sum = 0.0f32;
                    for &s in frame {
                        sum += f32::from_sample(s);
                    }
                    mono.push(sum / frame.len() as f32);
                }
                processor.push_mono_block(&mono);
            },
            move |err| {
                let _ = error_tx.send(SttEvent::Error(format!(
                    "Microphone error: {err}. Check Windows Settings -> System -> Sound -> Input."
                )));
            },
            None,
        )
        .map_err(|e| e.to_string())
}

#[cfg(windows)]
fn run_segment_recognizer(
    rx: mpsc::Receiver<Vec<i16>>,
    tx: mpsc::Sender<SttEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut seq = 0u64;
    while let Ok(samples) = rx.recv() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if samples.len() < MIC_FRAME * MIC_MIN_SPEECH_FRAMES {
            continue;
        }
        let path =
            env::temp_dir().join(format!("deckterm-stt-seg-{}-{seq}.wav", std::process::id()));
        seq += 1;
        if let Err(e) = write_wav_48k_mono_i16(&path, &samples) {
            let _ = tx.send(SttEvent::Error(format!(
                "Cannot save microphone audio: {e}"
            )));
            continue;
        }
        match SttSession::start_inner(Some(&path)) {
            Ok(session) => {
                while let Ok(ev) = session.rx.recv() {
                    match ev {
                        SttEvent::Ready | SttEvent::Ended => {}
                        SttEvent::Transcript(t) => {
                            if !t.trim().is_empty() {
                                let _ = tx.send(SttEvent::Transcript(t));
                            }
                        }
                        SttEvent::Error(e) => {
                            let _ = tx.send(SttEvent::Error(e));
                        }
                    }
                }
                drop(session);
            }
            Err(e) => {
                let _ = tx.send(SttEvent::Error(e));
            }
        }
        let _ = fs::remove_file(&path);
    }
}

/// A running dictation process. Dropping it stops the recognizer.
pub struct SttSession {
    child: Option<Child>,
    stop: Arc<AtomicBool>,
    pub rx: mpsc::Receiver<SttEvent>,
}

impl SttSession {
    /// Start live dictation from the default microphone. On Windows this
    /// captures 48 kHz audio, removes ambient noise with RNNoise and only
    /// sends detected speech segments to the recognizer.
    pub fn start() -> Result<Self, String> {
        #[cfg(windows)]
        {
            return Self::start_noise_suppressed();
        }
        #[cfg(not(windows))]
        {
            Self::start_inner(None)
        }
    }

    /// Start live dictation without Rust-side noise suppression (legacy
    /// System.Speech microphone input).
    pub fn start_raw() -> Result<Self, String> {
        Self::start_inner(None)
    }

    /// Run dictation over a WAV file instead of a microphone (E2E tests and
    /// offline transcription). Ends with `SttEvent::Ended` after the file.
    pub fn start_from_wav(path: &std::path::Path) -> Result<Self, String> {
        Self::start_inner(Some(path))
    }

    #[cfg(windows)]
    fn start_noise_suppressed() -> Result<Self, String> {
        use cpal::SampleFormat;
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        let host = cpal::default_host();
        let Some(device) = host.default_input_device() else {
            return Err(
                "No microphone detected. Connect or enable an audio input device (Windows Settings -> System -> Sound -> Input), then try again."
                    .to_string(),
            );
        };
        let supported = device
            .default_input_config()
            .map_err(|e| format!("Cannot read microphone configuration: {e}"))?;
        let sample_format = supported.sample_format();
        let channels = supported.channels() as usize;
        let input_rate = supported.sample_rate().0;
        let config: cpal::StreamConfig = supported.into();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let tx_thread = tx.clone();
        thread::spawn(move || {
            let (seg_tx, seg_rx) = mpsc::channel::<Vec<i16>>();
            let rec_tx = tx_thread.clone();
            let rec_stop = stop_thread.clone();
            let worker = thread::spawn(move || run_segment_recognizer(seg_rx, rec_tx, rec_stop));
            let processor = SpeechProcessor::new(seg_tx, input_rate);
            let err_tx = tx_thread.clone();
            let result = match sample_format {
                SampleFormat::F32 => build_input_stream_for_format::<f32>(
                    &device, &config, channels, processor, err_tx,
                ),
                SampleFormat::I16 => build_input_stream_for_format::<i16>(
                    &device, &config, channels, processor, err_tx,
                ),
                SampleFormat::U16 => build_input_stream_for_format::<u16>(
                    &device, &config, channels, processor, err_tx,
                ),
                SampleFormat::I32 => build_input_stream_for_format::<i32>(
                    &device, &config, channels, processor, err_tx,
                ),
                other => Err(format!(
                    "Unsupported microphone sample format: {other:?}. Use a 16-bit or 32-bit PCM microphone."
                )),
            };
            match result {
                Ok(stream) => {
                    if let Err(e) = stream.play() {
                        let _ = tx_thread.send(SttEvent::Error(friendly_stt_error(&e.to_string())));
                        let _ = tx_thread.send(SttEvent::Ended);
                        return;
                    }
                    let _ = tx_thread.send(SttEvent::Ready);
                    while !stop_thread.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(40));
                    }
                    drop(stream);
                }
                Err(e) => {
                    let _ = tx_thread.send(SttEvent::Error(friendly_stt_error(&e)));
                    let _ = tx_thread.send(SttEvent::Ended);
                    return;
                }
            }
            let _ = worker.join();
        });
        Ok(Self {
            child: None,
            stop,
            rx,
        })
    }

    fn start_inner(wav: Option<&std::path::Path>) -> Result<Self, String> {
        let mut cmd = hidden_command("powershell");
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
        Ok(Self {
            child: Some(child),
            stop: Arc::new(AtomicBool::new(false)),
            rx,
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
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
    #[cfg(windows)]
    fn sapi_renders_wav() {
        let path =
            std::env::temp_dir().join(format!("deckterm-voice-test-{}.wav", std::process::id()));
        let _ = std::fs::remove_file(&path);
        synthesize_to_wav("TermFlow voice check.", &path, "", 0).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert!(meta.len() > 1_000, "wav too small: {}", meta.len());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn bilingual_chunks_route_english_and_vietnamese_sentences() {
        let chunks = split_bilingual_chunks(
            "All 24 tests passed. Tất cả kiểm tra đã hoàn thành. Build failed with error 1.",
            TTS_CHUNK_CHARS,
        );
        assert_eq!(chunks.len(), 3, "chunks: {chunks:?}");
        assert_eq!(chunks[0].lang, SpeechLang::English);
        assert_eq!(chunks[1].lang, SpeechLang::Vietnamese);
        assert_eq!(chunks[2].lang, SpeechLang::English);
        assert!(chunks[1].text.contains("hoàn thành"), "{:?}", chunks[1]);

        // Accent-less Vietnamese should still be detected by common words.
        assert_eq!(
            detect_language("khong the chay kiem tra duoc trong moi truong nay"),
            SpeechLang::Vietnamese
        );
        assert_eq!(
            detect_language("cargo test failed with exit code 1"),
            SpeechLang::English
        );
    }

    #[test]
    fn speech_normalization_strips_markdown_and_urls() {
        let chunks = split_bilingual_chunks(
            "**Done** — see [the report](https://example.com/a?b=1).\n- `cargo test` passed.",
            TTS_CHUNK_CHARS,
        );
        let joined = chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("Done"), "{joined}");
        assert!(joined.contains("see the report"), "{joined}");
        assert!(joined.contains("cargo test passed"), "{joined}");
        assert!(!joined.contains('*'), "{joined}");
        assert!(!joined.contains('`'), "{joined}");
        assert!(!joined.contains("https://"), "{joined}");
    }

    #[test]
    fn vietnamese_summary_and_priority_are_supported() {
        let output = "\
Đang phân tích mã nguồn...\n\
Đã hoàn thành sửa lỗi.\n\
Kiểm thử thất bại ở bước hai.\n\
Kết quả: 3 bài kiểm tra thành công.\n";
        let speech = clean_for_speech(output, ReadingMode::Summary);
        assert!(speech.contains("hoàn thành"), "{speech}");
        assert!(speech.contains("thất bại"), "{speech}");
        assert!(speech.contains("Kết quả"), "{speech}");

        assert!(is_priority_speech("Claude đang chờ phê duyệt lệnh rm."));
        assert!(is_priority_speech("Cần bạn xác nhận để tiếp tục."));

        // Bulleted Vietnamese prose is kept; diff '+' lines still dropped.
        let full = clean_for_speech(
            "Kết quả kiểm thử:\n- Tất cả bài kiểm tra đều đã thành công.\n+added line\n",
            ReadingMode::Full,
        );
        assert!(full.contains("Tất cả bài kiểm tra"), "{full}");
        assert!(!full.contains("added line"), "{full}");
    }

    #[test]
    fn voice_labels_and_plan_resolution() {
        assert_eq!(voice_label(""), AUTO_VOICE_LABEL);
        assert_eq!(
            voice_label("neural:vi-VN-HoaiMyNeural"),
            "Tiếng Việt · Hoài My (neural, nữ)"
        );
        assert_eq!(
            voice_label("Microsoft Zira Desktop"),
            "Local · Microsoft Zira Desktop"
        );

        match resolve_voice_plan("") {
            VoicePlan::Auto { en, vi } => {
                assert_eq!(en, DEFAULT_EN_VOICE);
                assert_eq!(vi, DEFAULT_VI_VOICE);
            }
            other => panic!("expected auto plan, got {other:?}"),
        }
        match resolve_voice_plan("neural:en-US-GuyNeural") {
            VoicePlan::Neural { short } => assert_eq!(short, "en-US-GuyNeural"),
            other => panic!("expected neural plan, got {other:?}"),
        }
        match resolve_voice_plan("Microsoft David Desktop") {
            VoicePlan::Sapi { name } => assert_eq!(name, "Microsoft David Desktop"),
            other => panic!("expected sapi plan, got {other:?}"),
        }
        assert_eq!(
            edge_voice_full_name("vi-VN-HoaiMyNeural"),
            "Microsoft Server Speech Text to Speech Voice (vi-VN, HoaiMyNeural)"
        );
    }

    /// Network E2E for the bilingual neural voice path. Run explicitly:
    /// `cargo test --lib neural_bilingual_synthesis_and_playback_e2e -- --ignored --nocapture`.
    #[test]
    #[ignore]
    #[cfg(windows)]
    fn neural_bilingual_synthesis_and_playback_e2e() {
        let item = TtsItem {
            text: "All tests passed. Tất cả bài kiểm tra đã hoàn thành.".into(),
            voice: String::new(),
            rate: 0,
            priority: true,
        };
        let chunks = split_bilingual_chunks(&item.text, TTS_CHUNK_CHARS);
        assert_eq!(chunks.len(), 2, "chunks: {chunks:?}");
        assert_eq!(chunks[0].lang, SpeechLang::English);
        assert_eq!(chunks[1].lang, SpeechLang::Vietnamese);
        let dir = new_tts_dir();
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cancel = AtomicBool::new(false);
        let plan = resolve_voice_plan("");
        let files = synthesize_neural_chunks(&item, &chunks, &plan, &cancel, &dir)
            .expect("neural synthesis should succeed online");
        assert_eq!(files.len(), 2);
        for f in &files {
            let len = fs::metadata(f).map(|m| m.len()).unwrap_or(0);
            assert!(len > 1_000, "audio too small for {}: {len}", f.display());
        }
        let mut child = spawn_audio_playback(&files).expect("spawn playback");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut playback_ok = None;
        while Instant::now() < deadline {
            match child.try_wait().unwrap() {
                Some(status) => {
                    playback_ok = Some(status.success());
                    break;
                }
                None => thread::sleep(Duration::from_millis(50)),
            }
        }
        if playback_ok.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(playback_ok, Some(true), "MCI playback failed");
    }

    #[test]
    #[cfg(windows)]
    fn resampler_and_wav_writer_preserve_audio() {
        let mut resampler = StreamResampler::new(44_100);
        let input: Vec<f32> = (0..4410).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        let out = resampler.process(&input);
        assert!(
            (4700..=4820).contains(&out.len()),
            "unexpected resampled length {}",
            out.len()
        );
        assert!(out.iter().any(|s| s.abs() > 0.1));
        // 48 kHz passes through unchanged.
        let mut passthrough = StreamResampler::new(48_000);
        assert_eq!(passthrough.process(&[0.1, -0.2, 0.3]), vec![0.1, -0.2, 0.3]);

        let path = env::temp_dir().join(format!("deckterm-wav-test-{}.wav", std::process::id()));
        let samples = vec![0i16, 1000, -1000, 2000];
        write_wav_48k_mono_i16(&path, &samples).unwrap();
        let bytes = fs::read(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(bytes.len(), 44 + samples.len() * 2);
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 48000);
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 8);
    }

    #[test]
    #[cfg(windows)]
    fn rnnoise_reduces_ambient_noise() {
        let mut denoiser = nnnoiseless::DenoiseState::new();
        let mut state = 0x1234_5678u32;
        let mut input_rms = 0.0f32;
        let mut output_rms = 0.0f32;
        let mut frames = 0usize;
        for frame_idx in 0..120 {
            let mut input = [0.0f32; MIC_FRAME];
            for s in &mut input {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Pink-ish ambient noise in 16-bit range.
                *s = ((state >> 16) as i16 as f32) * 0.08;
            }
            let mut out = [0.0f32; MIC_FRAME];
            denoiser.process_frame(&mut out, &input);
            if frame_idx >= 60 {
                input_rms += input.iter().map(|v| v * v).sum::<f32>();
                output_rms += out.iter().map(|v| v * v).sum::<f32>();
                frames += 1;
            }
        }
        input_rms = (input_rms / (frames * MIC_FRAME) as f32).sqrt();
        output_rms = (output_rms / (frames * MIC_FRAME) as f32).sqrt();
        assert!(
            output_rms < input_rms * 0.90,
            "RNNoise did not reduce noise significantly: in={input_rms:.1}, out={output_rms:.1}"
        );
    }

    #[test]
    #[cfg(windows)]
    fn speech_processor_emits_speech_segment_and_ignores_noise() {
        let (tx, rx) = mpsc::channel();
        let mut proc_ = SpeechProcessor::new(tx, 48_000);
        let mut noise_state = 0x9e37_79b9u32;
        let noise_frame = |state: &mut u32, amp: f32| -> Vec<f32> {
            (0..MIC_FRAME)
                .map(|_| {
                    *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    ((*state >> 16) as i16 as f32 / 32768.0) * amp
                })
                .collect()
        };
        // 600 ms of louder ambient noise must not emit a segment.
        for _ in 0..60 {
            let frame = noise_frame(&mut noise_state, 0.08);
            proc_.push_mono_block(&frame);
        }
        assert!(
            rx.try_recv().is_err(),
            "ambient noise was mistaken for speech"
        );
        // 500 ms vowel-like speech (harmonics) followed by 600 ms silence.
        let (seg_tx, seg_rx) = mpsc::channel();
        drop(rx);
        proc_.segment_tx = seg_tx;
        for i in 0..50 {
            let t = i as f32 / MIC_SAMPLE_RATE as f32;
            let frame: Vec<f32> = (0..MIC_FRAME)
                .map(|j| {
                    let tt = t + j as f32 / MIC_SAMPLE_RATE as f32;
                    let v = (2.0 * std::f32::consts::PI * 180.0 * tt).sin() * 0.45
                        + (2.0 * std::f32::consts::PI * 360.0 * tt).sin() * 0.25
                        + (2.0 * std::f32::consts::PI * 540.0 * tt).sin() * 0.15;
                    v + (noise_frame(&mut noise_state, 0.01)[j])
                })
                .collect();
            proc_.push_mono_block(&frame);
        }
        for _ in 0..60 {
            let frame = noise_frame(&mut noise_state, 0.03);
            proc_.push_mono_block(&frame);
        }
        let segment = seg_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("speech segment should be emitted");
        assert!(
            segment.len() >= MIC_FRAME * MIC_MIN_SPEECH_FRAMES,
            "segment too short: {} samples",
            segment.len()
        );
    }
}
