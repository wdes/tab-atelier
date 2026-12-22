// SPDX-License-Identifier: MPL-2.0

//! The decision journal, written from the daemon: read it, and append to it.
//!
//! The Kiosk already *serves* the journal — it renders the cards and takes the verdicts. What it
//! could not do is let another process put a decision on the board without going through the UI,
//! which is the whole point of a decision log in a fleet: the thing that needs a human is usually
//! not the thing with a browser open.
//!
//! This is why the journal became the `tab-atelier-decisions` crate rather than a kiosk internal.
//! The daemon appends through the same [`Journal::append`] the Kiosk reads with, so the two cannot
//! drift on the file format, the deduplication rule, or what "already ruled" protects.

use std::path::PathBuf;

use log::info;
use serde::Serialize;
use tab_atelier_api::schemars;
use tab_atelier_api::schemars::JsonSchema;
use tab_atelier_api::{Doc, Failure, Reply, Request};
use tab_atelier_decisions::Journal;
use tab_atelier_render::{DocumentKind, DocumentTimestamps, LinkResolver, Toolbar};

/// What an append did, in the words the CLI prints.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Appended {
    /// One of `appended`, `already-present`, `already-ruled`, `updated`.
    result: &'static str,
    /// Whether the journal changed, so a producer can tell "did something" from "was already done"
    /// without diffing the file.
    wrote: bool,
    id: String,
}

/// The decisions a caller asked for.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Decisions {
    decisions: Vec<tab_atelier_decisions::Decision>,
}

/// Where the journal lives.
///
/// `TAB_ATELIER_DECISIONS` first, exactly as the Kiosk reads it, so an operator can point both
/// processes at one file — which is the configuration that makes this feature useful at all. The
/// fallback is the daemon's own state directory rather than a hard-coded path, so a test or a
/// per-user install does not need root.
///
/// `outbox` is where the referenced files live: the daemon now serves them too
/// (`/decisions/file`, `/decisions/view`, `/decisions/pdf`) with the same
/// sandbox the Kiosk uses, so an operator who sets both variables gets one
/// layout rather than two. The Kiosk keeps its own copies for its own base URL.
fn journal() -> Journal {
    let state = crate::state_dir(&crate::platform::state_base_dir());
    let path = std::env::var("TAB_ATELIER_DECISIONS").map_or_else(|_| state.join("decisions.jsonl"), PathBuf::from);
    let outbox = std::env::var("TAB_ATELIER_OUTBOX").map_or_else(|_| state.join("outbox"), PathBuf::from);
    Journal { path, outbox }
}

pub(super) fn list(request: &Request<'_>) -> Result<Doc<Decisions>, Failure> {
    list_in(&journal(), request)
}

pub(super) fn append(request: &Request<'_>) -> Result<Doc<Appended>, Failure> {
    append_to(&journal(), request)
}

/// The list rule, against a given journal.
///
/// Split from [`list`] so the behaviour is testable without touching a process-global environment:
/// `std::env::set_var` is `unsafe` in edition 2024, and a test that mutated it would race every
/// other test in the binary. The seam is the journal, not the environment.
fn list_in(journal: &Journal, request: &Request<'_>) -> Result<Doc<Decisions>, Failure> {
    // `?includeArchived=true` matches what the Kiosk's own list accepts, so a client does not have
    // to learn a second spelling for the same thing.
    let include_archived = request
        .query_value("includeArchived")
        .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
    let decisions = journal
        .list(include_archived)
        .map_err(|_| Failure::problem(500, "the decision journal could not be read"))?;
    Ok(Doc::ok(Decisions { decisions }))
}

/// The append rule, against a given journal — see [`list_in`] for why the seam exists.
fn append_to(journal: &Journal, request: &Request<'_>) -> Result<Doc<Appended>, Failure> {
    // The body IS a decision: `{"id":"…","state":"open","title":"…",…}`. Validating it by parsing
    // into the type the journal stores means a malformed post is refused here with a 400 rather
    // than written as a line that nothing can read back.
    let decision: tab_atelier_decisions::Decision = serde_json::from_slice(request.body)
        .map_err(|e| Failure::problem(400, format!("expected a decision object: {e}")))?;
    if decision.id.trim().is_empty() {
        return Err(Failure::problem(400, "a decision needs a non-empty id"));
    }
    let result = journal
        .append(&decision)
        .map_err(|_| Failure::problem(500, "the decision journal could not be written"))?;
    // Logged at info, and the outcome is in the message: a producer that re-posts all day should be
    // visible in the log as no-ops rather than silent.
    info!("API: decision {} {}", decision.id, result.describe());
    Ok(Doc::at(
        200,
        Appended {
            result: result.describe(),
            wrote: result.wrote(),
            id: decision.id,
        },
    ))
}

/// Parse the `?path=` value every served-file route requires.
fn path_param(request: &Request<'_>) -> Option<String> {
    request
        .query_value("path")
        .map(super::url_decode)
        .map(|path| path.trim().to_owned())
        .filter(|path| !path.is_empty())
}

fn download_param(request: &Request<'_>) -> bool {
    request
        .query_value("download")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn encode(value: &str) -> String {
    // Keep RFC 3986 unreserved characters readable (`suite.md`, not
    // `suite%2Emd`); everything else, `/` included, is percent-encoded.
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    percent_encoding::utf8_percent_encode(value, SET).to_string()
}

/// Keeps the exact character set `encodeURIComponent` leaves alone, so the
/// token the gate compared on the request is the token in the links.
fn encode_token(value: &str) -> String {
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

fn file_stem(relative: &str) -> String {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem).to_owned()
}

/// Builds the URLs a rendered decision document links to, carrying the token.
struct DecisionsLinks<'a> {
    journal: &'a Journal,
    link_sig: &'a str,
}

impl DecisionsLinks<'_> {
    fn url(&self, route: &str, relative_to_outbox: &str, extra: &str) -> String {
        let path = self.journal.route_path(relative_to_outbox);
        let mut url = format!("/decisions/{route}?path={}{extra}", encode(&path));
        if !self.link_sig.is_empty() {
            url.push_str("&sig=");
            url.push_str(&encode_token(self.link_sig));
        }
        url
    }

    fn toolbar(&self, relative_to_outbox: &str, download_title: &str, pdf_title: Option<&str>) -> Toolbar {
        Toolbar {
            download_href: self.url("file", relative_to_outbox, "&download=1"),
            download_title: download_title.to_owned(),
            pdf: pdf_title.map(|title| (self.url("pdf", relative_to_outbox, ""), title.to_owned())),
        }
    }
}

impl LinkResolver for DecisionsLinks<'_> {
    fn view(&self, path: &str) -> String {
        self.url("view", path, "")
    }

    fn raw(&self, path: &str) -> String {
        self.url("file", path, "")
    }
}

struct ResolvedDocument {
    relative: String,
    bytes: Vec<u8>,
    kind: DocumentKind,
    root: PathBuf,
    base_dir: String,
    timestamps: DocumentTimestamps,
}

fn resolve_document(journal: &Journal, raw: &str) -> Result<ResolvedDocument, Reply> {
    let len = journal
        .file_len_at(raw)
        .map_err(|_| tab_atelier_api::text(404, "no such file in the outbox"))?;
    if len > tab_atelier_render::MAX_DOCUMENT_BYTES as u64 {
        return Err(tab_atelier_api::text(413, "document is too large to render"));
    }
    let (resolved, bytes, _content_type) = journal
        .read_file_at(raw)
        .map_err(|_| tab_atelier_api::text(404, "no such file in the outbox"))?;
    let root = journal
        .outbox_root()
        .map_err(|_| tab_atelier_api::text(500, "the outbox directory is unavailable"))?;
    let relative = resolved
        .strip_prefix(&root)
        .map_err(|_| tab_atelier_api::text(404, "no such file in the outbox"))?
        .to_string_lossy()
        .replace('\\', "/");
    let base_dir = relative
        .rsplit_once('/')
        .map_or_else(String::new, |(dir, _)| dir.to_owned());
    let kind = tab_atelier_render::document_kind(&relative);
    let timestamps = DocumentTimestamps::from_path(&resolved);
    Ok(ResolvedDocument {
        relative,
        bytes,
        kind,
        root,
        base_dir,
        timestamps,
    })
}

fn html_reply(html: String) -> Reply {
    tab_atelier_api::Reply::bytes(200, bytes::Bytes::from(html))
        .with_header("content-type", "text/html; charset=utf-8".to_owned())
        .with_header("referrer-policy", "no-referrer".to_owned())
        .with_header("x-content-type-options", "nosniff".to_owned())
        .with_header("x-frame-options", "DENY".to_owned())
        .with_header("content-security-policy", super::files::DOCUMENT_CSP.to_owned())
        .with_header("cache-control", "no-store".to_owned())
}

/// `GET /decisions/file?path=…[&download=1]`: the original bytes of a file the
/// journal references.
pub(super) fn file(request: &Request<'_>) -> Reply {
    file_in(&journal(), request)
}

fn file_in(journal: &Journal, request: &Request<'_>) -> Reply {
    let Some(raw) = path_param(request) else {
        return tab_atelier_api::text(400, "missing ?path=");
    };
    let Ok((resolved, bytes, content_type)) = journal.read_file_at(&raw) else {
        return tab_atelier_api::text(404, "no such file in the outbox");
    };
    let mut reply = Reply::bytes(200, bytes::Bytes::from(bytes))
        .with_header("content-type", content_type.to_owned())
        .with_header("x-content-type-options", "nosniff".to_owned())
        .with_header("referrer-policy", "no-referrer".to_owned());
    let active_document = resolved
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|extension| matches!(extension.as_str(), "html" | "htm" | "svg" | "xml"));
    if download_param(request) || active_document {
        let name = resolved.file_name().and_then(|name| name.to_str()).unwrap_or(&raw);
        reply = reply.with_header(
            "content-disposition",
            format!(
                "attachment; filename=\"{}\"",
                tab_atelier_render::attachment_filename(name)
            ),
        );
    }
    reply
}

/// `GET /decisions/view?path=…[&sig=…]`: a decision document rendered
/// server-side, as Markdown or as an HTML document.
pub(super) fn view(request: &Request<'_>, link_sig: &str) -> Reply {
    view_in(&journal(), request, link_sig)
}

fn view_in(journal: &Journal, request: &Request<'_>, link_sig: &str) -> Reply {
    let Some(raw) = path_param(request) else {
        return tab_atelier_api::text(400, "missing ?path=");
    };
    let document = match resolve_document(journal, &raw) {
        Ok(document) => document,
        Err(reply) => return reply,
    };
    let links = DecisionsLinks { journal, link_sig };
    match document.kind {
        DocumentKind::Other => Reply::empty(302)
            .with_header("location", links.raw(&document.relative))
            .with_header("cache-control", "no-store".to_owned()),
        DocumentKind::Markdown => {
            let markdown = String::from_utf8_lossy(&document.bytes);
            let body = tab_atelier_render::markdown_to_html(&markdown, &document.base_dir, &links);
            let title = tab_atelier_render::first_heading(&markdown).unwrap_or_else(|| file_stem(&document.relative));
            let toolbar = links.toolbar(&document.relative, "Download source", Some("Download PDF"));
            let page = tab_atelier_render::render_markdown_page(&tab_atelier_render::Page {
                title: &title,
                body_html: &body,
                toolbar: &toolbar,
                back: None,
                full_width: false,
            });
            html_reply(page)
        }
        DocumentKind::Html => {
            let html = String::from_utf8_lossy(&document.bytes);
            let toolbar = links.toolbar(&document.relative, "Download source", None);
            html_reply(tab_atelier_render::prepare_html_document(
                &html,
                &document.base_dir,
                &links,
                &toolbar,
            ))
        }
        DocumentKind::Diff => {
            let diff = String::from_utf8_lossy(&document.bytes);
            let body = tab_atelier_render::diff_to_html(&diff);
            let title = file_stem(&document.relative);
            let toolbar = links.toolbar(&document.relative, "Download source", None);
            html_reply(tab_atelier_render::render_markdown_page(&tab_atelier_render::Page {
                title: &title,
                body_html: &body,
                toolbar: &toolbar,
                back: None,
                full_width: true,
            }))
        }
    }
}

/// `GET /decisions/pdf?path=…`: the document rendered to PDF.
pub(super) fn pdf(request: &Request<'_>) -> Reply {
    pdf_in(&journal(), request)
}

fn pdf_in(journal: &Journal, request: &Request<'_>) -> Reply {
    let Some(raw) = path_param(request) else {
        return tab_atelier_api::text(400, "missing ?path=");
    };
    let document = match resolve_document(journal, &raw) {
        Ok(document) => document,
        Err(reply) => return reply,
    };
    if document.kind != DocumentKind::Markdown {
        return tab_atelier_api::text(415, "PDF export is only available for Markdown documents");
    }
    let markdown = String::from_utf8_lossy(&document.bytes);
    let rewritten = tab_atelier_render::rewrite_markdown_for_pdf(&markdown, &document.base_dir);
    let rendered = tab_atelier_render::markdown_to_pdf(&rewritten, &document.root, &document.timestamps);
    match rendered {
        Ok(bytes) => Reply::bytes(200, bytes::Bytes::from(bytes))
            .with_header("content-type", "application/pdf".to_owned())
            .with_header(
                "content-disposition",
                format!(
                    "attachment; filename=\"{}\"",
                    tab_atelier_render::pdf_filename(&document.relative)
                ),
            )
            .with_header("x-content-type-options", "nosniff".to_owned())
            .with_header("cache-control", "no-store".to_owned()),
        Err(tab_atelier_render::RenderError::TooLarge { .. }) => {
            tab_atelier_api::text(413, "document is too large to render")
        }
        Err(error) => {
            log::warn!("API: decision pdf rendering failed for {raw:?}: {error}");
            tab_atelier_api::text(500, "the document could not be rendered to PDF")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{append_to, file_in, list_in, pdf_in, view_in};
    use bytes::Bytes;
    use tab_atelier_api::Request;
    use tab_atelier_decisions::{Decision, Journal};
    use tempfile::TempDir;

    /// A throwaway journal directory. Returned by value so the caller owns it — dropping the
    /// `TempDir` removes the tree, and a journal whose file was deleted behind it would make a
    /// failing test read as a passing one.
    fn scratch() -> (Journal, TempDir) {
        let dir = TempDir::new().expect("temp dir");
        let journal = Journal {
            path: dir.path().join("decisions.jsonl"),
            outbox: dir.path().join("outbox"),
        };
        (journal, dir)
    }

    /// A POST whose body outlives the request.
    ///
    /// Leaked on purpose: `Request` borrows its body, and the alternative is a
    /// thread-local or a `OnceLock` per test body — both more machinery than a
    /// handful of bytes that live as long as the test binary does anyway.
    fn post(body: &'static str) -> Request<'static> {
        let body: &'static Bytes = Box::leak(Box::new(Bytes::from_static(body.as_bytes())));
        Request {
            method: "POST",
            path: "/decisions",
            query: "",
            body,
            conditional: tab_atelier_api::Conditional::none(),
        }
    }

    #[test]
    fn posting_a_decision_puts_it_on_the_board_and_says_so() {
        let (journal, _dir) = scratch();
        let doc = append_to(&journal, &post(r#"{"id":"d1","state":"open","title":"Ship?"}"#)).expect("append");
        assert_eq!(doc.body().result, "appended");
        assert!(doc.body().wrote);
        let listed = list_in(&journal, &Request::get("/decisions")).expect("list");
        assert_eq!(listed.body().decisions.len(), 1);
    }

    #[test]
    fn a_repeat_post_changes_nothing_and_admits_it() {
        // The property that makes a re-runnable producer safe, proven through the route rather than
        // only the crate: a hook that fires twice must not put two cards in front of a person.
        let (journal, _dir) = scratch();
        let body = r#"{"id":"d1","state":"open","title":"Ship?"}"#;
        append_to(&journal, &post(body)).expect("first");
        let again = append_to(&journal, &post(body)).expect("second");
        assert_eq!(again.body().result, "already-present");
        assert!(!again.body().wrote, "nothing was written");
        let listed = list_in(&journal, &Request::get("/decisions")).expect("list");
        assert_eq!(listed.body().decisions.len(), 1, "one card, not two");
    }

    #[test]
    fn a_re_post_cannot_overturn_a_ruling_through_the_route() {
        // The rule that protects a person's decision: the producer's later version is stale, and
        // writing it would silently reverse a verdict a human gave.
        let (journal, _dir) = scratch();
        append_to(&journal, &post(r#"{"id":"d1","state":"open","title":"Ship?"}"#)).expect("open");
        journal
            .update("d1", |d| {
                d.state = tab_atelier_decisions::STATE_TRANCHED.to_owned();
                d.verdict = Some("yes".to_owned());
            })
            .expect("rule on it");

        let re_post = append_to(&journal, &post(r#"{"id":"d1","state":"open","title":"Hold off"}"#)).expect("re-post");
        assert_eq!(re_post.body().result, "already-ruled");
        assert!(!re_post.body().wrote);

        let listed = list_in(&journal, &Request::get("/decisions")).expect("list");
        assert_eq!(listed.body().decisions.len(), 1);
        assert_eq!(listed.body().decisions[0].title.as_deref(), Some("Ship?"));
        assert_eq!(listed.body().decisions[0].verdict.as_deref(), Some("yes"));
    }

    #[test]
    fn a_malformed_post_is_a_400_and_does_not_reach_the_journal() {
        let (journal, _dir) = scratch();
        let refusal = append_to(&journal, &post(r#"{"title":"no id"}"#)).expect_err("must refuse");
        assert_eq!(refusal.status, 400, "a decision needs an id");
        let listed = list_in(&journal, &Request::get("/decisions")).expect("list");
        assert!(listed.body().decisions.is_empty(), "nothing was written");
    }

    #[test]
    fn the_list_hides_archived_decisions_unless_asked() {
        // `archived` is what the flag hides — NOT `tranched`. A ruled decision stays on the board
        // carrying its verdict, because "we already decided this, and here is why" is the record
        // the journal exists to keep. Only an archived one is *done being looked at*.
        //
        // This test first asserted the flag hid ruled decisions too. That is a plausible reading of
        // the parameter name and is not what the journal does, so the distinction is pinned here.
        let (journal, _dir) = scratch();
        append_to(&journal, &post(r#"{"id":"open-one","state":"open","title":"Waiting"}"#)).expect("open");
        append_to(&journal, &post(r#"{"id":"ruled-one","state":"open","title":"Ruled"}"#)).expect("open");
        journal
            .update("ruled-one", |d| {
                d.state = tab_atelier_decisions::STATE_TRANCHED.to_owned();
                d.verdict = Some("ship it".to_owned());
            })
            .expect("rule");
        append_to(
            &journal,
            &post(r#"{"id":"gone","state":"archived","title":"Old news"}"#),
        )
        .expect("archive");

        let board = list_in(&journal, &Request::get("/decisions")).expect("list");
        assert_eq!(board.body().decisions.len(), 2, "open and ruled, not archived");
        let ruled = board
            .body()
            .decisions
            .iter()
            .find(|d| d.id == "ruled-one")
            .expect("a ruled decision stays on the board");
        assert_eq!(ruled.verdict.as_deref(), Some("ship it"), "with its verdict");

        let all = list_in(
            &journal,
            &Request {
                query: "includeArchived=true",
                ..Request::get("/decisions")
            },
        )
        .expect("list all");
        assert_eq!(all.body().decisions.len(), 3, "the archived one rejoins");
    }

    /// The type the route claims to answer, so a rename cannot silently change the contract.
    #[test]
    fn the_decision_type_is_the_one_the_journal_stores() {
        let parsed: Decision = serde_json::from_str(r#"{"id":"x","state":"open"}"#).expect("parse");
        assert_eq!(parsed.id, "x");
    }

    fn get_with(path: &'static str, query: &'static str) -> Request<'static> {
        let body: &'static Bytes = Box::leak(Box::new(Bytes::new()));
        Request {
            method: "GET",
            path,
            query,
            body,
            conditional: tab_atelier_api::Conditional::none(),
        }
    }

    fn reply_bytes(reply: &tab_atelier_api::Reply) -> Vec<u8> {
        match &reply.body {
            tab_atelier_api::marshal::ReplyBody::Bytes(bytes) => bytes.to_vec(),
            tab_atelier_api::marshal::ReplyBody::Stream(_) => panic!("unexpected stream"),
        }
    }

    fn header<'a>(reply: &'a tab_atelier_api::Reply, name: &str) -> Option<&'a str> {
        reply
            .headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }

    fn markdown_fixture() -> (Journal, TempDir) {
        let (journal, dir) = scratch();
        let reports = journal.outbox.join("reports");
        std::fs::create_dir_all(&reports).expect("outbox");
        std::fs::write(
            reports.join("report.md"),
            "# Bonjour\n\n**gras** [suite](suite.md)\n\n![logo](pic.png)\n",
        )
        .expect("write md");
        std::fs::write(reports.join("suite.md"), "# Suite\n").expect("write sibling");
        std::fs::write(
            reports.join("page.html"),
            "<!DOCTYPE html><html><body><h1>Page</h1><img src=\"pic.png\"><a href=\"suite.md\">s</a></body></html>",
        )
        .expect("write html");
        std::fs::write(reports.join("note.txt"), "plain text").expect("write txt");
        std::fs::write(
            reports.join("change.diff"),
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n",
        )
        .expect("write diff");
        (journal, dir)
    }

    #[test]
    fn decision_file_download_is_an_attachment_with_the_source_name() {
        let (journal, _dir) = markdown_fixture();
        let reply = file_in(
            &journal,
            &get_with("/decisions/file", "path=outbox/reports/report.md&download=1"),
        );
        assert_eq!(reply.status, 200);
        assert_eq!(header(&reply, "content-type"), Some("text/markdown; charset=utf-8"));
        assert_eq!(
            header(&reply, "content-disposition"),
            Some("attachment; filename=\"report.md\"")
        );
        assert!(reply_bytes(&reply).starts_with(b"# Bonjour"));
    }

    #[test]
    fn decision_view_renders_markdown_with_rewritten_links_and_toolbar() {
        let (journal, _dir) = markdown_fixture();
        let reply = view_in(
            &journal,
            &get_with("/decisions/view", "path=outbox/reports/report.md&token=tok"),
            "dsig",
        );
        assert_eq!(reply.status, 200);
        assert_eq!(header(&reply, "content-type"), Some("text/html; charset=utf-8"));
        let body = String::from_utf8(reply_bytes(&reply)).expect("utf8");
        assert!(body.contains("<strong>gras</strong>"));
        assert!(body.contains("/decisions/view?path=outbox%2Freports%2Fsuite.md"));
        assert!(body.contains("/decisions/file?path=outbox%2Freports%2Fpic.png"));
        assert!(body.contains("ta-tools"));
        assert!(body.contains("&amp;download=1"));
        assert!(body.contains("Download PDF"));
        assert!(body.contains("&amp;sig=dsig"));
    }

    #[test]
    fn decision_view_serves_html_documents_with_the_toolbar_injected() {
        let (journal, _dir) = markdown_fixture();
        let reply = view_in(
            &journal,
            &get_with("/decisions/view", "path=outbox/reports/page.html"),
            "dsig",
        );
        assert_eq!(reply.status, 200);
        let body = String::from_utf8(reply_bytes(&reply)).expect("utf8");
        assert!(body.contains("<h1>Page</h1>"));
        assert!(body.contains("ta-tools"));
        assert!(!body.contains("Download PDF"));
        assert!(body.contains("src=\"/decisions/file?path=outbox%2Freports%2Fpic.png"));
    }

    #[test]
    fn decision_view_redirects_non_documents_and_pdf_refuses_them() {
        let (journal, _dir) = markdown_fixture();
        let reply = view_in(
            &journal,
            &get_with("/decisions/view", "path=outbox/reports/note.txt"),
            "dsig",
        );
        assert_eq!(reply.status, 302);
        assert!(header(&reply, "location").is_some_and(|location| location.starts_with("/decisions/file?path=")));
        let reply = pdf_in(&journal, &get_with("/decisions/pdf", "path=outbox/reports/note.txt"));
        assert_eq!(reply.status, 415);
    }

    #[test]
    fn decision_view_renders_diff_documents_with_delta() {
        let (journal, _dir) = markdown_fixture();
        let reply = view_in(
            &journal,
            &get_with("/decisions/view", "path=outbox/reports/change.diff"),
            "dsig",
        );
        assert_eq!(reply.status, 200);
        let body = String::from_utf8(reply_bytes(&reply)).expect("utf8");
        assert!(body.contains("class=\"delta"));
        assert!(body.contains("new"));
        assert!(!body.contains("Download PDF"));
    }

    #[test]
    fn decision_pdf_renders_markdown_only_and_refuses_html_and_diff() {
        let (journal, _dir) = markdown_fixture();
        let query: &'static str = "path=outbox/reports/report.md";
        let reply = pdf_in(&journal, &get_with("/decisions/pdf", query));
        assert_eq!(reply.status, 200);
        assert_eq!(header(&reply, "content-type"), Some("application/pdf"));
        assert_eq!(
            header(&reply, "content-disposition"),
            Some("attachment; filename=\"report.pdf\"")
        );
        assert!(reply_bytes(&reply).starts_with(b"%PDF-"));
        for name in ["outbox/reports/page.html", "outbox/reports/change.diff"] {
            let query: &'static str = Box::leak(format!("path={name}").into_boxed_str());
            let reply = pdf_in(&journal, &get_with("/decisions/pdf", query));
            assert_eq!(reply.status, 415, "{name}");
        }
    }

    #[test]
    fn decision_document_routes_require_a_confined_path() {
        let (journal, _dir) = markdown_fixture();
        let reply = view_in(&journal, &get_with("/decisions/view", "path=../outside.md"), "dsig");
        assert_eq!(reply.status, 404);
        let reply = file_in(&journal, &get_with("/decisions/file", ""));
        assert_eq!(reply.status, 400);
    }
}
