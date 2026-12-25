// SPDX-License-Identifier: MPL-2.0

//! Markdown conversion with document-relative links rewritten into viewer URLs.

use comrak::nodes::NodeValue;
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
