//! Output search over a terminal pane's captured text (Ctrl+Shift+F).

/// Maximum bytes of stripped output text retained per session for searching.
pub const MAX_SEARCH_TEXT: usize = 512 * 1024;

/// Append `chunk` to the retained search text, keeping the newest bytes.
/// Truncation happens on a UTF-8 boundary.
pub fn push_capped(buf: &mut String, chunk: &str) {
    buf.push_str(chunk);
    if buf.len() > MAX_SEARCH_TEXT {
        let mut cut = buf.len() - MAX_SEARCH_TEXT;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        // Drop whole lines when possible so partial lines don't confuse search.
        if let Some(nl) = buf[cut..].find('\n') {
            cut += nl + 1;
        }
        buf.drain(..cut);
    }
}

/// Normalize CRLF and drop carriage returns that only rewind the cursor.
pub fn clean_output_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split('\n') {
        let clean = line.trim_end_matches('\r');
        // Overstrike-style line rewrites (`\r` mid-line) keep the last segment.
        let segment = clean.rsplit('\r').next().unwrap_or(clean);
        out.push_str(segment);
        out.push('\n');
    }
    out
}

/// One matching line in the captured output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// 1-based line number in the retained output.
    pub line: usize,
    pub text: String,
    /// Byte offset of the match within `text` (for highlighting / copy).
    pub column: usize,
}

/// Case-insensitive substring search over `haystack`. Returns at most `limit`
/// hits (newest kept if capped? kept in order, first `limit`).
pub fn search_lines(haystack: &str, query: &str, limit: usize) -> Vec<SearchHit> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for (idx, line) in haystack.lines().enumerate() {
        let low = line.to_lowercase();
        if let Some(col) = low.find(&q) {
            hits.push(SearchHit {
                line: idx + 1,
                text: line.trim_end().to_string(),
                column: col,
            });
            if hits.len() >= limit {
                break;
            }
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_case_insensitive_lines() {
        let text = "alpha\nError: boom\nbeta\nerror again\n";
        let hits = search_lines(text, "ERROR", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line, 2);
        assert_eq!(hits[0].text, "Error: boom");
        assert_eq!(hits[0].column, 0);
        assert_eq!(hits[1].line, 4);
        assert!(search_lines(text, "   ", 10).is_empty());
        assert_eq!(search_lines(text, "a", 1).len(), 1);
    }

    #[test]
    fn cap_keeps_newest_output() {
        let mut buf = String::new();
        for i in 0..40_000 {
            push_capped(&mut buf, &format!("line-{i}-abcdefghij\n"));
        }
        assert!(buf.len() <= MAX_SEARCH_TEXT + 64);
        assert!(buf.contains("line-39999"));
        assert!(!buf.contains("line-0-"));
        // Still valid UTF-8 and char boundaries after trimming.
        assert!(buf.is_char_boundary(buf.len()));
    }

    #[test]
    fn clean_output_handles_crlf_and_overstrike() {
        assert_eq!(clean_output_text("a\r\nb"), "a\nb\n");
        assert_eq!(clean_output_text("50%\r100%"), "100%\n");
    }
}
