// SPDX-License-Identifier: MPL-2.0

//! The viewer page: standalone HTML for rendered Markdown, and the floating
//! download toolbar injected into HTML documents.

use comrak::nodes::NodeValue;
use comrak::{Arena, parse_document};

use crate::LinkResolver;

/// The two top-right actions on a rendered document.
#[derive(Debug, Clone)]
pub struct Toolbar {
    /// URL that downloads the original source file as an attachment.
    pub download_href: String,
    /// Accessible label for the disk action.
    pub download_title: String,
    /// The PDF action (href and accessible label) when the document kind can
    /// be rendered to PDF. HTML and diff documents show only the disk icon.
    pub pdf: Option<(String, String)>,
}

/// Optional link back to the list the document was opened from.
#[derive(Debug, Clone)]
pub struct BackLink {
    /// Destination URL.
    pub href: String,
    /// Visible label.
    pub label: String,
}

/// Everything needed to wrap rendered Markdown in a standalone page.
pub struct Page<'a> {
    /// Document title shown in the header and the browser tab.
    pub title: &'a str,
    /// The HTML fragment produced by [`crate::markdown_to_html`].
    pub body_html: &'a str,
    /// The two top-right actions.
    pub toolbar: &'a Toolbar,
    /// Optional link back.
    pub back: Option<&'a BackLink>,
    /// Diff reviews use the full page width instead of the prose column.
    pub full_width: bool,
}

const VIEWER_CSS: &str = r#"
:root {
  color-scheme: light dark;
  --bg: #f7f7f5; --fg: #1d1d1f; --muted: #5c5c63; --line: #d9d9de;
  --panel: #ffffff; --code-bg: #f0f0f3; --accent: #2f6fec; --tool-bg: rgba(255,255,255,.92);
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #16161a; --fg: #e8e8ec; --muted: #9a9aa5; --line: #2f2f38;
    --panel: #1d1d23; --code-bg: #26262e; --accent: #7aa7ff; --tool-bg: rgba(29,29,35,.92);
  }
}
* { box-sizing: border-box; }
html, body { margin: 0; padding: 0; background: var(--bg); color: var(--fg); }
body { font: 16px/1.6 -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif; }
.ta-topbar {
  display: flex; align-items: center; gap: 12px; padding: 10px 16px; min-height: 48px;
  border-bottom: 1px solid var(--line); background: var(--panel); padding-right: 112px;
}
.ta-topbar a.ta-back { color: var(--accent); text-decoration: none; white-space: nowrap; }
.ta-topbar a.ta-back:hover { text-decoration: underline; }
.ta-title { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.ta-doc {
  max-width: 960px; margin: 0 auto; padding: 28px 22px 64px;
}
.ta-doc.ta-doc-wide { max-width: none; padding: 20px 24px 64px; }
.ta-doc > :first-child { margin-top: 0; }
.ta-doc h1, .ta-doc h2, .ta-doc h3, .ta-doc h4 { line-height: 1.25; margin: 1.4em 0 .55em; }
.ta-doc h1 { font-size: 1.9em; border-bottom: 1px solid var(--line); padding-bottom: .25em; }
.ta-doc h2 { font-size: 1.45em; border-bottom: 1px solid var(--line); padding-bottom: .2em; }
.ta-doc h3 { font-size: 1.18em; }
.ta-doc p, .ta-doc ul, .ta-doc ol, .ta-doc table, .ta-doc pre, .ta-doc blockquote { margin: .8em 0; }
.ta-doc a { color: var(--accent); }
.ta-doc code { background: var(--code-bg); border-radius: 4px; padding: .12em .35em; font-size: .9em; }
.ta-doc pre { background: var(--code-bg); border-radius: 8px; padding: 12px 14px; overflow-x: auto; }
.ta-doc pre code { background: none; padding: 0; }
.ta-doc blockquote { border-left: 4px solid var(--line); margin-left: 0; padding: .2em 1em; color: var(--muted); }
.ta-doc table { border-collapse: collapse; display: block; overflow-x: auto; }
.ta-doc th, .ta-doc td { border: 1px solid var(--line); padding: 6px 10px; }
.ta-doc th { background: var(--code-bg); }
.ta-doc img { max-width: 100%; height: auto; }
.ta-doc .delta-wrap {
  background: #0d1117; color: #c9d1d9; border-radius: 8px; margin: .8em 0;
  overflow-x: auto;
}
.ta-doc table.delta {
  display: table; width: 100%; border-collapse: collapse;
  font: 13px/1.45 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
}
.ta-doc table.delta td { border: 0; padding: 0 8px; vertical-align: top; white-space: pre; }
.ta-doc table.delta td.delta-ln {
  width: 1%; min-width: 2.8em; text-align: right; color: #8b949e;
  user-select: none; -webkit-user-select: none;
}
.ta-doc table.delta td.delta-sign {
  width: 1%; padding: 0 4px; color: #8b949e; text-align: center;
  user-select: none; -webkit-user-select: none;
}
.ta-doc table.delta td.delta-code { width: 100%; }
.ta-doc table.delta tr.delta-add td { background: rgba(63, 185, 80, .18); }
.ta-doc table.delta tr.delta-del td { background: rgba(248, 81, 73, .18); }
.ta-doc table.delta tr.delta-ctx td { background: transparent; }
.ta-doc table.delta span.delta-novel { border-radius: 2px; box-shadow: inset 0 -1px 0 currentColor; }
.ta-doc table.delta span.delta-novel-add { background: rgba(46, 160, 67, .55); }
.ta-doc table.delta span.delta-novel-del { background: rgba(248, 81, 73, .55); }
.ta-doc .delta-review { display: flex; flex-direction: column; gap: 14px; }
.ta-doc .delta-file-section {
  position: relative; border: 1px solid #30363d; border-radius: 8px;
  background: #0d1117; color: #c9d1d9; overflow: hidden;
}
.ta-doc .delta-file-summary {
  display: flex; align-items: center; gap: 8px; cursor: pointer; list-style: none;
  padding: 8px 116px 8px 12px; background: #161b22; color: #58a6ff; font-weight: 600;
}
.ta-doc .delta-file-summary::-webkit-details-marker { display: none; }
.ta-doc .delta-chevron {
  width: 0; height: 0; flex: none; transition: transform .15s ease;
  border-top: 5px solid transparent; border-bottom: 5px solid transparent;
  border-left: 6px solid #8b949e;
}
.ta-doc .delta-file-details[open] .delta-chevron { transform: rotate(90deg); }
.ta-doc .delta-file-name { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.ta-doc .delta-stats {
  margin-left: auto; color: #8b949e; white-space: nowrap;
  font: 12px/1.4 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
}
.ta-doc .delta-add-count { color: #3fb950; }
.ta-doc .delta-del-count { color: #f85149; }
.ta-doc .delta-viewed {
  position: absolute; top: 8px; right: 12px; z-index: 1; display: flex;
  align-items: center; gap: 6px; color: #c9d1d9; cursor: pointer;
  font: 13px/1.4 -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  user-select: none; -webkit-user-select: none;
}
.ta-doc .delta-viewed input {
  width: 15px; height: 15px; margin: 0; cursor: pointer; accent-color: #2f6fec;
}
.ta-doc .delta-file-body .delta-wrap { margin: 0; border-radius: 0; }
.ta-doc .delta-file-section:has(.delta-viewed-input:checked) .delta-file-body { display: none; }
.ta-doc table.delta tr.delta-hunk td {
  background: #161b22; color: #79c0ff; padding: 4px 10px;
}
.ta-doc table.delta tr.delta-meta td {
  color: #8b949e; font-style: italic; padding: 2px 10px;
}
.ta-doc hr { border: 0; border-top: 1px solid var(--line); margin: 1.6em 0; }
.ta-doc .task-list-item { list-style: none; }
.ta-tools {
  position: fixed; top: 8px; right: 12px; z-index: 1000; display: flex; gap: 8px;
}
.ta-tool {
  display: inline-flex; align-items: center; justify-content: center; width: 36px; height: 36px;
  border-radius: 8px; border: 1px solid var(--line); background: var(--tool-bg); color: var(--fg);
  text-decoration: none; box-shadow: 0 1px 3px rgba(0,0,0,.12);
}
.ta-tool:hover { border-color: var(--accent); color: var(--accent); }
.ta-tool svg { width: 22px; height: 22px; fill: currentColor; display: block; }
@media print { .ta-tools, .ta-topbar a.ta-back { display: none; } .ta-topbar { padding-right: 16px; } }
"#;

pub(crate) fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn icon(path: &str) -> String {
    format!("<svg viewBox=\"0 0 24 24\" aria-hidden=\"true\" focusable=\"false\"><path d=\"{path}\"/></svg>")
}

fn toolbar_html(toolbar: &Toolbar) -> String {
    let save = icon(material_design_icons::CONTENT_SAVE);
    let save_href = escape_html(&toolbar.download_href);
    let save_title = escape_html(&toolbar.download_title);
    let mut out = format!(
        "<div class=\"ta-tools\">\
         <a class=\"ta-tool\" href=\"{save_href}\" title=\"{save_title}\" aria-label=\"{save_title}\" download>{save}</a>"
    );
    if let Some((href, title)) = &toolbar.pdf {
        let href = escape_html(href);
        let title = escape_html(title);
        let pdf = icon(material_design_icons::FILE_PDF_BOX);
        out.push_str(&format!(
            "<a class=\"ta-tool\" href=\"{href}\" title=\"{title}\" aria-label=\"{title}\" download>{pdf}</a>"
        ));
    }
    out.push_str("</div>");
    out
}

/// Wrap a rendered Markdown fragment in the standalone viewer page.
#[must_use]
pub fn render_markdown_page(page: &Page<'_>) -> String {
    let back = match page.back {
        Some(back) => format!(
            "<a class=\"ta-back\" href=\"{}\">&larr; {}</a>",
            escape_html(&back.href),
            escape_html(&back.label)
        ),
        None => String::new(),
    };
    let doc_class = if page.full_width {
        "ta-doc ta-doc-wide"
    } else {
        "ta-doc"
    };
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"referrer\" content=\"no-referrer\">\n\
         <title>{title}</title>\n<style>{css}</style>\n</head>\n<body>\n\
         <header class=\"ta-topbar\">{back}<span class=\"ta-title\">{title}</span></header>\n\
         {tools}\n<main class=\"{doc_class}\">{body}</main>\n</body>\n</html>\n",
        title = escape_html(page.title),
        css = VIEWER_CSS,
        tools = toolbar_html(page.toolbar),
        body = page.body_html,
    )
}

/// Inject the floating toolbar into an HTML document.
///
/// Inserts before the closing `</body>` (case-insensitive, last occurrence)
/// and appends when the document is a fragment without one. The document's
/// own markup, styles, scripts and external resources are left untouched.
#[must_use]
pub fn inject_toolbar(html: &str, toolbar: &Toolbar) -> String {
    let snippet = format!(
        "<style>{}</style>\n{}\n",
        ".ta-tools{position:fixed;top:8px;right:12px;z-index:1000;display:flex;gap:8px;}\
         .ta-tool{display:inline-flex;align-items:center;justify-content:center;width:36px;height:36px;\
         border-radius:8px;border:1px solid rgba(128,128,128,.45);background:rgba(255,255,255,.92);\
         color:#1d1d1f;text-decoration:none;box-shadow:0 1px 3px rgba(0,0,0,.12);}\
         .ta-tool:hover{border-color:#2f6fec;color:#2f6fec;}\
         .ta-tool svg{width:22px;height:22px;fill:currentColor;display:block;}\
         @media (prefers-color-scheme:dark){.ta-tool{background:rgba(29,29,35,.92);color:#e8e8ec;}}\
         @media print{.ta-tools{display:none;}}",
        toolbar_html(toolbar)
    );
    let lower = html.to_ascii_lowercase();
    if let Some(index) = lower.rfind("</body>") {
        let mut out = String::with_capacity(html.len() + snippet.len());
        out.push_str(&html[..index]);
        out.push_str(&snippet);
        out.push_str(&html[index..]);
        out
    } else {
        format!("{html}\n{snippet}")
    }
}

/// Prepare an HTML document for display: rewrite its relative URLs and inject
/// the download toolbar.
#[must_use]
pub fn prepare_html_document(html: &str, base_dir: &str, resolver: &dyn LinkResolver, toolbar: &Toolbar) -> String {
    let rewritten = crate::markdown::rewrite_html_urls(html, base_dir, resolver);
    inject_toolbar(&rewritten, toolbar)
}

/// The text of the first level-1 heading in a Markdown document, if any.
#[must_use]
pub fn first_heading(markdown: &str) -> Option<String> {
    let arena = Arena::new();
    let options = comrak::Options::default();
    let root = parse_document(&arena, markdown, &options);
    for node in root.descendants() {
        let data = node.data.borrow();
        if let NodeValue::Heading(heading) = &data.value
            && heading.level == 1
        {
            let mut text = String::new();
            for child in node.descendants() {
                let child_data = child.data.borrow();
                match &child_data.value {
                    NodeValue::Text(value) => text.push_str(value),
                    NodeValue::Code(code) => text.push_str(&code.literal),
                    _ => {}
                }
            }
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toolbar() -> Toolbar {
        Toolbar {
            download_href: "/raw?path=a.md&download=1".to_owned(),
            download_title: "Download source".to_owned(),
            pdf: Some(("/pdf?path=a.md".to_owned(), "Download PDF".to_owned())),
        }
    }

    #[test]
    fn markdown_page_contains_title_body_and_both_icons() {
        let tools = toolbar();
        let html = render_markdown_page(&Page {
            title: "Report <1>",
            body_html: "<h1>Report</h1>",
            toolbar: &tools,
            back: Some(&BackLink {
                href: "/kiosk".to_owned(),
                label: "Retour".to_owned(),
            }),
            full_width: false,
        });
        assert!(html.contains("<title>Report &lt;1&gt;</title>"));
        assert!(html.contains("<h1>Report</h1>"));
        assert!(html.contains("href=\"/raw?path=a.md&amp;download=1\""));
        assert!(html.contains("href=\"/pdf?path=a.md\""));
        // Material Design icon path data, not an external font or CDN request.
        assert!(html.contains("<svg viewBox=\"0 0 24 24\""));
        assert!(!html.contains("http://"));
    }

    #[test]
    fn toolbar_omits_the_pdf_icon_when_there_is_no_pdf_action() {
        let tools = Toolbar {
            download_href: "/raw?path=a.html&download=1".to_owned(),
            download_title: "Download source".to_owned(),
            pdf: None,
        };
        let html = render_markdown_page(&Page {
            title: "Page",
            body_html: "<h1>Page</h1>",
            toolbar: &tools,
            back: None,
            full_width: false,
        });
        assert!(html.contains("ta-tools"));
        assert!(html.contains("Download source"));
        assert!(!html.contains("Download PDF"));
    }

    #[test]
    fn toolbar_is_injected_before_body_close() {
        let html = "<html><head><style>body{color:red}</style></head><body><h1>x</h1></body></html>";
        let out = inject_toolbar(html, &toolbar());
        assert!(out.contains("<h1>x</h1>"));
        assert!(out.contains("color:red"));
        assert!(
            out.find("ta-tools")
                .is_some_and(|tools| tools < out.rfind("</body>").unwrap())
        );
    }

    #[test]
    fn toolbar_is_appended_to_a_fragment() {
        let out = inject_toolbar("<h1>fragment</h1>", &toolbar());
        assert!(out.starts_with("<h1>fragment</h1>"));
        assert!(out.contains("ta-tools"));
    }

    #[test]
    fn first_heading_reads_the_first_h1() {
        assert_eq!(
            first_heading("# Bonjour\n\n## Sous-titre\n"),
            Some("Bonjour".to_owned())
        );
        assert_eq!(first_heading("no heading\n"), None);
    }

    #[test]
    fn wide_pages_use_the_full_width_and_diff_review_has_viewed_collapse() {
        let tools = toolbar();
        let html = render_markdown_page(&Page {
            title: "Diff",
            body_html: "<div class=\"delta-review\"></div>",
            toolbar: &tools,
            back: None,
            full_width: true,
        });
        assert!(html.contains("<main class=\"ta-doc ta-doc-wide\">"));
        assert!(html.contains(".ta-doc.ta-doc-wide { max-width: none;"));
        assert!(html.contains(":has(.delta-viewed-input:checked) .delta-file-body { display: none; }"));
    }
}
