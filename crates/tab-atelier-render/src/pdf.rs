// SPDX-License-Identifier: MPL-2.0

//! Markdown to PDF rendering through `markdown2pdf`, with the PDF's creation
//! and modification dates taken from the source document.

use std::fmt;
use std::path::Path;
use std::time::SystemTime;

use printpdf::{DateTime as PdfDateTime, PdfDocument, PdfParseOptions, PdfSaveOptions};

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
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { bytes, limit } => {
                write!(f, "document is {bytes} bytes, over the {limit} byte limit")
            }
            Self::Pdf(message) => write!(f, "PDF rendering failed: {message}"),
        }
    }
}

impl std::error::Error for RenderError {}

/// The source document's timestamps, written into the PDF metadata.
#[derive(Debug, Clone, Copy)]
pub struct DocumentTimestamps {
    /// Creation time of the source file (its modification time when the
    /// filesystem does not report a birth time).
    pub created: SystemTime,
    /// Modification time of the source file.
    pub modified: SystemTime,
}

impl DocumentTimestamps {
    /// Read the timestamps of a file on disk.
    #[must_use]
    pub fn from_path(path: &Path) -> Self {
        let metadata = std::fs::metadata(path).ok();
        let modified = metadata
            .as_ref()
            .and_then(|metadata| metadata.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let created = metadata
            .as_ref()
            .and_then(|metadata| metadata.created().ok())
            .unwrap_or(modified);
        Self { created, modified }
    }
}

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
/// resources. `timestamps` are the source file's creation/modification times,
/// written into the PDF metadata instead of `markdown2pdf`'s 1970 default.
///
/// # Errors
///
/// [`RenderError::TooLarge`] over [`MAX_DOCUMENT_BYTES`], or
/// [`RenderError::Pdf`] when rendering or metadata stamping fails.
pub fn markdown_to_pdf(
    markdown: &str,
    image_root: &Path,
    timestamps: &DocumentTimestamps,
) -> Result<Vec<u8>, RenderError> {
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
    let bytes = markdown2pdf::parse_into_bytes_with_style(markdown.to_owned(), style, None)
        .map_err(|error| RenderError::Pdf(error.to_string()))?;
    stamp_pdf(&bytes, timestamps)
}

fn unix_seconds(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(error) => i64::try_from(error.duration().as_secs())
            .map(|seconds| -seconds)
            .unwrap_or(i64::MIN),
    }
}

/// Rewrite the PDF's creation and modification dates from the source file's.
fn stamp_pdf(bytes: &[u8], timestamps: &DocumentTimestamps) -> Result<Vec<u8>, RenderError> {
    let mut warnings = Vec::new();
    let mut document =
        PdfDocument::parse(bytes, &PdfParseOptions::default(), &mut warnings).map_err(RenderError::Pdf)?;
    let created = PdfDateTime::from_unix_timestamp(unix_seconds(timestamps.created))
        .map_err(|error| RenderError::Pdf(error.to_owned()))?;
    let modified = PdfDateTime::from_unix_timestamp(unix_seconds(timestamps.modified))
        .map_err(|error| RenderError::Pdf(error.to_owned()))?;
    document.metadata.info.creation_date = created;
    document.metadata.info.modification_date = modified;
    document.metadata.info.metadata_date = modified;
    let stamped = document.save(&PdfSaveOptions::default(), &mut warnings);
    if !warnings.is_empty() {
        log::warn!("tab-atelier-render: PDF stamping warnings: {warnings:?}");
    }
    if stamped.is_empty() {
        Err(RenderError::Pdf("stamped PDF is empty".to_owned()))
    } else {
        Ok(stamped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn fixed_timestamps() -> DocumentTimestamps {
        let created = SystemTime::UNIX_EPOCH + Duration::from_secs(1_592_224_200);
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_592_224_800);
        DocumentTimestamps { created, modified }
    }

    #[test]
    fn filename_strips_paths_and_quotes() {
        assert_eq!(pdf_filename("outbox/reports/Rapport final.md"), "Rapport final.pdf");
        assert_eq!(pdf_filename("outbox/a\"b\r\n.md"), "a_b__.pdf");
        assert_eq!(pdf_filename("outbox/.md"), "md.pdf");
    }

    #[test]
    fn markdown_pdf_is_a_pdf_with_the_source_dates() {
        let root = std::env::temp_dir();
        let bytes = markdown_to_pdf("# Bonjour\n\nTexte accentue: ete.\n", &root, &fixed_timestamps()).expect("pdf");
        assert!(bytes.starts_with(b"%PDF-"));
        let text = String::from_utf8_lossy(&bytes);
        // 1592224200 -> 2020-06-15 12:30:00 UTC, 1592224800 -> 12:40:00 UTC.
        assert!(text.contains("D:20200615123000+00'00'"), "creation date missing");
        assert!(text.contains("D:20200615124000+00'00'"), "modification date missing");
        assert!(!text.contains("D:19700101000000"), "1970 default still present");
    }

    #[test]
    fn oversized_documents_are_refused() {
        let big = "x".repeat(MAX_DOCUMENT_BYTES + 1);
        assert!(matches!(
            markdown_to_pdf(&big, &std::env::temp_dir(), &fixed_timestamps()),
            Err(RenderError::TooLarge { .. })
        ));
    }
}
