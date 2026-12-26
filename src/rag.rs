//! Lightweight local project context index for the AI assistant.
//!
//! Walks a project directory (skipping VCS/build folders and binaries), splits
//! text files into line chunks, and ranks chunks by keyword overlap with the
//! question (TF + filename bonus + phrase bonus). No external service or
//! embedding model is required, so it works offline.

use std::path::{Path, PathBuf};

const MAX_FILES: usize = 800;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const MAX_CHUNKS: usize = 4000;
const MAX_SNIPPET_CHARS: usize = 1600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextChunk {
    pub path: String,
    pub start_line: usize,
    pub text: String,
    pub score: usize,
}

fn skip_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | "dist"
            | "build"
            | ".next"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".idea"
            | ".vscode"
            | "vendor"
            | ".dart_tool"
    )
}

fn is_text_like(path: &Path, sample: &[u8]) -> bool {
    if sample.iter().take(512).any(|b| *b == 0) {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "pdf"
            | "zip"
            | "gz"
            | "tar"
            | "7z"
            | "rar"
            | "exe"
            | "dll"
            | "so"
            | "dylib"
            | "bin"
            | "wasm"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "mp3"
            | "mp4"
            | "mov"
            | "avi"
            | "wav"
            | "ogg"
            | "sqlite"
            | "db"
    ) {
        return false;
    }
    true
}

fn collect_files(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if out.len() >= MAX_FILES || depth > 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        if out.len() >= MAX_FILES {
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') && name != ".env.example" {
            if path.is_dir() || skip_dir(&name) {
                continue;
            }
        }
        if path.is_dir() {
            if !skip_dir(&name) {
                collect_files(&path, depth + 1, out);
            }
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch >= '\u{00C0}' {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            if cur.chars().count() > 1 || cur.chars().all(|c| c.is_ascii_digit()) {
                tokens.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn score_text(chunk: &str, path: &str, terms: &[String], phrase: &str) -> usize {
    let lower = chunk.to_lowercase();
    let path_lower = path.to_lowercase();
    let mut score = 0usize;
    for term in terms {
        let in_chunk = lower.matches(term.as_str()).count();
        score += in_chunk.min(12) * 3;
        if path_lower.contains(term.as_str()) {
            score += 8;
        }
    }
    if !phrase.is_empty() && lower.contains(phrase) {
        score += 25;
    }
    score
}

/// Search `root` for chunks relevant to `query`.
pub fn search_project(root: &Path, query: &str, max_chunks: usize) -> Vec<ContextChunk> {
    if max_chunks == 0 || query.trim().is_empty() || !root.is_dir() {
        return Vec::new();
    }
    let terms = tokenize(query);
    if terms.is_empty() {
        return Vec::new();
    }
    let phrase = query.trim().to_lowercase();
    let mut files = Vec::new();
    collect_files(root, 0, &mut files);
    files.sort();
    let mut scored: Vec<ContextChunk> = Vec::new();
    let mut total_chunks = 0usize;
    for path in files {
        if total_chunks >= MAX_CHUNKS {
            break;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if !is_text_like(&path, &bytes) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let lines: Vec<&str> = text.lines().collect();
        // Chunks of ~40 lines with one line overlap; only keep chunks that
        // actually match a query term.
        let mut start = 0usize;
        while start < lines.len() && total_chunks < MAX_CHUNKS {
            let end = (start + 40).min(lines.len());
            let chunk = lines[start..end].join("\n");
            total_chunks += 1;
            let score = score_text(&chunk, &rel, &terms, &phrase);
            if score > 0 {
                let text: String = chunk.chars().take(MAX_SNIPPET_CHARS).collect();
                scored.push(ContextChunk {
                    path: rel.clone(),
                    start_line: start + 1,
                    text,
                    score,
                });
            }
            if end == lines.len() {
                break;
            }
            start = end.saturating_sub(1);
        }
    }
    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    scored.truncate(max_chunks);
    scored
}

/// Format retrieved chunks as a compact prompt section.
pub fn format_context(chunks: &[ContextChunk]) -> String {
    if chunks.is_empty() {
        return String::new();
    }
    let mut out = String::from("Project context (most relevant snippets):\n");
    for c in chunks {
        out.push_str(&format!(
            "\n--- {} (line {}) ---\n{}\n",
            c.path, c.start_line, c.text
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_matching_chunks_and_skips_build_dirs() {
        let root = std::env::temp_dir().join(format!("deckterm-rag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(
            root.join("src/retry.rs"),
            "pub fn retry_policy() {\n    // exponential backoff retry policy\n    let max_retries = 5;\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/unrelated.rs"), "pub fn hello() {}\n").unwrap();
        std::fs::write(root.join("target/retry.rs"), "retry policy retry policy\n").unwrap();
        std::fs::write(root.join("blob.bin"), [0u8, 1, 2, 3]).unwrap();

        let hits = search_project(&root, "where is the retry backoff policy?", 3);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].path, "src/retry.rs");
        assert_eq!(hits[0].start_line, 1);
        assert!(hits.iter().all(|h| !h.path.starts_with("target/")));
        assert!(hits.iter().all(|h| h.path != "blob.bin"));
        assert!(format_context(&hits).contains("exponential backoff"));
        assert!(search_project(&root, "", 3).is_empty());
        assert!(search_project(&root.join("missing"), "retry", 3).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
