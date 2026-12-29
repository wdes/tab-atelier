// SPDX-License-Identifier: MPL-2.0

//! Where the Kiosk's HTTP behaviour is pinned.
//!
//! Unit tests rather than integration tests, because the things worth checking
//! are not the public API: the socket loop, the hop deadlines and the
//! classification table are all `pub(crate)`. What is checked is what a CLIENT
//! meets, so each test stands up real loopback sockets and drives them — a test
//! that only calls the pieces would not see a status line built wrong or a
//! header dropped somewhere between them.

use std::fs;
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ureq::http::{Method, Request, Response, header};

use tab_atelier_catalog::Catalog;

use crate::config::{Config, HopTimeouts};
use crate::server::build;
use tab_atelier_decisions::Journal;

/// Factor the production deadlines are compressed by in these tests.
///
/// The deadlines exist to bound a remote that has stopped answering; keeping
/// them at their real values would make a test that trips one wait minutes.
const SCALE: u32 = 100;

/// Floor under a scaled deadline, so none becomes too tight to measure.
const MIN_DEADLINE: Duration = Duration::from_millis(100);

fn scaled(base: Duration) -> Duration {
    (base / SCALE).max(MIN_DEADLINE)
}

fn scaled_timeouts() -> HopTimeouts {
    let base = HopTimeouts::default();
    HopTimeouts {
        resolve: base.resolve.map(scaled),
        connect: base.connect.map(scaled),
        send_request: base.send_request.map(scaled),
        send_body: base.send_body.map(scaled),
        // Stays `None` however it is scaled: see the dedicated test below.
        recv_response: base.recv_response.map(scaled),
        recv_body: base.recv_body.map(scaled),
    }
}

/// A fresh state directory, with an empty outbox, for one test.
fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ta-kiosk-tests-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("outbox")).expect("make outbox");
    dir
}

/// A config with the journal and remotes under `state`.
fn test_config(state: &Path, token: Option<&str>) -> Config {
    Config {
        link_secret: "test-link-secret".to_owned(),
        bind: "127.0.0.1:0".parse().expect("a valid bind address"),
        journal: Journal {
            path: state.join("decisions.jsonl"),
            outbox: state.join("outbox"),
        },
        token: token.map(str::to_string),
        token_file: None,
        remotes: crate::remotes::Remotes {
            path: state.join("remotes.json"),
        },
        intentions: crate::intent::Intentions::new(state.join("intentions")).expect("intentions dir"),
        catalog: Catalog {
            path: state.join("catalog.jsonl"),
        },
        // The UI is served from disk, so the tests point at the crate's own
        // assets — the same files the packaged install ships.
        web_root: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets"),
    }
}

/// Launch the kiosk on a free port and return where it landed.
///
/// Rocket binds the port itself, so the port is picked first — a throwaway
/// listener on `:0`, read its number, let it go — and handed over through the
/// config. The small window where another process could take it is fine for a
/// test, and cheaper than threading a pre-bound listener into Rocket, which it
/// does not accept. The loop then waits for Rocket to answer, so a test never
/// races the server's own startup.
/// A fresh port, retried until Rocket actually binds it.
///
/// The obvious form — probe a free port by binding `:0`, read the number, drop the
/// listener, hand the number to Rocket — has a real race: the tests run
/// concurrently, and between the release and Rocket's own bind another test (or
/// another process) can take that port. `launch()` then fails, its error is
/// swallowed by the spawn, and the test hangs for five seconds and panics with
/// "the kiosk never came up" — a failure that names nothing and reproduces
/// nowhere.
///
/// Rocket 0.5 has no `launch_on(pre_bound_listener)` (that arrives in 0.6), so the
/// socket cannot be handed over directly. The honest fix is to retry the whole
/// probe-and-launch until one sticks, and to *look at* the launch error instead of
/// discarding it: a bind conflict is worth retrying, anything else is a real bug
/// and should be reported as itself.
async fn spawn_kiosk_with(mut cfg: Config) -> SocketAddr {
    /// How many times to re-probe. Each attempt is cheap; the failures are rare.
    const ATTEMPTS: usize = 8;

    let mut last: Option<String> = None;
    for _ in 0..ATTEMPTS {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("find a free port")
            .local_addr()
            .expect("a port")
            .port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("a bind address");
        cfg.bind = addr;

        // The launch future reports *why* it failed, and the reason decides whether
        // retrying is right. Keep it rather than dropping it on the floor.
        let (tx, mut rx) = tokio::sync::oneshot::channel::<String>();
        let to_launch = cfg.clone();
        tokio::spawn(async move {
            if let Err(e) = build(to_launch, scaled_timeouts()).launch().await {
                let _ = tx.send(e.to_string());
            }
        });

        // Wait for Rocket to answer, or for the launch to report a failure — whichever
        // comes first. Without racing the two, a lost port costs the full wait budget
        // before the retry even starts.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                return addr;
            }
            if let Ok(reason) = rx.try_recv() {
                last = Some(reason);
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                last = Some(format!("nothing listening at {addr} after 5s"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    panic!(
        "the kiosk never came up after {ATTEMPTS} attempts; last: {}",
        last.unwrap_or_else(|| "no reason reported".to_owned())
    );
}

/// A kiosk with its own uniquely-named state directory, no token.
async fn spawn_kiosk() -> SocketAddr {
    // A unique state dir per call: several tests run concurrently and each
    // `scratch_dir` wipes its directory, so a shared name would have one test
    // deleting another's state mid-run.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!("kiosk{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    spawn_kiosk_with(test_config(&scratch_dir(&name), None)).await
}

fn agent() -> ureq::Agent {
    // A 4xx/5xx is a status to assert on, not a transport error to raise.
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// One request through a fresh agent (so a test never reuses a pooled socket).
fn send(method: Method, addr: SocketAddr, path: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Response<ureq::Body> {
    let mut builder = Request::builder().method(method).uri(format!("http://{addr}{path}"));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    agent()
        .run(builder.body(body).expect("build request"))
        .expect("kiosk answered")
}

fn get(addr: SocketAddr, path: &str) -> Response<ureq::Body> {
    send(Method::GET, addr, path, &[], Vec::new())
}

fn body_bytes(mut resp: Response<ureq::Body>) -> Vec<u8> {
    let mut out = Vec::new();
    resp.body_mut().as_reader().read_to_end(&mut out).expect("read body");
    out
}

fn body_string(mut resp: Response<ureq::Body>) -> String {
    let mut out = String::new();
    resp.body_mut().as_reader().read_to_string(&mut out).expect("read body");
    out
}

/// The page and its assets come from this crate, with their content types, and
/// no daemon is needed to serve them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serves_the_embedded_assets_locally() {
    // Port 1: nothing is there, so anything proxied fails. The local fetches
    // must still answer, or the page would not render without a daemon.
    let addr = spawn_kiosk().await;

    let page = get(addr, "/");
    assert_eq!(page.status(), 200);
    assert!(
        page.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(body_string(page).to_ascii_lowercase().contains("<!doctype html"));

    let script = get(addr, "/assets/kiosk.js");
    assert_eq!(script.status(), 200);
    assert!(
        script.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    assert!(script.headers().contains_key(header::CACHE_CONTROL));
    assert!(body_string(script).len() > 1000);
}

/// The `recv_response` deadline must stay unarmed. ureq keeps that deadline
/// armed while the body is being read, so any value caps a stream's TOTAL life;
/// a body is bounded by the idle `recv_body` deadline instead.
#[test]
fn the_response_deadline_is_not_armed() {
    assert!(
        HopTimeouts::default().recv_response.is_none(),
        "recv_response must stay None or it would cap every streamed body's life"
    );
}

/// Every mounted route is either documented or explicitly exempt, and the
/// document is served.
///
/// This is the drift test, not a coverage percentage: a route added without an
/// `#[openapi]` and without an entry in `exempt` fails here, so the document
/// cannot silently fall behind the router. The server runs the same check at
/// boot; running it here means a broken document is a test failure with a
/// readable diff rather than a panic in production.
#[test]
fn the_openapi_document_covers_every_route() {
    let dir = scratch_dir("openapi");
    let cfg = test_config(&dir, Some("t"));
    let (routes, spec) = crate::routes::all();
    // `all()` returns the same route list the server mounts; build the rocket
    // from it so the check sees exactly what ships. The mount adds the document
    // route itself, so the mounted count is one more than `all()` returns.
    let rocket = crate::server::build(cfg, scaled_timeouts());
    assert_eq!(
        rocket.routes().count(),
        routes.len() + 1,
        "every route in all() is mounted, plus the document"
    );
    tab_atelier_api::assert_covers(&rocket, &spec, &crate::routes::exempt());
}

/// The document is reachable over HTTP, and it is the derived one — it names a
/// documented path, so a hand-written stub or an empty document would fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_openapi_document_is_served() {
    let addr = spawn_kiosk().await;
    let document = get(addr, "/openapi.json");
    assert_eq!(document.status(), 200);
    let body = body_string(document);
    assert!(body.contains("/kiosk/fleet"), "the document names a real route: {body}");
    assert!(body.contains("\"openapi\""), "and it is an OpenAPI document");
}

/// Encode a path for a query, the way a browser would.
fn urlencode(raw: &str) -> String {
    raw.replace('/', "%2F")
}

/// The board is behind the token, and a kiosk with no token lets nobody in.
///
/// The pane is the kiosk's own, so a refused request is a 401 here and never a
/// relay to the daemon — proving the guard is the kiosk's, not the daemon's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_decision_pane_requires_the_token() {
    let dir = scratch_dir("pane-auth");
    let addr = spawn_kiosk_with(test_config(&dir, Some("s3cret"))).await;

    let anon = get(addr, "/decisions");
    assert_eq!(anon.status(), 401, "no token is refused");

    let wrong = send(
        Method::GET,
        addr,
        "/decisions",
        &[("authorization", "Bearer nope")],
        vec![],
    );
    assert_eq!(wrong.status(), 401, "a wrong token is refused");

    let ok = send(
        Method::GET,
        addr,
        "/decisions",
        &[("authorization", "Bearer s3cret")],
        vec![],
    );
    assert_eq!(ok.status(), 200);
    assert!(body_string(ok).contains("\"decisions\""));

    // A kiosk with no token configured refuses everyone, not no one.
    let open_dir = scratch_dir("pane-notoken");
    let open = spawn_kiosk_with(test_config(&open_dir, None)).await;
    assert_eq!(get(open, "/decisions").status(), 401);
}

/// The whole board round-trips over HTTP: list, read, rule, serve a linked file,
/// and refuse everything that should be refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn the_board_is_read_and_ruled_through_http() {
    let dir = scratch_dir("pane-board");
    fs::write(
        dir.join("decisions.jsonl"),
        "{\"id\":\"a\",\"title\":\"Ship it?\"}\n{\"id\":\"b\",\"state\":\"archived\",\"title\":\"Old\"}\n",
    )
    .expect("write journal");
    fs::write(dir.join("outbox/note.md"), "# note\n\n**fort** [suite](suite.md)\n").expect("write note");
    fs::write(
        dir.join("outbox/page.html"),
        "<!DOCTYPE html><html><body><h1>Page</h1><p>texte</p></body></html>",
    )
    .expect("write html");
    fs::write(
        dir.join("outbox/change.diff"),
        "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n",
    )
    .expect("write diff");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;
    let auth = ("authorization", "Bearer t");

    // Open listed, archived hidden until asked for.
    let board = body_string(send(Method::GET, addr, "/decisions", &[auth], vec![]));
    assert!(board.contains("\"id\":\"a\""), "open decision listed: {board}");
    assert!(!board.contains("\"id\":\"b\""), "archived hidden by default");
    let all = body_string(send(
        Method::GET,
        addr,
        "/decisions?includeArchived=true",
        &[auth],
        vec![],
    ));
    assert!(all.contains("\"id\":\"b\""), "archived shown when asked");

    // A linked file is served from inside the outbox with its type...
    let note = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/file?path={}",
            urlencode(&dir.join("outbox/note.md").to_string_lossy())
        ),
        &[auth],
        vec![],
    );
    assert_eq!(note.status(), 200);
    assert!(body_string(note).starts_with("# note\n"));

    // The rendered viewer serves Markdown server-side, with the token carried
    // into the toolbar links (download + PDF).
    let viewed = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/view?path={}&token=t",
            urlencode(&dir.join("outbox/note.md").to_string_lossy())
        ),
        &[auth],
        vec![],
    );
    assert_eq!(viewed.status(), 200);
    assert!(
        viewed
            .headers()
            .get("content-type")
            .is_some_and(|v| v.to_str().unwrap_or("").contains("text/html"))
    );
    let viewed_body = body_string(viewed);
    assert!(viewed_body.contains("<h1>note</h1>"));
    assert!(viewed_body.contains("<strong>fort</strong>"));
    assert!(viewed_body.contains("/decisions/file?path="));
    assert!(viewed_body.contains("&amp;download=1"));
    assert!(viewed_body.contains("/decisions/pdf?path="));
    assert!(viewed_body.contains("&amp;sig="));
    assert!(viewed_body.contains("ta-tools"));

    // The baked-in document links are path-bound HMAC signatures: the file
    // link opens without a header, and the same sig cannot be replayed on the
    // viewer route.
    let note_path = "outbox/note.md".to_owned();
    let file_target = format!("/decisions/file?path={}&download=1", urlencode(&note_path));
    let file_link = crate::links::signed_kiosk_url("test-link-secret", "GET", &file_target);
    assert!(
        viewed_body.contains(&file_link.replace('&', "&amp;")),
        "signed file link present in document toolbar: {viewed_body}"
    );
    let opened = send(Method::GET, addr, &file_link, &[], vec![]);
    assert_eq!(opened.status(), 200, "path-bound link authorizes its own route");
    let replayed = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/view?path={}&sig={}",
            urlencode(&note_path),
            file_link.rsplit("sig=").next().unwrap_or("")
        ),
        &[],
        vec![],
    );
    assert_eq!(replayed.status(), 401, "a sig minted for another path is refused");
    let legacy = send(
        Method::GET,
        addr,
        &format!("/decisions/view?path={}&token=t", urlencode(&note_path)),
        &[],
        vec![],
    );
    assert_eq!(legacy.status(), 401, "legacy ?token= document links are broken");
    let html_file = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/file?path={}",
            urlencode(&dir.join("outbox/page.html").to_string_lossy())
        ),
        &[auth],
        vec![],
    );
    assert!(
        html_file
            .headers()
            .get("content-disposition")
            .is_some_and(|v| v.to_str().unwrap_or("").contains("attachment")),
        "active documents are always served as attachments"
    );

    // HTML documents are served as HTML with the toolbar injected.
    let page = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/view?path={}",
            urlencode(&dir.join("outbox/page.html").to_string_lossy())
        ),
        &[auth],
        vec![],
    );
    assert_eq!(page.status(), 200);
    let page_body = body_string(page);
    assert!(page_body.contains("<h1>Page</h1>"));
    assert!(page_body.contains("ta-tools"));
    assert!(!page_body.contains("Download PDF"));

    // Diff documents render as a plain preformatted block and show no PDF action.
    let diff = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/view?path={}",
            urlencode(&dir.join("outbox/change.diff").to_string_lossy())
        ),
        &[auth],
        vec![],
    );
    assert_eq!(diff.status(), 200);
    let diff_body = body_string(diff);
    assert!(diff_body.contains("class=\"delta"));
    assert!(diff_body.contains("new"));
    assert!(!diff_body.contains("Download PDF"));

    // The disk icon's raw attachment names the source file.
    let download = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/file?path={}&download=1",
            urlencode(&dir.join("outbox/note.md").to_string_lossy())
        ),
        &[auth],
        vec![],
    );
    assert_eq!(download.status(), 200);
    assert!(
        download
            .headers()
            .get("content-disposition")
            .is_some_and(|v| v.to_str().unwrap_or("").contains("attachment; filename=\"note.md\""))
    );

    // Markdown renders to a PDF attachment named after the source.
    let pdf = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/pdf?path={}",
            urlencode(&dir.join("outbox/note.md").to_string_lossy())
        ),
        &[auth],
        vec![],
    );
    assert_eq!(pdf.status(), 200);
    assert_eq!(
        pdf.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/pdf")
    );
    assert!(
        pdf.headers()
            .get("content-disposition")
            .is_some_and(|v| v.to_str().unwrap_or("").contains("filename=\"note.pdf\""))
    );
    assert!(body_bytes(pdf).starts_with(b"%PDF-"));
    // HTML and diff documents are refused by the PDF route.
    for name in ["page.html", "change.diff"] {
        let pdf = send(
            Method::GET,
            addr,
            &format!(
                "/decisions/pdf?path={}",
                urlencode(&dir.join("outbox").join(name).to_string_lossy())
            ),
            &[auth],
            vec![],
        );
        assert_eq!(pdf.status(), 415, "{name}");
    }

    // ... and a real file OUTSIDE the outbox is refused, so the guarantee is the
    // confinement and not the file's existence.
    let outside = send(
        Method::GET,
        addr,
        &format!(
            "/decisions/file?path={}",
            urlencode(&dir.join("decisions.jsonl").to_string_lossy())
        ),
        &[auth],
        vec![],
    );
    assert_eq!(outside.status(), 404, "a real file outside the outbox is still refused");

    // Read, then rule.
    let read = send(Method::POST, addr, "/decisions/a/read", &[auth], vec![]);
    assert_eq!(read.status(), 200);
    assert!(body_string(read).contains("\"state\":\"read\""));

    let ruled = send(
        Method::POST,
        addr,
        "/decisions/a/tranch",
        &[auth],
        br#"{"verdict":"ship"}"#.to_vec(),
    );
    assert_eq!(ruled.status(), 200);
    let ruled_body = body_string(ruled);
    assert!(ruled_body.contains("\"state\":\"tranched\""));
    assert!(ruled_body.contains("\"verdict\":\"ship\""));

    // Archive, then the card leaves the board.
    let archived = send(Method::POST, addr, "/decisions/a/archive", &[auth], vec![]);
    assert_eq!(archived.status(), 200);
    assert!(body_string(archived).contains("\"state\":\"archived\""));

    // An unknown id is a 404; a body that is not the expected JSON is a 400.
    let unknown = send(
        Method::POST,
        addr,
        "/decisions/zzz/tranch",
        &[auth],
        br#"{"verdict":"x"}"#.to_vec(),
    );
    assert_eq!(unknown.status(), 404);
    let junk = send(Method::POST, addr, "/decisions/a/tranch", &[auth], b"not json".to_vec());
    assert_eq!(junk.status(), 400);
}

/// The reports tab lists the outbox, newest first, and is behind the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reports_pane_lists_the_outbox() {
    let dir = scratch_dir("reports");
    fs::write(dir.join("outbox/audit-01.md"), "x").expect("write report");
    fs::write(dir.join("outbox/notes.txt"), "x").expect("write a non-report");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;
    let auth = ("authorization", "Bearer t");

    assert_eq!(get(addr, "/reports").status(), 401, "no token is refused");

    let listed = send(Method::GET, addr, "/reports", &[auth], vec![]);
    assert_eq!(listed.status(), 200);
    let body = body_string(listed);
    assert!(body.contains("\"reports\""), "the listing envelope: {body}");
    assert!(body.contains("audit-01.md"), "the markdown report is listed: {body}");
    assert!(!body.contains("notes.txt"), "a non-markdown file is not a report");
    assert!(body.contains("outbox/audit-01.md"), "path is how the page addresses it");
}

/// The intent tab records an intention and works it: list, view, ask, promote —
/// all behind the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_intent_pane_records_and_works_an_intention() {
    let dir = scratch_dir("intent");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;
    let auth = ("authorization", "Bearer t");

    assert_eq!(
        send(Method::POST, addr, "/intent", &[], br#"{"content":"x"}"#.to_vec()).status(),
        401,
        "no token is refused"
    );

    // Record one; its first line titles it, and the title becomes the slug.
    let recorded = send(
        Method::POST,
        addr,
        "/intent",
        &[auth],
        r#"{"content":"Décision congés\n\nThe team needs dates.\n"}"#.as_bytes().to_vec(),
    );
    assert_eq!(recorded.status(), 201, "a new intention is a 201");
    let body = body_string(recorded);
    assert!(
        body.contains("\"slug\":\"decision-conges\""),
        "slugged from the title: {body}"
    );

    // The list shows it; the view returns the whole file.
    let listed = body_string(send(Method::GET, addr, "/intent/list", &[auth], vec![]));
    assert!(listed.contains("decision-conges"), "the list has it: {listed}");
    let view = send(Method::GET, addr, "/intent/decision-conges", &[auth], vec![]);
    assert_eq!(view.status(), 200);
    assert!(
        body_string(view).contains("The team needs dates."),
        "the pitch is there"
    );

    // Ask appends a turn to the same file.
    let asked = send(
        Method::POST,
        addr,
        "/intent/decision-conges/ask",
        &[auth],
        br#"{"text":"what dates?"}"#.to_vec(),
    );
    assert_eq!(asked.status(), 200);
    assert!(body_string(asked).contains("### Question"), "the turn is a heading");

    // Promote moves it to the ready pool — a move, not a flag.
    let promoted = send(Method::POST, addr, "/intent/decision-conges/promote", &[auth], vec![]);
    assert_eq!(promoted.status(), 200);
    assert!(
        dir.join("intentions/READY-intentions/decision-conges.md").is_file(),
        "promote moves the file into the ready pool"
    );

    // An empty intention is a 400; an unknown slug a 404.
    assert_eq!(
        send(Method::POST, addr, "/intent", &[auth], br#"{"content":"   "}"#.to_vec()).status(),
        400
    );
    assert_eq!(send(Method::GET, addr, "/intent/nope", &[auth], vec![]).status(), 404);
}

/// The catalog tab loads: the Kiosk serves the read-model rather than relaying
/// to a daemon that has no such route — where the daemon's auth gate would
/// answer 401, reading as "your token is wrong" for a route that is not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_catalog_pane_serves_the_read_model() {
    let dir = scratch_dir("catalog");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;
    let auth = ("authorization", "Bearer t");
    let json = [("authorization", "Bearer t"), ("content-type", "application/json")];

    assert_eq!(get(addr, "/catalog/list").status(), 401, "still behind the token");

    // Empty to start: the read-model the page expects, both keys present.
    let listed = body_string(send(Method::GET, addr, "/catalog/list", &[auth], vec![]));
    assert!(listed.contains("\"retired\":[]"), "the read-model: {listed}");
    assert!(listed.contains("\"skills\":[]"), "empty but shaped: {listed}");

    // Add a skill — this is the whole point: authoring by hand.
    let edit = send(
        Method::POST,
        addr,
        "/catalog/review/edit",
        &json,
        br#"{"prompt":"review the diff","specialty":"reviewer"}"#.to_vec(),
    );
    assert_eq!(edit.status(), 200, "{}", body_string(edit));
    let body = body_string(send(Method::GET, addr, "/catalog/list", &[auth], vec![]));
    assert!(body.contains("\"skill\":\"review\""), "the skill is listed: {body}");
    assert!(body.contains("\"promptVersion\":1"), "at version 1: {body}");

    // A stale promptVersion is a 409 (two editors cannot silently clobber).
    let stale = send(
        Method::POST,
        addr,
        "/catalog/review/edit",
        &json,
        br#"{"prompt":"x","promptVersion":0}"#.to_vec(),
    );
    assert_eq!(stale.status(), 409, "a stale version conflicts");

    // An empty prompt is a 409 too.
    let blank = send(
        Method::POST,
        addr,
        "/catalog/review/edit",
        &json,
        br#"{"prompt":"   "}"#.to_vec(),
    );
    assert_eq!(blank.status(), 409, "no prompt is not a skill");

    // Delete hides it; includeDeleted shows the tombstone; restore brings it back.
    assert_eq!(
        send(Method::POST, addr, "/catalog/review/delete", &[auth], vec![]).status(),
        200
    );
    assert!(!body_string(send(Method::GET, addr, "/catalog/list", &[auth], vec![])).contains("review"));
    assert!(
        body_string(send(
            Method::GET,
            addr,
            "/catalog/list?includeDeleted=true",
            &[auth],
            vec![]
        ))
        .contains("\"deleted\":true"),
        "the tombstone shows when asked for"
    );
    assert_eq!(
        send(Method::POST, addr, "/catalog/review/restore", &[auth], vec![]).status(),
        200
    );
    assert!(body_string(send(Method::GET, addr, "/catalog/list", &[auth], vec![])).contains("review"));

    // An unknown skill is a 404.
    assert_eq!(
        send(Method::POST, addr, "/catalog/nope/delete", &[auth], vec![]).status(),
        404
    );
}

/// A Kiosk path reached with the wrong method is a 405 with an `Allow` header,
/// not a relay to the daemon's misleading 401.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_method_on_a_pane_is_a_405_not_a_relay() {
    let dir = scratch_dir("405");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;

    // No token needed: a method error is not data, so it is answered before the
    // gate — and never handed to a daemon that is not listening here.
    let resp = send(Method::GET, addr, "/intent", &[], vec![]);
    assert_eq!(resp.status(), 405);
    assert_eq!(
        resp.headers()[header::ALLOW].to_str().unwrap(),
        "POST",
        "the Allow header names what the route does answer"
    );
}

/// The fleet view — the landing page's data — is behind the token and, with no
/// remotes configured, is an empty list rather than an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fleet_lists_every_server_behind_the_token() {
    let dir = scratch_dir("fleet");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;
    let auth = ("authorization", "Bearer t");

    assert_eq!(get(addr, "/kiosk/fleet").status(), 401, "the fleet is behind the token");

    let listed = send(Method::GET, addr, "/kiosk/fleet", &[auth], vec![]);
    assert_eq!(listed.status(), 200);
    let body = body_string(listed);
    assert!(body.contains("\"servers\""), "the fleet envelope: {body}");
}

/// The servers can be added, listed and forgotten through the Kiosk's own API —
/// and the remote's token never comes back to the browser. The Kiosk is what
/// holds it, so it is the Kiosk, not a page, that reaches the fleet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remotes_are_managed_server_side() {
    let dir = scratch_dir("remotes");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;
    let auth = ("authorization", "Bearer t");

    assert_eq!(
        get(addr, "/kiosk/remotes").status(),
        401,
        "the remote list is behind the token"
    );

    // Add a server. Point it at a closed port so the later reach fails fast.
    let added = send(
        Method::POST,
        addr,
        "/kiosk/remotes",
        &[auth],
        br#"{"label":"build-box","url":"http://127.0.0.1:1","token":"remote-secret"}"#.to_vec(),
    );
    assert_eq!(added.status(), 201);
    let added_body = body_string(added);
    assert!(
        added_body.contains("build-box"),
        "the added server comes back: {added_body}"
    );
    assert!(
        !added_body.contains("remote-secret"),
        "the remote's token must not be echoed: {added_body}"
    );
    let added_json: serde_json::Value = serde_json::from_str(&added_body).expect("the reply is JSON");
    let id = added_json["remote"]["id"]
        .as_str()
        .expect("the new remote has an id")
        .to_string();

    // The list redacts the token; the file on disk holds it.
    let listed = body_string(send(Method::GET, addr, "/kiosk/remotes", &[auth], vec![]));
    assert!(listed.contains("build-box"));
    assert!(
        listed.contains("\"has_token\":true"),
        "the list says a token is set: {listed}"
    );
    assert!(!listed.contains("remote-secret"), "the list never carries the token");
    let on_disk = fs::read_to_string(dir.join("remotes.json")).expect("read remotes");
    assert!(on_disk.contains("remote-secret"), "the token IS stored, server-side");

    // A malformed add is a 400.
    let bad = send(
        Method::POST,
        addr,
        "/kiosk/remotes",
        &[auth],
        br#"{"label":"","url":"not-a-url"}"#.to_vec(),
    );
    assert_eq!(bad.status(), 400);

    // Reaching the server fails closed: a 502, naming nothing internal.
    let unreachable = send(Method::GET, addr, &format!("/kiosk/remotes/{id}/tabs"), &[auth], vec![]);
    assert_eq!(unreachable.status(), 502, "a down remote is a 502, not a hang");
    assert!(body_string(unreachable).contains("remote_unreachable"));

    // Forget it.
    let removed = send(
        Method::POST,
        addr,
        &format!("/kiosk/remotes/{id}/remove"),
        &[auth],
        vec![],
    );
    assert_eq!(removed.status(), 200);
    let after = body_string(send(Method::GET, addr, "/kiosk/remotes", &[auth], vec![]));
    assert!(!after.contains("build-box"), "the server is gone: {after}");
}

/// A stub daemon on an ephemeral port answers the share mint the kiosk asks
/// before it redirects the browser — so the redirect can be asserted without a
/// real remote, and the kiosk really calls `url` (the stub).
fn stub_remote() -> u16 {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("stub bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"rw_path":"/tabs/by-id/t1/view?token=share-token"}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    port
}

/// GET that does not follow the redirect — the viewer link is a 302 to another host.
fn send_unfollowed(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Response<ureq::Body> {
    let no_follow = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .new_agent();
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(format!("http://{addr}{path}"));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    no_follow
        .run(builder.body(Vec::new()).expect("build request"))
        .expect("kiosk answered")
}

/// A remote can carry a browser-facing base URL, told apart from the address
/// the Kiosk calls: the browser is sent to `public_url`, the Kiosk keeps
/// calling `url`. The server's tab link is a 302 to the remote's terminal
/// viewer; when the operator reaches that remote through a tunnel, that 302
/// must point at the tunnel, not at the loopback address the Kiosk uses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_sends_the_browser_to_its_public_url() {
    let dir = scratch_dir("public-url");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;
    let auth = ("authorization", "Bearer t");
    let port = stub_remote();

    // Add a remote with a public URL, pointing its API at the stub.
    let added_body = send(
        Method::POST,
        addr,
        "/kiosk/remotes",
        &[auth],
        format!(
            r#"{{"label":"home2","url":"http://127.0.0.1:{port}","token":"s","public_url":"https://box.example/"}}"#
        )
        .into_bytes(),
    );
    assert_eq!(added_body.status(), 201, "{}", body_string(added_body));
    let json: serde_json::Value = serde_json::from_str(&body_string(added_body)).expect("json");
    let id = json["remote"]["id"].as_str().expect("id").to_string();
    assert_eq!(
        json["remote"]["public_url"], "https://box.example",
        "the trailing slash is trimmed"
    );

    // The viewer redirect goes to the public URL, and mints through the api URL.
    let view = send_unfollowed(addr, &format!("/kiosk/remotes/{id}/tabs/t1/view"), &[auth]);
    assert_eq!(view.status(), 302, "the viewer link is a redirect");
    let location = view
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        location, "https://box.example/tabs/by-id/t1/view?token=share-token",
        "the browser is sent to the public URL, not to the api url"
    );

    // Clearing it sends the browser back to the API url (the stub).
    let cleared = send(
        Method::POST,
        addr,
        &format!("/kiosk/remotes/{id}/public-url"),
        &[auth],
        br#"{"public_url":""}"#.to_vec(),
    );
    assert_eq!(cleared.status(), 200, "{}", body_string(cleared));
    let view = send_unfollowed(addr, &format!("/kiosk/remotes/{id}/tabs/t1/view"), &[auth]);
    let location = view
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        location,
        format!("http://127.0.0.1:{port}/tabs/by-id/t1/view?token=share-token"),
        "no public URL: the browser goes to the api url"
    );
}

/// The browser-facing URL is validated: http(s) or empty, at add time and on
/// the edit route; an unknown remote is a 404.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_public_url_is_validated() {
    let dir = scratch_dir("public-url-check");
    let addr = spawn_kiosk_with(test_config(&dir, Some("t"))).await;
    let auth = ("authorization", "Bearer t");

    let bad_add = send(
        Method::POST,
        addr,
        "/kiosk/remotes",
        &[auth],
        br#"{"label":"bad","url":"http://127.0.0.1:1","token":"s","public_url":"box.example"}"#.to_vec(),
    );
    assert_eq!(bad_add.status(), 400, "a bare host is not a browser URL");

    let added = send(
        Method::POST,
        addr,
        "/kiosk/remotes",
        &[auth],
        br#"{"label":"ok","url":"http://127.0.0.1:1","token":"s"}"#.to_vec(),
    );
    assert_eq!(added.status(), 201, "{}", body_string(added));
    let json: serde_json::Value = serde_json::from_str(&body_string(added)).expect("json");
    let id = json["remote"]["id"].as_str().expect("id").to_string();
    assert!(json["remote"].get("public_url").is_none(), "absent when not set");

    let bad_set = send(
        Method::POST,
        addr,
        &format!("/kiosk/remotes/{id}/public-url"),
        &[auth],
        br#"{"public_url":"ftp://box.example"}"#.to_vec(),
    );
    assert_eq!(bad_set.status(), 400);

    let unknown = send(
        Method::POST,
        addr,
        "/kiosk/remotes/nope/public-url",
        &[auth],
        br#"{"public_url":"https://x.example"}"#.to_vec(),
    );
    assert_eq!(unknown.status(), 404);
}
