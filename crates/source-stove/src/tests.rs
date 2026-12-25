// SPDX-License-Identifier: MPL-2.0

#![allow(
    clippy::too_many_lines,
    clippy::significant_drop_tightening,
    clippy::needless_pass_by_value
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rocket::http::{ContentType, Header, Method, Status};
use rocket::local::blocking::Client;
use serde_json::{Value, json};

use crate::auth::SessionKey;
use crate::data::{DataStore, ImapAccount, ImapFolder, RepoCounts, Repository, Source};
use crate::events::{EmailEvent, EventAction, EventRoute, EventRouter};
use crate::providers::{EmailHeaders, EmailSignal, ProviderCounts, ProviderRegistry};
use crate::server::{AppState, build_rocket};
use crate::users::{UserStore, validate_username};
use crate::util::random_hex;
use crate::{service, test_support};

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn user_store_hashes_passwords_and_manages_accounts() {
    let dir = test_support::ScratchDir::new("users");
    let path = dir.path().join("users.json");
    let mut store = UserStore::load(&path).unwrap();
    assert!(store.list().is_empty());

    store.add("alice", "correct horse").unwrap();
    assert!(store.add("alice", "another password").is_err());
    assert!(store.add("bob", "short").is_err());
    assert!(validate_username("bad name").is_err());
    assert!(validate_username("good.name-1").is_ok());

    let alice = store.get("alice").unwrap();
    assert_ne!(alice.password_hash, "correct horse");
    assert!(alice.password_hash.starts_with("$argon2"));
    assert!(store.verify("alice", "correct horse").is_some());
    assert!(store.verify("alice", "wrong password").is_none());
    assert!(store.verify("nobody", "correct horse").is_none());

    store.save().unwrap();
    let loaded = UserStore::load(&path).unwrap();
    assert_eq!(loaded.list().len(), 1);
    assert!(loaded.verify("alice", "correct horse").is_some());

    let first_version = loaded.get("alice").unwrap().session_version.clone();
    let mut changed = loaded;
    changed.set_password("alice", "new password").unwrap();
    assert_ne!(changed.get("alice").unwrap().session_version, first_version);
    assert!(changed.verify("alice", "correct horse").is_none());
    assert!(changed.verify("alice", "new password").is_some());

    changed.set_disabled("alice", true).unwrap();
    assert!(changed.verify("alice", "new password").is_none());
    changed.set_disabled("alice", false).unwrap();
    assert!(changed.verify("alice", "new password").is_some());

    changed.remove("alice").unwrap();
    assert!(changed.list().is_empty());
    assert!(changed.remove("alice").is_err());
}

#[test]
fn session_cookies_verify_expire_and_reject_tampering() {
    let dir = test_support::ScratchDir::new("auth");
    let key_path = dir.path().join("session.key");
    let key = SessionKey::load_or_create(&key_path).unwrap();
    let token = key.issue("alice", "version-1").unwrap();
    let claims = key.verify(&token).unwrap();
    assert_eq!(claims.username, "alice");
    assert_eq!(claims.session_version, "version-1");

    let tampered = format!("{}x", &token[..token.len() - 1]);
    assert!(key.verify(&tampered).is_none());
    assert!(key.verify("not-a-token").is_none());

    let expired = key.issue_at("alice", "version-1", 1).unwrap();
    assert!(key.verify(&expired).is_none());

    let cookie = crate::auth::session_cookie(&token);
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("SameSite=Lax"));
    assert!(crate::auth::clear_session_cookie().contains("Max-Age=0"));

    // Reloading gets the same persisted key.
    let reloaded = SessionKey::load_or_create(&key_path).unwrap();
    assert!(reloaded.verify(&token).is_some());
}

#[test]
fn data_store_roundtrips_and_views_hide_secrets() {
    let dir = test_support::ScratchDir::new("data");
    let path = dir.path().join("data.json");
    let mut store = DataStore::load(&path).unwrap();
    assert!(store.user("alice").is_none());

    let source = Source {
        id: "source-1".to_owned(),
        provider: "github".to_owned(),
        label: "Work".to_owned(),
        base_url: "https://github.com".to_owned(),
        username: "alice".to_owned(),
        token: "super-secret-token".to_owned(),
        created_at: 10,
        last_sync_at: Some(20),
        last_error: None,
    };
    let repository = Repository {
        id: "source-1:101".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: Some("A widget".to_owned()),
        web_url: "https://github.com/acme/widget".to_owned(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        project_id: None,
        counts: RepoCounts {
            issues: Some(2),
            open_prs: Some(1),
            refreshed_at: Some(30),
            error: None,
        },
        last_event_at: None,
    };
    let user = store.user_mut("alice");
    user.sources.push(source);
    user.repositories.push(repository);
    user.imap_accounts.push(crate::data::ImapAccount {
        id: "imap-1".to_owned(),
        label: "Mail".to_owned(),
        host: "imap.example.com".to_owned(),
        port: 993,
        security: "tls".to_owned(),
        username: "alice".to_owned(),
        password: "mail-password-secret".to_owned(),
        folders: vec![ImapFolder {
            path: "INBOX".to_owned(),
            name: "INBOX".to_owned(),
            selected: true,
            last_uid: 42,
            uid_validity: Some(7),
        }],
        created_at: 10,
        last_polled_at: None,
        last_error: None,
    });
    store.save().unwrap();

    let loaded = DataStore::load(&path).unwrap();
    let user = loaded.user("alice").unwrap();
    assert_eq!(user.sources[0].token, "super-secret-token");
    assert_eq!(user.repositories[0].counts.issues, Some(2));

    let source_json =
        serde_json::to_string(&crate::data::SourceView::new(&user.sources[0], "GitHub".to_owned(), 1)).unwrap();
    assert!(!source_json.contains("super-secret-token"));
    assert!(source_json.contains("\"token_set\":true"));

    let imap_json = serde_json::to_string(&crate::data::ImapAccountView::new(&user.imap_accounts[0])).unwrap();
    assert!(!imap_json.contains("mail-password-secret"));
}

#[test]
fn email_headers_unfold_and_provider_headers_are_recognised() {
    let headers = EmailHeaders::parse(
        b"List-ID: acme/widget <widget.acme.github.com>\r\nX-GitHub-Event: pull_request\r\nX-GitLab-Project-Path:\r\n  group/sub/app\r\nX-Gitea-Repository-Path: acme/widget\r\nX-Gitea-Event: issues\r\n",
    );
    assert_eq!(headers.get("list-id"), Some("acme/widget <widget.acme.github.com>"));
    assert_eq!(headers.get("x-gitlab-project-path"), Some("group/sub/app"));
    assert_eq!(headers.get("x-gitea-repository-path"), Some("acme/widget"));
    assert_eq!(headers.get("missing"), None);

    let registry = ProviderRegistry::builtin();
    let github = registry.match_email(&headers).unwrap();
    assert_eq!(github.provider, "github");
    assert_eq!(github.repo_path, "acme/widget");
    assert_eq!(github.event_type.as_deref(), Some("pull_request"));

    let gitea_headers = EmailHeaders::parse(b"X-Gitea-Repository-Path: acme/widget\nX-Gitea-Event: issues\n");
    let gitea = registry.match_email(&gitea_headers).unwrap();
    assert_eq!(gitea.provider, "gitea");
    assert_eq!(gitea.repo_path, "acme/widget");
    assert_eq!(gitea.event_type.as_deref(), Some("issues"));

    let gitlab_headers =
        EmailHeaders::parse(b"X-GitLab-Project-Path: group/sub/app\nX-GitLab-Event: Merge Request Hook\n");
    let gitlab = registry.match_email(&gitlab_headers).unwrap();
    assert_eq!(gitlab.provider, "gitlab");
    assert_eq!(gitlab.repo_path, "group/sub/app");
    assert_eq!(gitlab.event_type.as_deref(), Some("Merge Request Hook"));

    // Fallback to the bracketed List-ID form and quoted path form.
    let fallback = EmailHeaders::from_pairs(&[("List-ID", "<widget.acme.github.com>")]);
    assert_eq!(
        registry.match_email(&fallback).map(|signal| signal.repo_path),
        Some("acme/widget".to_owned())
    );
    let quoted = EmailHeaders::from_pairs(&[("List-ID", "\"acme/widget\" <widget.acme.github.com>")]);
    assert_eq!(
        registry.match_email(&quoted).map(|signal| signal.repo_path),
        Some("acme/widget".to_owned())
    );
    assert!(registry.match_email(&EmailHeaders::default()).is_none());
}

#[test]
fn event_router_allows_future_event_types_to_be_filtered() {
    let signal = EmailSignal {
        provider: "github".to_owned(),
        repo_path: "acme/widget".to_owned(),
        event_type: Some("pull_request".to_owned()),
    };
    let event = EmailEvent::new("account", "INBOX", 10, signal, EmailHeaders::default());
    let mut router = EventRouter::default_routes();
    assert_eq!(router.actions_for(&event), vec![EventAction::RefreshCounts]);

    router.add_route(EventRoute {
        name: "pull-requests-only",
        accepts: Box::new(|event| event.event_type.as_deref() == Some("pull_request")),
        action: EventAction::RefreshCounts,
    });
    assert_eq!(router.actions_for(&event).len(), 2);

    let issue_signal = EmailSignal {
        provider: "github".to_owned(),
        repo_path: "acme/widget".to_owned(),
        event_type: Some("issues".to_owned()),
    };
    let issue_event = EmailEvent::new("account", "INBOX", 11, issue_signal, EmailHeaders::default());
    assert_eq!(router.actions_for(&issue_event).len(), 1);
}

struct FakeImap {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeImap {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => serve_imap_connection(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for FakeImap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_imap_line(stream: &mut TcpStream) -> Option<String> {
    let mut line = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    return Some(String::from_utf8_lossy(&line).into_owned());
                }
            }
        }
    }
}

fn serve_imap_connection(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    if stream.write_all(b"* OK fake IMAP ready\r\n").is_err() {
        return;
    }
    while let Some(line) = read_imap_line(&mut stream) {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.split_whitespace();
        let Some(tag) = parts.next() else { break };
        let command = parts.next().unwrap_or_default().to_ascii_uppercase();
        let written = match command.as_str() {
            "LOGIN" => write!(stream, "{tag} OK LOGIN completed\r\n"),
            "LIST" => write!(
                stream,
                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren) \"/\" \"Work/Mail\"\r\n{tag} OK LIST completed\r\n"
            ),
            "SELECT" => write!(
                stream,
                "* FLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft)\r\n* 2 EXISTS\r\n* OK [UIDVALIDITY 7] UIDs valid\r\n* OK [UIDNEXT 12] Predicted next UID\r\n{tag} OK [READ-WRITE] SELECT completed\r\n"
            ),
            "UID" => {
                let subcommand = parts.next().unwrap_or_default().to_ascii_uppercase();
                if subcommand == "SEARCH" {
                    write!(stream, "* SEARCH 10 11\r\n{tag} OK SEARCH completed\r\n")
                } else if subcommand == "FETCH" {
                    let headers = [
                        (
                            10_u32,
                            "List-ID: acme/widget <widget.acme.github.com>\r\nX-GitHub-Event: issues\r\n\r\n",
                        ),
                        (
                            11_u32,
                            "X-Gitea-Repository-Path: acme/widget\r\nX-Gitea-Event: pull_request\r\n\r\n",
                        ),
                    ];
                    let mut result = std::io::Result::Ok(());
                    for (index, (uid, header)) in headers.iter().enumerate() {
                        if let Err(error) = write!(
                            stream,
                            "* {seq} FETCH (UID {uid} BODY[HEADER] {{{len}}}\r\n{header})\r\n",
                            seq = index + 1,
                            uid = uid,
                            len = header.len(),
                            header = header
                        ) {
                            result = Err(error);
                            break;
                        }
                    }
                    if result.is_ok() {
                        write!(stream, "{tag} OK FETCH completed\r\n")
                    } else {
                        result
                    }
                } else {
                    write!(stream, "{tag} BAD unsupported UID command\r\n")
                }
            }
            "LOGOUT" => {
                let _ = write!(stream, "* BYE Logging out\r\n{tag} OK LOGOUT completed\r\n");
                break;
            }
            _ => write!(stream, "{tag} BAD unknown command\r\n"),
        };
        if written.is_err() {
            break;
        }
    }
}

#[test]
fn imap_connector_lists_folders_baselines_and_fetches_new_headers() {
    let server = FakeImap::start();
    let account = ImapAccount {
        id: "imap-test".to_owned(),
        label: "Test".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: server.port,
        security: "plain".to_owned(),
        username: "alice".to_owned(),
        password: "secret".to_owned(),
        folders: Vec::new(),
        created_at: 1,
        last_polled_at: None,
        last_error: None,
    };
    let folders = crate::imap::list_folders(&account).unwrap();
    let paths = folders.iter().map(|folder| folder.path.as_str()).collect::<Vec<_>>();
    assert_eq!(paths, vec!["INBOX", "Work/Mail"]);
    assert_eq!(folders[1].name, "Mail");

    let (baseline, validity) = crate::imap::folder_baseline(&account, "INBOX").unwrap();
    assert_eq!(baseline, 11);
    assert_eq!(validity, Some(7));

    let mut watched = account;
    watched.folders = vec![ImapFolder {
        path: "INBOX".to_owned(),
        name: "INBOX".to_owned(),
        selected: true,
        last_uid: 9,
        uid_validity: Some(7),
    }];
    let polled = crate::imap::poll_account(&watched).unwrap();
    let folder = &polled.folders[0];
    assert!(!folder.reset);
    assert_eq!(folder.highest_uid, 11);
    assert_eq!(folder.emails.len(), 2);
    assert_eq!(folder.emails[0].uid, 10);
    let registry = ProviderRegistry::builtin();
    let github = registry.match_email(&folder.emails[0].headers).unwrap();
    assert_eq!(github.provider, "github");
    assert_eq!(github.repo_path, "acme/widget");
    let gitea = registry.match_email(&folder.emails[1].headers).unwrap();
    assert_eq!(gitea.provider, "gitea");
    assert_eq!(gitea.repo_path, "acme/widget");

    watched.folders[0].last_uid = 11;
    let no_new = crate::imap::poll_account(&watched).unwrap();
    assert!(no_new.folders[0].emails.is_empty());
    assert_eq!(no_new.folders[0].highest_uid, 11);

    watched.folders[0].last_uid = 9;
    watched.folders[0].uid_validity = Some(99);
    let reset = crate::imap::poll_account(&watched).unwrap();
    assert!(reset.folders[0].reset);
    assert!(reset.folders[0].emails.is_empty());
    assert_eq!(reset.folders[0].highest_uid, 11);
    assert_eq!(reset.folders[0].uid_validity, Some(7));
}

#[test]
fn committed_vite_assets_are_complete_and_served() {
    let web_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
    let index = std::fs::read_to_string(web_root.join("index.html")).unwrap();
    assert!(index.contains("/vite/"));
    let mut referenced = 0;
    for quote_part in index.split('"') {
        if let Some(relative) = quote_part.strip_prefix("/vite/") {
            referenced += 1;
            let asset = web_root.join("vite").join(relative);
            assert!(asset.is_file(), "missing built asset {}", asset.display());
            let bytes = std::fs::read(&asset).unwrap();
            assert!(!bytes.is_empty());
            assert!(bytes.iter().all(|byte| *byte < 128), "non-ASCII asset");
        }
    }
    assert!(referenced >= 2);

    let dir = test_support::ScratchDir::new("assets");
    let state = Arc::new(AppState::new(dir.path().join("state"), web_root).unwrap());
    let rocket = build_rocket(state, "127.0.0.1:0".parse().unwrap());
    let client = Client::tracked(rocket).unwrap();
    let response = client.get("/").dispatch();
    assert_eq!(response.status(), Status::Ok);
    let body = response.into_string().unwrap();
    assert!(body.contains("/vite/"));
    let response = client.get("/sources").dispatch();
    assert_eq!(response.status(), Status::Ok);
    let response = client.get("/vite/missing.js").dispatch();
    assert_eq!(response.status(), Status::NotFound);
}

// ---------------------------------------------------------------------------
// Mock HTTP server for provider and API tests
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

#[derive(Debug, Clone)]
struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockResponse {
    fn json(body: Value) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_thread = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        handle_connection(stream, &*handler, &requests_thread);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    handler: &dyn Fn(&RecordedRequest) -> MockResponse,
    requests: &Mutex<Vec<RecordedRequest>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                bytes.extend_from_slice(&chunk[..read]);
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let request = RecordedRequest { method, path, headers };
    let response = handler(&request);
    requests.lock().unwrap().push(request);
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Response",
    };
    let mut output = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\n",
        response.status
    );
    for (name, value) in &response.headers {
        let _ = write!(output, "{name}: {value}\r\n");
    }
    let _ = write!(
        output,
        "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.body.len(),
        response.body
    );
    let _ = stream.write_all(output.as_bytes());
    let _ = stream.flush();
}

fn github_mock() -> MockServer {
    MockServer::start(|request| {
        if request.path.starts_with("/api/v3/user/repos") {
            MockResponse::json(json!([
                {
                    "id": 101,
                    "full_name": "acme/widget",
                    "name": "widget",
                    "description": "A useful widget",
                    "html_url": "https://github.test/acme/widget",
                    "default_branch": "main",
                    "archived": false
                },
                {
                    "id": 102,
                    "full_name": "acme/archived",
                    "name": "archived",
                    "description": "Old",
                    "html_url": "https://github.test/acme/archived",
                    "default_branch": "main",
                    "archived": true
                }
            ]))
        } else if request.path.starts_with("/api/v3/search/issues") && request.path.contains("is%3Aissue") {
            MockResponse::json(json!({ "total_count": 5 }))
        } else if request.path.starts_with("/api/v3/search/issues") && request.path.contains("is%3Apr") {
            MockResponse::json(json!({ "total_count": 2 }))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: json!({ "error": "not found" }).to_string(),
            }
        }
    })
}

fn gitlab_mock() -> MockServer {
    MockServer::start(|request| {
        if request.path.starts_with("/api/v4/projects?") {
            MockResponse::json(json!([{
                "id": 7,
                "path_with_namespace": "team/app",
                "name": "app",
                "description": "GitLab app",
                "web_url": "https://gitlab.test/team/app",
                "default_branch": "main",
                "archived": false
            }]))
        } else if request.path.starts_with("/api/v4/projects/7/issues") {
            MockResponse::json(json!([])).with_header("X-Total", "4")
        } else if request.path.starts_with("/api/v4/projects/7/merge_requests") {
            MockResponse::json(json!([])).with_header("X-Total", "1")
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    })
}

fn gitea_mock() -> MockServer {
    MockServer::start(|request| {
        if request.path.starts_with("/api/v1/user/repos") {
            MockResponse::json(json!([{
                "id": 9,
                "full_name": "org/tool",
                "name": "tool",
                "description": "Gitea tool",
                "html_url": "https://gitea.test/org/tool",
                "default_branch": "main",
                "archived": false
            }]))
        } else if request.path.starts_with("/api/v1/repos/org/tool/issues") && request.path.contains("type=issues") {
            MockResponse::json(json!([])).with_header("X-Total-Count", "6")
        } else if request.path.starts_with("/api/v1/repos/org/tool/issues") && request.path.contains("type=pulls") {
            MockResponse::json(json!([])).with_header("X-Total-Count", "3")
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    })
}

fn source_for(provider: &str, base_url: &str) -> Source {
    Source {
        id: format!("source-{provider}"),
        provider: provider.to_owned(),
        label: format!("{provider} test"),
        base_url: base_url.to_owned(),
        username: "alice".to_owned(),
        token: format!("unit-{}", random_hex(4).unwrap()),
        created_at: 1,
        last_sync_at: None,
        last_error: None,
    }
}

#[test]
fn provider_layers_list_repositories_and_fetch_counts() {
    let registry = ProviderRegistry::builtin();
    let descriptors = registry.descriptors();
    assert_eq!(descriptors.len(), 3);
    let ids = descriptors.iter().map(|item| item.id.as_str()).collect::<Vec<_>>();
    assert!(ids.contains(&"github"));
    assert!(ids.contains(&"gitlab"));
    assert!(ids.contains(&"gitea"));

    // GitHub
    let github = github_mock();
    let source = source_for("github", &github.base_url);
    let provider = registry.get("github").unwrap();
    let repos = provider.list_repositories(&source).unwrap();
    assert_eq!(repos.len(), 2);
    assert_eq!(repos[0].path, "acme/widget");
    assert!(!repos[0].archived);
    assert!(repos[1].archived);
    let requests = github.requests();
    assert!(requests.iter().all(|request| request.method == "GET"));
    assert!(
        requests
            .iter()
            .all(|request| request.header("authorization") == Some(&format!("Bearer {}", source.token)))
    );
    let stored = Repository {
        id: "source-github:101".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
    };
    assert_eq!(
        provider.fetch_counts(&source, &stored).unwrap(),
        ProviderCounts { issues: 5, open_prs: 2 }
    );

    // GitLab
    let gitlab = gitlab_mock();
    let source = source_for("gitlab", &gitlab.base_url);
    let provider = registry.get("gitlab").unwrap();
    let repos = provider.list_repositories(&source).unwrap();
    assert_eq!(repos[0].path, "team/app");
    assert!(
        gitlab
            .requests()
            .iter()
            .all(|request| request.header("private-token") == Some(source.token.as_str()))
    );
    let stored = Repository {
        id: "source-gitlab:7".to_owned(),
        source_id: source.id.clone(),
        provider: "gitlab".to_owned(),
        external_id: "7".to_owned(),
        path: "team/app".to_owned(),
        name: "app".to_owned(),
        description: None,
        web_url: "https://gitlab.test/team/app".to_owned(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
    };
    assert_eq!(
        provider.fetch_counts(&source, &stored).unwrap(),
        ProviderCounts { issues: 4, open_prs: 1 }
    );

    // Gitea
    let gitea = gitea_mock();
    let source = source_for("gitea", &gitea.base_url);
    let provider = registry.get("gitea").unwrap();
    let repos = provider.list_repositories(&source).unwrap();
    assert_eq!(repos[0].path, "org/tool");
    assert!(
        gitea
            .requests()
            .iter()
            .all(|request| request.header("authorization") == Some(&format!("token {}", source.token)))
    );
    let stored = Repository {
        id: "source-gitea:9".to_owned(),
        source_id: source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "9".to_owned(),
        path: "org/tool".to_owned(),
        name: "tool".to_owned(),
        description: None,
        web_url: "https://gitea.test/org/tool".to_owned(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
    };
    assert_eq!(
        provider.fetch_counts(&source, &stored).unwrap(),
        ProviderCounts { issues: 6, open_prs: 3 }
    );
}

#[test]
fn poll_all_imap_refreshes_counts_from_new_mail() {
    let (_dir, state) = test_support::test_app("imap-poll-refresh");
    let imap_server = FakeImap::start();
    let github = github_mock();
    let source = source_for("github", &github.base_url);
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.repositories.push(Repository {
            id: "repo-poll".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,
        });
        user.imap_accounts.push(ImapAccount {
            id: "imap-poll".to_owned(),
            label: "Mail".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: imap_server.port,
            security: "plain".to_owned(),
            username: "alice".to_owned(),
            password: "secret".to_owned(),
            folders: vec![ImapFolder {
                path: "INBOX".to_owned(),
                name: "INBOX".to_owned(),
                selected: true,
                last_uid: 9,
                uid_validity: Some(7),
            }],
            created_at: 1,
            last_polled_at: None,
            last_error: None,
        });
        data.save().unwrap();
    }
    service::poll_all_imap(&state);
    let data = state.lock_data();
    let user = data.user("alice").unwrap();
    let repository = &user.repositories[0];
    assert_eq!(repository.counts.issues, Some(5));
    assert_eq!(repository.counts.open_prs, Some(2));
    assert!(repository.last_event_at.is_some());
    let account = &user.imap_accounts[0];
    assert_eq!(account.folders[0].last_uid, 11);
    assert_eq!(account.folders[0].uid_validity, Some(7));
    assert!(account.last_error.is_none());
    assert!(account.last_polled_at.is_some());
}

#[test]
fn http_api_imap_accounts_list_select_and_hide_passwords() {
    let (_dir, state) = test_support::test_app("api-imap");
    let imap_server = FakeImap::start();
    let mut users = UserStore::load(&state.users_path).unwrap();
    users.add("alice", "password123").unwrap();
    users.save().unwrap();
    let rocket = build_rocket(Arc::clone(&state), "127.0.0.1:0".parse().unwrap());
    let client = Client::tracked(rocket).unwrap();
    let response = client
        .post("/api/auth/login")
        .header(ContentType::JSON)
        .body(json!({"username": "alice", "password": "password123"}).to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    let set_cookie = response.headers().get_one("set-cookie").unwrap();
    let cookie = set_cookie.split(';').next().unwrap().to_owned();

    let (status, created) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/imap",
        Some(json!({
            "label": "Mail",
            "host": "127.0.0.1",
            "port": imap_server.port,
            "security": "plain",
            "username": "alice",
            "password": "mailbox-secret"
        })),
    );
    assert_eq!(status, Status::Created);
    assert_eq!(created["folders"].as_array().unwrap().len(), 2);
    assert!(!created.to_string().contains("mailbox-secret"));
    assert!(created.get("password").is_none());
    let account_id = created["id"].as_str().unwrap().to_owned();

    let (status, updated) = request_json(
        &client,
        &cookie,
        Method::Put,
        &format!("/api/imap/{account_id}/folders"),
        Some(json!({"selected": ["Work/Mail"]})),
    );
    assert_eq!(status, Status::Ok);
    let folder = updated["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|folder| folder["path"] == "Work/Mail")
        .unwrap();
    assert_eq!(folder["selected"], true);
    assert_eq!(folder["last_uid"], 11);
    assert_eq!(folder["uid_validity"], 7);

    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Put,
        &format!("/api/imap/{account_id}/folders"),
        Some(json!({"selected": ["Missing"]})),
    );
    assert_eq!(status, Status::BadRequest);

    let (status, listed) = request_json(&client, &cookie, Method::Get, "/api/imap", None);
    assert_eq!(status, Status::Ok);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert!(!listed.to_string().contains("mailbox-secret"));

    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Delete,
        &format!("/api/imap/{account_id}"),
        None,
    );
    assert_eq!(status, Status::NoContent);
    let (_, listed) = request_json(&client, &cookie, Method::Get, "/api/imap", None);
    assert_eq!(listed, json!([]));
}

#[test]
fn apply_event_refreshes_only_enabled_repositories() {
    let (dir, state) = test_support::test_app("event-refresh");
    let mock = github_mock();
    let source = source_for("github", &mock.base_url);
    let enabled = Repository {
        id: "repo-enabled".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
    };
    let disabled = Repository {
        id: "repo-disabled".to_owned(),
        external_id: "102".to_owned(),
        setup: false,
        ..enabled.clone()
    };
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source);
        user.repositories.push(enabled);
        user.repositories.push(disabled);
        data.save().unwrap();
    }
    let event = EmailEvent::new(
        "imap-1",
        "INBOX",
        50,
        EmailSignal {
            provider: "github".to_owned(),
            repo_path: "ACME/WIDGET".to_owned(),
            event_type: Some("issues".to_owned()),
        },
        EmailHeaders::default(),
    );
    service::apply_event(&state, "alice", &event).unwrap();
    let data = state.lock_data();
    let user = data.user("alice").unwrap();
    let enabled = user
        .repositories
        .iter()
        .find(|repository| repository.id == "repo-enabled")
        .unwrap();
    assert_eq!(enabled.counts.issues, Some(5));
    assert_eq!(enabled.counts.open_prs, Some(2));
    assert!(enabled.last_event_at.is_some());
    let disabled = user
        .repositories
        .iter()
        .find(|repository| repository.id == "repo-disabled")
        .unwrap();
    assert_eq!(disabled.counts.issues, None);
    assert!(disabled.last_event_at.is_some());
    drop(data);
    drop(dir);
}

#[test]
fn imap_folder_selection_rejects_unknown_folders() {
    let (_dir, state) = test_support::test_app("imap-folders");
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.imap_accounts.push(crate::data::ImapAccount {
            id: "imap-1".to_owned(),
            label: "Mail".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 1,
            security: "plain".to_owned(),
            username: "alice".to_owned(),
            password: "secret".to_owned(),
            folders: vec![ImapFolder {
                path: "INBOX".to_owned(),
                name: "INBOX".to_owned(),
                selected: false,
                last_uid: 0,
                uid_validity: None,
            }],
            created_at: 1,
            last_polled_at: None,
            last_error: None,
        });
        data.save().unwrap();
    }
    let error = service::set_imap_folders(&state, "alice", "imap-1", &["Missing".to_owned()]).unwrap_err();
    assert!(error.contains("not in this account's folder list"));
}

#[test]
fn http_api_authentication_projects_dismiss_and_counts_flow() {
    let (_dir, state) = test_support::test_app("api-flow");
    let mock = github_mock();
    let token = format!("unit-{}", random_hex(4).unwrap());
    let mut users = UserStore::load(&state.users_path).unwrap();
    users.add("alice", "password123").unwrap();
    users.save().unwrap();

    let rocket = build_rocket(Arc::clone(&state), "127.0.0.1:0".parse().unwrap());
    let client = Client::tracked(rocket).unwrap();

    // Auth required.
    let response = client.get("/api/overview").dispatch();
    assert_eq!(response.status(), Status::Unauthorized);

    let response = client
        .post("/api/auth/login")
        .header(ContentType::JSON)
        .body(json!({"username": "alice", "password": "password123"}).to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    let set_cookie = response
        .headers()
        .get_one("set-cookie")
        .expect("session cookie")
        .to_owned();
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    let body = response.into_json::<Value>().unwrap();
    assert_eq!(body["username"], "alice");

    let (status, body) = request_json(&client, &cookie, Method::Get, "/api/auth/me", None);
    assert_eq!(status, Status::Ok);
    assert_eq!(body["username"], "alice");

    // Fresh user: home lists no projects and no repositories.
    let (status, overview) = request_json(&client, &cookie, Method::Get, "/api/overview", None);
    assert_eq!(status, Status::Ok);
    assert_eq!(overview["projects"], json!([]));
    assert_eq!(overview["repositories"], json!([]));

    let (status, providers) = request_json(&client, &cookie, Method::Get, "/api/providers", None);
    assert_eq!(status, Status::Ok);
    let ids = providers
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(ids.contains(&"github"));
    assert!(ids.contains(&"gitlab"));
    assert!(ids.contains(&"gitea"));

    // Enroll a source; sync discovers active + archived repos, home stays empty.
    let (status, source) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/sources",
        Some(json!({
            "provider": "github",
            "label": "Work",
            "base_url": mock.base_url,
            "username": "alice",
            "token": token
        })),
    );
    assert_eq!(status, Status::Created);
    assert_eq!(source["repository_count"], 1);
    assert!(source.get("token").is_none());

    let (status, overview) = request_json(&client, &cookie, Method::Get, "/api/overview", None);
    assert_eq!(status, Status::Ok);
    assert_eq!(overview["repositories"], json!([]));

    // Discovery lists only non-archived, unset-up repository.
    let (status, discovered) = request_json(&client, &cookie, Method::Get, "/api/repositories", None);
    assert_eq!(status, Status::Ok);
    let discovered = discovered.as_array().unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0]["path"], "acme/widget");
    assert_eq!(discovered[0]["setup"], false);
    let repo_id = discovered[0]["id"].as_str().unwrap().to_owned();
    assert_ne!(repo_id, "source-github:102");

    // Set up the repository; counts are fetched and it appears on home.
    let (status, repository) = request_json(
        &client,
        &cookie,
        Method::Post,
        &format!("/api/repositories/{repo_id}/setup"),
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(repository["setup"], true);
    assert_eq!(repository["counts"]["issues"], 5);
    assert_eq!(repository["counts"]["open_prs"], 2);

    let (status, overview) = request_json(&client, &cookie, Method::Get, "/api/overview", None);
    assert_eq!(status, Status::Ok);
    assert_eq!(overview["repositories"].as_array().unwrap().len(), 1);

    // Project creation and assignment.
    let (status, project) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/projects",
        Some(json!({"name": "Web"})),
    );
    assert_eq!(status, Status::Created);
    let project_id = project["id"].as_str().unwrap().to_owned();

    let (status, assigned) = request_json(
        &client,
        &cookie,
        Method::Post,
        &format!("/api/projects/{project_id}/repositories/{repo_id}"),
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(assigned["project_id"], project_id);

    let (_, overview) = request_json(&client, &cookie, Method::Get, "/api/overview", None);
    assert_eq!(overview["projects"][0]["repository_count"], 1);
    assert_eq!(overview["repositories"][0]["project_id"], project_id);

    // Dismiss hides it from home and exposes it on the separate dismissed page.
    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Post,
        &format!("/api/repositories/{repo_id}/dismiss"),
        None,
    );
    assert_eq!(status, Status::Ok);
    let (_, overview) = request_json(&client, &cookie, Method::Get, "/api/overview", None);
    assert_eq!(overview["repositories"], json!([]));
    let (_, dismissed) = request_json(&client, &cookie, Method::Get, "/api/repositories/dismissed", None);
    assert_eq!(dismissed.as_array().unwrap().len(), 1);

    let (status, restored) = request_json(
        &client,
        &cookie,
        Method::Post,
        &format!("/api/repositories/{repo_id}/restore"),
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(restored["dismissed"], false);
    let (_, overview) = request_json(&client, &cookie, Method::Get, "/api/overview", None);
    assert_eq!(overview["repositories"].as_array().unwrap().len(), 1);

    // Logout invalidates the client-side cookie; /me without cookie is 401.
    let response = client.post("/api/auth/logout").dispatch();
    assert_eq!(response.status(), Status::NoContent);
    let response = client.get("/api/auth/me").dispatch();
    assert_eq!(response.status(), Status::Unauthorized);

    // SPA fallback serves index.html and unknown API paths return JSON 404.
    let response = client.get("/dismissed").dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_eq!(response.content_type(), Some(ContentType::HTML));
    let response = client.get("/api/nope").dispatch();
    assert_eq!(response.status(), Status::NotFound);
}

fn request_json(client: &Client, cookie: &str, method: Method, path: &str, body: Option<Value>) -> (Status, Value) {
    let mut request = client
        .req(method, path)
        .header(Header::new("cookie", cookie.to_owned()));
    if let Some(body) = body {
        request = request.header(ContentType::JSON).body(body.to_string());
    }
    let response = request.dispatch();
    let status = response.status();
    let value = response.into_json::<Value>().unwrap_or(Value::Null);
    (status, value)
}
