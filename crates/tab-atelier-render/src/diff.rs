// SPDX-License-Identifier: MPL-2.0

//! Delta-style diff and patch rendering with difftastic-like novel-token
//! emphasis.
//!
//! `git-delta` and `difftastic` are binary-only crates (no reusable library
//! target), and `syndiff` only returns changed byte ranges from full
//! tree-sitter parses rather than rendering a unified diff, so the display
//! pipeline is reimplemented here with libraries: parse a unified diff into
//! file headers, hunks and old/new line numbers, syntax-highlight each side
//! with `syntect` (the same Sublime grammars/themes delta gets through `bat`),
//! compute intra-line word/character changes with `similar`, and paint added
//! lines on a green tint, removed lines on a red tint and changed tokens with a
//! stronger difftastic-style highlight, with line number columns in front.

use std::ops::Range;
use std::sync::OnceLock;

use similar::{ChangeTag, TextDiff};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};

use crate::page::escape_html;

struct Assets {
    syntaxes: SyntaxSet,
    theme: Theme,
}

fn assets() -> &'static Assets {
    static ASSETS: OnceLock<Assets> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let syntaxes = SyntaxSet::load_defaults_newlines();
        let themes = ThemeSet::load_defaults();
        let theme = themes
            .themes
            .get("base16-ocean.dark")
            .or_else(|| themes.themes.values().next())
            .cloned()
            .unwrap_or_default();
        Assets { syntaxes, theme }
    })
}

fn syntax_for<'a>(assets: &'a Assets, path: &str, hint: Option<&str>, content: &str) -> &'a SyntaxReference {
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase());
    let php_source = !content.contains("<?php");
    if let Some(syntax) = extension.and_then(|extension| {
        if extension == "php" && php_source {
            assets.syntaxes.find_syntax_by_name("PHP Source")
        } else {
            assets.syntaxes.find_syntax_by_extension(&extension)
        }
    }) {
        return syntax;
    }
    if let Some(hint) = hint {
        if hint.eq_ignore_ascii_case("php")
            && php_source
            && let Some(syntax) = assets.syntaxes.find_syntax_by_name("PHP Source")
        {
            return syntax;
        }
        if let Some(syntax) = assets
            .syntaxes
            .find_syntax_by_token(hint)
            .or_else(|| assets.syntaxes.find_syntax_by_extension(hint))
            .or_else(|| assets.syntaxes.find_syntax_by_name(hint))
        {
            return syntax;
        }
    }
    assets.syntaxes.find_syntax_plain_text()
}

fn color_hex(color: syntect::highlighting::Color) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

/// Above this many characters on a changed line pair, fall back from
/// character-level to word-level highlighting to bound the diff cost.
const INLINE_CHAR_LIMIT: usize = 512;

fn highlight_line(highlighter: &mut HighlightLines<'_>, syntaxes: &SyntaxSet, content: &str) -> String {
    highlight_line_with_changes(highlighter, syntaxes, content, &[], "")
}

fn highlight_line_with_changes(
    highlighter: &mut HighlightLines<'_>,
    syntaxes: &SyntaxSet,
    content: &str,
    changed: &[Range<usize>],
    changed_class: &str,
) -> String {
    let with_newline = format!("{content}\n");
    match highlighter.highlight_line(&with_newline, syntaxes) {
        Ok(regions) => {
            let mut out = String::new();
            let count = regions.len();
            let mut offset = 0usize;
            for (index, (style, text)) in regions.into_iter().enumerate() {
                // `highlight_line` keeps the newline in the final token; the
                // table already separates rows, so drop it here.
                let text = if index + 1 == count {
                    text.strip_suffix('\n').unwrap_or(text)
                } else {
                    text
                };
                if text.is_empty() {
                    continue;
                }
                let start = offset;
                let end = start + text.len();
                offset = end;
                let mut css = format!("color:{};", color_hex(style.foreground));
                if style.font_style.contains(FontStyle::BOLD) {
                    css.push_str("font-weight:600;");
                }
                if style.font_style.contains(FontStyle::ITALIC) {
                    css.push_str("font-style:italic;");
                }
                if style.font_style.contains(FontStyle::UNDERLINE) {
                    css.push_str("text-decoration:underline;");
                }
                append_highlighted_segments(&mut out, &css, text, start, changed, changed_class);
            }
            out
        }
        Err(_) => escape_html(content),
    }
}

fn append_highlighted_segments(
    out: &mut String,
    css: &str,
    text: &str,
    start: usize,
    changed: &[Range<usize>],
    changed_class: &str,
) {
    let end = start + text.len();
    let mut cursor = start;
    for range in changed {
        if range.end <= cursor || range.start >= end {
            continue;
        }
        let changed_start = range.start.max(start).max(cursor);
        let changed_end = range.end.min(end);
        if changed_start >= changed_end {
            continue;
        }
        if changed_start > cursor {
            push_syntax_span(out, css, &text[cursor - start..changed_start - start], None);
        }
        push_syntax_span(
            out,
            css,
            &text[changed_start - start..changed_end - start],
            Some(changed_class),
        );
        cursor = changed_end;
    }
    if cursor < end {
        push_syntax_span(out, css, &text[cursor - start..end - start], None);
    }
}

fn push_syntax_span(out: &mut String, css: &str, text: &str, changed_class: Option<&str>) {
    if text.is_empty() {
        return;
    }
    let escaped = escape_html(text);
    if let Some(class) = changed_class {
        out.push_str(&format!("<span style=\"{css}\" class=\"{class}\">{escaped}</span>"));
    } else {
        out.push_str(&format!("<span style=\"{css}\">{escaped}</span>"));
    }
}

fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if range.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && last.end >= range.start
        {
            last.end = last.end.max(range.end);
            continue;
        }
        merged.push(range);
    }
    merged
}

/// Byte ranges that changed on each side of a paired removed/added line.
fn changed_ranges(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let total_chars = old.chars().count() + new.chars().count();
    let diff = if total_chars <= INLINE_CHAR_LIMIT {
        TextDiff::from_chars(old, new)
    } else {
        TextDiff::from_words(old, new)
    };
    let mut old_ranges = Vec::new();
    let mut new_ranges = Vec::new();
    let mut old_offset = 0usize;
    let mut new_offset = 0usize;
    for change in diff.iter_all_changes() {
        let len = change.value().len();
        match change.tag() {
            ChangeTag::Delete => {
                old_ranges.push(old_offset..old_offset + len);
                old_offset += len;
            }
            ChangeTag::Insert => {
                new_ranges.push(new_offset..new_offset + len);
                new_offset += len;
            }
            ChangeTag::Equal => {
                old_offset += len;
                new_offset += len;
            }
        }
    }
    (merge_ranges(old_ranges), merge_ranges(new_ranges))
}

fn unquote(raw: &str) -> String {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(raw);
    raw.replace("\\\"", "\"").replace("\\\\", "\\")
}

/// Strip git's `a/`/`b/` prefixes and timestamp suffix from a diff path.
fn strip_side(path: &str, prefix: &str) -> String {
    let path = path.split('\t').next().unwrap_or(path);
    let path = unquote(path);
    if path == "/dev/null" || path.is_empty() {
        return String::new();
    }
    path.strip_prefix(prefix).unwrap_or(&path).to_owned()
}

/// Parse the paths after `diff --git ` (quoted or not).
fn parse_git_paths(rest: &str) -> (String, String) {
    if rest.starts_with('"') {
        if let Some((old, new)) = rest.split_once("\" \"") {
            return (unquote(old), unquote(new));
        }
        return (unquote(rest), String::new());
    }
    if let Some((old, new)) = rest.split_once(' ') {
        return (old.to_owned(), new.to_owned());
    }
    (rest.to_owned(), String::new())
}

struct HunkState {
    old_line: usize,
    new_line: usize,
    old_remaining: usize,
    new_remaining: usize,
    old_hl: HighlightLines<'static>,
    new_hl: HighlightLines<'static>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Add,
    Del,
}

struct PendingLine {
    kind: PendingKind,
    old_line: usize,
    new_line: usize,
    content: String,
}

fn row(kind: &str, old_line: &str, new_line: &str, sign: &str, code: &str) -> String {
    format!(
        "<tr class=\"{kind}\"><td class=\"delta-ln\">{old_line}</td>\
         <td class=\"delta-ln\">{new_line}</td><td class=\"delta-sign\">{sign}</td>\
         <td class=\"delta-code\">{code}</td></tr>\n"
    )
}

fn full_row(kind: &str, text: &str) -> String {
    format!(
        "<tr class=\"{kind}\"><td colspan=\"4\">{}</td></tr>\n",
        escape_html(text)
    )
}

#[derive(Default)]
struct FileBlock {
    name: String,
    rows: String,
    added: usize,
    removed: usize,
}

fn block_name(old_path: &str, new_path: &str) -> String {
    if new_path.is_empty() {
        old_path.to_owned()
    } else {
        new_path.to_owned()
    }
}

fn ensure_block<'a>(current: &'a mut Option<FileBlock>, old_path: &str, new_path: &str) -> &'a mut FileBlock {
    let block = current.get_or_insert_with(FileBlock::default);
    if block.name.is_empty() {
        block.name = block_name(old_path, new_path);
    }
    block
}

/// Pair adjacent removed/added lines, diff their contents, and emit rows with
/// difftastic-style novel-token spans.
fn flush_pending(block: &mut FileBlock, pending: &mut Vec<PendingLine>, state: &mut HunkState, assets: &Assets) {
    if pending.is_empty() {
        return;
    }
    let deleted: Vec<usize> = pending
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (line.kind == PendingKind::Del).then_some(index))
        .collect();
    let added: Vec<usize> = pending
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (line.kind == PendingKind::Add).then_some(index))
        .collect();
    let mut changed: Vec<Vec<Range<usize>>> = vec![Vec::new(); pending.len()];
    for (deleted_index, added_index) in deleted.iter().zip(added.iter()) {
        let (old_ranges, new_ranges) = changed_ranges(&pending[*deleted_index].content, &pending[*added_index].content);
        changed[*deleted_index] = old_ranges;
        changed[*added_index] = new_ranges;
    }
    for (line, ranges) in pending.drain(..).zip(changed) {
        match line.kind {
            PendingKind::Add => {
                let code = highlight_line_with_changes(
                    &mut state.new_hl,
                    &assets.syntaxes,
                    &line.content,
                    &ranges,
                    "delta-novel delta-novel-add",
                );
                block
                    .rows
                    .push_str(&row("delta-add", "", &line.new_line.to_string(), "+", &code));
                block.added += 1;
            }
            PendingKind::Del => {
                let code = highlight_line_with_changes(
                    &mut state.old_hl,
                    &assets.syntaxes,
                    &line.content,
                    &ranges,
                    "delta-novel delta-novel-del",
                );
                block
                    .rows
                    .push_str(&row("delta-del", &line.old_line.to_string(), "", "-", &code));
                block.removed += 1;
            }
        }
    }
}

fn render_file_block(block: &FileBlock, framed: bool) -> String {
    if !framed {
        if block.rows.is_empty() {
            return String::new();
        }
        return format!(
            "<div class=\"delta-wrap\"><table class=\"delta\">\n{}</table></div>\n",
            block.rows
        );
    }
    let name = if block.name.is_empty() {
        "(unknown file)".to_owned()
    } else {
        escape_html(&block.name)
    };
    let body = if block.rows.is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"delta-wrap\"><table class=\"delta\">\n{}</table></div>",
            block.rows
        )
    };
    let mut stats = String::new();
    if block.added > 0 || block.removed > 0 {
        stats = format!(
            "<span class=\"delta-stats\"><span class=\"delta-add-count\">+{}</span> \
             <span class=\"delta-del-count\">-{}</span></span>",
            block.added, block.removed
        );
    }
    format!(
        "<section class=\"delta-file-section\">\n\
         <details class=\"delta-file-details\" open>\n\
         <summary class=\"delta-file-summary\"><span class=\"delta-chevron\" aria-hidden=\"true\"></span>\
         <span class=\"delta-file-name\">{name}</span>{stats}</summary>\n\
         <div class=\"delta-file-body\">{body}</div>\n\
         </details>\n\
         <label class=\"delta-viewed\"><input type=\"checkbox\" class=\"delta-viewed-input\"><span>Viewed</span></label>\n\
         </section>\n"
    )
}

fn flush_block(out: &mut String, current: &mut Option<FileBlock>, framed: bool) {
    let Some(block) = current.take() else {
        return;
    };
    if block.name.is_empty() && block.rows.is_empty() {
        return;
    }
    out.push_str(&render_file_block(&block, framed));
}

/// Render a unified diff or patch as a per-file GitHub-style review view.
///
/// Each file becomes a `<section>` with a `<details open>` header (manual
/// collapse), a "Viewed" checkbox (checking it hides the file body via CSS,
/// with no script so the page's CSP can forbid scripts), and a delta-style
/// highlighted table inside. Stats (`+N -M`) count changed lines.
#[must_use]
pub fn diff_to_html(diff: &str) -> String {
    render_diff_html(diff, true, None)
}

/// Render a fenced diff inside a Markdown comment without the outer file
/// header and "Viewed" checkbox.
#[must_use]
pub fn diff_to_comment_html(diff: &str) -> String {
    render_diff_html(diff, false, None)
}

/// Render a fenced comment diff using an explicit syntax hint when the diff
/// has no file headers.
#[must_use]
pub fn diff_to_comment_html_with_language(diff: &str, language: Option<&str>) -> String {
    render_diff_html(diff, false, language)
}

fn render_diff_html(diff: &str, framed: bool, syntax_hint: Option<&str>) -> String {
    let assets = assets();
    let mut out = if framed {
        String::from("<div class=\"delta-review\">\n")
    } else {
        String::new()
    };
    let mut current: Option<FileBlock> = None;
    let mut old_path = String::new();
    let mut new_path = String::new();
    let mut header_shown = false;
    let mut hunk: Option<HunkState> = None;
    let mut pending: Vec<PendingLine> = Vec::new();

    for raw_line in diff.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(state) = hunk.as_mut() {
                let block = ensure_block(&mut current, &old_path, &new_path);
                flush_pending(block, &mut pending, state, assets);
            }
            hunk = None;
            flush_block(&mut out, &mut current, framed);
            let (old, new) = parse_git_paths(rest);
            old_path = strip_side(&old, "a/");
            new_path = strip_side(&new, "b/");
            header_shown = false;
            continue;
        }
        if hunk.is_none() {
            if let Some(rest) = line.strip_prefix("--- ") {
                flush_block(&mut out, &mut current, framed);
                old_path = strip_side(rest, "a/");
                new_path.clear();
                header_shown = false;
                continue;
            }
            if let Some(rest) = line.strip_prefix("+++ ") {
                new_path = strip_side(rest, "b/");
                let name = block_name(&old_path, &new_path);
                let block = ensure_block(&mut current, &old_path, &new_path);
                if !name.is_empty() {
                    block.name = name;
                }
                header_shown = true;
                continue;
            }
        }
        if line.starts_with("@@") {
            if let Some(state) = hunk.as_mut() {
                let block = ensure_block(&mut current, &old_path, &new_path);
                flush_pending(block, &mut pending, state, assets);
            }
            let (old_start, old_count, new_start, new_count) = parse_hunk_header(line);
            let syntax_path = if new_path.is_empty() {
                old_path.clone()
            } else {
                new_path.clone()
            };
            let block = ensure_block(&mut current, &old_path, &new_path);
            if !header_shown {
                if !syntax_path.is_empty() {
                    block.name = syntax_path.clone();
                }
                header_shown = true;
            }
            block.rows.push_str(&full_row("delta-hunk", line));
            let syntax = syntax_for(assets, &syntax_path, syntax_hint, diff);
            hunk = Some(HunkState {
                old_line: old_start,
                new_line: new_start,
                old_remaining: old_count,
                new_remaining: new_count,
                old_hl: HighlightLines::new(syntax, &assets.theme),
                new_hl: HighlightLines::new(syntax, &assets.theme),
            });
            continue;
        }
        if let Some(state) = hunk.as_mut() {
            let mut consumed = false;
            if state.new_remaining > 0
                && let Some(content) = line.strip_prefix('+')
            {
                pending.push(PendingLine {
                    kind: PendingKind::Add,
                    old_line: 0,
                    new_line: state.new_line,
                    content: content.to_owned(),
                });
                state.new_line += 1;
                state.new_remaining -= 1;
                consumed = true;
            } else if state.old_remaining > 0
                && let Some(content) = line.strip_prefix('-')
            {
                pending.push(PendingLine {
                    kind: PendingKind::Del,
                    old_line: state.old_line,
                    new_line: 0,
                    content: content.to_owned(),
                });
                state.old_line += 1;
                state.old_remaining -= 1;
                consumed = true;
            } else if state.old_remaining > 0 && state.new_remaining > 0 && (line.starts_with(' ') || line.is_empty()) {
                let content = line.strip_prefix(' ').unwrap_or("");
                let block = ensure_block(&mut current, &old_path, &new_path);
                flush_pending(block, &mut pending, state, assets);
                let code = highlight_line(&mut state.new_hl, &assets.syntaxes, content);
                let _ = state.old_hl.highlight_line(&format!("{content}\n"), &assets.syntaxes);
                block.rows.push_str(&row(
                    "delta-ctx",
                    &state.old_line.to_string(),
                    &state.new_line.to_string(),
                    " ",
                    &code,
                ));
                state.old_line += 1;
                state.new_line += 1;
                state.old_remaining -= 1;
                state.new_remaining -= 1;
                consumed = true;
            } else if let Some(content) = line.strip_prefix('\\') {
                let block = ensure_block(&mut current, &old_path, &new_path);
                flush_pending(block, &mut pending, state, assets);
                block.rows.push_str(&full_row("delta-meta", &format!("\\{content}")));
                consumed = true;
            }
            if consumed {
                if state.old_remaining == 0 && state.new_remaining == 0 {
                    let block = ensure_block(&mut current, &old_path, &new_path);
                    flush_pending(block, &mut pending, state, assets);
                    hunk = None;
                }
                continue;
            }
            if state.old_remaining == 0 && state.new_remaining == 0 {
                hunk = None;
            } else if line.starts_with(' ') || line.starts_with('+') || line.starts_with('-') {
                continue;
            }
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with("index ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            new_path = rest.to_owned();
        } else if let Some(rest) = line.strip_prefix("rename from ") {
            old_path = rest.to_owned();
        }
        let name = block_name(&old_path, &new_path);
        let block = ensure_block(&mut current, &old_path, &new_path);
        if !name.is_empty() {
            block.name = name;
        }
        block.rows.push_str(&full_row("delta-meta", line));
    }
    if let Some(state) = hunk.as_mut() {
        let block = ensure_block(&mut current, &old_path, &new_path);
        flush_pending(block, &mut pending, state, assets);
    }
    flush_block(&mut out, &mut current, framed);
    if framed {
        out.push_str("</div>\n");
    }
    out
}

/// `@@ -1,3 +1,4 @@ fn main` -> `(1, 3, 1, 4)`.
fn parse_hunk_header(line: &str) -> (usize, usize, usize, usize) {
    let mut parts = line.splitn(3, "@@");
    let _ = parts.next();
    let ranges = parts.next().unwrap_or("");
    let mut old_start = 1usize;
    let mut old_count = 1usize;
    let mut new_start = 1usize;
    let mut new_count = 1usize;
    for token in ranges.split_whitespace() {
        let (rest, start, count) = if let Some(rest) = token.strip_prefix('-') {
            (rest, &mut old_start, &mut old_count)
        } else if let Some(rest) = token.strip_prefix('+') {
            (rest, &mut new_start, &mut new_count)
        } else {
            continue;
        };
        let (starts, counts) = rest.split_once(',').unwrap_or((rest, "1"));
        *start = starts.parse().unwrap_or(1);
        *count = counts.parse().unwrap_or(1);
    }
    (old_start, old_count, new_start, new_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_renders_delta_style_rows_with_highlighting() {
        let diff =
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n-old <tag>\n+new & line\n keep\n";
        let html = diff_to_html(diff);
        assert!(html.starts_with("<div class=\"delta-review\">"));
        assert!(html.contains("<section class=\"delta-file-section\">"));
        assert!(html.contains("<details class=\"delta-file-details\" open>"));
        assert!(html.contains("<span class=\"delta-file-name\">a.txt</span>"));
        assert!(html.contains("class=\"delta-viewed-input\""));
        assert!(html.contains("<span>Viewed</span>"));
        assert!(html.contains("<div class=\"delta-wrap\"><table class=\"delta\">"));
        assert!(html.contains("<span class=\"delta-add-count\">+1</span>"));
        assert!(html.contains("<span class=\"delta-del-count\">-1</span>"));
        assert!(!html.contains("<script"));
        assert!(html.contains("<tr class=\"delta-hunk\">"));
        assert!(html.contains("<tr class=\"delta-del\">"));
        assert!(html.contains("<td class=\"delta-sign\">-</td>"));
        let text = visible_text(&html);
        assert!(text.contains("old &lt;tag&gt;"), "got: {text}");
        assert!(html.contains("&lt;tag&gt;"));
        assert!(html.contains("<tr class=\"delta-add\">"));
        assert!(html.contains("<td class=\"delta-sign\">+</td>"));
        assert!(text.contains("new &amp; line"), "got: {text}");
        assert!(html.contains("&amp;"));
        assert!(html.contains("<tr class=\"delta-ctx\">"));
        assert!(html.contains("</table></div>"));
    }

    #[test]
    fn paired_lines_highlight_changed_tokens_like_difftastic() {
        let diff = "--- a/workflow.yml\n+++ b/workflow.yml\n@@ -1 +1 @@\n-      uses: actions/checkout@v4\n+      uses: actions/checkout@v5\n";
        let html = diff_to_html(diff);
        assert!(html.contains("class=\"delta-novel delta-novel-del\">4</span>"));
        assert!(html.contains("class=\"delta-novel delta-novel-add\">5</span>"));
        let text = visible_text(&html);
        assert!(text.contains("uses: actions/checkout@v4"), "got: {text}");
        assert!(text.contains("uses: actions/checkout@v5"), "got: {text}");
    }

    #[test]
    fn multibyte_lines_highlight_without_panicking() {
        let diff = "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-caf\u{e9} noir\n+caf\u{e9} blanc\n";
        let html = diff_to_html(diff);
        assert!(html.contains("class=\"delta-novel delta-novel-del\""));
        assert!(html.contains("class=\"delta-novel delta-novel-add\""));
        let text = visible_text(&html);
        assert!(text.contains("caf\u{e9} noir"), "got: {text}");
        assert!(text.contains("caf\u{e9} blanc"), "got: {text}");
    }

    #[test]
    fn long_paired_lines_use_word_level_highlighting() {
        let old = format!("key: {}", "a".repeat(600));
        let new = format!("key: {}", "b".repeat(600));
        let diff = format!("--- a/a.yml\n+++ b/a.yml\n@@ -1 +1 @@\n-{old}\n+{new}\n");
        let html = diff_to_html(&diff);
        assert!(html.contains("class=\"delta-novel delta-novel-del\""));
        assert!(html.contains("class=\"delta-novel delta-novel-add\""));
    }

    #[test]
    fn rust_diff_gets_syntax_colours_and_line_numbers() {
        let diff = "diff --git a/src/main.rs b/src/main.rs\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,2 @@ fn main\n-fn old() {}\n+fn new() { let x = 1; }\n fn keep() {}\n";
        let html = diff_to_html(diff);
        assert!(html.contains("src/main.rs"));
        assert!(html.contains("<span style=\"color:#"));
        assert!(html.contains("<td class=\"delta-ln\">1</td>"));
        assert!(html.contains("<td class=\"delta-ln\">2</td>"));
    }

    fn visible_text(html: &str) -> String {
        let mut out = String::new();
        let mut in_tag = false;
        for character in html.chars() {
            match character {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => out.push(character),
                _ => {}
            }
        }
        out
    }

    #[test]
    fn hunk_content_lines_resembling_headers_stay_content() {
        let diff = "--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1,2 @@\n--- sql comment\n+++ added two pluses\n keep\n";
        let html = diff_to_html(diff);
        let text = visible_text(&html);
        assert!(html.contains("<tr class=\"delta-del\">"));
        assert!(text.contains("-- sql comment"), "got: {text}");
        assert!(html.contains("<tr class=\"delta-add\">"));
        assert!(text.contains("++ added two pluses"));
        assert!(html.contains("<tr class=\"delta-ctx\">"));
    }

    #[test]
    fn hunk_closes_after_counts_and_trailing_text_is_not_content() {
        let diff = "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\nnot part of the hunk\n@@ -10 +10 @@\n+second\n";
        let html = diff_to_html(diff);
        assert!(html.contains("not part of the hunk"));
        assert!(!html.contains("delta-add\"><td class=\"delta-ln\"></td><td class=\"delta-ln\">2</td><td class=\"delta-sign\">+</td><td class=\"delta-code\">not part"));
        assert!(html.contains("<td class=\"delta-ln\">10</td>"));
    }

    #[test]
    fn two_plain_files_each_get_a_header_and_crlf_is_stripped() {
        let diff = "--- a/one.txt\r\n+++ b/one.txt\r\n@@ -1 +1 @@\r\n-a\r\n+b\r\n--- a/two.txt\r\n+++ b/two.txt\r\n@@ -1 +1 @@\r\n-c\r\n+d\r\n";
        let html = diff_to_html(diff);
        assert_eq!(html.matches("<section class=\"delta-file-section\">").count(), 2);
        assert_eq!(html.matches("class=\"delta-viewed-input\"").count(), 2);
        assert_eq!(html.matches("<details class=\"delta-file-details\" open>").count(), 2);
        assert!(html.contains("<span class=\"delta-file-name\">one.txt</span>"));
        assert!(html.contains("<span class=\"delta-file-name\">two.txt</span>"));
        assert!(!html.contains('\r'));
    }

    #[test]
    fn rename_and_binary_metadata_render_with_a_header() {
        let diff = "diff --git a/old.md b/new.md\nsimilarity index 100%\nrename from old.md\nrename to new.md\n";
        let html = diff_to_html(diff);
        assert!(html.contains("<span class=\"delta-file-name\">new.md</span>"));
        assert!(html.contains("delta-meta"));
        assert!(html.contains("rename to new.md"));
    }

    #[test]
    fn script_tags_are_escaped() {
        let diff = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-<script>alert(1)</script>\n+<img src=x onerror=alert(1)>\n";
        let html = diff_to_html(diff);
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
        let text = visible_text(&html);
        assert!(text.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "got: {text}");
        assert!(text.contains("&lt;img src=x onerror=alert(1)&gt;"), "got: {text}");
    }
}
