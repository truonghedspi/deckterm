//! Syntax-highlighted file viewing: code, markdown, bash, configs, etc.
//! Uses syntect (fancy-regex backend, no C toolchain) to colorize a file's
//! contents into ratatui styles.

use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

/// One highlighted line: a sequence of (text, style) spans.
pub struct ViewLine {
    pub spans: Vec<(String, RStyle)>,
}

/// A fully highlighted file, ready to render.
pub struct Highlighted {
    pub lang: String,
    pub bg: RColor,
    pub lines: Vec<ViewLine>,
}

/// Colorize a file for display. Returns the detected language name, the
/// theme's default background, and the highlighted lines.
pub fn highlight(path: &str, contents: &str) -> Highlighted {
    let ss = SyntaxSet::load_defaults_newlines();
    let ts = ThemeSet::load_defaults();
    let theme: &Theme = &ts.themes["base16-ocean.dark"];
    let bg = theme
        .settings
        .background
        .map(map_color)
        .unwrap_or(RColor::Black);

    let syntax = detect_syntax(&ss, path, contents.lines().next().unwrap_or(""));
    let lang = syntax.name.clone();

    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut lines = Vec::new();
    for line in LinesWithEndings::from(contents) {
        let regions = highlighter.highlight_line(line, &ss).unwrap_or_default();
        let spans: Vec<(String, RStyle)> = regions
            .into_iter()
            .map(|(style, text)| {
                let text = text.trim_end_matches(['\r', '\n']);
                (
                    text.to_string(),
                    map_font(style.font_style)
                        .fg(map_color(style.foreground))
                        .bg(map_color(style.background)),
                )
            })
            .filter(|(t, _)| !t.is_empty())
            .collect();
        lines.push(ViewLine { spans });
    }

    Highlighted { lang, bg, lines }
}

/// Pick a syntect syntax by file name, extension or first line (shebang).
pub fn detect_syntax<'a>(ss: &'a SyntaxSet, path: &str, first_line: &str) -> &'a SyntaxReference {
    let p = std::path::Path::new(path);
    let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let extension = p.extension().and_then(|x| x.to_str()).unwrap_or("");
    ss.find_syntax_by_extension(file_name)
        .or_else(|| ss.find_syntax_by_extension(extension))
        .or_else(|| ss.find_syntax_by_first_line(first_line))
        .unwrap_or_else(|| ss.find_syntax_plain_text())
}

fn map_color(c: syntect::highlighting::Color) -> RColor {
    RColor::Rgb(c.r, c.g, c.b)
}

fn map_font(fs: FontStyle) -> RStyle {
    let mut style = RStyle::new();
    if fs.contains(FontStyle::BOLD) {
        style = style.add_modifier(Modifier::BOLD);
    }
    if fs.contains(FontStyle::ITALIC) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if fs.contains(FontStyle::UNDERLINE) {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_language_and_highlights() {
        let hl = highlight("main.rs", "fn main() {\n    // hi\n}\n");
        assert!(hl.lang.contains("Rust"), "lang = {:?}", hl.lang);
        assert_eq!(hl.lines.len(), 3);
        assert!(!hl.lines[0].spans.is_empty());
        // Every line should carry some fg style (not just the default).
        assert!(hl.lines[0].spans.iter().all(|(t, _)| !t.is_empty()));
    }

    #[test]
    fn detects_markdown() {
        let hl = highlight("README.md", "# Title\n");
        assert!(
            hl.lang.to_lowercase().contains("markdown"),
            "lang = {:?}",
            hl.lang
        );
    }
}
