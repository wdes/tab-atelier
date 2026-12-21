// SPDX-License-Identifier: MPL-2.0

//! PDF rendering for both document kinds: Markdown through `markdown2pdf`,
//! HTML by converting it to Markdown with `htmd` and using the same pipeline.

use std::fmt;
use std::path::Path;

use lol_html::{RewriteStrSettings, element, rewrite_str};

use crate::markdown::resolve_relative;

/// Largest document (in bytes) the servers hand to a renderer.
pub const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;

/// Why a PDF could not be produced.
#[derive(Debug)]
pub enum RenderError {
    /// The document exceeds [`MAX_DOCUMENT_BYTES`].
    TooLarge {
        /// Size of the document in bytes.
        bytes: usize,
        /// Configured limit.
        limit: usize,
    },
    /// The PDF engine refused the document.
    Pdf(String),
    /// Reading a local resource failed.
    Resource(String),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { bytes, limit } => {
                write!(f, "document is {bytes} bytes, over the {limit} byte limit")
            }
            Self::Pdf(message) => write!(f, "PDF rendering failed: {message}"),
            Self::Resource(message) => write!(f, "resource error: {message}"),
        }
    }
}

impl std::error::Error for RenderError {}

/// The attachment filename for a document.
///
/// Strips directory components and characters that would break or inject into
/// a `Content-Disposition` header.
#[must_use]
pub fn attachment_filename(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let clean = clean.trim().trim_matches('.').trim();
    if clean.is_empty() {
        "document".to_owned()
    } else {
        clean.to_owned()
    }
}

/// The attachment filename for a document rendered to PDF.
#[must_use]
pub fn pdf_filename(path: &str) -> String {
    let name = attachment_filename(path);
    let stem = name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem);
    let clean = stem.trim().trim_matches('.').trim();
    if clean.is_empty() {
        "document.pdf".to_owned()
    } else {
        format!("{clean}.pdf")
    }
}

/// The size limit for rendered documents.
#[must_use]
pub const fn maximal_document_bytes() -> usize {
    MAX_DOCUMENT_BYTES
}

fn check_size(len: usize) -> Result<(), RenderError> {
    if len > MAX_DOCUMENT_BYTES {
        Err(RenderError::TooLarge {
            bytes: len,
            limit: MAX_DOCUMENT_BYTES,
        })
    } else {
        Ok(())
    }
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Render Markdown to PDF bytes.
///
/// `image_root` is the sandbox root: relative image paths resolve inside it
/// and paths escaping it are refused. Remote images (`http`/`https`) are
/// fetched and embedded, matching the viewer's allowance of external
/// resources.
pub fn markdown_to_pdf(markdown: &str, image_root: &Path) -> Result<Vec<u8>, RenderError> {
    check_size(markdown.len())?;
    let overrides = format!(
        "[security]\nimage_root = {}\nallow_absolute_image_paths = false\nallow_remote_images = true\n",
        toml_string(&image_root.to_string_lossy()),
    );
    let style = markdown2pdf::config::load_config_strict_with_overrides(
        markdown2pdf::config::ConfigSource::Theme("github"),
        None,
        Some(&overrides),
    )
    .map_err(|error| RenderError::Pdf(error.to_string()))?;
    markdown2pdf::parse_into_bytes_with_style(markdown.to_owned(), style, None)
        .map_err(|error| RenderError::Pdf(error.to_string()))
}

/// Render an HTML document to PDF bytes.
///
/// HTML is converted to Markdown with `htmd` and rendered through the same
/// `markdown2pdf` pipeline as Markdown documents: relative asset paths resolve
/// inside `root`, remote images are fetched by markdown2pdf, and the source
/// HTML's CSS/layout is not preserved.
pub fn html_to_pdf(html: &str, base_dir: &str, root: &Path) -> Result<Vec<u8>, RenderError> {
    check_size(html.len())?;
    let root = root
        .canonicalize()
        .map_err(|error| RenderError::Resource(error.to_string()))?;
    let prepared = prepare_html_for_markdown(html, base_dir);
    let markdown = htmd::convert(&prepared).map_err(|error| RenderError::Pdf(error.to_string()))?;
    markdown_to_pdf(&markdown, &root)
}

/// Rewrite relative asset URLs in an HTML document to sandbox-root-relative
/// paths so the Markdown conversion carries paths `markdown2pdf` resolves
/// against the sandbox root.
fn prepare_html_for_markdown(html: &str, base_dir: &str) -> String {
    let settings = RewriteStrSettings::new().append_element_content_handler(element!("*", |element| {
        for attribute in ["href", "src", "poster"] {
            let Some(value) = element.get_attribute(attribute) else {
                continue;
            };
            if value.starts_with("data:") {
                continue;
            }
            match resolve_relative(base_dir, &value) {
                Some((path, fragment)) => {
                    let _ = element.set_attribute(attribute, &format!("{path}{fragment}"));
                }
                None if value.starts_with("..") && attribute == "src" => {
                    let _ = element.set_attribute(attribute, "");
                }
                None => {}
            }
        }
        if let Some(srcset) = element.get_attribute("srcset") {
            let rewritten: Vec<String> = srcset
                .split(',')
                .map(|candidate| {
                    let trimmed = candidate.trim();
                    let mut parts = trimmed.split_whitespace();
                    let Some(url) = parts.next() else {
                        return trimmed.to_owned();
                    };
                    let descriptor: Vec<&str> = parts.collect();
                    let rewritten = resolve_relative(base_dir, url).map(|(path, fragment)| format!("{path}{fragment}"));
                    match (rewritten, descriptor.is_empty()) {
                        (Some(url), true) => url,
                        (Some(url), false) => format!("{url} {}", descriptor.join(" ")),
                        (None, _) => trimmed.to_owned(),
                    }
                })
                .collect();
            let _ = element.set_attribute("srcset", &rewritten.join(", "));
        }
        Ok(())
    }));
    rewrite_str(html, settings).unwrap_or_else(|_| html.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_strips_paths_and_quotes() {
        assert_eq!(pdf_filename("outbox/reports/Rapport final.md"), "Rapport final.pdf");
        assert_eq!(pdf_filename("outbox/a\"b\r\n.md"), "a_b__.pdf");
        assert_eq!(pdf_filename("outbox/.md"), "md.pdf");
    }

    #[test]
    fn markdown_pdf_is_a_pdf() {
        let root = std::env::temp_dir();
        let bytes = markdown_to_pdf("# Bonjour\n\nTexte accentue: ete.\n", &root).expect("pdf");
        assert!(bytes.starts_with(b"%PDF-"));
    }

    #[test]
    fn html_pdf_is_a_pdf() {
        let root = std::env::temp_dir();
        let bytes = html_to_pdf(
            "<!DOCTYPE html><html><body><h1>Hello</h1><p>World</p></body></html>",
            "",
            &root,
        )
        .expect("pdf");
        assert!(bytes.starts_with(b"%PDF-"));
    }

    #[test]
    fn oversized_documents_are_refused() {
        let big = "x".repeat(MAX_DOCUMENT_BYTES + 1);
        assert!(matches!(
            markdown_to_pdf(&big, &std::env::temp_dir()),
            Err(RenderError::TooLarge { .. })
        ));
    }
}
