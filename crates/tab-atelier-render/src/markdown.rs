// SPDX-License-Identifier: MPL-2.0

//! Markdown conversion with document-relative links rewritten into viewer URLs.

use comrak::nodes::{AstNode, NodeHtmlBlock, NodeValue};
use comrak::{Arena, Options, format_commonmark, format_html_with_plugins, parse_document};
use lol_html::{RewriteStrSettings, element, rewrite_str};
use percent_encoding::percent_decode_str;

use crate::LinkResolver;

/// What kind of document a path names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentKind {
    /// Markdown source, converted to HTML for display.
    Markdown,
    /// HTML source, displayed as HTML.
    Html,
    /// Unified diff or patch, rendered delta-style with syntax colours, line
    /// numbers and intra-line novel-token highlighting.
    Diff,
    /// Anything else: served as raw bytes.
    Other,
}

/// Classify a path by its extension (case-insensitive).
#[must_use]
pub fn document_kind(path: &str) -> DocumentKind {
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("md" | "markdown") => DocumentKind::Markdown,
        Some("html" | "htm") => DocumentKind::Html,
        Some("diff" | "patch") => DocumentKind::Diff,
        _ => DocumentKind::Other,
    }
}

fn options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.footnotes = true;
    // Documents are trusted operator/agent output: raw HTML and external
    // resources inside Markdown pass through.
    options.render.r#unsafe = true;
    options.render.escape = false;
    options
}

/// Render Markdown to an HTML fragment, rewriting relative links and images
/// through `resolver`.
///
/// `base_dir` is the document's directory relative to the sandbox root (empty
/// for a document at the root). Destinations that leave the root or are not
/// relative files are left untouched.
#[must_use]
pub fn markdown_to_html(markdown: &str, base_dir: &str, resolver: &dyn LinkResolver) -> String {
    let arena = Arena::new();
    let options = options();
    let root = parse_document(&arena, markdown, &options);
    transform_markdown_ast(root, None);
    for node in root.descendants() {
        let mut data = node.data.borrow_mut();
        match &mut data.value {
            NodeValue::Link(link) | NodeValue::Image(link) => {
                if let Some(rewritten) = rewrite_destination(&link.url, base_dir, resolver) {
                    link.url = rewritten;
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    format_html_with_plugins(root, &options, &mut out, &comrak::options::Plugins::default())
        .expect("formatting into a String cannot fail");
    out
}

/// Render Markdown authored by a third party to a sanitized HTML fragment.
///
/// HTML comments and raw markup are parsed as HTML (not shown as literal
/// text), while scripts, event handlers, styles and unsafe URLs are removed.
#[must_use]
pub fn markdown_to_sanitized_html(markdown: &str) -> String {
    markdown_to_sanitized_html_with_path(markdown, None)
}

/// Render a third-party Markdown comment, inheriting the reviewed file's
/// syntax when diff or suggestion fences do not name a language.
#[must_use]
pub fn markdown_to_sanitized_html_with_path(markdown: &str, path_hint: Option<&str>) -> String {
    let arena = Arena::new();
    let options = options();
    let root = parse_document(&arena, markdown, &options);
    transform_markdown_ast(root, path_hint);
    let mut out = String::new();
    format_html_with_plugins(root, &options, &mut out, &comrak::options::Plugins::default())
        .expect("formatting into a String cannot fail");
    sanitize_comment_html(&out)
}

fn transform_markdown_ast<'a>(root: &'a AstNode<'a>, path_hint: Option<&str>) {
    for node in root.descendants() {
        let diff_html = {
            let data = node.data.borrow();
            match &data.value {
                NodeValue::CodeBlock(code) => comment_diff_html(&code.info, &code.literal, path_hint),
                _ => None,
            }
        };
        if let Some(html) = diff_html {
            node.data.borrow_mut().value = NodeValue::HtmlBlock(NodeHtmlBlock::new(html));
            continue;
        }
        let expanded = {
            let data = node.data.borrow();
            match &data.value {
                NodeValue::Text(text) if text.contains(':') => Some(emoji_expander::expand(text)),
                NodeValue::HtmlInline(html) if html.contains(':') => Some(expand_html_emoji(html)),
                NodeValue::HtmlBlock(block) if block.literal.contains(':') => Some(expand_html_emoji(&block.literal)),
                _ => None,
            }
        };
        if let Some(text) = expanded {
            let mut data = node.data.borrow_mut();
            match &mut data.value {
                NodeValue::Text(current) => *current = text.into(),
                NodeValue::HtmlInline(current) => *current = text,
                NodeValue::HtmlBlock(block) => block.literal = text,
                _ => {}
            }
        }
    }
}

/// Expand `:shortcodes:` in HTML text segments without touching tags or attributes.
fn expand_html_emoji(html: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Text,
        Tag,
        Quoted(char),
    }
    let mut state = State::Text;
    let mut text = String::new();
    let mut output = String::with_capacity(html.len());
    for ch in html.chars() {
        match state {
            State::Text => {
                if ch == '<' {
                    if !text.is_empty() {
                        output.push_str(&emoji_expander::expand(&text));
                        text.clear();
                    }
                    output.push(ch);
                    state = State::Tag;
                } else {
                    text.push(ch);
                }
            }
            State::Tag => {
                output.push(ch);
                match ch {
                    '"' | '\'' => state = State::Quoted(ch),
                    '>' => state = State::Text,
                    _ => {}
                }
            }
            State::Quoted(quote) => {
                output.push(ch);
                if ch == quote {
                    state = State::Tag;
                }
            }
        }
    }
    if !text.is_empty() {
        output.push_str(&emoji_expander::expand(&text));
    }
    output
}

fn comment_diff_html(info: &str, literal: &str, path_hint: Option<&str>) -> Option<String> {
    let mut tokens = info.split_whitespace();
    let first = tokens.next().unwrap_or_default();
    let (kind_token, inline_hint) = first.split_once(':').unwrap_or((first, ""));
    let language = kind_token.to_ascii_lowercase();
    if !matches!(language.as_str(), "diff" | "patch" | "suggestion") {
        return None;
    }
    let inline_hint = inline_hint.trim();
    let hint = tokens
        .find(|token| !token.is_empty())
        .or_else(|| {
            (!inline_hint.is_empty() && inline_hint.chars().all(|character| character.is_ascii_alphabetic()))
                .then_some(inline_hint)
        })
        .map(str::to_ascii_lowercase);
    let normalized = normalize_comment_diff(&language, literal)?;
    let path_extension = path_hint.and_then(path_extension);
    let language_hint = hint
        .as_deref()
        .or(path_extension.as_deref())
        .or_else(|| guess_diff_language(&normalized));
    let rendered = crate::diff::diff_to_comment_html_with_language(&normalized, language_hint);
    if rendered.trim().is_empty() {
        return None;
    }
    Some(format!("<div class=\"comment-diff\">{rendered}</div>"))
}

fn path_extension(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    let (_, extension) = name.rsplit_once('.')?;
    let extension = extension.to_ascii_lowercase();
    (!extension.is_empty()).then_some(extension)
}

/// Render a provider review-thread diff hunk to sanitized, highlighted HTML.
#[must_use]
pub fn diff_hunk_to_sanitized_html(hunk: &str, path_hint: Option<&str>) -> String {
    comment_diff_html("diff", hunk, path_hint)
        .map(|html| sanitize_comment_html(&html))
        .unwrap_or_default()
}

fn guess_diff_language(diff: &str) -> Option<&'static str> {
    let lower = diff.to_ascii_lowercase();
    if lower.contains("<?php") || (lower.contains('$') && (lower.contains("->") || lower.contains("function "))) {
        Some("php")
    } else if lower.contains("fn ") && lower.contains("let ") {
        Some("rs")
    } else if lower.contains("def ") && lower.contains(':') {
        Some("py")
    } else if lower.contains("const ") || lower.contains("function ") || lower.contains("=>") {
        Some("js")
    } else if lower.contains("select ") || lower.contains("insert into ") || lower.contains("update ") {
        Some("sql")
    } else {
        None
    }
}

fn normalize_comment_diff(language: &str, literal: &str) -> Option<String> {
    let lines = literal.lines().collect::<Vec<_>>();
    let has_hunk = lines.iter().any(|line| line.starts_with("@@"));
    let has_header = lines
        .iter()
        .any(|line| line.starts_with("diff --git ") || line.starts_with("--- "));
    let has_markers = lines
        .iter()
        .any(|line| line.starts_with('+') || line.starts_with('-') || line.starts_with(' '));
    if language == "suggestion" && !has_hunk && !has_header && !has_markers {
        let mut out = format!("--- a/suggestion\n+++ b/suggestion\n@@ -0,0 +1,{} @@\n", lines.len());
        for line in lines {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
        return Some(out);
    }
    if has_hunk || has_header {
        return Some(literal.to_owned());
    }
    if !has_markers {
        return None;
    }
    let old_count = lines.iter().filter(|line| !line.starts_with('+')).count();
    let new_count = lines.iter().filter(|line| !line.starts_with('-')).count();
    let mut out = if old_count == 0 {
        format!("@@ -0,0 +1,{new_count} @@\n")
    } else {
        format!("@@ -1,{old_count} +1,{new_count} @@\n")
    };
    for line in lines {
        if line.starts_with(['+', '-', ' ']) {
            out.push_str(line);
        } else {
            out.push(' ');
            out.push_str(line);
        }
        out.push('\n');
    }
    Some(out)
}

fn sanitize_comment_html(html: &str) -> String {
    let settings = RewriteStrSettings::new().append_element_content_handler(element!("*", |element| {
        let tag = element.tag_name().to_ascii_lowercase();
        if !is_allowed_comment_tag(&tag) {
            if is_dangerous_tag(&tag) {
                element.remove();
            } else {
                element.remove_and_keep_content();
            }
            return Ok(());
        }
        let attributes = element
            .attributes()
            .iter()
            .map(|attribute| (attribute.name(), attribute.value()))
            .collect::<Vec<_>>();
        for (name, _) in &attributes {
            element.remove_attribute(name);
        }
        for (name, value) in attributes {
            if let Some(clean) = sanitized_attribute(&tag, &name, &value) {
                let _ = element.set_attribute(&name, &clean);
                if tag == "a" && name == "href" {
                    let _ = element.set_attribute("target", "_blank");
                    let _ = element.set_attribute("rel", "noopener noreferrer");
                }
            }
        }
        if tag == "input" {
            let _ = element.set_attribute("disabled", "");
        }
        Ok(())
    }));
    rewrite_str(html, settings).unwrap_or_else(|_| html.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))
}

fn is_allowed_comment_tag(tag: &str) -> bool {
    matches!(
        tag,
        "a" | "p"
            | "br"
            | "hr"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "ul"
            | "ol"
            | "li"
            | "blockquote"
            | "pre"
            | "code"
            | "em"
            | "strong"
            | "del"
            | "s"
            | "sub"
            | "sup"
            | "kbd"
            | "span"
            | "div"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "th"
            | "td"
            | "img"
            | "input"
            | "details"
            | "summary"
    )
}

fn is_dangerous_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "iframe"
            | "object"
            | "embed"
            | "template"
            | "noscript"
            | "svg"
            | "math"
            | "form"
            | "textarea"
            | "select"
            | "option"
            | "button"
            | "link"
            | "meta"
            | "base"
            | "title"
            | "audio"
            | "video"
            | "source"
    )
}

fn sanitized_attribute(tag: &str, name: &str, value: &str) -> Option<String> {
    match (tag, name) {
        ("a", "href") => safe_url(value, false),
        ("img", "src") => safe_url(value, true),
        ("a" | "img", "alt" | "title") => Some(value.to_owned()),
        ("div" | "table" | "tr" | "td" | "span" | "pre" | "code" | "ul" | "li", "class")
            if value.split_whitespace().all(|token| {
                matches!(token, "comment-diff" | "delta" | "delta-wrap" | "task-list-item")
                    || token.starts_with("delta-")
                    || (tag == "code" && token.starts_with("language-"))
            }) =>
        {
            Some(value.to_owned())
        }
        ("span", "style") if safe_diff_span_style(value) => Some(value.to_owned()),
        ("img", "width" | "height") => value
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
            .ok()
            .map(|number| number.to_string()),
        ("code", "class") if value.starts_with("language-") => value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '+'))
            .then(|| value.to_owned()),
        ("input", "type") if value.eq_ignore_ascii_case("checkbox") => Some("checkbox".to_owned()),
        ("input", "checked" | "disabled") => Some(String::new()),
        ("th" | "td", "colspan" | "rowspan") => value
            .parse::<u32>()
            .ok()
            .filter(|number| *number > 0 && *number <= 100)
            .map(|number| number.to_string()),
        ("details", "open") => Some(String::new()),
        _ => None,
    }
}

fn safe_diff_span_style(style: &str) -> bool {
    style.split(';').all(|declaration| {
        let declaration = declaration.trim();
        if declaration.is_empty() {
            return true;
        }
        let Some((name, value)) = declaration.split_once(':') else {
            return false;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_ascii_lowercase();
        match name.as_str() {
            "color" => {
                value.len() == 7
                    && value.starts_with('#')
                    && value[1..].chars().all(|character| character.is_ascii_hexdigit())
            }
            "font-weight" => matches!(value.as_str(), "normal" | "bold" | "600"),
            "font-style" => matches!(value.as_str(), "normal" | "italic"),
            "text-decoration" => matches!(value.as_str(), "underline"),
            _ => false,
        }
    })
}

fn safe_url(raw: &str, allow_image_data: bool) -> Option<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with('#')
    {
        return Some(trimmed.to_owned());
    }
    if allow_image_data
        && (lower.starts_with("data:image/png;")
            || lower.starts_with("data:image/jpeg;")
            || lower.starts_with("data:image/gif;")
            || lower.starts_with("data:image/webp;"))
    {
        return Some(trimmed.to_owned());
    }
    None
}

/// Rewrite relative link and image destinations into root-relative paths, for
/// PDF engines whose image root is the sandbox root.
///
/// Returns the original string when nothing changed, so Markdown without
/// relative references is handed to the PDF renderer byte for byte.
#[must_use]
pub fn rewrite_markdown_for_pdf(markdown: &str, base_dir: &str) -> String {
    let arena = Arena::new();
    let options = options();
    let root = parse_document(&arena, markdown, &options);
    let mut changed = false;
    for node in root.descendants() {
        let mut data = node.data.borrow_mut();
        match &mut data.value {
            NodeValue::Link(link) | NodeValue::Image(link) => {
                if let Some((path, fragment)) = resolve_relative(base_dir, &link.url) {
                    let rewritten = format!("{path}{fragment}");
                    if rewritten != link.url {
                        link.url = rewritten;
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }
    if !changed {
        return markdown.to_owned();
    }
    let mut out = String::new();
    format_commonmark(root, &options, &mut out).expect("formatting into a String cannot fail");
    out
}

fn rewrite_destination(destination: &str, base_dir: &str, resolver: &dyn LinkResolver) -> Option<String> {
    let (path, fragment) = resolve_relative(base_dir, destination)?;
    let url = match document_kind(&path) {
        DocumentKind::Markdown | DocumentKind::Html | DocumentKind::Diff => resolver.view(&path),
        DocumentKind::Other => resolver.raw(&path),
    };
    Some(format!("{url}{fragment}"))
}

/// Resolve a document-relative destination against `base_dir` inside the
/// sandbox root.
///
/// Returns the percent-decoded root-relative path and the `#fragment` suffix
/// (empty when there is none). Absolute URLs, protocol-relative URLs, in-page
/// anchors and destinations that escape the root return `None`.
pub(crate) fn resolve_relative(base_dir: &str, destination: &str) -> Option<(String, String)> {
    let destination = destination.trim();
    if destination.is_empty() || destination.starts_with('#') || destination.starts_with("//") {
        return None;
    }
    let (before_fragment, fragment) = match destination.find('#') {
        Some(index) => (&destination[..index], &destination[index..]),
        None => (destination, ""),
    };
    let path_part = before_fragment.split('?').next().unwrap_or(before_fragment);
    if path_part.is_empty() {
        return None;
    }
    let scheme_like = path_part
        .chars()
        .take_while(|c| *c != '/' && *c != '\\')
        .any(|c| c == ':');
    if scheme_like {
        return None;
    }
    let decoded = percent_decode_str(path_part).decode_utf8().ok()?.replace('\\', "/");
    let absolute_from_root = decoded.starts_with('/');
    let mut segments: Vec<String> = if absolute_from_root {
        Vec::new()
    } else {
        base_dir
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    };
    for segment in decoded.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other.to_owned()),
        }
    }
    if segments.is_empty() {
        return None;
    }
    Some((segments.join("/"), fragment.to_owned()))
}

/// Rewrite relative URL attributes in an HTML document into viewer/raw URLs.
///
/// Covers `href`, `src`, `poster`, `action`, `data` and the candidates of
/// `srcset`; absolute URLs, anchors and `data:` URIs pass through. The
/// document's markup and inline styles are otherwise untouched.
#[must_use]
pub fn rewrite_html_urls(html: &str, base_dir: &str, resolver: &dyn LinkResolver) -> String {
    let settings = RewriteStrSettings::new().append_element_content_handler(element!("*", |element| {
        for attribute in ["href", "src", "poster", "action", "data"] {
            if let Some(value) = element.get_attribute(attribute)
                && let Some(rewritten) = rewrite_destination(&value, base_dir, resolver)
            {
                let _ = element.set_attribute(attribute, &rewritten);
            }
        }
        if let Some(srcset) = element.get_attribute("srcset") {
            let candidates: Vec<String> = srcset
                .split(',')
                .map(|candidate| {
                    let trimmed = candidate.trim();
                    let mut parts = trimmed.split_whitespace();
                    let Some(url) = parts.next() else {
                        return trimmed.to_owned();
                    };
                    let descriptor: Vec<&str> = parts.collect();
                    match rewrite_destination(url, base_dir, resolver) {
                        Some(rewritten) if descriptor.is_empty() => rewritten,
                        Some(rewritten) => {
                            format!("{rewritten} {}", descriptor.join(" "))
                        }
                        None => trimmed.to_owned(),
                    }
                })
                .collect();
            let _ = element.set_attribute("srcset", &candidates.join(", "));
        }
        Ok(())
    }));
    rewrite_str(html, settings).unwrap_or_else(|_| html.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Resolver;

    impl LinkResolver for Resolver {
        fn view(&self, path: &str) -> String {
            format!("/view?path={path}")
        }

        fn raw(&self, path: &str) -> String {
            format!("/raw?path={path}")
        }
    }

    #[test]
    fn classifies_documents_by_extension() {
        assert_eq!(document_kind("outbox/a.md"), DocumentKind::Markdown);
        assert_eq!(document_kind("outbox/a.MARKDOWN"), DocumentKind::Markdown);
        assert_eq!(document_kind("outbox/a.html"), DocumentKind::Html);
        assert_eq!(document_kind("outbox/a.htm"), DocumentKind::Html);
        assert_eq!(document_kind("outbox/a.diff"), DocumentKind::Diff);
        assert_eq!(document_kind("outbox/a.PATCH"), DocumentKind::Diff);
        assert_eq!(document_kind("outbox/a.png"), DocumentKind::Other);
        assert_eq!(document_kind("outbox/README"), DocumentKind::Other);
    }

    #[test]
    fn relative_links_resolve_inside_the_root() {
        assert_eq!(
            resolve_relative("outbox/reports", "chart.png"),
            Some(("outbox/reports/chart.png".to_owned(), String::new()))
        );
        assert_eq!(
            resolve_relative("outbox/reports", "../shared/report.md#top"),
            Some(("outbox/shared/report.md".to_owned(), "#top".to_owned()))
        );
        assert_eq!(
            resolve_relative("outbox", "/root.html"),
            Some(("root.html".to_owned(), String::new()))
        );
        assert_eq!(
            resolve_relative("outbox", "my%20file.md"),
            Some(("outbox/my file.md".to_owned(), String::new()))
        );
    }

    #[test]
    fn absolute_and_escaping_links_are_left_alone() {
        assert_eq!(resolve_relative("outbox", "https://example.com/a.md"), None);
        assert_eq!(resolve_relative("outbox", "mailto:a@example.com"), None);
        assert_eq!(resolve_relative("outbox", "//cdn.example.com/a.png"), None);
        assert_eq!(resolve_relative("", "../outside.md"), None);
        assert_eq!(resolve_relative("outbox", "#anchor"), None);
    }

    #[test]
    fn markdown_links_and_images_are_rewritten() {
        let html = markdown_to_html(
            "[doc](other.md) [img](pic.png) [web](https://example.com/x)",
            "outbox/reports",
            &Resolver,
        );
        assert!(html.contains("href=\"/view?path=outbox/reports/other.md\""));
        assert!(html.contains("href=\"/raw?path=outbox/reports/pic.png\""));
        assert!(html.contains("href=\"https://example.com/x\""));
    }

    #[test]
    fn raw_html_and_external_resources_pass_through() {
        let html = markdown_to_html(
            "<img src=\"https://example.com/a.png\">\n\n# Title\n",
            "outbox",
            &Resolver,
        );
        assert!(html.contains("<img src=\"https://example.com/a.png\">"));
        assert!(html.contains("<h1>Title</h1>"));
    }

    #[test]
    fn gfm_tables_and_task_lists_render() {
        let html = markdown_to_html("| a | b |\n|---|---|\n| 1 | 2 |\n\n- [x] done\n", "", &Resolver);
        assert!(html.contains("<table>"));
        assert!(html.contains("type=\"checkbox\""));
    }

    #[test]
    fn sanitized_markdown_hides_comments_and_removes_active_content() {
        let html = markdown_to_sanitized_html(
            "<!-- hidden -->\n\n**bold** <script>alert(1)</script> [bad](javascript:alert(1)) [ok](https://example.com)\n\n- [x] done\n",
        );
        assert!(!html.contains("&lt;!--"));
        assert!(!html.contains("<script"));
        assert!(!html.contains("javascript:"));
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("href=\"https://example.com\""));
        assert!(html.contains("target=\"_blank\""));
        assert!(html.contains("type=\"checkbox\""));
    }

    #[test]
    fn sanitized_markdown_renders_diff_fences_and_named_emojis() {
        let html = markdown_to_sanitized_html(
            ":white_check_mark: done :rocket: launch\n\n```diff\n@@ -1 +1 @@\n-old\n+new <tag>\n```\n\n```suggestion\nlet value = 1;\n```\n\n```patch\n--- a/file\n+++ b/file\n+added\n```\n",
        );
        assert!(html.contains("\u{2705}"));
        assert!(html.contains("\u{1F680}"), "rocket shortcode was not expanded: {html}");
        for sample in [
            "**:rocket:**",
            "- :rocket:",
            "# :rocket:",
            "> :rocket:",
            "| :rocket: |\n| --- |",
        ] {
            let rendered = markdown_to_sanitized_html(sample);
            assert!(
                rendered.contains("\u{1F680}"),
                "rocket shortcode in `{sample}` was not expanded: {rendered}"
            );
        }
        let html_emoji = markdown_to_sanitized_html(
            "<details><summary>:rocket: Release</summary><p title=\":rocket: attr\">:rocket: text</p></details>\n",
        );
        assert!(html_emoji.contains("\u{1F680} Release"), "{html_emoji}");
        assert!(html_emoji.contains("\u{1F680} text"), "{html_emoji}");
        assert_eq!(
            expand_html_emoji(r#"<p title=":rocket: attr">:rocket: text</p>"#),
            "<p title=\":rocket: attr\">\u{1F680} text</p>"
        );
        assert!(html.contains("class=\"comment-diff\""));
        assert!(html.contains("class=\"delta\""));
        assert!(html.contains("class=\"delta-hunk\""));
        assert!(html.contains("class=\"delta-del\""));
        assert!(html.contains("class=\"delta-add\""));
        assert!(html.contains("new &lt;tag&gt;"));
        assert!(html.contains("let value = 1;"));
        assert!(html.contains("class=\"delta-meta\""));
        assert!(html.contains("style=\"color:#"));
    }

    #[test]
    fn comment_diff_uses_php_syntax_highlighting() {
        let html = markdown_to_sanitized_html(
            "```diff\n--- a/file.php\n+++ b/file.php\n@@ -1,2 +1,2 @@\n-<?php $value = 1;\n+<?php $value = 2;\n echo $value;\n```\n",
        );
        assert!(html.contains("class=\"delta-add\""));
        assert!(html.contains("class=\"delta-del\""));
        assert!(html.contains("delta-novel-add"));
        let colors = html
            .split("color:#")
            .skip(1)
            .filter_map(|part| part.get(..6))
            .collect::<std::collections::BTreeSet<_>>();
        assert!(colors.len() >= 2, "expected multiple syntax colours, got {colors:?}");
    }

    #[test]
    fn review_diff_hunk_uses_file_path_syntax_highlighting() {
        let html = diff_hunk_to_sanitized_html(
            "@@ -1,2 +1,2 @@\n-const value = 1;\n+const value = 2;\n",
            Some("src/app.js"),
        );
        assert!(html.contains("class=\"comment-diff\""));
        assert!(html.contains("class=\"delta-add\""));
        assert!(html.contains("class=\"delta-del\""));
        let colors = html
            .split("color:#")
            .skip(1)
            .filter_map(|part| part.get(..6))
            .collect::<std::collections::BTreeSet<_>>();
        assert!(colors.len() >= 2, "expected JS syntax colours, got {colors:?}");
    }

    #[test]
    fn comment_suggestion_inherits_file_path_language() {
        let html = markdown_to_sanitized_html_with_path(
            "```suggestion\n$value = 1;\n$other = $value;\n```\n",
            Some("src/Example.php"),
        );
        assert!(html.contains("class=\"comment-diff\""));
        assert!(html.contains("class=\"delta-add\""));
        let colors = html
            .split("color:#")
            .skip(1)
            .filter_map(|part| part.get(..6))
            .collect::<std::collections::BTreeSet<_>>();
        assert!(colors.len() >= 2, "expected PHP syntax colours, got {colors:?}");
    }

    #[test]
    fn comment_diff_accepts_language_hint_and_gitlab_suggestion_marker() {
        let hinted = markdown_to_sanitized_html("```diff php\n-<?php echo 1;\n+<?php echo 2;\n```\n");
        assert!(hinted.contains("class=\"comment-diff\""));
        assert!(hinted.contains("style=\"color:#"));
        let suggestion = markdown_to_sanitized_html("```suggestion:-0+0\n$x = 1;\n```\n");
        assert!(suggestion.contains("class=\"comment-diff\""));
        assert!(suggestion.contains("class=\"delta-add\""));
    }

    #[test]
    fn html_document_relative_urls_are_rewritten() {
        let html = "<html><body><img src=\"chart.png\" width=\"10\"><a href=\"https://example.com\">x</a><img srcset=\"a.png 1x, b.png 2x\"></body></html>";
        let out = rewrite_html_urls(html, "outbox/reports", &Resolver);
        assert!(out.contains("src=\"/raw?path=outbox/reports/chart.png\""));
        assert!(out.contains("href=\"https://example.com\""));
        assert!(out.contains("srcset=\"/raw?path=outbox/reports/a.png 1x, /raw?path=outbox/reports/b.png 2x\""));
    }

    #[test]
    fn pdf_rewrite_only_changes_relative_paths() {
        let source = "![img](pic.png)\n\n[web](https://example.com)\n";
        let rewritten = rewrite_markdown_for_pdf(source, "outbox/reports");
        assert!(rewritten.contains("outbox/reports/pic.png"));
        assert!(rewritten.contains("https://example.com"));
        let plain = "![img](https://example.com/pic.png)\n";
        assert_eq!(rewrite_markdown_for_pdf(plain, "outbox"), plain);
    }
}
