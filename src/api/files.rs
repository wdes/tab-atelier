// SPDX-License-Identifier: MPL-2.0

//! File transfer inside a tab's sandbox: upload into `inbox/` (atomic,
//! symlink-guarded, per-token concurrency cap) and download from `inbox/` /
//! `outbox/` (sandbox-resolved, no-sniff).

use std::sync::{Arc, Mutex};

use log::info;
use serde::Serialize;
use tab_atelier_api::schemars;
use tab_atelier_api::schemars::JsonSchema;
use tab_atelier_api::{Doc, Failure, Reply, Request, cached};

use super::{
    DOWNLOAD_GZIP_MAX, TabSnapshot, UPLOAD_MAX_BYTES, UPLOAD_MAX_BYTES_MIB, UPLOAD_MAX_INFLIGHT_PER_TOKEN, UploadSlot,
    parse_tab_key, resolve_sandbox_path, resolve_tab_idx, sanitize_basename, write_new_file_no_symlink,
};

/// Where an upload landed.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Stored {
    /// Absolute, for a caller on the same host.
    path: String,
    /// Relative to the tab's cwd, for anything addressable through this API.
    relpath: String,
    bytes: usize,
}

pub(super) fn upload(
    request: &Request<'_>,
    state: &Arc<Mutex<TabSnapshot>>,
    provided_token: Option<&str>,
) -> Result<Doc<Stored>, Failure> {
    // Upload file body into the tab's `cwd/inbox/<name>`.
    // `?name=<basename>` is required and is sanitised to a
    // path-component (no `..`, no separators) so a malicious
    // remote can't write outside `inbox/`. Accepts both
    // `/tabs/<idx>/files` and `/tabs/by-id/<uuid>/files`
    // forms; share-token auth (rw only) was vetted upstream.
    // Per-token concurrency cap: refuse with 429 when N
    // uploads are already in flight from this same token, so
    // one share recipient can't queue dozens of concurrent
    // 100 MiB POSTs and amplify memory pressure (audit #3).
    let upload_token = provided_token.unwrap_or("");
    let _slot = UploadSlot::try_acquire(upload_token).map_err(|n| {
        Failure::problem(
            429,
            format!("too many concurrent uploads from this token ({n} already in flight; cap {UPLOAD_MAX_INFLIGHT_PER_TOKEN})"),
        )
    })?;
    let Some((key_raw, is_uuid)) = parse_tab_key(request.path, "/files") else {
        return Err(Failure::problem(404, "invalid tab key"));
    };
    let snap = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(idx) = resolve_tab_idx(&snap, key_raw, is_uuid) else {
        return Err(Failure::problem(404, "tab not found"));
    };
    let Some(t) = snap.tabs.get(idx) else {
        return Err(Failure::problem(404, "tab index out of range"));
    };
    // Refuse uploads to a locked tab — same policy as POST
    // /input. Lock means "this tab is read-only right now";
    // a share recipient shouldn't be able to drop files
    // into the agent's inbox while the operator has paused
    // the session. `effective_locked()` covers BOTH the
    // manual flag and the off-hours schedule.
    if crate::schedule::LockState::effective_locked(t) {
        return Err(Failure::problem(423, "tab is locked"));
    }
    let cwd = t.cwd.clone();
    drop(snap);
    let Some(cwd) = cwd else {
        return Err(Failure::problem(400, "tab has no known cwd"));
    };
    let Some(name) = request.query_value("name").and_then(sanitize_basename) else {
        return Err(Failure::problem(400, "missing or invalid ?name=<basename>"));
    };
    // Hard cap. The Content-Length pre-check already 413'd
    // anything bigger (see UPLOAD_MAX_BYTES below), so this
    // is the post-read safety net for `Transfer-Encoding:
    // chunked` requests we can't size in advance.
    let body_bytes = request.body;
    if body_bytes.len() > UPLOAD_MAX_BYTES {
        return Err(Failure::problem(
            413,
            format!("upload exceeds {UPLOAD_MAX_BYTES_MIB} MiB limit"),
        ));
    }
    let inbox = std::path::Path::new(&*cwd).join("inbox");
    if let Err(e) = std::fs::create_dir_all(&inbox) {
        return Err(Failure::problem(500, format!("mkdir inbox: {e}")));
    }
    // Sandbox guard (parity with the GET /files download path,
    // which funnels through resolve_sandbox_path). The upload
    // path used to `std::fs::write` straight into `cwd/inbox`
    // with no symlink check, so a symlinked `inbox` (or a
    // symlink planted at the destination) could redirect the
    // write to an arbitrary file. Canonicalise and confirm the
    // resolved inbox is a real directory *inside* the tab's cwd
    // whose final component is still `inbox`.
    let resolved = std::path::Path::new(&*cwd)
        .canonicalize()
        .ok()
        .zip(inbox.canonicalize().ok());
    let Some((cwd_canon, inbox_canon)) = resolved else {
        return Err(Failure::problem(404, "inbox path unreadable"));
    };
    if !inbox_canon.starts_with(&cwd_canon) || inbox_canon.file_name() != Some(std::ffi::OsStr::new("inbox")) {
        return Err(Failure::problem(403, "inbox escapes the tab's cwd"));
    }
    // Atomic write: stage to <name>.tmp then rename. A reader
    // walking inbox/ never sees a half-written file. `create_new`
    // (O_EXCL) refuses to create *through* a symlink, so a
    // pre-planted symlink at the staging name can't redirect the
    // write — we drop any stale entry (incl. a symlink) first so
    // the exclusive create lands fresh.
    let dest = inbox_canon.join(&name);
    let staging = inbox_canon.join(format!(".{name}.tmp"));
    if let Err(e) = write_new_file_no_symlink(&staging, body_bytes) {
        return Err(Failure::problem(500, format!("write inbox/.{name}.tmp: {e}")));
    }
    // rename() replaces the destination entry itself (it does
    // not follow a symlink at `dest`), so the rename can't be
    // redirected either.
    if let Err(e) = std::fs::rename(&staging, &dest) {
        let _ = std::fs::remove_file(&staging);
        return Err(Failure::problem(500, format!("rename into inbox/{name}: {e}")));
    }
    info!("API: stored {} bytes in {}", body_bytes.len(), dest.display());
    Ok(Doc::at(
        201,
        Stored {
            path: dest.to_string_lossy().into_owned(),
            relpath: format!("inbox/{name}"),
            bytes: body_bytes.len(),
        },
    ))
}

/// `GET /tabs/{key}/outbox/{name}` — the same download, addressed by path.
///
/// The viewer used `…/files?path=outbox/x.md`, whose LAST URL SEGMENT is
/// `files`. An `<a download>` only applies same-origin, so the moment the page
/// and the API differ (a share link, a tunnel), the browser ignores the
/// attribute and names the file after the URL — hence `files.bin`, the segment
/// plus an extension guessed from `application/octet-stream`.
///
/// With the name in the path there is nothing left to guess: the fallback name
/// IS the filename, `Content-Disposition` agrees with it, and a plain
/// `<a href download>` needs no JavaScript to work.
pub(super) fn download_by_path(request: &Request<'_>, state: &Arc<Mutex<TabSnapshot>>) -> Result<Reply, Failure> {
    // `/tabs/<key>/outbox/<rel>` → key, and `outbox/<rel>` as the sandbox path.
    let Some((left, rest)) = request.path.split_once("/outbox/") else {
        return Err(Failure::problem(404, "not a file path"));
    };
    let rel = super::url_decode(rest);
    if rel.is_empty() {
        return Err(Failure::problem(404, "no file named"));
    }
    // Reuse the query-form handler so the sandbox check, the ETag and the
    // Content-Disposition are the same code — a second copy of a path check
    // is a second chance to get it wrong.
    //
    // The handler below is path-shaped (`…/files?path=…`), so the suffix is
    // re-attached here rather than passing a second "what to serve" argument
    // through it.
    serve_path(state, &format!("{left}/files"), &format!("outbox/{rel}"), request)
}

pub(super) fn download(request: &Request<'_>, state: &Arc<Mutex<TabSnapshot>>) -> Result<Reply, Failure> {
    // Download a file from the tab's sandbox. `?path=…` must
    // resolve inside one of `FILE_SANDBOX_DIRS` (currently
    // `inbox/` + `outbox/`) of the tab's cwd — anything
    // else is rejected before any filesystem access. See
    // `resolve_sandbox_path` for the full check.
    let Some(raw_path) = request.query_value("path") else {
        return Err(Failure::problem(400, "missing ?path=<relative-path>"));
    };
    // Percent-decoded here, not by the caller: the dispatcher used to decode
    // this query value before handing it over, and a handler that reads the raw
    // query now owns that step. Without it an uploaded "Frédéric report.txt"
    // is looked up as the literal `Fr%C3%A9d%C3%A9ric%20report.txt` and 404s —
    // which is exactly what the RFC 5987 test caught.
    let raw_path = super::url_decode(raw_path);
    serve_path(state, request.path, &raw_path, request)
}

/// Resolve, guard and read one sandbox file, then answer it conditionally.
fn serve_path(
    state: &Arc<Mutex<TabSnapshot>>,
    path: &str,
    raw_path: &str,
    request: &Request<'_>,
) -> Result<Reply, Failure> {
    let Some((key_raw, is_uuid)) = parse_tab_key(path, "/files") else {
        return Err(Failure::problem(404, "invalid tab key"));
    };
    let snap = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(idx) = resolve_tab_idx(&snap, key_raw, is_uuid) else {
        return Err(Failure::problem(404, "tab not found"));
    };
    let Some(t) = snap.tabs.get(idx) else {
        return Err(Failure::problem(404, "tab index out of range"));
    };
    let cwd = t.cwd.clone();
    let tab_id = t.id.to_string();
    let link_secret = t.link_secret.to_string();
    drop(snap);
    let Some(cwd) = cwd else {
        return Err(Failure::problem(400, "tab has no known cwd"));
    };
    let canonical = resolve_sandbox_path(&cwd, raw_path).map_err(|(status, msg)| Failure::problem(status, msg))?;
    // Defense in depth against a component being swapped for a
    // symlink in the window between resolve_sandbox_path's
    // canonicalize and the read below: confirm the final entry
    // is still a regular file (not a symlink/dir/fifo) via an
    // lstat that does NOT follow links. Narrows the TOCTOU and
    // avoids reading through a freshly-planted symlink.
    let Ok(meta) = std::fs::symlink_metadata(&canonical) else {
        return Err(Failure::problem(404, "file not found"));
    };
    if !meta.file_type().is_file() {
        return Err(Failure::problem(403, "not a regular file"));
    }
    if request.query_value("view").is_some()
        && meta.len() > u64::try_from(tab_atelier_render::MAX_DOCUMENT_BYTES).unwrap_or(u64::MAX)
    {
        return Err(Failure::problem(413, "document is too large to render"));
    }
    // Generic message — do not echo the absolute server path /
    // OS error back to a remote share-link holder.
    let Ok(bytes) = std::fs::read(&canonical) else {
        return Err(Failure::problem(404, "file not found"));
    };
    if let Some(view_raw) = request.query_value("view") {
        let view = super::url_decode(view_raw);
        if view != "html" && view != "pdf" {
            return Err(Failure::problem(400, "unknown ?view= (expected html or pdf)"));
        }
        let cwd_str: &str = &cwd;
        let root = std::fs::canonicalize(cwd_str).unwrap_or_else(|_| std::path::PathBuf::from(cwd_str));
        let relative = canonical
            .strip_prefix(&root)
            .map_err(|_| Failure::problem(403, "file is outside the tab directory"))?
            .to_string_lossy()
            .replace('\\', "/");
        let kind = tab_atelier_render::document_kind(&relative);
        if kind == tab_atelier_render::DocumentKind::Other {
            return Err(Failure::problem(415, "not a Markdown, HTML or diff document"));
        }
        let base_dir = relative
            .rsplit_once('/')
            .map_or_else(String::new, |(dir, _)| dir.to_owned());
        let files_base = match request.path.split_once("/outbox/") {
            Some((_, rest)) => format!("{}files", "../".repeat(rest.matches('/').count() + 1)),
            None => "files".to_owned(),
        };
        let links = TabLinks {
            tab_id: &tab_id,
            link_secret: &link_secret,
            files_base: &files_base,
        };
        if view == "html" {
            let pdf_title = (kind == tab_atelier_render::DocumentKind::Markdown).then_some("Download PDF");
            let toolbar = links.toolbar(&relative, "Download source", pdf_title);
            match kind {
                tab_atelier_render::DocumentKind::Markdown => {
                    let markdown = String::from_utf8_lossy(&bytes);
                    let body = tab_atelier_render::markdown_to_html(&markdown, &base_dir, &links);
                    let title = tab_atelier_render::first_heading(&markdown).unwrap_or_else(|| file_stem(&relative));
                    let page = tab_atelier_render::render_markdown_page(&tab_atelier_render::Page {
                        title: &title,
                        body_html: &body,
                        toolbar: &toolbar,
                        back: None,
                        full_width: false,
                    });
                    return Ok(html_page_reply(page));
                }
                tab_atelier_render::DocumentKind::Html => {
                    let html = String::from_utf8_lossy(&bytes);
                    return Ok(html_page_reply(tab_atelier_render::prepare_html_document(
                        &html, &base_dir, &links, &toolbar,
                    )));
                }
                tab_atelier_render::DocumentKind::Diff => {
                    let diff = String::from_utf8_lossy(&bytes);
                    let body = tab_atelier_render::diff_to_html(&diff);
                    let title = file_stem(&relative);
                    return Ok(html_page_reply(tab_atelier_render::render_markdown_page(
                        &tab_atelier_render::Page {
                            title: &title,
                            body_html: &body,
                            toolbar: &toolbar,
                            back: None,
                            full_width: true,
                        },
                    )));
                }
                tab_atelier_render::DocumentKind::Other => unreachable!("guarded above"),
            }
        }
        if kind != tab_atelier_render::DocumentKind::Markdown {
            return Err(Failure::problem(
                415,
                "PDF export is only available for Markdown documents",
            ));
        }
        let timestamps = tab_atelier_render::DocumentTimestamps::from_path(&canonical);
        let rendered = {
            let markdown = String::from_utf8_lossy(&bytes);
            let rewritten = tab_atelier_render::rewrite_markdown_for_pdf(&markdown, &base_dir);
            tab_atelier_render::markdown_to_pdf(&rewritten, &root, &timestamps)
        };
        return match rendered {
            Ok(pdf) => Ok(Reply::bytes(200, bytes::Bytes::from(pdf))
                .with_header("content-type", "application/pdf".to_owned())
                .with_header(
                    "content-disposition",
                    format!(
                        "attachment; filename=\"{}\"",
                        tab_atelier_render::pdf_filename(&relative)
                    ),
                )
                .with_header("x-content-type-options", "nosniff".to_owned())
                .with_header("cache-control", "no-store".to_owned())),
            Err(tab_atelier_render::RenderError::TooLarge { .. }) => {
                Err(Failure::problem(413, "document is too large to render"))
            }
            Err(error) => {
                log::warn!("API: document rendering failed for {relative:?}: {error}");
                Err(Failure::problem(500, "the document could not be rendered to PDF"))
            }
        };
    }
    let display_name = canonical.file_name().and_then(|s| s.to_str()).unwrap_or("download");
    info!("API: served {} bytes from {}", bytes.len(), canonical.display());
    // See DOWNLOAD_GZIP_MAX — no gzip for big binary downloads.
    let client = tab_atelier_api::Conditional {
        accept_gzip: request.conditional.accept_gzip && bytes.len() <= DOWNLOAD_GZIP_MAX,
        if_none_match: request.conditional.if_none_match,
    };
    // RFC 5987 `filename*=UTF-8''…` so accented / non-ASCII
    // names ("Frédéric.txt") survive transit; the ASCII
    // fallback `filename="…"` is also included for legacy
    // user-agents.
    let mut percent: String = String::with_capacity(display_name.len());
    for byte in display_name.bytes() {
        if matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~') {
            percent.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut percent, "%{byte:02X}");
        }
    }
    let ascii_fallback: String = display_name
        .chars()
        .filter(|c| c.is_ascii() && *c != '"' && *c != '\\')
        .collect();
    let etag = format!("{:08x}", crate::crc32(&bytes));
    let force_download = request
        .query_value("download")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let force_inline = request
        .query_value("inline")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let inline = if force_download {
        false
    } else if force_inline {
        inline_allowed(&canonical)
    } else {
        inline_by_default(&canonical)
    };
    let content_type = if inline {
        tab_atelier_web::assets::content_type(&canonical)
    } else {
        "application/octet-stream"
    };
    let reply = cached(200, content_type, bytes::Bytes::from(bytes), &etag, client)
        // `nosniff` so a browser never second-guesses `application/octet-stream`
        // from the file's leading bytes — an uploaded HTML file must download, not
        // render as a page on this origin.
        .with_header("x-content-type-options", "nosniff".to_owned());
    if inline {
        Ok(reply)
    } else {
        Ok(reply.with_header(
            "content-disposition",
            format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{percent}"),
        ))
    }
}

/// Builds the URLs a rendered tab document links to, signing each linked file
/// with that file's own path-bound HMAC tag.
struct TabLinks<'a> {
    /// Tab id bound into every per-file HMAC tag.
    tab_id: &'a str,
    /// Per-tab HMAC secret signing each linked outbox/inbox file.
    link_secret: &'a str,
    /// Relative route prefix to the tab's `files` endpoint, computed from the
    /// URL the document is actually being viewed at: `files` under
    /// `…/tabs/<key>/files?path=…`, and `../files` (one `../` per outbox
    /// directory level) under `…/tabs/<key>/outbox/<rel>`.
    files_base: &'a str,
}

pub(super) fn encode_query(value: &str) -> String {
    // Keep RFC 3986 unreserved characters readable (`suite.md`, not
    // `suite%2Emd`); everything else, `/` included, is percent-encoded.
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    percent_encoding::utf8_percent_encode(value, SET).to_string()
}

pub(super) fn encode_token(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')')
        {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

impl TabLinks<'_> {
    /// Build a link for one file, signed with that file's own HMAC tag.
    ///
    /// `path` is the sandbox-relative path (`outbox/report.md`), the same
    /// string the outbox listing signs and the auth gate compares against.
    fn url(&self, path: &str, extra: &str) -> String {
        let sig = crate::tab_file_sig(self.link_secret, self.tab_id, path);
        let mut url = format!("{}?path={}{extra}", self.files_base, encode_query(path));
        if !sig.is_empty() {
            url.push_str("&sig=");
            url.push_str(&encode_token(&sig));
        }
        url
    }

    fn toolbar(&self, relative: &str, download_title: &str, pdf_title: Option<&str>) -> tab_atelier_render::Toolbar {
        tab_atelier_render::Toolbar {
            download_href: self.url(relative, "&download=1"),
            download_title: download_title.to_owned(),
            pdf: pdf_title.map(|title| (self.url(relative, "&view=pdf"), title.to_owned())),
        }
    }
}

impl tab_atelier_render::LinkResolver for TabLinks<'_> {
    fn view(&self, path: &str) -> String {
        self.url(path, "&view=html")
    }

    fn raw(&self, path: &str) -> String {
        self.url(path, "&inline=1")
    }
}

/// File types served inline (not as an attachment) unless `download=1` asks
/// otherwise: documents and images the browser displays natively.
pub(super) fn inline_by_default(path: &std::path::Path) -> bool {
    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("pdf" | "txt" | "diff" | "patch" | "jpg" | "jpeg" | "jxl" | "jpx" | "jpxl" | "png")
    )
}

/// Extensions `inline=1` may serve with their real content type: the
/// inline-by-default set plus the subresources a rendered HTML document needs.
/// HTML/SVG/XML are excluded so uploaded actives cannot run on the API origin.
pub(super) fn inline_allowed(path: &std::path::Path) -> bool {
    if inline_by_default(path) {
        return true;
    }
    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("css" | "js" | "mjs" | "woff2")
    )
}

/// Headers for server-rendered document pages: external images/styles allowed,
/// scripts/connections/forms blocked so a document cannot exfiltrate signed
/// link credentials.
pub(super) const DOCUMENT_CSP: &str = "default-src 'none'; img-src 'self' data: https: http:; style-src 'unsafe-inline' https: http:; font-src 'self' data: https: http:; script-src 'none'; object-src 'none'; connect-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'";

fn file_stem(relative: &str) -> String {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem).to_owned()
}

fn html_page_reply(html: String) -> Reply {
    Reply::bytes(200, bytes::Bytes::from(html))
        .with_header("content-type", "text/html; charset=utf-8".to_owned())
        .with_header("referrer-policy", "no-referrer".to_owned())
        .with_header("x-content-type-options", "nosniff".to_owned())
        .with_header("x-frame-options", "DENY".to_owned())
        .with_header("content-security-policy", DOCUMENT_CSP.to_owned())
        .with_header("cache-control", "no-store".to_owned())
}
