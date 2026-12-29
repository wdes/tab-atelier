// SPDX-License-Identifier: MPL-2.0

//! Server-side document rendering shared by the kiosk and the headless daemon.
//!
//! Markdown and HTML documents become standalone HTML pages and Markdown can
//! be rendered to PDF; diffs become delta-style syntax-highlighted tables with
//! difftastic-like intra-line novel-token highlighting.
//! Documents are written by the operator's own agents and served behind the
//! servers' existing authentication, so raw HTML and external resources inside
//! them pass through on purpose.

mod diff;
mod html_diff;
mod markdown;
mod page;
mod pdf;

pub use diff::{diff_to_comment_html, diff_to_comment_html_with_language, diff_to_html};
pub use html_diff::{HtmlDiffError, html_diff_to_html, markdown_diff_to_html};
pub use markdown::{
    DocumentKind, diff_hunk_to_sanitized_html, document_kind, markdown_to_html, markdown_to_sanitized_html,
    markdown_to_sanitized_html_with_path, rewrite_html_urls, rewrite_markdown_for_pdf,
};
pub use page::{BackLink, Page, Toolbar, first_heading, inject_toolbar, prepare_html_document, render_markdown_page};
pub use pdf::{
    DocumentTimestamps, MAX_DOCUMENT_BYTES, RenderError, attachment_filename, markdown_to_pdf, maximal_document_bytes,
    pdf_filename,
};

/// Resolves sandbox-relative paths into viewer and raw-file URLs.
///
/// `path` is normalised (forward slashes, no `.`/`..`, relative to the
/// document root) and percent-decoded; implementations re-encode it for the
/// route they build.
pub trait LinkResolver {
    /// URL that renders the document at `path` in the viewer.
    fn view(&self, path: &str) -> String;

    /// URL that serves the raw bytes of `path`.
    fn raw(&self, path: &str) -> String;
}
