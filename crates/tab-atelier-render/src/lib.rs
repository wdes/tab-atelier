// SPDX-License-Identifier: MPL-2.0

//! Server-side document rendering shared by the kiosk and the headless daemon.
//!
//! Markdown and HTML documents become standalone HTML pages and PDF downloads.
//! Documents are written by the operator's own agents and served behind the
//! servers' existing authentication, so raw HTML and external resources inside
//! them pass through on purpose.

mod markdown;
mod page;
mod pdf;

pub use markdown::{DocumentKind, document_kind, markdown_to_html, rewrite_html_urls, rewrite_markdown_for_pdf};
pub use page::{
    BackLink, Page, Toolbar, first_heading, inject_toolbar, is_viewable, prepare_html_document, render_markdown_page,
};
pub use pdf::{
    MAX_DOCUMENT_BYTES, RenderError, attachment_filename, html_to_pdf, markdown_to_pdf, maximal_document_bytes,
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
