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
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rocket::http::{ContentType, Header, Method, Status};
use rocket::local::blocking::Client;
use serde_json::{Value, json};

use crate::audit::{AuditActor, AuditEntry, AuditLog};
use crate::auth::SessionKey;
use crate::data::{DataStore, ImapAccount, ImapFolder, RepoCounts, Repository, Source};
use crate::events::{EmailEvent, EventAction, EventRoute, EventRouter};
use crate::providers::{EmailHeaders, EmailSignal, ProviderCounts, ProviderRegistry, PullRequestItem};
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
        token_scopes: crate::data::TokenScopeInfo::default(),
        quota_remaining: None,
        quota_remaining_at: None,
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
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts {
            issues: Some(2),
            open_prs: Some(1),
            refreshed_at: Some(30),
            error: None,
        },
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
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

    let registry = ProviderRegistry::builtin(Arc::new(crate::audit::AuditLog::memory()));
    let gitea_wins = registry.match_email(&headers).unwrap();
    assert_eq!(gitea_wins.provider, "gitea");
    assert_eq!(gitea_wins.repo_path, "acme/widget");

    let github_headers =
        EmailHeaders::parse(b"List-ID: acme/widget <widget.acme.github.com>\r\nX-GitHub-Event: pull_request\r\n");
    let github = registry.match_email(&github_headers).unwrap();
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
fn provider_email_headers_extract_instance_kind_and_number() {
    let registry = ProviderRegistry::builtin(Arc::new(crate::audit::AuditLog::memory()));

    let github = EmailHeaders::parse(
        b"X-GitHub-Reason: pull\r\nMessage-Id: <acme/widget/pull/20738\x40github.com>\r\nX-GitHub-Event: pull_request\r\n",
    );
    let github = registry.match_email(&github).unwrap();
    assert_eq!(github.provider, "github");
    assert_eq!(github.repo_path, "acme/widget");
    assert_eq!(github.instance, "github.com");
    assert_eq!(github.kind, Some(crate::providers::EmailEventKind::PullRequest));
    assert_eq!(github.number, Some(20738));

    let gitea = EmailHeaders::parse(
        b"X-Gitea-Issue-ID: 1522\r\nX-Gitea-Issue-Link: https://git.example.test/acme/widget/pulls/1522\r\nX-Gitea-Reason: pull\r\nX-Gitea-Repository-Link: https://git.example.test/acme/widget\r\nX-Gitea-Repository-Path: acme/widget\r\nX-Gitea-Sender: bot\r\n",
    );
    let gitea = registry.match_email(&gitea).unwrap();
    assert_eq!(gitea.provider, "gitea");
    assert_eq!(gitea.repo_path, "acme/widget");
    assert_eq!(gitea.instance, "git.example.test");
    assert_eq!(gitea.kind, Some(crate::providers::EmailEventKind::PullRequest));
    assert_eq!(gitea.number, Some(1522));

    let gitea_comment = EmailHeaders::parse(
        b"X-GitHub-Reason: pull\r\nX-GitHub-Recipient: alice\r\nX-Gitea-Repository-Path: acme/widget\r\nX-Gitea-Repository-Link: https://git.example.test/acme/widget\r\nX-Gitea-Issue-ID: 1521\r\nX-Gitea-Issue-Link: https://git.example.test/acme/widget/pulls/1521\r\nX-Gitea-Reason: pull\r\nMessage-ID: <acme/widget/pulls/1521/comment/16198\x40git.example.test>\r\nList-ID: acme/widget <widget.acme.git.example.test>\r\n",
    );
    let gitea_comment = registry.match_email(&gitea_comment).unwrap();
    assert_eq!(gitea_comment.provider, "gitea");
    assert_eq!(gitea_comment.repo_path, "acme/widget");
    assert_eq!(gitea_comment.instance, "git.example.test");
    assert_eq!(gitea_comment.kind, Some(crate::providers::EmailEventKind::PullRequest));
    assert_eq!(gitea_comment.number, Some(1521));

    let gitlab_issue = EmailHeaders::parse(
        b"X-GitLab-Project: widget\r\nX-GitLab-Project-Id: 12\r\nX-GitLab-Project-Path: team/widget\r\nList-Id: team/widget <12.widget.team.git.example.test>\r\nList-Unsubscribe: <https://git.example.test/-/namespace/21/sent_notifications/token/unsubscribe>\r\nX-GitLab-Issue-ID: 252\r\nX-GitLab-Issue-IID: 11\r\nX-GitLab-Issue-State: opened\r\nX-Origin-Message-Id: <issue_252\x40git.example.test>\r\n",
    );
    let gitlab_issue = registry.match_email(&gitlab_issue).unwrap();
    assert_eq!(gitlab_issue.provider, "gitlab");
    assert_eq!(gitlab_issue.repo_path, "team/widget");
    assert_eq!(gitlab_issue.instance, "git.example.test");
    assert_eq!(gitlab_issue.kind, Some(crate::providers::EmailEventKind::Issue));
    assert_eq!(gitlab_issue.number, Some(11));

    let gitlab_mr = EmailHeaders::parse(
        b"X-GitLab-Project-Path: team/widget\r\nX-GitLab-MergeRequest-ID: 1246\r\nX-GitLab-MergeRequest-IID: 366\r\nX-GitLab-MergeRequest-State: opened\r\nX-Origin-Message-Id: <digest\x40git.example.test>\r\nList-Id: team/widget <12.widget.team.git.example.test>\r\n",
    );
    let gitlab_mr = registry.match_email(&gitlab_mr).unwrap();
    assert_eq!(gitlab_mr.provider, "gitlab");
    assert_eq!(gitlab_mr.repo_path, "team/widget");
    assert_eq!(gitlab_mr.instance, "git.example.test");
    assert_eq!(gitlab_mr.kind, Some(crate::providers::EmailEventKind::PullRequest));
    assert_eq!(gitlab_mr.number, Some(366));
}

#[test]
fn event_instance_matching_is_scoped_to_source_host_and_port() {
    use crate::providers::instance_matches_source;
    assert!(instance_matches_source("git.example.test", "https://git.example.test"));
    assert!(instance_matches_source(
        "repo.org.git.example.test",
        "https://git.example.test"
    ));
    assert!(!instance_matches_source("git.other.test", "https://git.example.test"));
    assert!(instance_matches_source(
        "git.example.test:8443",
        "https://git.example.test:8443"
    ));
    assert!(!instance_matches_source(
        "git.example.test:9999",
        "https://git.example.test:8443"
    ));
    assert!(instance_matches_source("127.0.0.1:4321", "http://127.0.0.1:4321"));
    assert!(!instance_matches_source("127.0.0.1:4000", "http://127.0.0.1:4321"));
}

#[test]
fn realtime_hub_delivers_messages_only_to_the_subscribed_user() {
    let hub = crate::realtime::RealtimeHub::default();
    let (alice_id, mut alice) = hub.subscribe("alice");
    let (_bob_id, mut bob) = hub.subscribe("bob");
    hub.publish("alice", &crate::realtime::RealtimeMessage::Ping { at: 1_700_000_000 });
    let text = alice.try_recv().unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["type"], "ping");
    assert_eq!(value["at"], 1_700_000_000);
    assert!(bob.try_recv().is_err());
    hub.unsubscribe("alice", alice_id);
    hub.publish("alice", &crate::realtime::RealtimeMessage::Ping { at: 1_700_000_001 });
    assert!(alice.try_recv().is_err());
}

#[test]
fn github_pull_request_detail_includes_comments_and_resolved_threads() {
    let mock = MockServer::start(|request| {
        let path = request.path.as_str();
        if request.method == "POST" && path == "/api/graphql" {
            return MockResponse::json(json!({
                "data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": [
                    {"isResolved": true, "isOutdated": false, "comments": {"nodes": [{"databaseId": 101}, {"databaseId": 102}]}},
                    {"isResolved": false, "isOutdated": true, "comments": {"nodes": [{"databaseId": 201}]}}
                ]}}}}
            }));
        }
        if path == "/api/v3/user" {
            return MockResponse::json(json!({"login": "reviewer", "name": "Reviewer"}));
        }
        if path == "/api/v3/repos/acme/widget/pulls/20" {
            return MockResponse::json(json!({
                "number": 20, "title": "Widget", "state": "open", "draft": false,
                "user": {"login": "alice", "name": "Alice"},
                "head": {"ref": "feature", "sha": "head-sha"},
                "base": {"ref": "main", "sha": "base-sha"},
                "html_url": "https://github.test/acme/widget/pull/20",
                "labels": [{"name": "bug", "color": "d73a4a"}],
                "assignees": [{"login": "bob", "name": "Bob"}],
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:05:00Z"
            }));
        }
        if path.starts_with("/api/v3/repos/acme/widget/pulls/20/files?") {
            return MockResponse::json(json!([]));
        }
        if path.starts_with("/api/v3/repos/acme/widget/issues/20/comments?") {
            return MockResponse::json(json!([{
                "id": 10, "body": "**General** comment <!-- hidden -->", "html_url": "https://github.test/acme/widget/pull/20#issuecomment-10",
                "user": {"login": "alice", "name": "Alice"},
                "created_at": "2026-01-01T00:01:00Z", "updated_at": "2026-01-01T00:01:00Z"
            }]));
        }
        if path.starts_with("/api/v3/repos/acme/widget/pulls/20/reviews?") {
            return MockResponse::json(json!([{
                "id": 30, "state": "CHANGES_REQUESTED", "body": "Please adjust",
                "html_url": "https://github.test/acme/widget/pull/20#pullrequestreview-30",
                "user": {"login": "bob", "name": "Bob"},
                "submitted_at": "2026-01-01T00:02:00Z"
            }]));
        }
        if path.starts_with("/api/v3/repos/acme/widget/pulls/20/comments?") {
            return MockResponse::json(json!([
                {
                    "id": 101, "body": "Root line note", "path": "src/lib.rs", "line": 12,
                    "original_line": 12, "side": "RIGHT", "diff_hunk": "@@ -10 +10 @@",
                    "html_url": "https://github.test/acme/widget/pull/20#discussion_r101",
                    "user": {"login": "alice", "name": "Alice"},
                    "created_at": "2026-01-01T00:03:00Z", "updated_at": "2026-01-01T00:03:00Z"
                },
                {
                    "id": 102, "body": "Reply note", "path": "src/lib.rs", "line": 12,
                    "original_line": 12, "side": "RIGHT", "in_reply_to_id": 101,
                    "user": {"login": "bob", "name": "Bob"},
                    "created_at": "2026-01-01T00:04:00Z", "updated_at": "2026-01-01T00:04:00Z"
                },
                {
                    "id": 201, "body": "Old line note", "path": "src/old.rs", "line": null,
                    "original_line": 5, "side": "LEFT",
                    "user": {"login": "bob", "name": "Bob"},
                    "created_at": "2026-01-01T00:05:00Z", "updated_at": "2026-01-01T00:05:00Z"
                }
            ]));
        }
        MockResponse {
            status: 404,
            headers: Vec::new(),
            body: "{}".to_owned(),
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let actor = AuditActor::user("alice");
    let source = source_for("github", &mock.base_url);
    let repository = Repository {
        id: "repo-github".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let detail = registry
        .get("github")
        .unwrap()
        .fetch_pull_request_detail(&source, &repository, 20, &actor)
        .unwrap();
    let requests = mock.requests();
    let meta_request = requests
        .iter()
        .find(|request| request.path == "/api/v3/repos/acme/widget/pulls/20")
        .unwrap();
    assert_eq!(
        meta_request.headers.get("user-agent").map(String::as_str),
        Some(concat!(
            "source-stove/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/wdes/tab-atelier)"
        ))
    );
    let accept_encoding = meta_request
        .headers
        .get("accept-encoding")
        .map(String::as_str)
        .unwrap_or_default();
    assert!(accept_encoding.contains("gzip"));
    assert!(accept_encoding.contains("br"));
    assert_eq!(detail.comments.len(), 2);
    assert_eq!(detail.comments[0].kind, "comment");
    assert_eq!(detail.comments[0].body, "**General** comment <!-- hidden -->");
    assert!(detail.comments[0].body_html.contains("<strong>General</strong>"));
    assert!(!detail.comments[0].body_html.contains("&lt;!--"));
    assert_eq!(detail.comments[1].kind, "review");
    assert_eq!(detail.comments[1].state.as_deref(), Some("changes_requested"));
    assert_eq!(detail.comments[1].body, "Please adjust");
    assert_eq!(detail.labels.len(), 1);
    assert_eq!(detail.labels[0].name, "bug");
    assert_eq!(detail.labels[0].color.as_deref(), Some("#d73a4a"));
    assert_eq!(detail.assignees.len(), 1);
    assert_eq!(detail.assignees[0].username, "bob");
    assert_eq!(
        detail.viewer.as_ref().map(|viewer| viewer.username.as_str()),
        Some("reviewer")
    );
    assert_eq!(detail.threads.len(), 2);
    let resolved = detail
        .threads
        .iter()
        .find(|thread| thread.path == "src/lib.rs")
        .unwrap();
    assert!(resolved.resolved);
    assert!(!resolved.outdated);
    assert_eq!(resolved.line, Some(12));
    assert_eq!(resolved.side.as_deref(), Some("new"));
    assert_eq!(resolved.comments.len(), 2);
    assert_eq!(resolved.comments[0].id, "101");
    assert_eq!(resolved.comments[1].id, "102");
    let unresolved = detail
        .threads
        .iter()
        .find(|thread| thread.path == "src/old.rs")
        .unwrap();
    assert!(!unresolved.resolved);
    assert!(unresolved.outdated);
    assert_eq!(unresolved.line, Some(5));
    assert_eq!(unresolved.side.as_deref(), Some("old"));
}

#[test]
fn gitea_pull_request_detail_includes_comments_and_resolved_threads() {
    let mock = MockServer::start(|request| {
        let path = request.path.as_str();
        if path == "/api/v1/user" {
            return MockResponse::json(json!({"login": "reviewer", "full_name": "Reviewer"}));
        }
        if path == "/api/v1/repos/acme/widget/pulls/5" {
            return MockResponse::json(json!({
                "number": 5, "title": "Widget", "state": "open", "draft": false,
                "user": {"login": "alice", "full_name": "Alice"},
                "head": {"ref": "feature", "sha": "head-sha"},
                "base": {"ref": "main", "sha": "base-sha"},
                "html_url": "https://git.test/acme/widget/pulls/5",
                "labels": [{"name": "enhancement", "color": "a2eeef"}],
                "assignees": [{"login": "bob", "full_name": "Bob"}],
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:05:00Z"
            }));
        }
        if path.starts_with("/api/v1/repos/acme/widget/pulls/5/files?") {
            return MockResponse::json(json!([]));
        }
        if path.starts_with("/api/v1/repos/acme/widget/pulls/5/reviews?") {
            return MockResponse::json(json!([
                {"id": 7, "state": "COMMENT", "body": "Review summary", "comments_count": 2,
                 "html_url": "https://git.test/acme/widget/pulls/5#review-7",
                 "user": {"login": "alice", "full_name": "Alice"}, "created_at": "2026-01-01T00:01:00Z"},
                {"id": 8, "state": "COMMENT", "body": "", "comments_count": 1,
                 "user": {"login": "bob", "full_name": "Bob"}, "created_at": "2026-01-01T00:02:00Z"}
            ]));
        }
        if path.starts_with("/api/v1/repos/acme/widget/pulls/5/reviews/7/comments?") {
            return MockResponse::json(json!([
                {"id": 71, "body": "Line note", "path": "public/logo.svg", "position": 3,
                 "original_position": 3, "diff_hunk": "@@ -1 +1 @@", "resolver": {"login": "bob"},
                 "html_url": "https://git.test/acme/widget/pulls/5#comment-71",
                 "user": {"login": "alice", "full_name": "Alice"}, "created_at": "2026-01-01T00:03:00Z"},
                {"id": 72, "body": "Reply note", "path": "public/logo.svg", "position": 3,
                 "original_position": 3, "resolver": {"login": "bob"},
                 "user": {"login": "bob", "full_name": "Bob"}, "created_at": "2026-01-01T00:04:00Z"}
            ]));
        }
        if path.starts_with("/api/v1/repos/acme/widget/pulls/5/reviews/8/comments?") {
            return MockResponse::json(json!([{
                "id": 81, "body": "Old line note", "path": "src/app.ts", "position": 0,
                "original_position": 4, "resolver": null,
                "user": {"login": "bob", "full_name": "Bob"}, "created_at": "2026-01-01T00:05:00Z"
            }]));
        }
        if path.starts_with("/api/v1/repos/acme/widget/issues/5/comments?") {
            return MockResponse::json(json!([{
                "id": 9, "body": "General comment",
                "html_url": "https://git.test/acme/widget/pulls/5#issuecomment-9",
                "user": {"login": "alice", "full_name": "Alice"}, "created_at": "2026-01-01T00:00:30Z"
            }]));
        }
        MockResponse {
            status: 404,
            headers: Vec::new(),
            body: "{}".to_owned(),
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let actor = AuditActor::user("alice");
    let source = source_for("gitea", &mock.base_url);
    let repository = Repository {
        id: "repo-gitea".to_owned(),
        source_id: source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "9".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://git.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let detail = registry
        .get("gitea")
        .unwrap()
        .fetch_pull_request_detail(&source, &repository, 5, &actor)
        .unwrap();
    assert_eq!(detail.comments.len(), 2);
    assert_eq!(detail.comments[0].kind, "comment");
    assert_eq!(detail.comments[0].body, "General comment");
    assert_eq!(detail.comments[1].kind, "review");
    assert_eq!(detail.comments[1].body, "Review summary");
    assert_eq!(detail.labels.len(), 1);
    assert_eq!(detail.labels[0].name, "enhancement");
    assert_eq!(detail.assignees.len(), 1);
    assert_eq!(detail.assignees[0].username, "bob");
    assert_eq!(
        detail.viewer.as_ref().map(|viewer| viewer.username.as_str()),
        Some("reviewer")
    );
    assert_eq!(detail.threads.len(), 2);
    let resolved = detail
        .threads
        .iter()
        .find(|thread| thread.path == "public/logo.svg")
        .unwrap();
    assert!(resolved.resolved);
    assert_eq!(resolved.line, Some(3));
    assert_eq!(resolved.comments.len(), 2);
    let unresolved = detail
        .threads
        .iter()
        .find(|thread| thread.path == "src/app.ts")
        .unwrap();
    assert!(!unresolved.resolved);
    assert!(unresolved.outdated);
    assert_eq!(unresolved.line, Some(4));
}

#[test]
fn gitlab_pull_request_detail_includes_comments_and_resolved_threads() {
    let mock = MockServer::start(|request| {
        let path = request.path.as_str();
        if path == "/api/v4/user" {
            return MockResponse::json(json!({"id": 7, "username": "reviewer", "name": "Reviewer"}));
        }
        if path == "/api/v4/projects/42/merge_requests/9" {
            return MockResponse::json(json!({
                "title": "Widget", "state": "opened", "draft": false,
                "author": {"name": "Alice", "username": "alice"},
                "source_branch": "feature", "target_branch": "main",
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:05:00Z",
                "web_url": "https://gitlab.test/acme/widget/-/merge_requests/9",
                "labels": ["backend"],
                "assignees": [{"name": "Bob", "username": "bob"}],
                "diff_refs": {"base_sha": "base-sha", "head_sha": "head-sha"},
                "sha": "head-sha"
            }));
        }
        if path.starts_with("/api/v4/projects/42/merge_requests/9/diffs?") {
            return MockResponse::json(json!([]));
        }
        if path.starts_with("/api/v4/projects/42/merge_requests/9/discussions?") {
            return MockResponse::json(json!([
                {"id": "disc-general", "notes": [
                    {
                        "id": 1, "body": "General note", "system": false, "resolvable": false,
                        "author": {"name": "Alice", "username": "alice"}, "created_at": "2026-01-01T00:01:00Z"
                    },
                    {
                        "id": 5, "body": "General reply", "system": false, "resolvable": false,
                        "author": {"name": "Bob", "username": "bob"}, "created_at": "2026-01-01T00:01:30Z"
                    }
                ]},
                {"id": "disc-open", "notes": [
                    {"id": 2, "body": "Line note", "system": false, "resolvable": true, "resolved": false,
                     "author": {"name": "Alice", "username": "alice"}, "created_at": "2026-01-01T00:02:00Z",
                     "position": {"position_type": "text", "new_path": "src/lib.rs", "old_path": "src/lib.rs", "new_line": 7, "old_line": null}},
                    {"id": 3, "body": "Reply note", "system": false, "resolvable": true, "resolved": false,
                     "author": {"name": "Bob", "username": "bob"}, "created_at": "2026-01-01T00:03:00Z",
                     "position": null}
                ]},
                {"id": "disc-resolved", "notes": [{
                    "id": 4, "body": "Fixed note", "system": false, "resolvable": true, "resolved": true,
                    "author": {"name": "Bob", "username": "bob"}, "created_at": "2026-01-01T00:04:00Z",
                    "position": {"position_type": "text", "new_path": "README.md", "old_path": "README.md", "new_line": 2, "old_line": null}
                }]}
            ]));
        }
        MockResponse {
            status: 404,
            headers: Vec::new(),
            body: "{}".to_owned(),
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let actor = AuditActor::user("alice");
    let source = source_for("gitlab", &mock.base_url);
    let repository = Repository {
        id: "repo-gitlab".to_owned(),
        source_id: source.id.clone(),
        provider: "gitlab".to_owned(),
        external_id: "42".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://gitlab.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let detail = registry
        .get("gitlab")
        .unwrap()
        .fetch_pull_request_detail(&source, &repository, 9, &actor)
        .unwrap();
    assert_eq!(detail.comments.len(), 2);
    assert_eq!(detail.comments[0].body, "General note");
    assert_eq!(detail.comments[0].reply_to_id, None);
    assert_eq!(detail.comments[1].body, "General reply");
    assert_eq!(detail.comments[1].reply_to_id.as_deref(), Some("1"));
    assert_eq!(
        detail.comments[0].web_url.as_deref(),
        Some("https://gitlab.test/acme/widget/-/merge_requests/9#note_1")
    );
    assert_eq!(detail.labels.len(), 1);
    assert_eq!(detail.labels[0].name, "backend");
    assert_eq!(detail.assignees.len(), 1);
    assert_eq!(detail.assignees[0].username, "bob");
    assert_eq!(
        detail.viewer.as_ref().map(|viewer| viewer.username.as_str()),
        Some("reviewer")
    );
    assert_eq!(detail.threads.len(), 2);
    let resolved = detail
        .threads
        .iter()
        .find(|thread| thread.id == "disc-resolved")
        .unwrap();
    assert!(resolved.resolved);
    assert_eq!(resolved.path, "README.md");
    assert_eq!(resolved.line, Some(2));
    let unresolved = detail.threads.iter().find(|thread| thread.id == "disc-open").unwrap();
    assert!(!unresolved.resolved);
    assert_eq!(unresolved.path, "src/lib.rs");
    assert_eq!(unresolved.line, Some(7));
    assert_eq!(unresolved.comments.len(), 2);
    assert_eq!(unresolved.comments[0].body, "Line note");
    assert_eq!(unresolved.comments[1].body, "Reply note");
}

#[test]
fn review_diff_hunk_html_uses_thread_file_language() {
    let html = crate::providers::render_diff_hunk_html(
        "@@ -1,2 +1,2 @@\n-const value = 1;\n+const value = 2;\n",
        Some("src/app.js"),
    );
    assert!(html.contains("comment-diff"));
    assert!(html.contains("delta-add"));
    assert!(html.contains("delta-del"));
    let colors = html
        .split("color:#")
        .skip(1)
        .filter_map(|part| part.get(..6))
        .collect::<std::collections::BTreeSet<_>>();
    assert!(colors.len() >= 2);
}

#[test]
fn realtime_websocket_requires_authentication() {
    let (_dir, state) = test_support::test_app("realtime-auth");
    let rocket = build_rocket(Arc::clone(&state), "127.0.0.1:0".parse().unwrap());
    let client = Client::tracked(rocket).unwrap();
    let response = client
        .get("/api/ws")
        .header(Header::new("connection", "Upgrade"))
        .header(Header::new("upgrade", "websocket"))
        .header(Header::new("sec-websocket-version", "13"))
        .header(Header::new("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
        .dispatch();
    assert_eq!(response.status(), Status::Unauthorized);
    let response = client
        .get("/api/ws")
        .header(Header::new("connection", "Upgrade"))
        .header(Header::new("upgrade", "websocket"))
        .header(Header::new("sec-websocket-version", "13"))
        .header(Header::new("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
        .header(Header::new("cookie", "source_stove_session=forged-session"))
        .dispatch();
    assert_eq!(response.status(), Status::Unauthorized);
}

#[test]
fn apply_event_publishes_scoped_realtime_update_for_matching_instance() {
    let (_dir, state) = test_support::test_app("event-live");
    let mut source_one = source_for("gitea", "https://git-one.test");
    source_one.id = "source-one".to_owned();
    let mut source_two = source_for("gitea", "https://git-two.test");
    source_two.id = "source-two".to_owned();
    let repo_one = Repository {
        id: "repo-one".to_owned(),
        source_id: source_one.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "1".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://git-one.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: false,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let repo_two = Repository {
        id: "repo-two".to_owned(),
        source_id: source_two.id.clone(),
        ..repo_one.clone()
    };
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source_one);
        user.sources.push(source_two);
        user.repositories.push(repo_one);
        user.repositories.push(repo_two);
        data.save().unwrap();
    }
    let (alice_id, mut alice) = state.realtime.subscribe("alice");
    let (_bob_id, mut bob) = state.realtime.subscribe("bob");
    let event = EmailEvent::new(
        "imap-1",
        "INBOX",
        7,
        EmailSignal {
            provider: "gitea".to_owned(),
            repo_path: "acme/widget".to_owned(),
            instance: "git-one.test".to_owned(),
            event_type: Some("pull".to_owned()),
            kind: Some(crate::providers::EmailEventKind::PullRequest),
            number: Some(42),
        },
        EmailHeaders::default(),
    );
    service::apply_event(&state, "alice", &event, &crate::audit::AuditActor::automation()).unwrap();
    let text = alice.try_recv().unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["type"], "email_event");
    assert_eq!(value["repository_id"], "repo-one");
    assert_eq!(value["repository_path"], "acme/widget");
    assert_eq!(value["repository_name"], "widget");
    assert_eq!(value["provider"], "gitea");
    assert_eq!(value["instance"], "git-one.test");
    assert_eq!(value["event_kind"], "pull_request");
    assert_eq!(value["number"], 42);
    assert_eq!(value["event_type"], "pull");
    assert!(alice.try_recv().is_err());
    assert!(bob.try_recv().is_err());
    state.realtime.unsubscribe("alice", alice_id);
    let data = state.lock_data();
    let user = data.user("alice").unwrap();
    let one = user
        .repositories
        .iter()
        .find(|repository| repository.id == "repo-one")
        .unwrap();
    let two = user
        .repositories
        .iter()
        .find(|repository| repository.id == "repo-two")
        .unwrap();
    assert!(one.last_event_at.is_some());
    assert!(two.last_event_at.is_none());
}

#[test]
fn event_router_allows_future_event_types_to_be_filtered() {
    let signal = EmailSignal {
        provider: "github".to_owned(),
        repo_path: "acme/widget".to_owned(),
        instance: "github.com".to_owned(),
        event_type: Some("pull_request".to_owned()),
        kind: None,
        number: None,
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
        instance: "github.com".to_owned(),
        event_type: Some("issues".to_owned()),
        kind: None,
        number: None,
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
                            "List-ID: acme/widget <widget.acme.github.com>\r\nX-GitHub-Event: issues\r\nMessage-ID: <acme/widget/issues/10@127.0.0.1>\r\n\r\n",
                        ),
                        (
                            11_u32,
                            "X-Gitea-Repository-Path: acme/widget\r\nX-Gitea-Repository-Link: https://127.0.0.1/acme/widget\r\nX-Gitea-Issue-ID: 11\r\nX-Gitea-Issue-Link: https://127.0.0.1/acme/widget/pulls/11\r\nX-Gitea-Event: pull_request\r\nX-Gitea-Reason: pull\r\n\r\n",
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
    let registry = ProviderRegistry::builtin(Arc::new(crate::audit::AuditLog::memory()));
    let github = registry.match_email(&folder.emails[0].headers).unwrap();
    assert_eq!(github.provider, "github");
    assert_eq!(github.repo_path, "acme/widget");
    assert_eq!(github.instance, "127.0.0.1");
    assert_eq!(github.kind, Some(crate::providers::EmailEventKind::Issue));
    assert_eq!(github.number, Some(10));
    let gitea = registry.match_email(&folder.emails[1].headers).unwrap();
    assert_eq!(gitea.provider, "gitea");
    assert_eq!(gitea.repo_path, "acme/widget");
    assert_eq!(gitea.instance, "127.0.0.1");
    assert_eq!(gitea.kind, Some(crate::providers::EmailEventKind::PullRequest));
    assert_eq!(gitea.number, Some(11));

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
fn web_root_assets_are_served_with_spa_fallback() {
    let dir = test_support::ScratchDir::new("assets");
    let web_root = dir.path().join("web");
    std::fs::create_dir_all(web_root.join("vite")).unwrap();
    std::fs::write(
        web_root.join("index.html"),
        "<!doctype html><script type=\"module\" src=\"/vite/app.js\"></script>",
    )
    .unwrap();
    std::fs::write(web_root.join("vite/app.js"), "console.log('ok');\n").unwrap();
    std::fs::write(web_root.join("site.webmanifest"), "{}\n").unwrap();
    std::fs::write(web_root.join("favicon.ico"), b"ico").unwrap();
    std::fs::create_dir_all(web_root.join("icons")).unwrap();
    std::fs::write(web_root.join("icons/source-stove-favicon.svg"), "<svg/>").unwrap();
    let state = Arc::new(AppState::new(dir.path().join("state"), web_root).unwrap());
    let rocket = build_rocket(state, "127.0.0.1:0".parse().unwrap());
    let client = Client::tracked(rocket).unwrap();
    let response = client.get("/").dispatch();
    assert_eq!(response.status(), Status::Ok);
    let body = response.into_string().unwrap();
    assert!(body.contains("/vite/app.js"));
    let response = client.get("/sources").dispatch();
    assert_eq!(response.status(), Status::Ok);
    let response = client.get("/vite/app.js").dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert!(response.into_string().unwrap().contains("console.log"));
    let response = client.get("/vite/missing.js").dispatch();
    assert_eq!(response.status(), Status::NotFound);
    let response = client.get("/site.webmanifest").dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_eq!(
        response.headers().get_one("content-type"),
        Some("application/manifest+json")
    );
    let response = client.get("/favicon.ico").dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_eq!(response.headers().get_one("content-type"), Some("image/x-icon"));
    let response = client.get("/icons/source-stove-favicon.svg").dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_eq!(response.headers().get_one("content-type"), Some("image/svg+xml"));
}

fn php_available() -> bool {
    ["phpr", "php"].iter().any(|binary| {
        Command::new(binary)
            .arg("-v")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    })
}

fn base64_text(text: &str) -> String {
    STANDARD.encode(text.as_bytes())
}

const CI_WORKFLOW: &str = "name: CI\non: [push, pull_request]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - uses: actions/setup-node@v4.0.0\n      - uses: actions/cache@main\n      - uses: actions/pin@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n      - uses: ./local-action\n      - uses: docker://alpine:3\n      - run: echo test\n";

const LINT_WORKFLOW: &str =
    "name: Lint\non: push\njobs:\n  lint:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v5\n";

fn workflow_action_mock() -> MockServer {
    MockServer::start(|request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v3/repos/acme/widget/contents/.github/workflows?")
            || path == "/api/v3/repos/acme/widget/contents/.github/workflows"
        {
            MockResponse::json(json!([
                {"type": "file", "path": ".github/workflows/ci.yml"},
                {"type": "file", "path": ".github/workflows/lint.yaml"},
                {"type": "dir", "path": ".github/workflows/ignored"}
            ]))
        } else if path.starts_with("/api/v3/repos/acme/widget/contents/.github/workflows/ci.yml") {
            if request.method == "PUT" {
                MockResponse::json(json!({"content": {"path": ".github/workflows/ci.yml"}}))
            } else {
                MockResponse::json(json!({
                    "sha": "sha-ci",
                    "content": base64_text(CI_WORKFLOW)
                }))
            }
        } else if path.starts_with("/api/v3/repos/acme/widget/contents/.github/workflows/lint.yaml") {
            if request.method == "PUT" {
                MockResponse::json(json!({"content": {"path": ".github/workflows/lint.yaml"}}))
            } else {
                MockResponse::json(json!({
                    "sha": "sha-lint",
                    "content": base64_text(LINT_WORKFLOW)
                }))
            }
        } else if path.starts_with("/api/v3/repos/acme/widget/git/ref/heads/main") {
            MockResponse::json(json!({"object": {"sha": "base-sha"}}))
        } else if path == "/api/v3/repos/acme/widget/git/refs" && request.method == "POST" {
            MockResponse::json(json!({"ref": "refs/heads/source-stove/test"}))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls") && request.method == "POST" {
            MockResponse::json(json!({
                "html_url": "https://github.test/acme/widget/pull/42",
                "number": 42
            }))
        } else if path.starts_with("/api/v3/repos/actions/checkout/releases/latest") {
            MockResponse::json(json!({"tag_name": "v5.2.0"}))
        } else if path.starts_with("/api/v3/repos/actions/setup-node/releases/latest") {
            MockResponse::json(json!({"tag_name": "v5.0.0"}))
        } else if path.starts_with("/api/v3/repos/actions/cache/releases/latest") {
            MockResponse::json(json!({"tag_name": "v5.1.0"}))
        } else if path.starts_with("/api/v3/repos/actions/pin/releases/latest") {
            MockResponse::json(json!({"tag_name": "v2.0.0"}))
        } else if path.starts_with("/api/v3/repos/actions/pin/git/ref/tags/v2.0.0") {
            MockResponse::json(json!({
                "object": {"sha": "tag-object-sha", "type": "tag"}
            }))
        } else if path.starts_with("/api/v3/repos/actions/pin/git/tags/tag-object-sha") {
            MockResponse::json(json!({
                "object": {"sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}
            }))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: json!({"error": "not found"}).to_string(),
            }
        }
    })
}

fn workflow_context<'a>(
    workflow: &'a crate::workflows::SystemWorkflow,
    repository: &'a Repository,
    source: &'a Source,
    api_base_url: &str,
    inputs: &'a BTreeMap<String, String>,
) -> crate::workflows::WorkflowContext<'a> {
    crate::workflows::WorkflowContext {
        workflow: crate::workflows::WorkflowInfo {
            id: workflow.descriptor.id,
            name: workflow.descriptor.name,
        },
        run_id: "test-run",
        repository: crate::workflows::WorkflowRepository {
            id: &repository.id,
            path: &repository.path,
            name: &repository.name,
            provider: &repository.provider,
            external_id: &repository.external_id,
            default_branch: repository.default_branch.as_deref(),
            web_url: &repository.web_url,
            source: crate::workflows::WorkflowSource {
                id: &source.id,
                label: &source.label,
                provider: &source.provider,
                base_url: &source.base_url,
                api_base_url: api_base_url.to_owned(),
                actions_api_base_url: api_base_url.to_owned(),
                username: &source.username,
                token: &source.token,
            },
        },
        inputs,
    }
}

fn run_workflow_script(
    workflow: &'static crate::workflows::SystemWorkflow,
    context: &crate::workflows::WorkflowContext<'_>,
) -> Result<crate::workflows::ScriptRunResult, String> {
    crate::workflows::run_script_workflow(workflow, workflow.script_source().expect("script workflow"), context)
}

#[test]
fn update_github_actions_script_produces_diff_output() {
    if !php_available() {
        eprintln!("skipping PHP action test: no phpr or php runtime");
        return;
    }
    let mock = workflow_action_mock();
    let source = source_for("github", &mock.base_url);
    let repository = Repository {
        id: "repo-widget".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let action = crate::workflows::find("update-gh-actions").unwrap();
    let inputs = BTreeMap::new();
    let api_base = format!("{}/api/v3", mock.base_url);
    let context = workflow_context(action, &repository, &source, &api_base, &inputs);
    let result = run_workflow_script(action, &context).unwrap();
    assert!(
        result.success && result.exit_code == Some(0),
        "stdout={} stderr={}",
        result.stdout,
        result.stderr
    );
    assert!(result.runtime == "php" || result.runtime == "phpr");
    assert!(result.stdout.contains("actions/checkout@v4 -> v5"), "{}", result.stdout);
    assert!(result.stdout.contains("actions/setup-node@v4.0.0 -> v5.0.0"));
    assert!(result.stdout.contains("actions/cache@main -> v5.1.0"));
    assert!(
        result
            .stdout
            .contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa -> bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
    );
    assert!(
        result
            .stdout
            .contains("Updated 1 workflow file(s), 4 action reference(s) in diff output.")
    );

    assert!(!result.outbound.is_empty(), "PHP workflow HTTP calls must be audited");
    assert!(result.outbound.iter().any(|call| {
        call.provider == "github"
            && call.route == "GET /api/v3/repos/actions/checkout/releases/latest"
            && call.outcome == "ok"
    }));

    let outputs = &result.outputs;
    assert_eq!(outputs["has_changes"], true);
    assert_eq!(outputs["files"], json!([".github/workflows/ci.yml"]));
    assert_eq!(outputs["changes"].as_array().unwrap().len(), 4);
    let diff = outputs["diff"].as_str().unwrap();
    assert!(diff.contains("diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml"));
    assert!(diff.contains("-      - uses: actions/checkout@v4"));
    assert!(diff.contains("+      - uses: actions/checkout@v5"));
    assert!(diff.contains("+      - uses: actions/setup-node@v5.0.0"));
    assert!(diff.contains("+      - uses: actions/cache@v5.1.0"));
    assert!(diff.contains("+      - uses: actions/pin@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    assert!(diff.contains("       - uses: ./local-action"));
    assert!(diff.contains("       - uses: docker://alpine:3"));
    assert!(!diff.contains("lint.yaml"));

    let requests = mock.requests();
    assert!(
        !requests.iter().any(|request| request.method == "PUT"),
        "update workflow must not commit directly"
    );
    assert!(
        requests
            .iter()
            .filter(|request| request.path.contains("/repos/acme/widget/"))
            .all(|request| request.header("authorization") == Some(&format!("Bearer {}", source.token)))
    );
}

#[test]
fn open_pr_workflow_opens_pull_requests_on_github_gitea_and_gitlab() {
    if !php_available() {
        eprintln!("skipping PHP workflow test: no phpr or php runtime");
        return;
    }
    let github_mock = workflow_action_mock();
    let github_source = source_for("github", &github_mock.base_url);
    let github_repo = Repository {
        id: "repo-widget".to_owned(),
        source_id: github_source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let update_workflow = crate::workflows::find("update-gh-actions").unwrap();
    let no_inputs = BTreeMap::new();
    let update_base = format!("{}/api/v3", github_mock.base_url);
    let update_context = workflow_context(update_workflow, &github_repo, &github_source, &update_base, &no_inputs);
    let update = run_workflow_script(update_workflow, &update_context).unwrap();
    assert!(update.success, "{}", update.stdout);
    let diff = update.outputs["diff"].as_str().unwrap().to_owned();
    assert!(!diff.is_empty());

    let open_pr = crate::workflows::find("open-pr").unwrap();
    let mut pr_inputs = BTreeMap::new();
    pr_inputs.insert("diff".to_owned(), diff);
    pr_inputs.insert("title".to_owned(), "Update actions".to_owned());
    pr_inputs.insert("description".to_owned(), "Generated by Source Stove".to_owned());
    pr_inputs.insert("branch".to_owned(), "source-stove/test".to_owned());

    // GitHub
    let context = workflow_context(open_pr, &github_repo, &github_source, &update_base, &pr_inputs);
    let created = run_workflow_script(open_pr, &context).unwrap();
    assert!(created.success, "{}", created.stdout);
    assert_eq!(created.outputs["url"], "https://github.test/acme/widget/pull/42");
    assert_eq!(created.outputs["number"], 42);
    assert_eq!(created.outputs["branch"], "source-stove/test");
    assert_eq!(created.outputs["provider"], "github");
    assert_eq!(created.outputs["skipped"], false);
    assert_eq!(created.outputs["files"], json!([".github/workflows/ci.yml"]));
    let requests = github_mock.requests();
    let put = requests
        .iter()
        .find(|request| request.method == "PUT")
        .expect("github file update");
    let payload: Value = serde_json::from_str(&put.body).unwrap();
    assert_eq!(payload["sha"], "sha-ci");
    assert_eq!(payload["branch"], "source-stove/test");
    let updated = String::from_utf8(STANDARD.decode(payload["content"].as_str().unwrap()).unwrap()).unwrap();
    assert!(updated.contains("uses: actions/checkout@v5"));
    assert!(updated.contains("uses: actions/setup-node@v5.0.0"));
    assert!(updated.contains("uses: actions/cache@v5.1.0"));
    assert!(updated.contains("uses: actions/pin@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    assert!(updated.contains("uses: ./local-action"));
    assert!(updated.contains("uses: docker://alpine:3"));
    let refs = requests
        .iter()
        .find(|request| request.path == "/api/v3/repos/acme/widget/git/refs")
        .unwrap();
    let refs_payload: Value = serde_json::from_str(&refs.body).unwrap();
    assert_eq!(refs_payload["ref"], "refs/heads/source-stove/test");
    assert_eq!(refs_payload["sha"], "base-sha");
    let pull = requests
        .iter()
        .find(|request| request.path == "/api/v3/repos/acme/widget/pulls")
        .unwrap();
    let pull_payload: Value = serde_json::from_str(&pull.body).unwrap();
    assert_eq!(pull_payload["title"], "Update actions");
    assert_eq!(pull_payload["body"], "Generated by Source Stove");
    assert_eq!(pull_payload["head"], "source-stove/test");
    assert_eq!(pull_payload["base"], "main");
    assert!(
        requests
            .iter()
            .filter(|request| request.path.contains("/repos/acme/widget/"))
            .all(|request| request.header("authorization") == Some(&format!("Bearer {}", github_source.token)))
    );

    // Gitea
    let gitea_mock = MockServer::start(|request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v1/repos/org/tool/contents/.github/workflows/ci.yml") {
            if request.method == "PUT" {
                MockResponse::json(json!({"content": {}}))
            } else {
                MockResponse::json(json!({
                    "sha": "gitea-sha",
                    "content": base64_text(CI_WORKFLOW)
                }))
            }
        } else if path == "/api/v1/repos/org/tool/branches" && request.method == "POST" {
            MockResponse {
                status: 201,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        } else if path == "/api/v1/repos/org/tool/pulls" && request.method == "POST" {
            MockResponse::json(json!({
                "html_url": "https://gitea.test/org/tool/pulls/3",
                "number": 3
            }))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_source = source_for("gitea", &gitea_mock.base_url);
    let gitea_repo = Repository {
        id: "repo-gitea".to_owned(),
        source_id: gitea_source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "9".to_owned(),
        path: "org/tool".to_owned(),
        name: "tool".to_owned(),
        ..github_repo.clone()
    };
    let gitea_base = format!("{}/api/v1", gitea_mock.base_url);
    let context = workflow_context(open_pr, &gitea_repo, &gitea_source, &gitea_base, &pr_inputs);
    let gitea_result = run_workflow_script(open_pr, &context).unwrap();
    assert!(gitea_result.success, "{}", gitea_result.stdout);
    assert_eq!(gitea_result.outputs["url"], "https://gitea.test/org/tool/pulls/3");
    assert_eq!(gitea_result.outputs["number"], 3);
    assert_eq!(gitea_result.outputs["provider"], "gitea");
    let gitea_requests = gitea_mock.requests();
    let gitea_put = gitea_requests.iter().find(|request| request.method == "PUT").unwrap();
    let gitea_payload: Value = serde_json::from_str(&gitea_put.body).unwrap();
    let gitea_content =
        String::from_utf8(STANDARD.decode(gitea_payload["content"].as_str().unwrap()).unwrap()).unwrap();
    assert!(gitea_content.contains("uses: actions/checkout@v5"));
    let gitea_branch = gitea_requests
        .iter()
        .find(|request| request.path == "/api/v1/repos/org/tool/branches")
        .unwrap();
    let gitea_branch_payload: Value = serde_json::from_str(&gitea_branch.body).unwrap();
    assert_eq!(gitea_branch_payload["new_branch_name"], "source-stove/test");
    assert_eq!(gitea_branch_payload["old_branch_name"], "main");
    let gitea_pull = gitea_requests
        .iter()
        .find(|request| request.path == "/api/v1/repos/org/tool/pulls")
        .unwrap();
    let gitea_pull_payload: Value = serde_json::from_str(&gitea_pull.body).unwrap();
    assert_eq!(gitea_pull_payload["title"], "Update actions");
    assert_eq!(gitea_pull_payload["body"], "Generated by Source Stove");
    assert!(
        gitea_requests
            .iter()
            .all(|request| request.header("authorization") == Some(&format!("token {}", gitea_source.token)))
    );

    // GitLab
    let gitlab_mock = MockServer::start(|request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v4/projects/7/repository/files/") && path.contains("/raw") {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: CI_WORKFLOW.to_owned(),
            }
        } else if (path == "/api/v4/projects/7/repository/branches" || path == "/api/v4/projects/7/repository/commits")
            && request.method == "POST"
        {
            MockResponse {
                status: 201,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        } else if path == "/api/v4/projects/7/merge_requests" && request.method == "POST" {
            MockResponse {
                status: 201,
                headers: Vec::new(),
                body: json!({
                    "web_url": "https://gitlab.test/team/app/-/merge_requests/8",
                    "iid": 8
                })
                .to_string(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitlab_source = source_for("gitlab", &gitlab_mock.base_url);
    let gitlab_repo = Repository {
        id: "repo-gitlab".to_owned(),
        source_id: gitlab_source.id.clone(),
        provider: "gitlab".to_owned(),
        external_id: "7".to_owned(),
        path: "team/app".to_owned(),
        name: "app".to_owned(),
        ..github_repo.clone()
    };
    let gitlab_base = format!("{}/api/v4", gitlab_mock.base_url);
    let context = workflow_context(open_pr, &gitlab_repo, &gitlab_source, &gitlab_base, &pr_inputs);
    let gitlab_result = run_workflow_script(open_pr, &context).unwrap();
    assert!(gitlab_result.success, "{}", gitlab_result.stdout);
    assert_eq!(
        gitlab_result.outputs["url"],
        "https://gitlab.test/team/app/-/merge_requests/8"
    );
    assert_eq!(gitlab_result.outputs["number"], 8);
    assert_eq!(gitlab_result.outputs["provider"], "gitlab");
    let gitlab_requests = gitlab_mock.requests();
    let commit = gitlab_requests
        .iter()
        .find(|request| request.path == "/api/v4/projects/7/repository/commits")
        .unwrap();
    let commit_payload: Value = serde_json::from_str(&commit.body).unwrap();
    assert_eq!(commit_payload["branch"], "source-stove/test");
    let action = &commit_payload["actions"][0];
    assert_eq!(action["action"], "update");
    assert_eq!(action["file_path"], ".github/workflows/ci.yml");
    let commit_content = action["content"].as_str().unwrap();
    assert!(commit_content.contains("uses: actions/checkout@v5"));
    assert!(commit_content.contains("uses: actions/setup-node@v5.0.0"));
    let merge = gitlab_requests
        .iter()
        .find(|request| request.path == "/api/v4/projects/7/merge_requests")
        .unwrap();
    let merge_payload: Value = serde_json::from_str(&merge.body).unwrap();
    assert_eq!(merge_payload["source_branch"], "source-stove/test");
    assert_eq!(merge_payload["target_branch"], "main");
    assert_eq!(merge_payload["title"], "Update actions");
    assert_eq!(merge_payload["description"], "Generated by Source Stove");
    assert!(
        gitlab_requests
            .iter()
            .all(|request| request.header("private-token") == Some(gitlab_source.token.as_str()))
    );
}

#[test]
fn validate_yaml_action_validates_text_and_repository_files() {
    if !php_available() {
        eprintln!("skipping PHP action test: no phpr or php runtime");
        return;
    }
    let action = crate::workflows::find("validate-yaml").unwrap();
    let source = source_for("github", "http://127.0.0.1:1");
    let repository = Repository {
        id: "repo-widget".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let mut inputs = BTreeMap::new();
    inputs.insert(
        "yaml_text".to_owned(),
        "name: CI\non: push\njobs:\n  test:\n    steps:\n      - uses: actions/checkout@v4\n".to_owned(),
    );
    let context = workflow_context(action, &repository, &source, "http://127.0.0.1:1/api/v3", &inputs);
    let valid = run_workflow_script(action, &context).unwrap();
    assert!(valid.success, "{}", valid.stdout);
    assert!(valid.stdout.contains("YAML is valid: inline YAML text"));

    inputs.insert("yaml_text".to_owned(), "name: [unclosed".to_owned());
    let context = workflow_context(action, &repository, &source, "http://127.0.0.1:1/api/v3", &inputs);
    let invalid = run_workflow_script(action, &context).unwrap();
    assert!(!invalid.success);
    assert!(
        invalid
            .stdout
            .contains("YAML is invalid at line 1: unclosed flow collection"),
        "{}",
        invalid.stdout
    );

    let mock = MockServer::start(|request| {
        if request
            .path
            .starts_with("/api/v3/repos/acme/widget/contents/.github/workflows/ci.yml")
        {
            MockResponse::json(json!({
                "content": base64_text(CI_WORKFLOW)
            }))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let mock_source = source_for("github", &mock.base_url);
    let mut file_inputs = BTreeMap::new();
    file_inputs.insert("file_path".to_owned(), ".github/workflows/ci.yml".to_owned());
    let api_base = format!("{}/api/v3", mock.base_url);
    let context = workflow_context(action, &repository, &mock_source, &api_base, &file_inputs);
    let file_result = run_workflow_script(action, &context).unwrap();
    assert!(file_result.success, "{}", file_result.stdout);
    assert!(file_result.stdout.contains("YAML is valid: .github/workflows/ci.yml"));

    let mut both = BTreeMap::new();
    both.insert("file_path".to_owned(), ".github/workflows/ci.yml".to_owned());
    both.insert("yaml_text".to_owned(), "name: CI".to_owned());
    let context = workflow_context(action, &repository, &mock_source, &api_base, &both);
    let both_result = run_workflow_script(action, &context).unwrap();
    assert!(!both_result.success);
    assert!(
        both_result
            .stdout
            .contains("provide either file_path or yaml_text, not both")
    );

    // Anchor with nested block is valid YAML.
    let mut anchored = BTreeMap::new();
    anchored.insert(
        "yaml_text".to_owned(),
        "defaults: &defaults\n  runs-on: ubuntu-latest\njobs:\n  build:\n    <<: *defaults\n    steps:\n      - uses: actions/checkout@v4\n".to_owned(),
    );
    let context = workflow_context(action, &repository, &source, "http://127.0.0.1:1/api/v3", &anchored);
    let anchor_result = run_workflow_script(action, &context).unwrap();
    assert!(anchor_result.success, "{}", anchor_result.stdout);

    // The same file input works on Gitea and GitLab through their own APIs.
    let multi = MockServer::start(|request| {
        if request
            .path
            .starts_with("/api/v1/repos/org/tool/contents/.github/workflows/ci.yml")
        {
            MockResponse::json(json!({"content": base64_text(CI_WORKFLOW)}))
        } else if request.path.starts_with("/api/v4/projects/7/repository/files/") {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: CI_WORKFLOW.to_owned(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_source = source_for("gitea", &multi.base_url);
    let gitea_repo = Repository {
        id: "repo-gitea".to_owned(),
        source_id: gitea_source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "9".to_owned(),
        path: "org/tool".to_owned(),
        name: "tool".to_owned(),
        ..repository.clone()
    };
    let mut file_only = BTreeMap::new();
    file_only.insert("file_path".to_owned(), ".github/workflows/ci.yml".to_owned());
    let gitea_base = format!("{}/api/v1", multi.base_url);
    let context = workflow_context(action, &gitea_repo, &gitea_source, &gitea_base, &file_only);
    let gitea_result = run_workflow_script(action, &context).unwrap();
    assert!(gitea_result.success, "{}", gitea_result.stdout);

    let gitlab_source = source_for("gitlab", &multi.base_url);
    let gitlab_repo = Repository {
        id: "repo-gitlab".to_owned(),
        source_id: gitlab_source.id.clone(),
        provider: "gitlab".to_owned(),
        external_id: "7".to_owned(),
        path: "team/app".to_owned(),
        name: "app".to_owned(),
        ..repository.clone()
    };
    let gitlab_base = format!("{}/api/v4", multi.base_url);
    let context = workflow_context(action, &gitlab_repo, &gitlab_source, &gitlab_base, &file_only);
    let gitlab_result = run_workflow_script(action, &context).unwrap();
    assert!(gitlab_result.success, "{}", gitlab_result.stdout);
}

#[test]
fn http_api_workflow_runs_execute_single_list_and_composite_targets() {
    if !php_available() {
        eprintln!("skipping PHP workflow test: no phpr or php runtime");
        return;
    }
    let (_dir, state) = test_support::test_app("workflow-api");
    crate::server::start_workflow_runtime(&state).unwrap();
    let mock = workflow_action_mock();
    let source = source_for("github", &mock.base_url);
    let gitlab_source = Source {
        id: "source-gitlab".to_owned(),
        provider: "gitlab".to_owned(),
        label: "GitLab".to_owned(),
        base_url: "https://gitlab.example".to_owned(),
        username: "alice".to_owned(),
        token: "unit-gitlab".to_owned(),
        created_at: 1,
        last_sync_at: None,
        last_error: None,
        token_scopes: crate::data::TokenScopeInfo::default(),
        quota_remaining: None,
        quota_remaining_at: None,
    };
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.sources.push(gitlab_source.clone());
        user.repositories.push(Repository {
            id: "repo-widget".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,

            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        user.repositories.push(Repository {
            id: "repo-gitlab".to_owned(),
            source_id: gitlab_source.id,
            provider: "gitlab".to_owned(),
            external_id: "7".to_owned(),
            path: "team/app".to_owned(),
            name: "app".to_owned(),
            description: None,
            web_url: "https://gitlab.example/team/app".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,

            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }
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

    let (status, definitions) = request_json(&client, &cookie, Method::Get, "/api/workflows", None);
    assert_eq!(status, Status::Ok);
    let definitions = definitions.as_array().unwrap();
    assert_eq!(definitions.len(), 7);
    let composite = definitions
        .iter()
        .find(|definition| definition["id"] == "update-gh-actions-pr")
        .unwrap();
    assert_eq!(composite["kind"], "workflow");
    assert_eq!(composite["inputs"].as_array().unwrap().len(), 2);
    assert_eq!(composite["steps"].as_array().unwrap().len(), 4);
    assert_eq!(composite["steps"][0]["workflow_id"], "update-gh-actions");
    assert_eq!(composite["steps"][1]["workflow_id"], "catbus-review");
    assert_eq!(composite["steps"][2]["workflow_id"], "request-approval");
    assert_eq!(composite["steps"][3]["workflow_id"], "open-pr");
    let updater = definitions
        .iter()
        .find(|definition| definition["id"] == "update-gh-actions")
        .unwrap();
    assert_eq!(updater["outputs"][0]["name"], "diff");
    let open_pr = definitions
        .iter()
        .find(|definition| definition["id"] == "open-pr")
        .unwrap();
    assert_eq!(open_pr["inputs"].as_array().unwrap().len(), 4);
    let validate = definitions
        .iter()
        .find(|definition| definition["id"] == "validate-yaml")
        .unwrap();
    assert_eq!(validate["inputs"].as_array().unwrap().len(), 2);
    assert_eq!(validate["outputs"][0]["name"], "valid");
    let approval = definitions
        .iter()
        .find(|definition| definition["id"] == "request-approval")
        .unwrap();
    assert_eq!(approval["kind"], "approval");
    let review = definitions
        .iter()
        .find(|definition| definition["id"] == "catbus-review")
        .unwrap();
    assert_eq!(review["kind"], "ai");
    let internal_review = definitions
        .iter()
        .find(|definition| definition["id"] == "internal-pr-review")
        .unwrap();
    assert_eq!(internal_review["kind"], "ai");
    assert_eq!(internal_review["writes_repository"], false);

    // Invalid inputs and empty selections are rejected.
    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/workflows/runs",
        Some(json!({"workflow_id": "update-gh-actions", "repository_ids": []})),
    );
    assert_eq!(status, Status::BadRequest);
    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/workflows/runs",
        Some(json!({"workflow_id": "update-gh-actions", "repository_ids": ["repo-widget"], "inputs": {"bogus": "x"}})),
    );
    assert_eq!(status, Status::BadRequest);
    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/workflows/runs",
        Some(
            json!({"workflow_id": "update-gh-actions-pr", "repository_ids": ["repo-widget"], "inputs": {"title": "", "description": "x"}}),
        ),
    );
    assert_eq!(status, Status::BadRequest);

    // One run over a list: GitHub succeeds with diff output, GitLab is skipped.
    let (status, started) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/workflows/runs",
        Some(json!({
            "workflow_id": "update-gh-actions",
            "repository_ids": ["repo-widget", "repo-gitlab", "repo-widget"]
        })),
    );
    assert_eq!(status, Status::Accepted, "{started}");
    assert_eq!(started["total"], 2);
    let run_id = started["id"].as_str().unwrap().to_owned();
    let mut finished = Value::Null;
    for _ in 0..100 {
        let (status, current) = request_json(
            &client,
            &cookie,
            Method::Get,
            &format!("/api/workflows/runs/{run_id}"),
            None,
        );
        assert_eq!(status, Status::Ok);
        if current["status"] != "running" {
            finished = current;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(finished, Value::Null, "workflow run did not finish");
    assert_eq!(finished["status"], "success");
    assert_eq!(finished["workflow_id"], "update-gh-actions");
    assert_eq!(finished["results"].as_array().unwrap().len(), 2);
    assert_eq!(finished["results"][0]["status"], "success");
    assert!(
        finished["results"][0]["outputs"]["diff"]
            .as_str()
            .unwrap()
            .contains("+      - uses: actions/checkout@v5")
    );
    assert_eq!(finished["results"][1]["status"], "skipped");

    let (status, runs) = request_json(&client, &cookie, Method::Get, "/api/workflows/runs", None);
    assert_eq!(status, Status::Ok);
    assert_eq!(runs.as_array().unwrap().len(), 1);

    // Composite workflow calls update-gh-actions then open-pr with its diff.
    let (status, started) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/workflows/runs",
        Some(json!({
            "workflow_id": "update-gh-actions-pr",
            "repository_ids": ["repo-widget"],
            "inputs": {
                "title": "Update actions",
                "description": "Generated by Source Stove"
            }
        })),
    );
    assert_eq!(status, Status::Accepted, "{started}");
    let run_id = started["id"].as_str().unwrap().to_owned();
    let mut composite = Value::Null;
    for _ in 0..100 {
        let (_, current) = request_json(
            &client,
            &cookie,
            Method::Get,
            &format!("/api/workflows/runs/{run_id}"),
            None,
        );
        if current["status"] != "running" {
            composite = current;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(composite, Value::Null);
    assert_eq!(composite["status"], "waiting", "{composite}");
    assert_eq!(composite["results"][0]["status"], "waiting");
    let approval_id = composite["results"][0]["approval"]["id"].as_str().unwrap().to_owned();
    assert!(
        !mock
            .requests()
            .iter()
            .any(|request| request.path == "/api/v3/repos/acme/widget/pulls"),
        "open-pr must not run before approval"
    );

    let (status, approvals) = request_json(&client, &cookie, Method::Get, "/api/workflow-approvals", None);
    assert_eq!(status, Status::Ok);
    let approvals = approvals.as_array().unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0]["approval"]["id"], approval_id);
    assert_eq!(approvals[0]["repository_path"], "acme/widget");
    assert_eq!(approvals[0]["approval"]["verdict"], "unavailable");
    assert!(
        approvals[0]["approval"]["note"]
            .as_str()
            .unwrap()
            .contains("Configure an AI connector")
    );
    assert!(
        approvals[0]["approval"]["diff"]
            .as_str()
            .unwrap()
            .contains("+      - uses: actions/checkout@v5")
    );
    assert_eq!(approvals[0]["steps"].as_array().unwrap().len(), 2);

    let (status, decided) = request_json(
        &client,
        &cookie,
        Method::Post,
        &format!("/api/workflow-approvals/{approval_id}/decision"),
        Some(json!({"decision": "approve"})),
    );
    assert_eq!(status, Status::Ok, "{decided}");
    assert_eq!(decided["decision"], "approve");
    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Post,
        &format!("/api/workflow-approvals/{approval_id}/decision"),
        Some(json!({"decision": "refuse"})),
    );
    assert_eq!(status, Status::Conflict);

    let mut composite = Value::Null;
    for _ in 0..100 {
        let (_, current) = request_json(
            &client,
            &cookie,
            Method::Get,
            &format!("/api/workflows/runs/{run_id}"),
            None,
        );
        if current["status"] != "running" && current["status"] != "waiting" {
            composite = current;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(composite, Value::Null);
    assert_eq!(composite["status"], "success", "{composite}");
    assert_eq!(composite["results"][0]["status"], "success");
    let result = &composite["results"][0];
    assert_eq!(result["outputs"]["url"], "https://github.test/acme/widget/pull/42");
    assert_eq!(result["outputs"]["number"], 42);
    assert_eq!(result["outputs"]["skipped"], false);
    assert_eq!(result["outputs"]["review_verdict"], "unavailable");
    assert!(
        result["outputs"]["review_note"]
            .as_str()
            .unwrap()
            .contains("Configure an AI connector")
    );
    assert!(
        result["outputs"]["branch"]
            .as_str()
            .unwrap()
            .starts_with("source-stove/update-actions-")
    );
    assert!(
        result["outputs"]["diff"]
            .as_str()
            .unwrap()
            .contains("+      - uses: actions/checkout@v5")
    );
    let steps = result["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[0]["step_id"], "update");
    assert_eq!(steps[0]["workflow_id"], "update-gh-actions");
    assert_eq!(steps[0]["status"], "success");
    assert!(
        steps[0]["outputs"]["diff"]
            .as_str()
            .unwrap()
            .contains("diff --git a/.github/workflows/ci.yml")
    );
    assert_eq!(steps[1]["step_id"], "review");
    assert_eq!(steps[1]["workflow_id"], "catbus-review");
    assert_eq!(steps[1]["status"], "skipped");
    assert_eq!(steps[1]["outputs"]["verdict"], "unavailable");
    assert_eq!(steps[2]["step_id"], "approval");
    assert_eq!(steps[2]["workflow_id"], "request-approval");
    assert_eq!(steps[2]["status"], "success");
    assert_eq!(steps[2]["outputs"]["approved"], true);
    assert_eq!(steps[3]["step_id"], "open_pr");
    assert_eq!(steps[3]["workflow_id"], "open-pr");
    assert_eq!(steps[3]["status"], "success");
    assert_eq!(steps[3]["outputs"]["number"], 42);

    let pull = mock
        .requests()
        .into_iter()
        .find(|request| request.method == "POST" && request.path == "/api/v3/repos/acme/widget/pulls")
        .expect("pull request request");
    let pull_payload: Value = serde_json::from_str(&pull.body).unwrap();
    assert_eq!(pull_payload["title"], "Update actions");
    assert_eq!(pull_payload["body"], "Generated by Source Stove");
    assert_eq!(pull_payload["base"], "main");
    assert_eq!(pull_payload["head"], result["outputs"]["branch"]);

    // Refusing an approval stops the workflow before open-pr runs.
    let pulls_before_refusal = mock
        .requests()
        .iter()
        .filter(|request| request.method == "POST" && request.path == "/api/v3/repos/acme/widget/pulls")
        .count();
    let (status, refused_run) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/workflows/runs",
        Some(json!({
            "workflow_id": "update-gh-actions-pr",
            "repository_ids": ["repo-widget"],
            "inputs": {"title": "Refused actions", "description": "Do not open this"}
        })),
    );
    assert_eq!(status, Status::Accepted, "{refused_run}");
    let refused_run_id = refused_run["id"].as_str().unwrap().to_owned();
    let mut waiting = Value::Null;
    for _ in 0..100 {
        let (_, current) = request_json(
            &client,
            &cookie,
            Method::Get,
            &format!("/api/workflows/runs/{refused_run_id}"),
            None,
        );
        if current["status"] != "running" {
            waiting = current;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(waiting["status"], "waiting", "{waiting}");
    let refused_approval_id = waiting["results"][0]["approval"]["id"].as_str().unwrap().to_owned();
    let (status, decided) = request_json(
        &client,
        &cookie,
        Method::Post,
        &format!("/api/workflow-approvals/{refused_approval_id}/decision"),
        Some(json!({"decision": "refuse"})),
    );
    assert_eq!(status, Status::Ok, "{decided}");
    assert_eq!(decided["decision"], "refuse");
    let (_, after_refusal) = request_json(
        &client,
        &cookie,
        Method::Get,
        &format!("/api/workflows/runs/{refused_run_id}"),
        None,
    );
    assert_eq!(after_refusal["status"], "failed", "{after_refusal}");
    assert_eq!(after_refusal["results"][0]["status"], "refused");
    assert_eq!(after_refusal["results"][0]["summary"], "refused by user");
    assert_eq!(
        mock.requests()
            .iter()
            .filter(|request| request.method == "POST" && request.path == "/api/v3/repos/acme/widget/pulls")
            .count(),
        pulls_before_refusal
    );
    let (_, approvals) = request_json(&client, &cookie, Method::Get, "/api/workflow-approvals", None);
    assert!(approvals.as_array().unwrap().is_empty());

    // YAML text input run fails cleanly on invalid YAML and exposes outputs.
    let (status, started) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/workflows/runs",
        Some(json!({
            "workflow_id": "validate-yaml",
            "repository_ids": ["repo-widget"],
            "inputs": {"yaml_text": "name: [unclosed"}
        })),
    );
    assert_eq!(status, Status::Accepted, "{started}");
    let run_id = started["id"].as_str().unwrap().to_owned();
    let mut failed = Value::Null;
    for _ in 0..100 {
        let (_, current) = request_json(
            &client,
            &cookie,
            Method::Get,
            &format!("/api/workflows/runs/{run_id}"),
            None,
        );
        if current["status"] != "running" {
            failed = current;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(failed, Value::Null);
    assert_eq!(failed["status"], "failed");
    assert!(
        failed["results"][0]["stdout"]
            .as_str()
            .unwrap()
            .contains("YAML is invalid at line 1")
    );
    assert_eq!(failed["results"][0]["outputs"]["valid"], false);
    assert_eq!(failed["results"][0]["outputs"]["label"], "inline YAML text");

    let (status, audit) = request_json(&client, &cookie, Method::Get, "/api/audit", None);
    assert_eq!(status, Status::Ok);
    let entries = audit.as_array().unwrap();
    assert!(!entries.is_empty());
    assert!(entries.iter().all(|entry| entry["actor"]["kind"] == "user"));
    assert!(entries.iter().all(|entry| entry["actor"]["user_id"] == "alice"));
    assert!(entries.iter().any(|entry| {
        entry["provider"] == "github"
            && entry["route"] == "GET /api/v3/repos/acme/widget/contents/.github/workflows"
            && entry["status"] == 200
            && entry["outcome"] == "ok"
    }));
    assert!(entries.iter().any(|entry| {
        entry["provider"] == "github"
            && entry["route"] == "POST /api/v3/repos/acme/widget/pulls"
            && entry["outcome"] == "ok"
    }));

    let (status, workers) = request_json(&client, &cookie, Method::Get, "/api/workers", None);
    assert_eq!(status, Status::Ok);
    let workers = workers.as_array().unwrap();
    assert!(!workers.is_empty());
    assert!(workers[0]["last_seen_at"].as_u64().unwrap() > 0);
    assert!(workers[0]["status"].is_string());
}

fn items_github_mock() -> MockServer {
    MockServer::start(|request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v3/repos/acme/widget/issues?") {
            MockResponse::json(json!([
                {
                    "number": 10,
                    "title": "Bug A",
                    "html_url": "https://github.test/acme/widget/issues/10",
                    "labels": [{"name": "bug", "color": "d73a4a"}],
                    "assignees": [{"login": "alice", "avatar_url": "https://avatars.test/alice.png"}],
                    "created_at": "2026-01-02T10:00:00Z"
                },
                {
                    "number": 11,
                    "title": "Feature B",
                    "html_url": "https://github.test/acme/widget/issues/11",
                    "labels": [{"name": "enhancement", "color": "a2eeef"}],
                    "assignees": [],
                    "created_at": "2026-01-04T10:00:00Z"
                },
                {
                    "number": 12,
                    "title": "Filtered PR",
                    "pull_request": {},
                    "created_at": "2026-01-05T10:00:00Z"
                }
            ]))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls?") {
            MockResponse::json(json!([
                {
                    "number": 20,
                    "title": "Regular PR",
                    "html_url": "https://github.test/acme/widget/pull/20",
                    "user": {"login": "alice", "name": "Alice Example"},
                    "labels": [{"name": "enhancement", "color": "a2eeef"}],
                    "assignees": [{"login": "alice", "avatar_url": "https://avatars.test/alice.png"}],
                    "draft": false,
                    "base": {"ref": "main"},
                    "created_at": "2026-01-05T10:00:00Z"
                },
                {
                    "number": 21,
                    "title": "Draft PR",
                    "html_url": "https://github.test/acme/widget/pull/21",
                    "labels": [],
                    "assignees": [{"login": "bob", "avatar_url": "https://avatars.test/bob.png"}],
                    "draft": true,
                    "base": {"ref": "main"},
                    "created_at": "2026-01-06T10:00:00Z"
                },
                {
                    "number": 22,
                    "title": "Release PR",
                    "html_url": "https://github.test/acme/widget/pull/22",
                    "labels": [],
                    "assignees": [],
                    "draft": false,
                    "base": {"ref": "release"},
                    "created_at": "2026-01-03T10:00:00Z"
                }
            ]))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls/20/reviews") {
            MockResponse::json(json!([
                {"user": {"login": "alice", "avatar_url": "https://avatars.test/alice.png"}, "state": "APPROVED", "submitted_at": "2026-01-05T11:00:00Z"},
                {"user": {"login": "bob", "avatar_url": "https://avatars.test/bob.png"}, "state": "APPROVED", "submitted_at": "2026-01-05T12:00:00Z"},
                {"user": {"login": "bob", "avatar_url": "https://avatars.test/bob.png"}, "state": "CHANGES_REQUESTED", "submitted_at": "2026-01-05T13:00:00Z"},
                {"user": {"login": "carol", "avatar_url": "https://avatars.test/carol.png"}, "state": "COMMENTED", "submitted_at": "2026-01-05T14:00:00Z"},
                {"user": {"login": "dave", "avatar_url": "https://avatars.test/dave.png"}, "state": "APPROVED", "submitted_at": "2026-01-05T15:00:00Z"}
            ]))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls/21/reviews") {
            MockResponse::json(json!([]))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    })
}

#[test]
fn provider_layers_list_issues_and_pull_requests_with_approvals() {
    let registry = ProviderRegistry::builtin(Arc::new(crate::audit::AuditLog::memory()));

    // GitHub
    let github = items_github_mock();
    let source = source_for("github", &github.base_url);
    let repository = Repository {
        id: "repo-widget".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let provider = registry.get("github").unwrap();
    let mut issues = provider
        .list_issues(&source, &repository, &crate::audit::AuditActor::user("alice"))
        .unwrap();
    assert_eq!(issues.len(), 2);
    crate::providers::sort_issues(&mut issues);
    assert_eq!(issues[0].number, 11);
    assert_eq!(issues[0].title, "Feature B");
    assert_eq!(issues[0].labels[0].name, "enhancement");
    assert_eq!(issues[0].labels[0].color.as_deref(), Some("#a2eeef"));
    assert_eq!(issues[1].number, 10);
    assert_eq!(issues[1].assignees[0].username, "alice");
    assert_eq!(
        issues[1].assignees[0].avatar_url.as_deref(),
        Some("https://avatars.test/alice.png")
    );
    let mut pull_requests = provider
        .list_pull_requests(&source, &repository, &crate::audit::AuditActor::user("alice"))
        .unwrap();
    crate::providers::sort_pull_requests(&mut pull_requests);
    assert_eq!(
        pull_requests.iter().map(|item| item.number).collect::<Vec<_>>(),
        vec![20, 21, 22]
    );
    assert_eq!(pull_requests[0].target_branch, "main");
    assert_eq!(pull_requests[0].author.as_ref().unwrap().username, "alice");
    assert_eq!(pull_requests[0].author.as_ref().unwrap().name, "Alice Example");
    assert!(!pull_requests[0].is_draft);
    assert_eq!(pull_requests[1].number, 21);
    assert!(pull_requests[1].is_draft);
    assert_eq!(pull_requests[2].target_branch, "release");
    let actor = crate::audit::AuditActor::user("alice");
    let approvals = registry
        .get("github")
        .unwrap()
        .fetch_pull_request_approvals(&source, &repository, 20, &actor)
        .unwrap();
    let approval_usernames = approvals
        .iter()
        .map(|person| person.username.as_str())
        .collect::<Vec<_>>();
    assert_eq!(approval_usernames, vec!["alice", "dave"]);
    assert!(!pull_requests[0].approvals_known);
    assert_eq!(pull_requests[0].assignees[0].username, "alice");
    assert_eq!(pull_requests[0].labels[0].name, "enhancement");

    // GitLab
    let gitlab = MockServer::start(|request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v4/projects/7/issues?") {
            MockResponse::json(json!([{
                "iid": 30,
                "title": "GL Bug",
                "web_url": "https://gitlab.test/team/app/-/issues/30",
                "labels": ["bug"],
                "assignees": [{"username": "gina", "name": "Gina", "avatar_url": "https://avatars.test/gina.png"}],
                "created_at": "2026-01-01T10:00:00Z"
            }]))
        } else if path.starts_with("/api/v4/projects/7/merge_requests?") {
            MockResponse::json(json!([
                {
                    "iid": 40,
                    "title": "GL MR",
                    "web_url": "https://gitlab.test/team/app/-/merge_requests/40",
                    "author": {"username": "gitlab-user", "name": "GitLab User"},
                    "labels": ["review"],
                    "assignees": [{"username": "gina", "name": "Gina", "avatar_url": "https://avatars.test/gina.png"}],
                    "draft": false,
                    "target_branch": "main",
                    "created_at": "2026-01-02T10:00:00Z"
                },
                {
                    "iid": 41,
                    "title": "GL Draft MR",
                    "web_url": "https://gitlab.test/team/app/-/merge_requests/41",
                    "labels": [],
                    "assignees": [],
                    "draft": true,
                    "target_branch": "main",
                    "created_at": "2026-01-03T10:00:00Z"
                }
            ]))
        } else if path == "/api/v4/projects/7/merge_requests/40/approvals" {
            MockResponse::json(json!({
                "approved_by": [{"user": {"username": "gina", "name": "Gina", "avatar_url": "https://avatars.test/gina.png"}}]
            }))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let source = source_for("gitlab", &gitlab.base_url);
    let repository = Repository {
        id: "repo-gitlab".to_owned(),
        source_id: source.id.clone(),
        provider: "gitlab".to_owned(),
        external_id: "7".to_owned(),
        path: "team/app".to_owned(),
        name: "app".to_owned(),
        ..repository
    };
    let provider = registry.get("gitlab").unwrap();
    let issues = provider
        .list_issues(&source, &repository, &crate::audit::AuditActor::user("alice"))
        .unwrap();
    assert_eq!(issues[0].number, 30);
    assert_eq!(issues[0].labels[0].name, "bug");
    assert_eq!(issues[0].assignees[0].username, "gina");
    let mut pull_requests = provider
        .list_pull_requests(&source, &repository, &crate::audit::AuditActor::user("alice"))
        .unwrap();
    crate::providers::sort_pull_requests(&mut pull_requests);
    assert_eq!(pull_requests[0].number, 40);
    assert_eq!(pull_requests[0].author.as_ref().unwrap().username, "gitlab-user");
    assert_eq!(pull_requests[0].author.as_ref().unwrap().name, "GitLab User");
    let gitlab_approvals = registry
        .get("gitlab")
        .unwrap()
        .fetch_pull_request_approvals(&source, &repository, 40, &crate::audit::AuditActor::user("alice"))
        .unwrap();
    assert_eq!(gitlab_approvals[0].username, "gina");
    assert!(!pull_requests[0].approvals_known);
    assert!(pull_requests[1].is_draft);
    assert_eq!(pull_requests[1].target_branch, "main");

    // Gitea
    let gitea = MockServer::start(|request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v1/repos/org/tool/issues?") {
            MockResponse::json(json!([{
                "number": 50,
                "title": "GT Bug",
                "html_url": "https://gitea.test/org/tool/issues/50",
                "labels": [{"name": "bug", "color": "e11d48"}],
                "assignees": [{"login": "harry", "full_name": "Harry", "avatar_url": "https://avatars.test/harry.png"}],
                "created_at": "2026-01-01T10:00:00Z"
            }]))
        } else if path.starts_with("/api/v1/repos/org/tool/pulls?") {
            MockResponse::json(json!([{
                "number": 60,
                "title": "GT PR",
                "html_url": "https://gitea.test/org/tool/pulls/60",
                "user": {"login": "harry", "full_name": "Harry Gitea"},
                "labels": [{"name": "review", "color": "2563eb"}],
                "assignees": [{"login": "harry", "full_name": "Harry", "avatar_url": "https://avatars.test/harry.png"}],
                "draft": false,
                "base": {"ref": "main"},
                "created_at": "2026-01-02T10:00:00Z"
            }]))
        } else if path == "/api/v1/repos/org/tool/pulls/60/reviews" {
            MockResponse::json(json!([
                {"user": {"login": "harry", "full_name": "Harry", "avatar_url": "https://avatars.test/harry.png"}, "state": "APPROVED", "submitted_at": "2026-01-02T11:00:00Z"}
            ]))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let source = source_for("gitea", &gitea.base_url);
    let repository = Repository {
        id: "repo-gitea".to_owned(),
        source_id: source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "9".to_owned(),
        path: "org/tool".to_owned(),
        name: "tool".to_owned(),
        ..repository
    };
    let provider = registry.get("gitea").unwrap();
    let issues = provider
        .list_issues(&source, &repository, &crate::audit::AuditActor::user("alice"))
        .unwrap();
    assert_eq!(issues[0].number, 50);
    assert_eq!(issues[0].labels[0].color.as_deref(), Some("#e11d48"));
    let pull_requests = provider
        .list_pull_requests(&source, &repository, &crate::audit::AuditActor::user("alice"))
        .unwrap();
    assert_eq!(pull_requests[0].number, 60);
    assert_eq!(pull_requests[0].author.as_ref().unwrap().username, "harry");
    assert_eq!(pull_requests[0].author.as_ref().unwrap().name, "Harry Gitea");
    let gitea_approvals = registry
        .get("gitea")
        .unwrap()
        .fetch_pull_request_approvals(&source, &repository, 60, &crate::audit::AuditActor::user("alice"))
        .unwrap();
    assert_eq!(gitea_approvals[0].name, "Harry");
    assert!(!pull_requests[0].approvals_known);
    assert_eq!(pull_requests[0].target_branch, "main");
}

#[test]
fn http_api_repository_issues_pull_requests_and_icons() {
    let (_dir, state) = test_support::test_app("repository-items-api");
    let mock = items_github_mock();
    let source = source_for("github", &mock.base_url);
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.repositories.push(Repository {
            id: "repo-widget".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,

            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }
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

    let (status, icons) = request_json(&client, &cookie, Method::Get, "/api/icons", None);
    assert_eq!(status, Status::Ok);
    assert!(icons["bugOutline"].as_str().unwrap().starts_with('M'));
    assert!(icons["pullRequest"].as_str().unwrap().starts_with('M'));
    assert!(icons["approved"].as_str().unwrap().starts_with('M'));
    assert!(icons["assignee"].as_str().unwrap().starts_with('M'));

    let (status, issues) = request_json(
        &client,
        &cookie,
        Method::Get,
        "/api/repositories/repo-widget/issues",
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(issues["repository"]["path"], "acme/widget");
    assert_eq!(issues["issues"].as_array().unwrap().len(), 2);
    assert_eq!(issues["issues"][0]["number"], 11);
    assert_eq!(issues["issues"][1]["labels"][0]["name"], "bug");
    assert_eq!(issues["issues"][1]["assignees"][0]["username"], "alice");

    let (status, pull_requests) = request_json(
        &client,
        &cookie,
        Method::Get,
        "/api/repositories/repo-widget/pull-requests",
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(pull_requests["repository"]["path"], "acme/widget");
    let items = pull_requests["pull_requests"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["number"], 20);
    assert_eq!(items[0]["target_branch"], "main");
    assert_eq!(items[0]["approvals"].as_array().unwrap().len(), 0);
    assert_eq!(items[0]["approvals_known"], false);
    let (status, approvals) = request_json(
        &client,
        &cookie,
        Method::Get,
        "/api/repositories/repo-widget/pull-requests/20/approvals",
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(approvals["approvals"].as_array().unwrap().len(), 2);
    assert_eq!(items[1]["number"], 21);
    assert_eq!(items[1]["is_draft"], true);
    assert_eq!(items[2]["number"], 22);
    assert_eq!(items[2]["target_branch"], "release");

    let (status, _) = request_json(&client, &cookie, Method::Get, "/api/repositories/missing/issues", None);
    assert_eq!(status, Status::NotFound);
}

#[test]
fn listing_cache_ttl_email_invalidation_zero_count_and_50_item_limit() {
    let (_dir, state) = test_support::test_app("listing-cache");
    let mock = items_github_mock();
    let source = source_for("github", &mock.base_url);
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.repositories.push(Repository {
            id: "repo-widget".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: false,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,

            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }

    let (_, issues) =
        service::list_repository_issues(&state, "alice", "repo-widget", &crate::audit::AuditActor::user("alice"))
            .unwrap();
    assert_eq!(issues.len(), 2);
    let after_first_issues = mock.requests().len();
    let (_, cached_issues) =
        service::list_repository_issues(&state, "alice", "repo-widget", &crate::audit::AuditActor::user("alice"))
            .unwrap();
    assert_eq!(cached_issues.len(), 2);
    assert_eq!(
        mock.requests().len(),
        after_first_issues,
        "second issues listing should use the 24h cache"
    );

    let (_, pull_requests) = service::list_repository_pull_requests(
        &state,
        "alice",
        "repo-widget",
        &crate::audit::AuditActor::user("alice"),
    )
    .unwrap();
    assert_eq!(pull_requests.len(), 3);
    let after_first_prs = mock.requests().len();
    let (_, cached_prs) = service::list_repository_pull_requests(
        &state,
        "alice",
        "repo-widget",
        &crate::audit::AuditActor::user("alice"),
    )
    .unwrap();
    assert_eq!(cached_prs.len(), 3);
    assert_eq!(
        mock.requests().len(),
        after_first_prs,
        "second PR listing should use the 24h cache"
    );

    // A matching email event invalidates both listing caches.
    let event = EmailEvent::new(
        "imap-1",
        "INBOX",
        1,
        EmailSignal {
            provider: "github".to_owned(),
            repo_path: "acme/widget".to_owned(),
            instance: "127.0.0.1".to_owned(),
            event_type: Some("issues".to_owned()),
            kind: None,
            number: None,
        },
        EmailHeaders::default(),
    );
    service::apply_event(&state, "alice", &event, &crate::audit::AuditActor::automation()).unwrap();
    let (_, refreshed) =
        service::list_repository_issues(&state, "alice", "repo-widget", &crate::audit::AuditActor::user("alice"))
            .unwrap();
    assert_eq!(refreshed.len(), 2);
    assert_eq!(
        mock.requests().len(),
        after_first_prs + 1,
        "email event should force a fresh issues fetch"
    );
    let after_event = mock.requests().len();
    let (_, refreshed_prs) = service::list_repository_pull_requests(
        &state,
        "alice",
        "repo-widget",
        &crate::audit::AuditActor::user("alice"),
    )
    .unwrap();
    assert_eq!(refreshed_prs.len(), 3);
    assert!(mock.requests().len() > after_event);

    // Expired cache (>24h) forces a fresh fetch.
    {
        let mut data = state.lock_data();
        let cache = data
            .user_mut("alice")
            .listing_cache
            .get_mut("repo-widget")
            .unwrap()
            .issues
            .as_mut()
            .unwrap();
        cache.fetched_at = crate::util::now_unix() - 90_000;
    }
    let before_expired = mock.requests().len();
    let (_, after_expiry) =
        service::list_repository_issues(&state, "alice", "repo-widget", &crate::audit::AuditActor::user("alice"))
            .unwrap();
    assert_eq!(after_expiry.len(), 2);
    assert_eq!(mock.requests().len(), before_expired + 1);

    // Refreshing the repository bursts all listing cache entries.
    {
        let data = state.lock_data();
        let cache = data.user("alice").unwrap().listing_cache.get("repo-widget").unwrap();
        assert!(cache.issues.is_some() || cache.pull_requests.is_some());
    }
    service::refresh_counts(&state, "alice", "repo-widget", &crate::audit::AuditActor::user("alice")).unwrap();
    {
        let data = state.lock_data();
        let cache = data.user("alice").unwrap().listing_cache.get("repo-widget");
        let cache_cleared = cache.is_none_or(|cache| cache.issues.is_none() && cache.pull_requests.is_none());
        assert!(cache_cleared, "refresh must clear the listing cache");
    }

    // Known zero counts bypass fetching and caching entirely.
    {
        let mut data = state.lock_data();
        let repository = data
            .user_mut("alice")
            .repositories
            .iter_mut()
            .find(|repository| repository.id == "repo-widget")
            .unwrap();
        repository.counts.issues = Some(0);
        repository.counts.open_prs = Some(0);
    }
    let before_zero = mock.requests().len();
    let (_, zero_issues) =
        service::list_repository_issues(&state, "alice", "repo-widget", &crate::audit::AuditActor::user("alice"))
            .unwrap();
    assert!(zero_issues.is_empty());
    let (_, zero_prs) = service::list_repository_pull_requests(
        &state,
        "alice",
        "repo-widget",
        &crate::audit::AuditActor::user("alice"),
    )
    .unwrap();
    assert!(zero_prs.is_empty());
    assert_eq!(mock.requests().len(), before_zero);

    // The listing is capped at 50 items (newest first after sorting).
    let many = MockServer::start(|request| {
        if request.path.starts_with("/api/v3/repos/acme/widget/issues?") {
            let items = (1..=55)
                .map(|number| {
                    json!({
                        "number": number,
                        "title": format!("Issue {number}"),
                        "html_url": format!("https://github.test/acme/widget/issues/{number}"),
                        "labels": [],
                        "assignees": [],
                        "created_at": format!("2026-01-01T10:{:02}:{:02}Z", number / 60, number % 60)
                    })
                })
                .collect::<Vec<_>>();
            MockResponse::json(Value::Array(items))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let (_many_dir, many_state) = test_support::test_app("listing-limit");
    let mut many_source = source_for("github", &many.base_url);
    many_source.id = "source-many".to_owned();
    {
        let mut data = many_state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(many_source.clone());
        user.repositories.push(Repository {
            id: "repo-many".to_owned(),
            source_id: many_source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: false,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,

            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }
    let (_, limited) = service::list_repository_issues(
        &many_state,
        "alice",
        "repo-many",
        &crate::audit::AuditActor::user("alice"),
    )
    .unwrap();
    assert_eq!(limited.len(), 50);
    assert_eq!(limited[0].number, 55);
    assert_eq!(limited[49].number, 6);
}

#[test]
fn http_api_user_settings_timezone_validation_and_persistence() {
    let (_dir, state) = test_support::test_app("settings-api");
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

    let (status, settings) = request_json(&client, &cookie, Method::Get, "/api/settings", None);
    assert_eq!(status, Status::Ok);
    assert_eq!(settings["timezone"], "UTC");
    assert!(
        settings["ai_tool_options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool == "Read")
    );
    assert!(
        settings["ai_tool_options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool == "Bash")
    );

    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Put,
        "/api/settings",
        Some(json!({"timezone": "Mars/Olympus"})),
    );
    assert_eq!(status, Status::BadRequest);

    let (status, updated) = request_json(
        &client,
        &cookie,
        Method::Put,
        "/api/settings",
        Some(json!({"timezone": "Europe/Paris"})),
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(updated["timezone"], "Europe/Paris");

    let (_, persisted) = request_json(&client, &cookie, Method::Get, "/api/settings", None);
    assert_eq!(persisted["timezone"], "Europe/Paris");
    assert!(persisted["ai_connector"].is_null());

    let (status, saved) = request_json(
        &client,
        &cookie,
        Method::Put,
        "/api/settings/ai-connector",
        Some(json!({
            "name": "Review bot",
            "kind": "catbus",
            "binary": "catbus-agent",
            "relay_url": "https://relay.example",
            "relay_token": "relay-secret-value",
            "system_prompt": "You are a careful reviewer.",
            "allowed_tools": ["Grep", "Read", "Grep"],
            "timeout_secs": 120
        })),
    );
    assert_eq!(status, Status::Ok, "{saved}");
    assert_eq!(saved["ai_connector"]["name"], "Review bot");
    assert_eq!(saved["ai_connector"]["relay_url"], "https://relay.example");
    assert_eq!(saved["ai_connector"]["relay_token_set"], true);
    assert_eq!(saved["ai_connector"]["timeout_secs"], 120);
    assert_eq!(saved["ai_connector"]["system_prompt"], "You are a careful reviewer.");
    assert_eq!(saved["ai_connector"]["allowed_tools"], json!(["Read", "Grep"]));
    assert!(saved["ai_connector"].get("review_prompt").is_none());
    assert!(!saved.to_string().contains("relay-secret-value"));

    let (status, kept) = request_json(
        &client,
        &cookie,
        Method::Put,
        "/api/settings/ai-connector",
        Some(json!({
            "name": "Review bot",
            "kind": "catbus",
            "binary": "/usr/local/bin/catbus-agent",
            "relay_url": "https://relay.example",
            "relay_token": "",
            "system_prompt": "",
            "allowed_tools": ["Read"],
            "timeout_secs": 180
        })),
    );
    assert_eq!(status, Status::Ok, "{kept}");
    assert_eq!(kept["ai_connector"]["relay_token_set"], true);
    assert_eq!(kept["ai_connector"]["binary"], "/usr/local/bin/catbus-agent");
    assert_eq!(kept["ai_connector"]["system_prompt"], "");
    assert_eq!(kept["ai_connector"]["allowed_tools"], json!(["Read"]));
    {
        let data = state.lock_data();
        let stored = data.user("alice").unwrap().settings.ai_connector.as_ref().unwrap();
        assert_eq!(stored.relay_token, "relay-secret-value");
    }

    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Put,
        "/api/settings/ai-connector",
        Some(json!({
            "name": "Bad",
            "kind": "other",
            "binary": "catbus-agent",
            "relay_url": "https://relay.example",
            "relay_token": "token",
            "system_prompt": "",
            "allowed_tools": [],
            "timeout_secs": 180
        })),
    );
    assert_eq!(status, Status::BadRequest);

    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Put,
        "/api/settings/ai-connector",
        Some(json!({
            "name": "Bad tool",
            "kind": "catbus",
            "binary": "catbus-agent",
            "relay_url": "https://relay.example",
            "relay_token": "token",
            "system_prompt": "",
            "allowed_tools": ["NotATool"],
            "timeout_secs": 180
        })),
    );
    assert_eq!(status, Status::BadRequest);

    let (status, removed) = request_json(&client, &cookie, Method::Delete, "/api/settings/ai-connector", None);
    assert_eq!(status, Status::Ok, "{removed}");
    assert!(removed["ai_connector"].is_null());

    let data = state.lock_data();
    assert_eq!(data.user("alice").unwrap().settings.timezone, "Europe/Paris");
}

#[test]
fn outbound_http_records_provider_routes_actors_and_errors() {
    let audit = Arc::new(AuditLog::memory());
    let registry = ProviderRegistry::builtin(Arc::clone(&audit));
    let mock = items_github_mock();
    let source = source_for("github", &mock.base_url);
    let repository = Repository {
        id: "repo-widget".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let provider = registry.get("github").unwrap();
    provider
        .list_issues(&source, &repository, &AuditActor::user("alice"))
        .unwrap();
    provider
        .list_issues(&source, &repository, &AuditActor::automation())
        .unwrap();

    let missing = Repository {
        id: "repo-missing".to_owned(),
        path: "acme/missing".to_owned(),
        ..repository
    };
    let error = provider
        .list_issues(&source, &missing, &AuditActor::user("bob"))
        .unwrap_err();
    assert!(error.0.contains("404"));

    let entries = audit.recent(10);
    assert_eq!(entries.len(), 3);
    let user_entry = entries
        .iter()
        .find(|entry| {
            entry.actor.kind == crate::audit::AuditActorKind::User && entry.actor.user_id.as_deref() == Some("alice")
        })
        .unwrap();
    assert_eq!(user_entry.provider, "github");
    assert_eq!(user_entry.route, "GET /api/v3/repos/acme/widget/issues");
    assert_eq!(user_entry.status, Some(200));
    assert_eq!(user_entry.outcome, "ok");
    assert!(user_entry.last_action_at > 0);
    let automation_entry = entries
        .iter()
        .find(|entry| entry.actor.kind == crate::audit::AuditActorKind::Automation)
        .unwrap();
    assert_eq!(automation_entry.actor.user_id, None);
    let error_entry = entries
        .iter()
        .find(|entry| entry.actor.user_id.as_deref() == Some("bob"))
        .unwrap();
    assert_eq!(error_entry.route, "GET /api/v3/repos/acme/missing/issues");
    assert_eq!(error_entry.status, Some(404));
    assert_eq!(error_entry.outcome, "error");
    assert!(error_entry.error.is_some());
}

#[test]
fn audit_log_persists_sorts_and_returns_last_100() {
    let dir = test_support::ScratchDir::new("audit-log");
    let path = dir.path().join("audit.json");
    let log = AuditLog::load(&path).unwrap();
    for index in 0..105_u64 {
        log.record(AuditEntry {
            id: format!("entry-{index}"),
            provider: "github".to_owned(),
            route: format!("GET /route/{index}"),
            actor: AuditActor::user("alice"),
            status: Some(200),
            outcome: "ok".to_owned(),
            error: None,
            last_action_at: index,
        });
    }
    let recent = log.recent(100);
    assert_eq!(recent.len(), 100);
    assert_eq!(recent[0].last_action_at, 104);
    assert_eq!(recent[99].last_action_at, 5);

    let reloaded = AuditLog::load(&path).unwrap();
    let persisted = reloaded.recent(3);
    assert_eq!(persisted[0].last_action_at, 104);
    assert_eq!(persisted[2].last_action_at, 102);
    assert_eq!(persisted[0].actor.user_id.as_deref(), Some("alice"));
}

#[test]
fn cli_state_directory_owner_guard_refuses_other_uid() {
    let dir = test_support::ScratchDir::new("owner-guard");
    let state = dir.path().join("state");
    let euid = crate::util::current_euid().unwrap();
    crate::util::ensure_owned_state_dir_as(&state, euid).unwrap();
    let error = crate::util::ensure_owned_state_dir_as(&state, euid.wrapping_add(1)).unwrap_err();
    assert!(error.contains("owned by uid"), "{error}");
    assert!(error.contains("refusing"), "{error}");

    let file_path = dir.path().join("not-a-dir");
    std::fs::write(&file_path, b"x").unwrap();
    let error = crate::util::ensure_owned_state_dir_as(&file_path, euid).unwrap_err();
    assert!(error.contains("not a directory"), "{error}");
}

#[test]
fn gitea_disabled_issues_counts_as_zero() {
    let issue_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let issue_requests_for_mock = Arc::clone(&issue_requests);
    let gitea = MockServer::start(move |request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v1/repos/org/tool/issues") {
            if path.contains("type=pulls") {
                MockResponse::json(json!([])).with_header("X-Total-Count", "3")
            } else {
                issue_requests_for_mock.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                MockResponse {
                    status: 403,
                    headers: Vec::new(),
                    body: "{\"message\":\"no permission to read issues or pulls\"}".to_owned(),
                }
            }
        } else if path == "/api/v1/repos/org/tool" {
            MockResponse::json(json!({
                "has_issues": false,
                "open_issues_count": 0,
                "open_pr_counter": 2
            }))
        } else if path.starts_with("/api/v1/user/repos") {
            MockResponse::json(json!([{
                "id": 9,
                "full_name": "org/tool",
                "name": "tool",
                "html_url": "https://gitea.test/org/tool",
                "default_branch": "main",
                "archived": false,
                "has_issues": false,
                "has_pull_requests": true
            }]))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let source = source_for("gitea", &gitea.base_url);
    let repositories = registry
        .get("gitea")
        .unwrap()
        .list_repositories(&source, &AuditActor::user("alice"))
        .unwrap();
    assert_eq!(repositories[0].has_issues, Some(false));
    assert_eq!(repositories[0].has_pull_requests, Some(true));
    let mut repository = Repository {
        id: "repo-gitea".to_owned(),
        source_id: source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "9".to_owned(),
        path: "org/tool".to_owned(),
        name: "tool".to_owned(),
        description: None,
        web_url: "https://gitea.test/org/tool".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let counts = registry
        .get("gitea")
        .unwrap()
        .fetch_counts(&source, &repository, &AuditActor::user("alice"))
        .unwrap();
    assert_eq!(counts.issues, 0);
    assert_eq!(counts.open_prs, 3);

    // Once the repository sync has recorded has_issues=false, the issues
    // endpoint is not called at all.
    assert!(issue_requests.load(std::sync::atomic::Ordering::Relaxed) >= 1);
    issue_requests.store(0, std::sync::atomic::Ordering::Relaxed);
    repository.has_issues = Some(false);
    let counts = registry
        .get("gitea")
        .unwrap()
        .fetch_counts(&source, &repository, &AuditActor::user("alice"))
        .unwrap();
    assert_eq!(counts.issues, 0);
    assert_eq!(counts.open_prs, 3);
    assert_eq!(issue_requests.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn github_provider_includes_organization_repositories_without_duplicates() {
    let mock = MockServer::start(|request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v3/user/repos") {
            MockResponse::json(json!([{
                "id": 1,
                "full_name": "alice/personal",
                "name": "personal",
                "html_url": "https://github.test/alice/personal",
                "default_branch": "main",
                "archived": false
            }]))
        } else if path.starts_with("/api/v3/user/orgs") {
            MockResponse::json(json!([
                {"login": "acme-org"},
                {"login": "restricted-org"}
            ]))
        } else if path.starts_with("/api/v3/orgs/acme-org/repos") {
            MockResponse::json(json!([
                {
                    "id": 2,
                    "full_name": "acme-org/shared",
                    "name": "shared",
                    "html_url": "https://github.test/acme-org/shared",
                    "default_branch": "main",
                    "archived": false
                },
                {
                    "id": 1,
                    "full_name": "alice/personal",
                    "name": "personal",
                    "html_url": "https://github.test/alice/personal",
                    "default_branch": "main",
                    "archived": false
                }
            ]))
        } else if path.starts_with("/api/v3/orgs/restricted-org/repos") {
            MockResponse {
                status: 403,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let source = source_for("github", &mock.base_url);
    let repositories = registry
        .get("github")
        .unwrap()
        .list_repositories(&source, &AuditActor::user("alice"))
        .unwrap();
    let paths = repositories
        .iter()
        .map(|repository| repository.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths, vec!["alice/personal", "acme-org/shared"]);
    assert!(
        mock.requests()
            .iter()
            .any(|request| request.path.starts_with("/api/v3/orgs/acme-org/repos"))
    );
}

// ---------------------------------------------------------------------------
// Mock HTTP server for provider and API tests
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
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
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break bytes.len(),
            Ok(read) => bytes.extend_from_slice(&chunk[..read]),
        }
    };
    let header_text = String::from_utf8_lossy(&bytes[..header_end.min(bytes.len())]);
    let mut lines = header_text.split("\r\n");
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
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = (header_end + 4).min(bytes.len());
    while bytes.len() < body_start.saturating_add(content_length) {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => bytes.extend_from_slice(&chunk[..read]),
        }
    }
    let body_end = body_start.saturating_add(content_length).min(bytes.len());
    let body = String::from_utf8_lossy(&bytes[body_start..body_end]).into_owned();
    let request = RecordedRequest {
        method,
        path,
        headers,
        body,
    };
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
        if request.method == "POST" && request.path == "/api/graphql" {
            MockResponse::json(json!({
                "data": {
                    "repository": {
                        "issues": { "totalCount": 5 },
                        "pullRequests": { "totalCount": 2 }
                    }
                }
            }))
        } else if request.path.starts_with("/api/v3/user/repos") {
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
        } else if request.path.contains("/issues?") && request.path.contains("per_page=1") {
            MockResponse::json(json!([{ "number": 1 }])).with_header(
                "Link",
                "<https://api.github.test/repos/acme/widget/issues?state=open&per_page=1&page=7>; rel=\"last\"",
            )
        } else if request.path.contains("/pulls?") && request.path.contains("per_page=1") {
            MockResponse::json(json!([{ "number": 1 }])).with_header(
                "Link",
                "<https://api.github.test/repos/acme/widget/pulls?state=open&per_page=1&page=2>; rel=\"last\"",
            )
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
    let token_scopes = match provider {
        "github" => crate::data::TokenScopeInfo {
            kind: Some("classic".to_owned()),
            scopes: vec!["repo".to_owned(), "workflow".to_owned()],
            checked_at: Some(1),
            error: None,
        },
        "gitlab" => crate::data::TokenScopeInfo {
            kind: Some("personal access token".to_owned()),
            scopes: vec!["api".to_owned()],
            checked_at: Some(1),
            error: None,
        },
        "gitea" => crate::data::TokenScopeInfo {
            kind: Some("access token".to_owned()),
            scopes: vec!["write:repository".to_owned()],
            checked_at: Some(1),
            error: None,
        },
        _ => crate::data::TokenScopeInfo::default(),
    };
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
        token_scopes,
        quota_remaining: None,
        quota_remaining_at: None,
    }
}

#[test]
fn provider_layers_list_repositories_and_fetch_counts() {
    let registry = ProviderRegistry::builtin(Arc::new(crate::audit::AuditLog::memory()));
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
    let repos = provider
        .list_repositories(&source, &crate::audit::AuditActor::user("alice"))
        .unwrap();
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
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    assert_eq!(
        provider
            .fetch_counts(&source, &stored, &crate::audit::AuditActor::user("alice"))
            .unwrap(),
        ProviderCounts { issues: 5, open_prs: 2 }
    );

    // GitLab
    let gitlab = gitlab_mock();
    let source = source_for("gitlab", &gitlab.base_url);
    let provider = registry.get("gitlab").unwrap();
    let repos = provider
        .list_repositories(&source, &crate::audit::AuditActor::user("alice"))
        .unwrap();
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
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    assert_eq!(
        provider
            .fetch_counts(&source, &stored, &crate::audit::AuditActor::user("alice"))
            .unwrap(),
        ProviderCounts { issues: 4, open_prs: 1 }
    );

    // Gitea
    let gitea = gitea_mock();
    let source = source_for("gitea", &gitea.base_url);
    let provider = registry.get("gitea").unwrap();
    let repos = provider
        .list_repositories(&source, &crate::audit::AuditActor::user("alice"))
        .unwrap();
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
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    assert_eq!(
        provider
            .fetch_counts(&source, &stored, &crate::audit::AuditActor::user("alice"))
            .unwrap(),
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
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,

            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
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

    let (status, polled) = request_json(
        &client,
        &cookie,
        Method::Post,
        &format!("/api/imap/{account_id}/poll"),
        None,
    );
    assert_eq!(status, Status::Ok);
    assert!(polled["last_polled_at"].is_number());
    assert!(polled["last_error"].is_null());
    assert!(!polled.to_string().contains("mailbox-secret"));

    let (status, _) = request_json(&client, &cookie, Method::Post, "/api/imap/missing/poll", None);
    assert_eq!(status, Status::NotFound);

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
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,

        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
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
            instance: "127.0.0.1".to_owned(),
            event_type: Some("issues".to_owned()),
            kind: None,
            number: None,
        },
        EmailHeaders::default(),
    );
    service::apply_event(&state, "alice", &event, &crate::audit::AuditActor::automation()).unwrap();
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

    // Project assignment counts an uninitialized repository on the project.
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
    assert_eq!(overview["repositories"], json!([]));

    // Setting up the repository fetches counts and puts it on home.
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

    let (_, overview) = request_json(&client, &cookie, Method::Get, "/api/overview", None);
    assert_eq!(overview["projects"][0]["repository_count"], 1);
    assert_eq!(overview["repositories"].as_array().unwrap().len(), 1);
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

fn web_source_has_word(line: &str, word: &str) -> bool {
    line.split(|character: char| !character.is_ascii_alphanumeric())
        .any(|part| part == word)
}

fn scan_web_sources(directory: &std::path::Path, problems: &mut Vec<String>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scan_web_sources(&path, problems);
            continue;
        }
        let extension = path.extension().and_then(std::ffi::OsStr::to_str).unwrap_or("");
        if extension != "ts" && extension != "vue" {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (index, line) in text.lines().enumerate() {
            if web_source_has_word(line, "any") || web_source_has_word(line, "unknown") {
                problems.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
            }
        }
    }
}

#[test]
fn gitea_pull_request_detail_reads_raw_diff_without_inline_patch() {
    let gitea = MockServer::start(|request| {
        let path = request.path.as_str();
        if path == "/api/v1/repos/org/tool/pulls/5" {
            MockResponse::json(json!({
                "number": 5,
                "title": "Gitea PR",
                "state": "open",
                "user": {"login": "alice", "full_name": "Alice"},
                "head": {"ref": "feature/gitea", "sha": "gitea-head-sha"},
                "base": {"ref": "main", "sha": "gitea-base-sha"},
                "created_at": "2026-01-01T10:00:00Z",
                "updated_at": "2026-01-02T10:00:00Z",
                "html_url": "https://gitea.test/org/tool/pulls/5"
            }))
        } else if path.starts_with("/api/v1/repos/org/tool/pulls/5/files") {
            MockResponse::json(json!([
                {
                    "filename": "src/a.php",
                    "status": "modified",
                    "additions": 1,
                    "deletions": 1
                },
                {
                    "filename": "img.png",
                    "status": "modified",
                    "additions": 0,
                    "deletions": 0
                }
            ]))
        } else if path == "/api/v1/repos/org/tool/pulls/5.diff" {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: "diff --git a/src/a.php b/src/a.php\n--- a/src/a.php\n+++ b/src/a.php\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/img.png b/img.png\nBinary files a/img.png and b/img.png differ\n"
                    .to_owned(),
            }
        } else if path == "/api/v1/repos/org/tool/pulls/5/reviews" {
            MockResponse::json(json!([]))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let source = source_for("gitea", &gitea.base_url);
    let repository = Repository {
        id: "repo-gitea".to_owned(),
        source_id: source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "9".to_owned(),
        path: "org/tool".to_owned(),
        name: "tool".to_owned(),
        description: None,
        web_url: "https://gitea.test/org/tool".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: Some(true),
        has_pull_requests: Some(true),
        has_actions: None,
        open_issues_count: None,
    };
    let detail = registry
        .get("gitea")
        .unwrap()
        .fetch_pull_request_detail(&source, &repository, 5, &AuditActor::user("alice"))
        .unwrap();
    assert_eq!(detail.files.len(), 2);
    assert_eq!(detail.files[0].path, "src/a.php");
    assert!(!detail.files[0].binary);
    assert!(detail.files[0].diff.contains("@@ -1 +1 @@"));
    assert!(detail.files[0].diff.contains("+new"));
    assert!(!detail.files[0].content_hash.is_empty());
    assert_eq!(detail.files[1].path, "img.png");
    assert!(detail.files[1].binary);
    assert_eq!(detail.base_sha, "gitea-base-sha");
    assert_eq!(detail.head_sha, "gitea-head-sha");
}

#[test]
fn providers_fetch_repository_file_bytes_at_ref() {
    let github = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v3/repos/acme/widget/contents/assets/logo.svg?ref=base-sha"
        {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: "<svg>github</svg>".to_owned(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v1/repos/org/tool/raw/assets/logo.svg?ref=base-sha" {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: "gitea-bytes".to_owned(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_fallback = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v1/repos/org/tool/raw/assets/logo.ico?ref=base-sha" {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: String::new(),
            }
        } else if request.method == "GET"
            && request.path == "/api/v1/repos/org/tool/contents/assets/logo.ico?ref=base-sha"
        {
            MockResponse::json(json!({"content": "SUNPLUJZVEVT\n", "encoding": "base64"}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitlab = MockServer::start(|request| {
        if request.method == "GET"
            && request.path.starts_with("/api/v4/projects/42/repository/files/")
            && request.path.ends_with("/raw?ref=base-sha")
        {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: "gitlab-bytes".to_owned(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let actor = AuditActor::user("alice");
    let make_repo = |id: &str, provider: &str, path: &str, external_id: &str, source_id: &str| Repository {
        id: id.to_owned(),
        source_id: source_id.to_owned(),
        provider: provider.to_owned(),
        external_id: external_id.to_owned(),
        path: path.to_owned(),
        name: path.rsplit('/').next().unwrap_or(path).to_owned(),
        description: None,
        web_url: format!("https://{provider}.test/{path}"),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };

    let github_source = source_for("github", &github.base_url);
    let github_repo = make_repo("repo-github", "github", "acme/widget", "101", &github_source.id);
    let bytes = registry
        .get("github")
        .unwrap()
        .fetch_file_bytes(&github_source, &github_repo, "assets/logo.svg", "base-sha", &actor)
        .unwrap();
    assert_eq!(bytes, b"<svg>github</svg>".to_vec());
    let github_requests = github.requests();
    assert_eq!(
        github_requests[0].path,
        "/api/v3/repos/acme/widget/contents/assets/logo.svg?ref=base-sha"
    );
    assert_eq!(
        github_requests[0].headers.get("accept").map(String::as_str),
        Some("application/vnd.github.raw+json")
    );

    let gitea_source = source_for("gitea", &gitea.base_url);
    let gitea_repo = make_repo("repo-gitea", "gitea", "org/tool", "9", &gitea_source.id);
    let bytes = registry
        .get("gitea")
        .unwrap()
        .fetch_file_bytes(&gitea_source, &gitea_repo, "assets/logo.svg", "base-sha", &actor)
        .unwrap();
    assert_eq!(bytes, b"gitea-bytes".to_vec());
    let gitea_requests = gitea.requests();
    assert_eq!(
        gitea_requests[0].path,
        "/api/v1/repos/org/tool/raw/assets/logo.svg?ref=base-sha"
    );
    assert_eq!(gitea_requests[0].headers.get("accept").map(String::as_str), Some("*/*"));
    let gitea_fallback_source = source_for("gitea", &gitea_fallback.base_url);
    let bytes = registry
        .get("gitea")
        .unwrap()
        .fetch_file_bytes(
            &gitea_fallback_source,
            &gitea_repo,
            "assets/logo.ico",
            "base-sha",
            &actor,
        )
        .unwrap();
    assert_eq!(bytes, b"ICO-BYTES".to_vec());
    let fallback_requests = gitea_fallback.requests();
    assert_eq!(fallback_requests.len(), 2);
    assert_eq!(
        fallback_requests[1].path,
        "/api/v1/repos/org/tool/contents/assets/logo.ico?ref=base-sha"
    );

    let gitlab_source = source_for("gitlab", &gitlab.base_url);
    let gitlab_repo = make_repo("repo-gitlab", "gitlab", "group/project", "42", &gitlab_source.id);
    let bytes = registry
        .get("gitlab")
        .unwrap()
        .fetch_file_bytes(&gitlab_source, &gitlab_repo, "assets/logo.svg", "base-sha", &actor)
        .unwrap();
    assert_eq!(bytes, b"gitlab-bytes".to_vec());
    let gitlab_requests = gitlab.requests();
    assert_eq!(
        gitlab_requests[0].path,
        "/api/v4/projects/42/repository/files/assets%2Flogo.svg/raw?ref=base-sha"
    );
    assert_eq!(
        gitlab_requests[0].headers.get("accept").map(String::as_str),
        Some("*/*")
    );
}

#[test]
fn pull_request_image_endpoint_proxies_bytes_with_safe_headers() {
    let mock = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v3/repos/acme/widget/contents/assets/logo.svg?ref=head-sha"
        {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_owned(),
            }
        } else if request.method == "GET"
            && request.path == "/api/v3/repos/acme/widget/contents/assets/icon.png?ref=head-sha"
        {
            MockResponse {
                status: 200,
                headers: Vec::new(),
                body: "PNG-BYTES".to_owned(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let (_dir, state) = test_support::test_app("pr-image");
    let source = source_for("github", &mock.base_url);
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.repositories.push(Repository {
            id: "repo-widget".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,
            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }
    let mut users = UserStore::load(&state.users_path).unwrap();
    users.add("alice", "password123").unwrap();
    users.save().unwrap();
    let rocket = build_rocket(Arc::clone(&state), "127.0.0.1:0".parse().unwrap());
    let client = Client::tracked(rocket).unwrap();
    let image_path = "/api/repositories/repo-widget/pull-requests/20/image?path=assets%2Flogo.svg&git_ref=head-sha";
    let unauthorized = client.get(image_path).dispatch();
    assert_eq!(unauthorized.status(), Status::Unauthorized);

    let response = client
        .post("/api/auth/login")
        .header(ContentType::JSON)
        .body(json!({"username": "alice", "password": "password123"}).to_string())
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    let cookie = response
        .headers()
        .get_one("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let response = client
        .get(image_path)
        .header(Header::new("cookie", cookie.clone()))
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_eq!(response.headers().get_one("content-type"), Some("image/svg+xml"));
    assert_eq!(response.headers().get_one("x-content-type-options"), Some("nosniff"));
    assert_eq!(response.headers().get_one("cache-control"), Some("private, no-store"));
    let csp = response
        .headers()
        .get_one("content-security-policy")
        .unwrap_or_default();
    assert!(csp.contains("default-src 'none'"));
    assert!(!csp.contains("sandbox"));
    assert_eq!(
        response.into_string().unwrap(),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"
    );

    let response = client
        .get("/api/repositories/repo-widget/pull-requests/20/image?path=assets%2Ficon.png&git_ref=head-sha")
        .header(Header::new("cookie", cookie.clone()))
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_eq!(response.headers().get_one("content-type"), Some("image/png"));
    assert_eq!(response.into_bytes().unwrap(), b"PNG-BYTES");

    let response = client
        .get("/api/repositories/repo-widget/pull-requests/20/image?path=src%2Fa.php&git_ref=head-sha")
        .header(Header::new("cookie", cookie.clone()))
        .dispatch();
    assert_eq!(response.status(), Status::BadRequest);

    let response = client
        .get("/api/repositories/repo-widget/pull-requests/20/image?path=..%2Fsecret.svg&git_ref=head-sha")
        .header(Header::new("cookie", cookie))
        .dispatch();
    assert_eq!(response.status(), Status::BadRequest);
}

#[test]
fn web_sources_forbid_any_and_unknown_types() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src");
    let mut problems = Vec::new();
    scan_web_sources(&root, &mut problems);
    assert!(problems.is_empty(), "forbidden types found:\n{}", problems.join("\n"));
}

#[test]
fn committed_openapi_document_matches_generator() {
    let generated: Value = serde_json::from_str(&crate::openapi::json_document()).unwrap();
    let committed: Value = serde_json::from_str(include_str!("../web/openapi.json")).unwrap();
    assert_eq!(generated, committed);
}

#[test]
fn pull_request_detail_serves_diffs_and_resets_review_on_hash_change() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let changed = Arc::new(AtomicBool::new(false));
    let changed_binary = Arc::new(AtomicBool::new(false));
    let changed_for_mock = Arc::clone(&changed);
    let binary_for_mock = Arc::clone(&changed_binary);
    let mock = MockServer::start(move |request| {
        let path = request.path.as_str();
        if path == "/api/v3/repos/acme/widget/pulls/20" {
            MockResponse::json(json!({
                "number": 20,
                "title": "Improve widget",
                "state": "open",
                "draft": false,
                "user": {"login": "alice", "name": "Alice"},
                "head": {"ref": "feature/widget", "sha": "github-head-sha"},
                "base": {"ref": "main", "sha": "github-base-sha"},
                "created_at": "2026-01-01T10:00:00Z",
                "updated_at": "2026-01-02T10:00:00Z",
                "html_url": "https://github.test/acme/widget/pull/20"
            }))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls?") {
            let head_sha = if changed_for_mock.load(Ordering::Relaxed) {
                "github-head-sha-2"
            } else {
                "github-head-sha"
            };
            MockResponse::json(json!([{
                "number": 20,
                "title": "Improve widget",
                "html_url": "https://github.test/acme/widget/pull/20",
                "draft": false,
                "head": {"ref": "feature/widget", "sha": head_sha},
                "base": {"ref": "main"},
                "created_at": "2026-01-01T10:00:00Z",
                "assignees": []
            }]))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls/20/reviews") {
            MockResponse::json(json!([]))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls/20/files") {
            let hunk_text = if changed_for_mock.load(Ordering::Relaxed) {
                "@@ -1 +1 @@\n-old\n+new changed\n"
            } else {
                "@@ -1 +1 @@\n-old\n+new\n"
            };
            let sha = if binary_for_mock.load(Ordering::Relaxed) {
                "blob-binary-2"
            } else {
                "blob-binary-1"
            };
            MockResponse::json(json!([
                {
                    "filename": "src/a.php",
                    "status": "modified",
                    "additions": 1,
                    "deletions": 1,
                    "patch": hunk_text,
                    "sha": "blob-text"
                },
                {
                    "filename": "img.png",
                    "status": "modified",
                    "additions": 0,
                    "deletions": 0,
                    "sha": sha
                }
            ]))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let (_dir, state) = test_support::test_app("pr-review");
    let source = source_for("github", &mock.base_url);
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.repositories.push(Repository {
            id: "repo-widget".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,

            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }
    let actor = AuditActor::user("alice");
    let listed_before = service::list_repository_pull_requests(&state, "alice", "repo-widget", &actor)
        .unwrap()
        .1;
    let item_before = listed_before.iter().find(|item| item.number == 20).unwrap();
    assert!(!item_before.viewed);
    assert!(!item_before.all_files_reviewed);
    let detail = service::get_pull_request_detail(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert_eq!(detail.title, "Improve widget");
    assert_eq!(detail.author.as_ref().unwrap().name, "Alice");
    assert_eq!(detail.base_sha, "github-base-sha");
    assert_eq!(detail.head_sha, "github-head-sha");
    assert_eq!(detail.files.len(), 2);
    assert!(detail.files[0].diff.contains("+new"));
    assert!(detail.files[0].diff.contains("diff --git a/src/a.php b/src/a.php"));
    assert!(!detail.files[0].reviewed);
    assert!(detail.files[1].binary);
    let first_hash = detail.files[0].content_hash.clone();
    let binary_hash = detail.files[1].content_hash.clone();

    let listed_viewed = service::list_repository_pull_requests(&state, "alice", "repo-widget", &actor)
        .unwrap()
        .1;
    let item_viewed = listed_viewed.iter().find(|item| item.number == 20).unwrap();
    assert!(item_viewed.viewed);
    assert!(!item_viewed.all_files_reviewed);

    let reviewed =
        service::set_pull_request_file_review(&state, "alice", "repo-widget", 20, "src/a.php", &first_hash, true)
            .unwrap();
    assert!(reviewed.reviewed);
    service::set_pull_request_file_review(&state, "alice", "repo-widget", 20, "img.png", &binary_hash, true).unwrap();
    let listed_all = service::list_repository_pull_requests(&state, "alice", "repo-widget", &actor)
        .unwrap()
        .1;
    let item_all = listed_all.iter().find(|item| item.number == 20).unwrap();
    assert!(item_all.all_files_reviewed);
    let after_review = service::get_pull_request_detail(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert_eq!(after_review.reviewed_count, 2);
    assert!(after_review.files[0].reviewed);
    assert!(!after_review.files[0].changed_since_review);

    changed.store(true, Ordering::Relaxed);
    changed_binary.store(true, Ordering::Relaxed);
    {
        let mut data = state.lock_data();
        data.user_mut("alice").listing_cache.remove("repo-widget");
    }
    let listed_changed = service::list_repository_pull_requests(&state, "alice", "repo-widget", &actor)
        .unwrap()
        .1;
    let item_changed = listed_changed.iter().find(|item| item.number == 20).unwrap();
    assert_eq!(item_changed.head_sha, "github-head-sha-2");
    assert!(!item_changed.all_files_reviewed);
    let after_change = service::get_pull_request_detail(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert_eq!(after_change.reviewed_count, 0);
    assert!(!after_change.files[0].reviewed);
    assert!(after_change.files[0].changed_since_review);
    assert_ne!(after_change.files[0].content_hash, first_hash);
    assert!(!after_change.files[1].reviewed);
    assert!(after_change.files[1].changed_since_review);
    assert_ne!(after_change.files[1].content_hash, binary_hash);

    service::set_pull_request_file_review(
        &state,
        "alice",
        "repo-widget",
        20,
        "src/a.php",
        &after_change.files[0].content_hash,
        false,
    )
    .unwrap();
    let after_uncheck = service::get_pull_request_detail(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert!(!after_uncheck.files[0].reviewed);
    assert!(!after_uncheck.files[0].changed_since_review);
    let listed_unchecked = service::list_repository_pull_requests(&state, "alice", "repo-widget", &actor)
        .unwrap()
        .1;
    let item_unchecked = listed_unchecked.iter().find(|item| item.number == 20).unwrap();
    assert!(!item_unchecked.all_files_reviewed);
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

fn workflow_test_job(workflow_id: &str, inputs: BTreeMap<String, String>) -> crate::workflows::WorkflowJob {
    crate::workflows::WorkflowJob {
        job_id: "job-1".to_owned(),
        run_id: "run-1".to_owned(),
        username: "alice".to_owned(),
        workflow_id: workflow_id.to_owned(),
        repository: crate::workflows::WorkflowJobRepository {
            id: "repo-1".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            provider: "github".to_owned(),
            external_id: "1".to_owned(),
            default_branch: Some("main".to_owned()),
            web_url: "https://github.example/acme/widget".to_owned(),
            source: crate::workflows::WorkflowJobSource {
                id: "source-1".to_owned(),
                label: "GitHub".to_owned(),
                provider: "github".to_owned(),
                base_url: "https://github.example".to_owned(),
                api_base_url: "https://api.github.example".to_owned(),
                actions_api_base_url: "https://api.github.example".to_owned(),
                username: "alice".to_owned(),
                token: "provider-token".to_owned(),
            },
        },
        inputs,
        ai_connector: None,
        worker_clone_root: String::new(),
        resume: None,
        attempt: 0,
    }
}

#[test]
fn plouf_tool_injects_skill_instructions() {
    let connector = crate::data::AiConnector {
        id: "ai-1".to_owned(),
        name: "Catbus".to_owned(),
        kind: "catbus".to_owned(),
        binary: "catbus-agent".to_owned(),
        relay_url: "https://relay.example".to_owned(),
        relay_token: "relay-secret".to_owned(),
        system_prompt: "Reviewer.".to_owned(),
        allowed_tools: vec!["Read".to_owned()],
        timeout_secs: 180,
        updated_at: 1,
    };
    let without = crate::workflows::catbus_identity(&connector);
    assert!(!without.contains("Plouf code graph skill"));
    let with_plouf = crate::data::AiConnector {
        allowed_tools: vec!["Read".to_owned(), "Plouf".to_owned()],
        ..connector
    };
    let identity = crate::workflows::catbus_identity(&with_plouf);
    assert!(identity.contains("AllowedTools: Read, Plouf"));
    assert!(identity.contains("Plouf code graph skill"));
    assert!(identity.contains("\"action\":\"index\""));
}

#[test]
fn worker_clone_root_setting_round_trips() {
    let dir = test_support::ScratchDir::new("worker-clone-root");
    let default_root = crate::config::load_worker_clone_root(dir.path());
    assert_eq!(
        default_root,
        dir.path().join("repositories").to_string_lossy().into_owned()
    );
    let saved = crate::config::save_worker_clone_root(dir.path(), " /clones/review ").unwrap();
    assert_eq!(saved, "/clones/review");
    assert_eq!(crate::config::load_worker_clone_root(dir.path()), "/clones/review");
    let reset = crate::config::save_worker_clone_root(dir.path(), "").unwrap();
    assert_eq!(reset, default_root);
}

#[test]
fn internal_pr_review_skips_clone_without_filesystem_tools() {
    use std::os::unix::fs::PermissionsExt;

    let dir = test_support::ScratchDir::new("internal-review-no-fs");
    let fake = dir.path().join("catbus-agent");
    let prompt_capture = dir.path().join("prompt.txt");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\ncat > '{}'\nprintf '%s\\n' 'COVERAGE' '- src/a.php | clean' 'VERDICT: approve'\n",
            prompt_capture.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let connector = crate::data::AiConnector {
        id: "ai-1".to_owned(),
        name: "Catbus".to_owned(),
        kind: "catbus".to_owned(),
        binary: fake.to_string_lossy().into_owned(),
        relay_url: "https://relay.example".to_owned(),
        relay_token: "relay-secret".to_owned(),
        system_prompt: "Reviewer.".to_owned(),
        allowed_tools: vec!["Read".to_owned()],
        timeout_secs: 20,
        updated_at: 1,
    };
    let clone_root = dir.path().join("must-not-be-created");
    let diff =
        "diff --git a/src/a.php b/src/a.php\n--- a/src/a.php\n+++ b/src/a.php\n@@ -1 +1,2 @@\n <?php\n+echo 1;\n";
    let inputs = BTreeMap::from([
        ("diff".to_owned(), diff.to_owned()),
        ("review_prompt".to_owned(), "Check it.".to_owned()),
        ("max_budgets".to_owned(), "{\"EUR\":5.0}".to_owned()),
        ("allowed_tools".to_owned(), "[\"AskUserQuestion\"]".to_owned()),
        ("pull_request_number".to_owned(), "20".to_owned()),
    ]);
    let mut job = workflow_test_job("internal-pr-review", inputs);
    job.worker_clone_root = clone_root.to_string_lossy().into_owned();
    job.ai_connector = Some(connector);
    let mut progress = Vec::new();
    let result = crate::workflows::execute_workflow_job_with_progress(&job, &mut |update| {
        progress.push(update.clone());
    });
    assert_eq!(result.status, crate::data::WorkflowTargetStatus::Success, "{result:?}");
    assert_eq!(result.outputs["verdict"], "approve");
    assert_eq!(result.outputs["clean"], true);
    assert!(!clone_root.exists());
    assert!(
        progress
            .iter()
            .any(|update| update.message.contains("skipping local checkout"))
    );
    let prompt = std::fs::read_to_string(&prompt_capture).unwrap();
    assert!(!prompt.contains("Repository root:"));
}

#[test]
fn internal_pr_review_uses_structured_method_and_emits_progress() {
    use std::os::unix::fs::PermissionsExt;

    let dir = test_support::ScratchDir::new("internal-review");
    let fake = dir.path().join("catbus-agent");
    let prompt_capture = dir.path().join("prompt.txt");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    --identity-file|--tools-config) shift ;;\n  esac\n  shift\ndone\ncat > '{}'\nprintf '%s\\n' '@@CATBUS_EVENT {{\"event\":\"request\",\"label\":\"POST https://relay.example/v1/messages\",\"attempt\":1}}' >&2\nprintf '%s\\n' '@@CATBUS_EVENT {{\"event\":\"cost\",\"amounts\":[{{\"currency\":\"EUR\",\"amount\":1.25}}]}}' >&2\nprintf '%s\\n' '@@CATBUS_EVENT {{\"event\":\"sse_delta\",\"block\":\"thinking\",\"text\":\"  original thinking line\"}}' >&2\nprintf '%s\\n' '@@CATBUS_EVENT {{\"event\":\"usage\",\"input_tokens\":100,\"output_tokens\":20,\"cache_read_tokens\":30,\"cache_write_tokens\":5}}' >&2\nprintf '%s\\n' '- important | src/a.php:1 | handle the empty case' 'COVERAGE' '- src/a.php | findings' 'VERDICT: request changes'\n",
            prompt_capture.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let connector = crate::data::AiConnector {
        id: "ai-1".to_owned(),
        name: "Catbus".to_owned(),
        kind: "catbus".to_owned(),
        binary: fake.to_string_lossy().into_owned(),
        relay_url: "https://relay.example".to_owned(),
        relay_token: "relay-secret".to_owned(),
        system_prompt: "Reviewer.".to_owned(),
        allowed_tools: vec!["Read".to_owned()],
        timeout_secs: 20,
        updated_at: 1,
    };
    let diff =
        "diff --git a/src/a.php b/src/a.php\n--- a/src/a.php\n+++ b/src/a.php\n@@ -1 +1,2 @@\n <?php\n+echo 1;\n";
    let source_dir = dir.path().join("source");
    let bare_dir = dir.path().join("remote.git");
    let clone_root = dir.path().join("clones");
    std::fs::create_dir_all(source_dir.join("src")).unwrap();
    std::fs::write(source_dir.join("src/a.php"), "<?php\n").unwrap();
    let git = |cwd: &std::path::Path, args: &[&str]| -> String {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "safe.directory=*",
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
            ])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    git(&source_dir, &["init", "--quiet"]);
    git(&source_dir, &["add", "src/a.php"]);
    git(&source_dir, &["commit", "--quiet", "--no-verify", "-m", "initial"]);
    let head_sha = git(&source_dir, &["rev-parse", "HEAD"]);
    git(dir.path(), &["clone", "--quiet", "--bare", "source", "remote.git"]);
    git(&bare_dir, &["update-ref", "refs/pull/20/head", &head_sha]);
    let inputs = BTreeMap::from([
        ("diff".to_owned(), diff.to_owned()),
        ("review_prompt".to_owned(), "Find correctness bugs only.".to_owned()),
        ("title".to_owned(), "Fix widget".to_owned()),
        ("description".to_owned(), "Adds a line.".to_owned()),
        ("max_budgets".to_owned(), "{\"EUR\":5.0}".to_owned()),
        ("allowed_tools".to_owned(), "[\"Read\"]".to_owned()),
        ("head_sha".to_owned(), head_sha.clone()),
        ("pull_request_number".to_owned(), "20".to_owned()),
    ]);
    let mut job = workflow_test_job("internal-pr-review", inputs);
    job.worker_clone_root = clone_root.to_string_lossy().into_owned();
    job.repository.web_url = format!("file://{}", bare_dir.display());
    job.ai_connector = Some(connector);
    let mut progress = Vec::new();
    let result = crate::workflows::execute_workflow_job_with_progress(&job, &mut |update| {
        progress.push(update.clone());
    });
    assert_eq!(result.status, crate::data::WorkflowTargetStatus::Success, "{result:?}");
    assert_eq!(result.outputs["verdict"], "request changes");
    assert_eq!(result.outputs["clean"], false);
    assert_eq!(result.outputs["input_tokens"], 100);
    assert_eq!(result.outputs["output_tokens"], 20);
    assert_eq!(result.outputs["cache_read_tokens"], 30);
    assert_eq!(result.outputs["cache_write_tokens"], 5);
    let findings = result.outputs["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["location"], "src/a.php:1");
    assert!(result.outputs["review"].as_str().unwrap().contains("COVERAGE"));
    assert!(progress.len() >= 3, "{progress:?}");
    assert!(progress.iter().any(|update| update.message.contains("Reviewing chunk")));
    assert!(
        progress
            .iter()
            .any(|update| update.step == "request" && update.message.contains("Sending request"))
    );
    assert!(
        progress
            .iter()
            .any(|update| update.step == "cost" && update.message.contains("EUR 1.250000"))
    );
    assert!(
        progress
            .iter()
            .any(|update| update.step == "usage" && update.message.contains("input 100"))
    );
    assert!(
        progress
            .iter()
            .any(|update| update.message.contains("thinking |   original thinking line"))
    );
    assert!(!result.stderr.contains("@@CATBUS_EVENT"));
    assert_eq!(progress.last().unwrap().percent, 99);
    let prompt = std::fs::read_to_string(&prompt_capture).unwrap();
    assert!(prompt.starts_with("Find correctness bugs only."));
    assert!(prompt.contains("Repository root:"));
    assert!(prompt.contains(&clone_root.to_string_lossy().into_owned()));
    assert!(prompt.contains("Never use / as the repository root."));
    assert!(prompt.contains("Expected COVERAGE entries"));
    assert!(prompt.contains("VERDICT: approve"));
    assert!(prompt.contains("diff --git a/src/a.php"));

    let repository_root = prompt
        .lines()
        .find_map(|line| line.strip_prefix("Repository root: "))
        .map(|path| std::path::PathBuf::from(path.trim()))
        .expect("prompt should contain the repository root");
    assert!(repository_root.join("src/a.php").exists());
    let cache_sentinel = repository_root.join(".git/source-stove-cache-sentinel");
    std::fs::write(&cache_sentinel, "keep").unwrap();

    git(&source_dir, &["rm", "--quiet", "src/a.php"]);
    std::fs::create_dir_all(source_dir.join("src")).unwrap();
    std::fs::write(source_dir.join("src/b.php"), "<?php\n").unwrap();
    git(&source_dir, &["add", "src/b.php"]);
    git(&source_dir, &["commit", "--quiet", "--no-verify", "-m", "second"]);
    let second_sha = git(&source_dir, &["rev-parse", "HEAD"]);
    let bare = bare_dir.to_string_lossy().into_owned();
    git(
        &source_dir,
        &["push", "--quiet", "--force", &bare, "HEAD:refs/pull/20/head"],
    );
    assert_ne!(head_sha, second_sha);

    let mut cached_progress = Vec::new();
    let cached_result = crate::workflows::execute_workflow_job_with_progress(&job, &mut |update| {
        cached_progress.push(update.clone());
    });
    assert_eq!(
        cached_result.status,
        crate::data::WorkflowTargetStatus::Success,
        "{cached_result:?}"
    );
    assert!(
        cache_sentinel.exists(),
        "second checkout should reuse the cached clone instead of cloning again"
    );
    assert_eq!(
        std::fs::read_to_string(repository_root.join("src/b.php")).unwrap(),
        "<?php\n"
    );
    assert!(
        !repository_root.join("src/a.php").exists(),
        "worktree should be reset to the fetched ref"
    );
    assert!(
        cached_progress
            .iter()
            .any(|update| update.message.contains("from cached checkout")),
        "{cached_progress:?}"
    );
}

#[test]
fn catbus_review_action_runs_configured_connector_and_skips_without_one() {
    use std::os::unix::fs::PermissionsExt;

    let dir = test_support::ScratchDir::new("catbus-review");
    let fake = dir.path().join("catbus-agent");
    let capture_dir = dir.path().join("capture");
    std::fs::create_dir_all(&capture_dir).unwrap();
    let identity_capture = capture_dir.join("identity.md");
    let tools_capture = capture_dir.join("tools.json");
    let prompt_capture = capture_dir.join("prompt.txt");
    let args_capture = capture_dir.join("args.txt");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    --identity-file) cp \"$2\" '{}'; shift ;;\n    --tools-config) cp \"$2\" '{}'; shift ;;\n  esac\n  shift\ndone\ncat > '{}'\nprintf 'CHECK correctness: ok\\nVERDICT: clean\\n'\n",
            args_capture.display(),
            identity_capture.display(),
            tools_capture.display(),
            prompt_capture.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let inputs = BTreeMap::from([("diff".to_owned(), "+      - uses: actions/checkout@v5".to_owned())]);
    let mut job = workflow_test_job("catbus-review", inputs);
    let skipped = crate::workflows::execute_workflow_job(&job);
    assert_eq!(skipped.status, crate::data::WorkflowTargetStatus::Skipped);
    assert_eq!(skipped.outputs["verdict"], "unavailable");
    assert!(
        skipped.outputs["note"]
            .as_str()
            .unwrap()
            .contains("Configure an AI connector")
    );

    job.ai_connector = Some(crate::data::AiConnector {
        id: "ai-1".to_owned(),
        name: "Catbus".to_owned(),
        kind: "catbus".to_owned(),
        binary: fake.to_string_lossy().into_owned(),
        relay_url: "https://relay.example".to_owned(),
        relay_token: "relay-secret".to_owned(),
        system_prompt: "You are a careful reviewer.".to_owned(),
        allowed_tools: vec!["Read".to_owned(), "Grep".to_owned()],
        timeout_secs: 20,
        updated_at: 1,
    });
    let reviewed = crate::workflows::execute_workflow_job(&job);
    assert_eq!(
        reviewed.status,
        crate::data::WorkflowTargetStatus::Success,
        "{reviewed:?}"
    );
    assert_eq!(reviewed.outputs["verdict"], "clean");
    assert_eq!(reviewed.outputs["clean"], true);
    assert!(reviewed.outputs["review"].as_str().unwrap().contains("VERDICT: clean"));
    assert_eq!(reviewed.outbound.len(), 1);
    assert_eq!(reviewed.outbound[0].provider, "catbus");
    assert_eq!(reviewed.outbound[0].outcome, "ok");
    let identity = std::fs::read_to_string(&identity_capture).unwrap();
    assert!(identity.contains("AllowedTools: Read, Grep"), "{identity}");
    assert!(identity.contains("You are a careful reviewer."), "{identity}");
    let tools: Value = serde_json::from_str(&std::fs::read_to_string(&tools_capture).unwrap()).unwrap();
    assert_eq!(tools, json!({"allow": ["Read", "Grep"]}));
    let prompt = std::fs::read_to_string(&prompt_capture).unwrap();
    assert!(prompt.contains("Work through this checklist"), "{prompt}");
    assert!(prompt.contains("Do not tell a story"), "{prompt}");
    assert!(prompt.contains("No narrative arc"), "{prompt}");
    assert!(prompt.contains("VERDICT: clean"), "{prompt}");
    assert!(!prompt.contains("You are a careful reviewer."), "{prompt}");
    let args = std::fs::read_to_string(&args_capture).unwrap();
    assert!(args.lines().any(|line| line == "open"), "{args}");
    assert!(!args.lines().any(|line| line == "plan"), "{args}");

    let connector = job.ai_connector.unwrap();
    let custom_inputs = BTreeMap::from([
        ("diff".to_owned(), "+added".to_owned()),
        ("review_prompt".to_owned(), "Custom review instructions.".to_owned()),
    ]);
    let mut custom_job = workflow_test_job("catbus-review", custom_inputs);
    custom_job.ai_connector = Some(connector);
    let custom_reviewed = crate::workflows::execute_workflow_job(&custom_job);
    assert_eq!(
        custom_reviewed.status,
        crate::data::WorkflowTargetStatus::Success,
        "{custom_reviewed:?}"
    );
    let custom_prompt = std::fs::read_to_string(&prompt_capture).unwrap();
    assert!(
        custom_prompt.starts_with("Custom review instructions."),
        "{custom_prompt}"
    );
    assert!(custom_prompt.contains("+added"), "{custom_prompt}");
    assert!(
        !custom_prompt.contains("Work through this checklist"),
        "{custom_prompt}"
    );

    let approval_inputs = BTreeMap::from([
        ("title".to_owned(), "Review the diff".to_owned()),
        ("diff".to_owned(), "+added".to_owned()),
        ("review".to_owned(), "VERDICT: clean".to_owned()),
    ]);
    let mut approval_job = workflow_test_job("request-approval", approval_inputs);
    let waiting = crate::workflows::execute_workflow_job(&approval_job);
    assert_eq!(waiting.status, crate::data::WorkflowTargetStatus::Waiting);
    assert_eq!(waiting.approval.as_ref().unwrap().title, "Review the diff");
    let resume = waiting.resume.unwrap();
    assert!(matches!(resume, crate::workflows::WorkflowResumeState::Approval { .. }));
    approval_job.resume = Some(resume);
    let approved = crate::workflows::execute_workflow_job(&approval_job);
    assert_eq!(approved.status, crate::data::WorkflowTargetStatus::Success);
    assert_eq!(approved.outputs["approved"], true);
    assert_eq!(approved.outputs["decision"], "approved");
}

#[test]
fn provider_token_scopes_fetch_and_validate_for_all_providers() {
    let registry = crate::providers::ProviderRegistry::builtin(Arc::new(crate::audit::AuditLog::memory()));
    let actor = AuditActor::user("alice");

    let github_mock = MockServer::start(|request| {
        if request.path == "/api/v3/user" {
            MockResponse::json(json!({"login": "alice"})).with_header("X-OAuth-Scopes", "workflow, repo")
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let github = registry.get("github").unwrap();
    let mut github_source = source_for("github", &github_mock.base_url);
    let github_info = github.fetch_token_scopes(&github_source, &actor).unwrap();
    assert_eq!(github_info.kind.as_deref(), Some("classic"));
    assert_eq!(github_info.scopes, vec!["repo", "workflow"]);
    github_source.token_scopes = crate::data::TokenScopeInfo {
        checked_at: Some(1),
        ..github_info
    };
    assert!(github.validate_write_scopes(&github_source, true).is_ok());
    github_source.token_scopes.scopes = vec!["workflow".to_owned()];
    let github_error = github.validate_write_scopes(&github_source, true).unwrap_err();
    assert!(github_error.contains("repo"), "{github_error}");

    let gitlab_mock = MockServer::start(|request| {
        if request.path == "/api/v4/personal_access_tokens/self" {
            MockResponse::json(json!({"scopes": ["read_api"]}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitlab = registry.get("gitlab").unwrap();
    let mut gitlab_source = source_for("gitlab", &gitlab_mock.base_url);
    let gitlab_info = gitlab.fetch_token_scopes(&gitlab_source, &actor).unwrap();
    assert_eq!(gitlab_info.kind.as_deref(), Some("personal access token"));
    assert_eq!(gitlab_info.scopes, vec!["read_api"]);
    gitlab_source.token_scopes = crate::data::TokenScopeInfo {
        checked_at: Some(1),
        ..gitlab_info
    };
    let gitlab_error = gitlab.validate_write_scopes(&gitlab_source, false).unwrap_err();
    assert!(gitlab_error.contains("api"), "{gitlab_error}");

    let gitlab_oauth_mock = MockServer::start(|request| {
        if request.path == "/api/v4/oauth/token/info" {
            MockResponse::json(json!({"scopes": ["api"]}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    gitlab_source.base_url = gitlab_oauth_mock.base_url.clone();
    let gitlab_oauth = gitlab.fetch_token_scopes(&gitlab_source, &actor).unwrap();
    assert_eq!(gitlab_oauth.kind.as_deref(), Some("oauth"));
    assert_eq!(gitlab_oauth.scopes, vec!["api"]);
    gitlab_source.token_scopes = crate::data::TokenScopeInfo {
        checked_at: Some(1),
        ..gitlab_oauth
    };
    assert!(gitlab.validate_write_scopes(&gitlab_source, false).is_ok());

    let gitea_mock = MockServer::start(|request| {
        if request.path == "/api/v1/token" {
            MockResponse::json(json!({"scopes": ["read:repository"]}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea = registry.get("gitea").unwrap();
    let mut gitea_source = source_for("gitea", &gitea_mock.base_url);
    let gitea_info = gitea.fetch_token_scopes(&gitea_source, &actor).unwrap();
    assert_eq!(gitea_info.kind.as_deref(), Some("access token"));
    assert_eq!(gitea_info.scopes, vec!["read:repository"]);
    gitea_source.token_scopes = crate::data::TokenScopeInfo {
        checked_at: Some(1),
        ..gitea_info
    };
    let gitea_error = gitea.validate_write_scopes(&gitea_source, false).unwrap_err();
    assert!(gitea_error.contains("write:repository"), "{gitea_error}");
    gitea_source.token_scopes.scopes = vec!["write:repository".to_owned()];
    assert!(gitea.validate_write_scopes(&gitea_source, false).is_ok());
}

#[test]
fn github_fine_grained_token_scopes_use_safe_ref_probe() {
    let registry = crate::providers::ProviderRegistry::builtin(Arc::new(crate::audit::AuditLog::memory()));
    let actor = AuditActor::user("alice");
    let provider = registry.get("github").unwrap();

    let read_only = MockServer::start(|request| match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/v3/user") => MockResponse::json(json!({"login": "alice"})),
        ("GET", path) if path.starts_with("/api/v3/user/repos") => {
            MockResponse::json(json!([{"full_name": "acme/widget", "default_branch": "main"}]))
        }
        ("GET", "/api/v3/repos/acme/widget/git/ref/heads/main") => {
            MockResponse::json(json!({"ref": "refs/heads/main", "object": {"sha": "abc123"}}))
        }
        ("POST", "/api/v3/repos/acme/widget/git/refs") => MockResponse {
            status: 403,
            headers: Vec::new(),
            body: json!({"message": "Resource not accessible by personal access token"}).to_string(),
        },
        _ => MockResponse {
            status: 404,
            headers: Vec::new(),
            body: "{}".to_owned(),
        },
    });
    let mut source = source_for("github", &read_only.base_url);
    source.token = format!("github_pat_{}", random_hex(4).unwrap());
    let info = provider.fetch_token_scopes(&source, &actor).unwrap();
    assert_eq!(info.kind.as_deref(), Some("fine-grained"));
    assert_eq!(info.scopes, vec!["contents:read"]);
    let post = read_only
        .requests()
        .into_iter()
        .find(|request| request.method == "POST")
        .expect("probe POST");
    let payload: Value = serde_json::from_str(&post.body).unwrap();
    assert_eq!(payload["ref"], "refs/heads/main");
    assert_eq!(payload["sha"], "abc123");
    source.token_scopes = crate::data::TokenScopeInfo {
        checked_at: Some(1),
        ..info
    };
    let error = provider.validate_write_scopes(&source, true).unwrap_err();
    assert!(error.contains("Contents: write"), "{error}");

    let writable = MockServer::start(|request| match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/v3/user") => MockResponse::json(json!({"login": "alice"})),
        ("GET", path) if path.starts_with("/api/v3/user/repos") => {
            MockResponse::json(json!([{"full_name": "acme/widget", "default_branch": "main"}]))
        }
        ("GET", "/api/v3/repos/acme/widget/git/ref/heads/main") => {
            MockResponse::json(json!({"ref": "refs/heads/main", "object": {"sha": "abc123"}}))
        }
        ("POST", "/api/v3/repos/acme/widget/git/refs") => MockResponse {
            status: 422,
            headers: Vec::new(),
            body: json!({"message": "Reference already exists"}).to_string(),
        },
        _ => MockResponse {
            status: 404,
            headers: Vec::new(),
            body: "{}".to_owned(),
        },
    });
    source.base_url = writable.base_url.clone();
    let writable_info = provider.fetch_token_scopes(&source, &actor).unwrap();
    assert_eq!(writable_info.scopes, vec!["contents:write"]);
    source.token_scopes = crate::data::TokenScopeInfo {
        checked_at: Some(1),
        ..writable_info
    };
    assert!(provider.validate_write_scopes(&source, true).is_ok());
}

#[test]
fn http_api_refreshes_token_scopes_and_workflow_preflight_refuses() {
    let (_dir, state) = test_support::test_app("scope-preflight");
    let mock = MockServer::start(|request| {
        if request.path == "/api/v3/user" {
            MockResponse::json(json!({"login": "alice"})).with_header("X-OAuth-Scopes", "read:org")
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let mut source = source_for("github", &mock.base_url);
    source.token_scopes = crate::data::TokenScopeInfo::default();
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.repositories.push(Repository {
            id: "repo-widget".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,
            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }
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

    let run_body = json!({
        "workflow_id": "open-pr",
        "repository_ids": ["repo-widget"],
        "inputs": {
            "title": "Update",
            "description": "Test",
            "diff": "--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-old\n+new\n"
        }
    });
    let (status, error) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/workflows/runs",
        Some(run_body.clone()),
    );
    assert_eq!(status, Status::BadRequest);
    assert!(error.to_string().contains("refresh token scopes"), "{error}");

    let (status, refreshed) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/sources/source-github/token-scopes/refresh",
        Some(json!({})),
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(refreshed["token_scopes"]["kind"], "classic");
    assert_eq!(refreshed["token_scopes"]["scopes"], json!(["read:org"]));
    assert!(refreshed["token_scopes"]["checked_at"].is_number());
    let persisted = state
        .lock_data()
        .user("alice")
        .unwrap()
        .sources
        .iter()
        .find(|item| item.id == "source-github")
        .unwrap()
        .token_scopes
        .clone();
    assert_eq!(persisted.scopes, vec!["read:org"]);
    assert!(persisted.checked_at.is_some());
    assert!(persisted.error.is_none());

    let (status, refused) = request_json(&client, &cookie, Method::Post, "/api/workflows/runs", Some(run_body));
    assert_eq!(status, Status::BadRequest);
    let refused_text = refused.to_string();
    assert!(refused_text.contains("missing scope"), "{refused_text}");
    assert!(state.lock_data().user("alice").unwrap().workflow_runs.is_empty());
}

#[test]
fn token_create_and_replace_share_refresh_scopes_then_sync_repositories() {
    let (_dir, state) = test_support::test_app("token-replace-sync");
    let mock = MockServer::start(|request| {
        if request.path == "/api/v3/user" {
            MockResponse::json(json!({"login": "alice"})).with_header("X-OAuth-Scopes", "repo, workflow")
        } else if request.path.starts_with("/api/v3/user/repos") {
            MockResponse::json(json!([{
                "id": 101,
                "full_name": "acme/widget",
                "name": "widget",
                "description": null,
                "html_url": "https://github.test/acme/widget",
                "default_branch": "main",
                "archived": false,
                "has_issues": true,
                "has_pull_requests": true
            }]))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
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
            "token": "token-one"
        })),
    );
    assert_eq!(status, Status::Created);
    assert_eq!(source["repository_count"], 1);
    assert_eq!(source["token_scopes"]["kind"], "classic");
    assert_eq!(source["token_scopes"]["scopes"], json!(["repo", "workflow"]));
    assert!(source["token_scopes"]["error"].is_null());
    let source_id = source["id"].as_str().unwrap().to_owned();
    let after_create = mock.requests();
    assert!(after_create.len() >= 2, "{after_create:?}");
    assert_eq!(after_create[0].path, "/api/v3/user");
    assert!(after_create[1].path.starts_with("/api/v3/user/repos"));
    assert!(after_create.iter().all(|request| {
        request
            .header("authorization")
            .is_some_and(|value| value.contains("token-one"))
    }));

    let (status, updated) = request_json(
        &client,
        &cookie,
        Method::Put,
        &format!("/api/sources/{source_id}/token"),
        Some(json!({"token": "token-two"})),
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(updated["repository_count"], 1);
    assert_eq!(updated["token_scopes"]["scopes"], json!(["repo", "workflow"]));
    assert!(updated["token_scopes"]["error"].is_null());
    assert!(updated["last_error"].is_null());
    let after_replace = mock.requests();
    let replacement_requests = &after_replace[after_create.len()..];
    assert!(replacement_requests.len() >= 2, "{replacement_requests:?}");
    assert_eq!(replacement_requests[0].path, "/api/v3/user");
    assert!(replacement_requests[1].path.starts_with("/api/v3/user/repos"));
    assert!(replacement_requests.iter().all(|request| {
        request
            .header("authorization")
            .is_some_and(|value| value.contains("token-two"))
    }));
    {
        let data = state.lock_data();
        let user = data.user("alice").unwrap();
        let stored = user.sources.iter().find(|source| source.id == source_id).unwrap();
        assert_eq!(stored.token, "token-two");
        assert_eq!(stored.token_scopes.scopes, vec!["repo", "workflow"]);
        assert!(stored.token_scopes.checked_at.is_some());
        assert!(stored.token_scopes.error.is_none());
        assert!(stored.last_error.is_none());
    }

    let (status, _) = request_json(
        &client,
        &cookie,
        Method::Put,
        &format!("/api/sources/{source_id}/token"),
        Some(json!({"token": "   "})),
    );
    assert_eq!(status, Status::BadRequest);
}

#[test]
fn providers_submit_pull_request_reviews_with_expected_events() {
    let registry = crate::providers::ProviderRegistry::builtin(Arc::new(crate::audit::AuditLog::memory()));
    let actor = AuditActor::user("alice");
    let repository = Repository {
        id: "repo-review".to_owned(),
        source_id: "source".to_owned(),
        provider: "github".to_owned(),
        external_id: "42".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };

    let github_mock = MockServer::start(|request| {
        if request.method == "POST" && request.path == "/api/v3/repos/acme/widget/pulls/7/reviews" {
            MockResponse::json(json!({"id": 1}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let github_source = source_for("github", &github_mock.base_url);
    registry
        .get("github")
        .unwrap()
        .submit_pull_request_review(&github_source, &repository, 7, "reject", "please fix", &actor)
        .unwrap();
    let request = github_mock.requests().into_iter().next().unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["event"], "REQUEST_CHANGES");
    assert_eq!(payload["body"], "please fix");

    let github_own_mock = MockServer::start(|request| {
        if request.method == "POST" && request.path == "/api/v3/repos/acme/widget/pulls/7/reviews" {
            MockResponse {
                status: 422,
                headers: Vec::new(),
                body: json!({"message": "Unprocessable Entity; Review Can not approve your own pull request"})
                    .to_string(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let github_own_source = source_for("github", &github_own_mock.base_url);
    let error = registry
        .get("github")
        .unwrap()
        .submit_pull_request_review(&github_own_source, &repository, 7, "approve", "ship it", &actor)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "GitHub does not allow approving or requesting changes on your own pull request"
    );

    let gitea_mock = MockServer::start(|request| {
        if request.method == "POST" && request.path == "/api/v1/repos/acme/widget/pulls/7/reviews" {
            MockResponse::json(json!({"id": 1}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_source = source_for("gitea", &gitea_mock.base_url);
    registry
        .get("gitea")
        .unwrap()
        .submit_pull_request_review(&gitea_source, &repository, 7, "approve", "", &actor)
        .unwrap();
    let request = gitea_mock.requests().into_iter().next().unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["event"], "APPROVED");
    assert_eq!(payload["body"], "");

    let gitea_closed_mock = MockServer::start(|request| {
        if request.method == "POST" && request.path == "/api/v1/repos/acme/widget/pulls/7/reviews" {
            MockResponse {
                status: 422,
                headers: Vec::new(),
                body: json!({"message": "can't submit review for a closed or merged PR"}).to_string(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_closed_source = source_for("gitea", &gitea_closed_mock.base_url);
    let error = registry
        .get("gitea")
        .unwrap()
        .submit_pull_request_review(&gitea_closed_source, &repository, 7, "reject", "no", &actor)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "Gitea only accepts comment reviews on a closed or merged pull request"
    );

    let gitlab_mock = MockServer::start(|request| {
        if request.method == "POST"
            && (request.path == "/api/v4/projects/42/merge_requests/7/approve"
                || request.path == "/api/v4/projects/42/merge_requests/7/notes")
        {
            MockResponse::json(json!({"id": 1}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitlab_source = source_for("gitlab", &gitlab_mock.base_url);
    let gitlab = registry.get("gitlab").unwrap();
    gitlab
        .submit_pull_request_review(&gitlab_source, &repository, 7, "approve", "ship it", &actor)
        .unwrap();
    let requests = gitlab_mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/api/v4/projects/42/merge_requests/7/approve");
    assert_eq!(requests[1].path, "/api/v4/projects/42/merge_requests/7/notes");
    let payload: Value = serde_json::from_str(&requests[1].body).unwrap();
    assert_eq!(payload["body"], "ship it");
    let reject = gitlab
        .submit_pull_request_review(&gitlab_source, &repository, 7, "reject", "no", &actor)
        .unwrap_err();
    assert!(reject.to_string().contains("reject"), "{reject}");
}

#[test]
fn providers_assign_pull_request_to_self() {
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let actor = AuditActor::user("alice");
    let repository = Repository {
        id: "repo-assign".to_owned(),
        source_id: "source".to_owned(),
        provider: "github".to_owned(),
        external_id: "42".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };

    let github_mock = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v3/user" {
            MockResponse::json(json!({"login": "reviewer", "name": "Reviewer"}))
        } else if request.method == "POST" && request.path == "/api/v3/repos/acme/widget/issues/9/assignees" {
            MockResponse::json(json!({"number": 9}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let github_source = source_for("github", &github_mock.base_url);
    registry
        .get("github")
        .unwrap()
        .assign_pull_request_to_self(&github_source, &repository, 9, &actor)
        .unwrap();
    let request = github_mock
        .requests()
        .into_iter()
        .find(|request| request.method == "POST")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["assignees"], json!(["reviewer"]));

    let gitea_mock = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v1/user" {
            MockResponse::json(json!({"login": "reviewer", "full_name": "Reviewer"}))
        } else if request.method == "POST" && request.path == "/api/v1/repos/acme/widget/issues/9/assignees" {
            MockResponse::json(json!({"number": 9}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_source = source_for("gitea", &gitea_mock.base_url);
    registry
        .get("gitea")
        .unwrap()
        .assign_pull_request_to_self(&gitea_source, &repository, 9, &actor)
        .unwrap();
    let request = gitea_mock
        .requests()
        .into_iter()
        .find(|request| request.method == "POST")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["assignees"], json!(["reviewer"]));

    let gitlab_mock = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v4/user" {
            MockResponse::json(json!({"id": 7, "username": "reviewer", "name": "Reviewer"}))
        } else if request.method == "GET" && request.path == "/api/v4/projects/42/merge_requests/9" {
            MockResponse::json(json!({"assignees": [{"id": 3, "username": "bob"}]}))
        } else if request.method == "PUT" && request.path == "/api/v4/projects/42/merge_requests/9" {
            MockResponse::json(json!({"iid": 9}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitlab_source = source_for("gitlab", &gitlab_mock.base_url);
    registry
        .get("gitlab")
        .unwrap()
        .assign_pull_request_to_self(&gitlab_source, &repository, 9, &actor)
        .unwrap();
    let request = gitlab_mock
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["assignee_ids"], json!([3, 7]));
}

#[test]
fn providers_list_and_update_repository_labels() {
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let actor = AuditActor::user("alice");

    let github_mock = MockServer::start(|request| {
        if request.method == "GET" && request.path.starts_with("/api/v3/repos/acme/widget/labels?") {
            MockResponse::json(json!([
                {"name": "bug", "color": "d73a4a", "description": "Broken thing"},
                {"name": "enhancement", "color": "a2eeef", "description": "New feature"}
            ]))
        } else if request.method == "PUT" && request.path == "/api/v3/repos/acme/widget/issues/20/labels" {
            MockResponse::json(json!([{"name": "bug", "color": "d73a4a", "description": "Broken thing"}]))
        } else if request.method == "PATCH" && request.path == "/api/v3/repos/acme/widget/pulls/20" {
            MockResponse::json(json!({"title": "PR title"}))
        } else if request.method == "PATCH" && request.path == "/api/v3/repos/acme/widget/issues/20" {
            MockResponse::json(json!({"title": "Issue title"}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let github_source = source_for("github", &github_mock.base_url);
    let github_repo = Repository {
        id: "repo-labels".to_owned(),
        source_id: github_source.id.clone(),
        provider: "github".to_owned(),
        external_id: "42".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let labels = registry
        .get("github")
        .unwrap()
        .fetch_repository_labels(&github_source, &github_repo, &actor)
        .unwrap();
    assert_eq!(labels.len(), 2);
    assert_eq!(labels[0].name, "bug");
    assert_eq!(labels[0].color.as_deref(), Some("#d73a4a"));
    assert_eq!(labels[0].description.as_deref(), Some("Broken thing"));
    let updated = registry
        .get("github")
        .unwrap()
        .update_pull_request_labels(&github_source, &github_repo, 20, &["bug".to_owned()], &actor)
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].name, "bug");
    let request = github_mock
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["labels"], json!(["bug"]));
    let issue_updated = registry
        .get("github")
        .unwrap()
        .update_issue_labels(&github_source, &github_repo, 20, &["bug".to_owned()], &actor)
        .unwrap();
    assert_eq!(issue_updated[0].name, "bug");
    assert_eq!(
        registry
            .get("github")
            .unwrap()
            .update_pull_request_title(&github_source, &github_repo, 20, "New PR", &actor)
            .unwrap(),
        "PR title"
    );
    assert_eq!(
        registry
            .get("github")
            .unwrap()
            .update_issue_title(&github_source, &github_repo, 20, "New issue", &actor)
            .unwrap(),
        "Issue title"
    );
    assert_eq!(
        github_mock
            .requests()
            .into_iter()
            .filter(|request| request.method == "PUT")
            .count(),
        2
    );

    let gitea_mock = MockServer::start(|request| {
        if (request.method == "GET" && request.path.starts_with("/api/v1/repos/acme/widget/labels?"))
            || (request.method == "PUT" && request.path == "/api/v1/repos/acme/widget/issues/20/labels")
        {
            MockResponse::json(json!([{"name": "bug", "color": "d73a4a", "description": "Broken thing"}]))
        } else if request.method == "PATCH" && request.path == "/api/v1/repos/acme/widget/pulls/20" {
            MockResponse::json(json!({"title": "Gitea PR title"}))
        } else if request.method == "PATCH" && request.path == "/api/v1/repos/acme/widget/issues/20" {
            MockResponse::json(json!({"title": "Gitea issue title"}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_source = source_for("gitea", &gitea_mock.base_url);
    let labels = registry
        .get("gitea")
        .unwrap()
        .fetch_repository_labels(&gitea_source, &github_repo, &actor)
        .unwrap();
    assert_eq!(labels[0].description.as_deref(), Some("Broken thing"));
    let updated = registry
        .get("gitea")
        .unwrap()
        .update_pull_request_labels(&gitea_source, &github_repo, 20, &["bug".to_owned()], &actor)
        .unwrap();
    assert_eq!(updated[0].name, "bug");
    let request = gitea_mock
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["labels"], json!(["bug"]));
    let issue_updated = registry
        .get("gitea")
        .unwrap()
        .update_issue_labels(&gitea_source, &github_repo, 20, &["bug".to_owned()], &actor)
        .unwrap();
    assert_eq!(issue_updated[0].name, "bug");
    assert_eq!(
        registry
            .get("gitea")
            .unwrap()
            .update_pull_request_title(&gitea_source, &github_repo, 20, "New PR", &actor)
            .unwrap(),
        "Gitea PR title"
    );
    assert_eq!(
        registry
            .get("gitea")
            .unwrap()
            .update_issue_title(&gitea_source, &github_repo, 20, "New issue", &actor)
            .unwrap(),
        "Gitea issue title"
    );

    let gitlab_mock = MockServer::start(|request| {
        if request.method == "GET" && request.path.starts_with("/api/v4/projects/42/labels?") {
            MockResponse::json(json!([{"name": "bug", "color": "d73a4a", "description": "Broken thing"}]))
        } else if request.method == "PUT" && request.path == "/api/v4/projects/42/merge_requests/20" {
            MockResponse::json(json!({"labels": ["bug", "enhancement"], "title": "GitLab MR title"}))
        } else if request.method == "PUT" && request.path == "/api/v4/projects/42/issues/20" {
            MockResponse::json(json!({"labels": ["bug"], "title": "GitLab issue title"}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitlab_source = source_for("gitlab", &gitlab_mock.base_url);
    let labels = registry
        .get("gitlab")
        .unwrap()
        .fetch_repository_labels(&gitlab_source, &github_repo, &actor)
        .unwrap();
    assert_eq!(labels[0].description.as_deref(), Some("Broken thing"));
    let updated = registry
        .get("gitlab")
        .unwrap()
        .update_pull_request_labels(
            &gitlab_source,
            &github_repo,
            20,
            &["bug".to_owned(), "enhancement".to_owned()],
            &actor,
        )
        .unwrap();
    assert_eq!(updated.len(), 2);
    let request = gitlab_mock
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["labels"], "bug,enhancement");
    let issue_updated = registry
        .get("gitlab")
        .unwrap()
        .update_issue_labels(&gitlab_source, &github_repo, 20, &["bug".to_owned()], &actor)
        .unwrap();
    assert_eq!(issue_updated[0].name, "bug");
    let issue_request = gitlab_mock
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT" && request.path.ends_with("/issues/20"))
        .unwrap();
    let issue_payload: Value = serde_json::from_str(&issue_request.body).unwrap();
    assert_eq!(issue_payload["labels"], "bug");
    assert_eq!(
        registry
            .get("gitlab")
            .unwrap()
            .update_pull_request_title(&gitlab_source, &github_repo, 20, "New MR", &actor)
            .unwrap(),
        "GitLab MR title"
    );
    assert_eq!(
        registry
            .get("gitlab")
            .unwrap()
            .update_issue_title(&gitlab_source, &github_repo, 20, "New issue", &actor)
            .unwrap(),
        "GitLab issue title"
    );
}

#[test]
fn providers_list_and_update_repository_milestones() {
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let actor = AuditActor::user("alice");

    let github_mock = MockServer::start(|request| {
        if request.method == "GET" && request.path.starts_with("/api/v3/repos/acme/widget/milestones?") {
            MockResponse::json(json!([{
                "number": 4,
                "title": "v1.0",
                "description": "First release",
                "due_on": "2026-12-31T00:00:00Z",
                "state": "open"
            }]))
        } else if request.method == "PATCH" && request.path == "/api/v3/repos/acme/widget/issues/20" {
            MockResponse::json(json!({"number": 20}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let github_source = source_for("github", &github_mock.base_url);
    let repository = Repository {
        id: "repo-milestones".to_owned(),
        source_id: github_source.id.clone(),
        provider: "github".to_owned(),
        external_id: "42".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let milestones = registry
        .get("github")
        .unwrap()
        .fetch_repository_milestones(&github_source, &repository, &actor)
        .unwrap();
    assert_eq!(milestones.len(), 1);
    assert_eq!(milestones[0].id, 4);
    assert_eq!(milestones[0].title, "v1.0");
    assert_eq!(milestones[0].description.as_deref(), Some("First release"));
    assert_eq!(milestones[0].due_on.as_deref(), Some("2026-12-31T00:00:00Z"));
    registry
        .get("github")
        .unwrap()
        .update_pull_request_milestone(&github_source, &repository, 20, Some(4), &actor)
        .unwrap();
    let request = github_mock
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PATCH")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["milestone"], json!(4));
    registry
        .get("github")
        .unwrap()
        .update_issue_milestone(&github_source, &repository, 20, None, &actor)
        .unwrap();
    let clear_request = github_mock
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PATCH")
        .unwrap();
    let clear_payload: Value = serde_json::from_str(&clear_request.body).unwrap();
    assert!(clear_payload["milestone"].is_null());

    let gitea_mock = MockServer::start(|request| {
        if request.method == "GET" && request.path.starts_with("/api/v1/repos/acme/widget/milestones?") {
            MockResponse::json(json!([{
                "id": 7,
                "title": "v2",
                "description": "Gitea milestone",
                "due_on": "2026-11-30T00:00:00Z",
                "state": "open"
            }]))
        } else if request.method == "PATCH" && request.path == "/api/v1/repos/acme/widget/issues/20" {
            MockResponse::json(json!({"number": 20}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_source = source_for("gitea", &gitea_mock.base_url);
    let gitea_milestones = registry
        .get("gitea")
        .unwrap()
        .fetch_repository_milestones(&gitea_source, &repository, &actor)
        .unwrap();
    assert_eq!(gitea_milestones[0].id, 7);
    assert_eq!(gitea_milestones[0].title, "v2");
    registry
        .get("gitea")
        .unwrap()
        .update_pull_request_milestone(&gitea_source, &repository, 20, Some(7), &actor)
        .unwrap();
    let request = gitea_mock
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PATCH")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["milestone"], json!(7));
    registry
        .get("gitea")
        .unwrap()
        .update_issue_milestone(&gitea_source, &repository, 20, None, &actor)
        .unwrap();
    let clear_request = gitea_mock
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PATCH")
        .unwrap();
    let clear_payload: Value = serde_json::from_str(&clear_request.body).unwrap();
    assert_eq!(clear_payload["milestone"], json!(0));

    let gitlab_mock = MockServer::start(|request| {
        if request.method == "GET" && request.path.starts_with("/api/v4/projects/42/milestones?") {
            MockResponse::json(json!([{
                "id": 9,
                "title": "v3",
                "description": "GitLab milestone",
                "due_date": "2026-10-15",
                "state": "active"
            }]))
        } else if request.method == "PUT"
            && (request.path == "/api/v4/projects/42/merge_requests/20"
                || request.path == "/api/v4/projects/42/issues/20")
        {
            MockResponse::json(json!({"milestone": {"id": 9, "title": "v3"}}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitlab_source = source_for("gitlab", &gitlab_mock.base_url);
    let gitlab_milestones = registry
        .get("gitlab")
        .unwrap()
        .fetch_repository_milestones(&gitlab_source, &repository, &actor)
        .unwrap();
    assert_eq!(gitlab_milestones[0].id, 9);
    assert_eq!(gitlab_milestones[0].due_on.as_deref(), Some("2026-10-15"));
    registry
        .get("gitlab")
        .unwrap()
        .update_pull_request_milestone(&gitlab_source, &repository, 20, Some(9), &actor)
        .unwrap();
    let request = gitlab_mock
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PUT")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["milestone_id"], json!(9));
    registry
        .get("gitlab")
        .unwrap()
        .update_issue_milestone(&gitlab_source, &repository, 20, None, &actor)
        .unwrap();
    let clear_request = gitlab_mock
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PUT")
        .unwrap();
    let clear_payload: Value = serde_json::from_str(&clear_request.body).unwrap();
    assert_eq!(clear_payload["milestone_id"], json!(0));
}

#[test]
fn pull_request_detail_caches_labels_and_refreshes_for_unknown_label() {
    use std::sync::atomic::AtomicUsize;

    let label_fetches = Arc::new(AtomicUsize::new(0));
    let milestone_fetches = Arc::new(AtomicUsize::new(0));
    let current_label = Arc::new(Mutex::new("bug".to_owned()));
    let fetches = Arc::clone(&label_fetches);
    let milestone_fetches_for_mock = Arc::clone(&milestone_fetches);
    let label = Arc::clone(&current_label);
    let mock = MockServer::start(move |request| {
        let path = request.path.as_str();
        if request.method == "GET" && path == "/api/v3/repos/acme/widget/pulls/20" {
            let label_name = label.lock().unwrap().clone();
            MockResponse::json(json!({
                "number": 20, "title": "Improve widget", "state": "open", "draft": false,
                "body": "**Description** :white_check_mark:",
                "user": {"login": "alice", "name": "Alice"},
                "head": {"ref": "feature", "sha": "head-sha"},
                "base": {"ref": "main", "sha": "base-sha"},
                "labels": [{"name": label_name, "color": "d73a4a"}],
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:05:00Z",
                "html_url": "https://github.test/acme/widget/pull/20"
            }))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls/20/files?") {
            MockResponse::json(json!([{
                "filename": "src/a.php",
                "status": "modified",
                "additions": 1,
                "deletions": 0,
                "patch": "@@ -1 +1,2 @@\n <?php\n+echo 1;",
                "sha": "blob-text"
            }]))
        } else if path.starts_with("/api/v3/repos/acme/widget/milestones?") {
            milestone_fetches_for_mock.fetch_add(1, Ordering::Relaxed);
            MockResponse::json(json!([
                {
                    "number": 4,
                    "title": "v1.0",
                    "description": "First release",
                    "due_on": "2026-12-31T00:00:00Z",
                    "state": "open"
                }
            ]))
        } else if path.starts_with("/api/v3/repos/acme/widget/labels?") {
            fetches.fetch_add(1, Ordering::Relaxed);
            MockResponse::json(json!([
                {"name": "bug", "color": "d73a4a", "description": "Broken thing"},
                {"name": "enhancement", "color": "a2eeef", "description": "New feature"}
            ]))
        } else if path.starts_with("/api/v3/repos/acme/widget/issues?") {
            MockResponse::json(json!([{
                "number": 7, "title": "Issue seven", "state": "open",
                "html_url": "https://github.test/acme/widget/issues/7",
                "labels": [{"name": "bug", "color": "d73a4a"}],
                "created_at": "2026-01-01T00:00:00Z",
                "user": {"login": "bob", "name": "Bob"}
            }]))
        } else if request.method == "PUT" && path == "/api/v3/repos/acme/widget/issues/7/labels" {
            MockResponse::json(json!([
                {"name": "enhancement", "color": "a2eeef", "description": "New feature"}
            ]))
        } else if request.method == "PATCH" && path == "/api/v3/repos/acme/widget/issues/7" {
            MockResponse::json(json!({"title": "Renamed issue"}))
        } else if request.method == "PATCH" && path == "/api/v3/repos/acme/widget/pulls/20" {
            MockResponse::json(json!({"title": "Renamed pull request"}))
        } else if request.method == "PATCH" && path == "/api/v3/repos/acme/widget/issues/20" {
            MockResponse::json(json!({"milestone": {"number": 4, "title": "v1.0"}}))
        } else if request.method == "PUT" && path == "/api/v3/repos/acme/widget/issues/20/labels" {
            MockResponse::json(json!([
                {"name": "bug", "color": "d73a4a", "description": "Broken thing"},
                {"name": "enhancement", "color": "a2eeef", "description": "New feature"}
            ]))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let (_dir, state) = test_support::test_app("pr-labels-cache");
    let source = source_for("github", &mock.base_url);
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.repositories.push(Repository {
            id: "repo-widget".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,
            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }
    let actor = AuditActor::user("alice");
    let detail = service::get_pull_request_detail(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert_eq!(label_fetches.load(Ordering::Relaxed), 1);
    assert_eq!(detail.description, "**Description** :white_check_mark:");
    assert!(detail.description_html.contains("<strong>Description</strong>"));
    assert!(detail.description_html.contains('\u{2705}'));
    assert_eq!(detail.available_labels.len(), 2);
    assert_eq!(detail.available_labels[0].description.as_deref(), Some("Broken thing"));
    {
        let data = state.lock_data();
        let cached = data
            .user("alice")
            .unwrap()
            .repository_labels
            .get("repo-widget")
            .unwrap();
        assert_eq!(cached.labels.len(), 2);
    }
    assert_eq!(milestone_fetches.load(Ordering::Relaxed), 1);
    assert_eq!(detail.available_milestones.len(), 1);
    assert_eq!(detail.available_milestones[0].title, "v1.0");
    assert_eq!(
        detail.available_milestones[0].due_on.as_deref(),
        Some("2026-12-31T00:00:00Z")
    );
    let _second = service::get_pull_request_detail(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert_eq!(label_fetches.load(Ordering::Relaxed), 1);
    assert_eq!(milestone_fetches.load(Ordering::Relaxed), 1);
    *current_label.lock().unwrap() = "unknown-label".to_owned();
    let refreshed = service::get_pull_request_detail(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert_eq!(label_fetches.load(Ordering::Relaxed), 2);
    assert!(
        refreshed
            .available_labels
            .iter()
            .any(|label| label.name == "unknown-label")
    );
    let response = service::set_pull_request_labels(
        &state,
        "alice",
        "repo-widget",
        20,
        &["bug".to_owned(), "enhancement".to_owned()],
        &actor,
    )
    .unwrap();
    assert_eq!(response.labels.len(), 2);
    assert_eq!(response.labels[0].description.as_deref(), Some("Broken thing"));
    let request = mock
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT")
        .unwrap();
    let payload: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(payload["labels"], json!(["bug", "enhancement"]));

    let repository_labels = service::get_repository_labels(&state, "alice", "repo-widget", &actor).unwrap();
    assert!(repository_labels.labels.iter().any(|label| label.name == "enhancement"));
    assert_eq!(label_fetches.load(Ordering::Relaxed), 2);
    let (_, issues) = service::list_repository_issues(&state, "alice", "repo-widget", &actor).unwrap();
    assert_eq!(issues[0].labels[0].name, "bug");
    let issue_response =
        service::set_issue_labels(&state, "alice", "repo-widget", 7, &["enhancement".to_owned()], &actor).unwrap();
    assert_eq!(issue_response.labels.len(), 1);
    assert_eq!(issue_response.labels[0].name, "enhancement");
    assert_eq!(issue_response.labels[0].description.as_deref(), Some("New feature"));
    let (_, issues_after) = service::list_repository_issues(&state, "alice", "repo-widget", &actor).unwrap();
    assert_eq!(issues_after[0].labels[0].name, "enhancement");
    let issue_request = mock
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT" && request.path.ends_with("/issues/7/labels"))
        .unwrap();
    let issue_payload: Value = serde_json::from_str(&issue_request.body).unwrap();
    assert_eq!(issue_payload["labels"], json!(["enhancement"]));
    let titled = service::set_issue_title(&state, "alice", "repo-widget", 7, "  Renamed issue  ", &actor).unwrap();
    assert_eq!(titled.title, "Renamed issue");
    let (_, issues_titled) = service::list_repository_issues(&state, "alice", "repo-widget", &actor).unwrap();
    assert_eq!(issues_titled[0].title, "Renamed issue");
    let title_request = mock
        .requests()
        .into_iter()
        .find(|request| request.method == "PATCH" && request.path.ends_with("/issues/7"))
        .unwrap();
    let title_payload: Value = serde_json::from_str(&title_request.body).unwrap();
    assert_eq!(title_payload["title"], "Renamed issue");
    let pr_titled =
        service::set_pull_request_title(&state, "alice", "repo-widget", 20, "Renamed pull request", &actor).unwrap();
    assert_eq!(pr_titled.title, "Renamed pull request");
    let invalid_title = service::set_issue_title(&state, "alice", "repo-widget", 7, "   ", &actor).unwrap_err();
    assert_eq!(invalid_title.0, 400);
    let milestones = service::get_repository_milestones(&state, "alice", "repo-widget", &actor).unwrap();
    assert_eq!(milestones.milestones.len(), 1);
    assert_eq!(milestones.milestones[0].id, 4);
    assert_eq!(milestone_fetches.load(Ordering::Relaxed), 1);
    let pr_milestone =
        service::set_pull_request_milestone(&state, "alice", "repo-widget", 20, Some(4), &actor).unwrap();
    assert_eq!(pr_milestone.milestone.unwrap().title, "v1.0");
    let pr_milestone_request = mock
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PATCH" && request.path == "/api/v3/repos/acme/widget/issues/20")
        .unwrap();
    let pr_milestone_payload: Value = serde_json::from_str(&pr_milestone_request.body).unwrap();
    assert_eq!(pr_milestone_payload["milestone"], json!(4));
    let cleared = service::set_pull_request_milestone(&state, "alice", "repo-widget", 20, None, &actor).unwrap();
    assert!(cleared.milestone.is_none());
    let clear_request = mock
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "PATCH" && request.path == "/api/v3/repos/acme/widget/issues/20")
        .unwrap();
    let clear_payload: Value = serde_json::from_str(&clear_request.body).unwrap();
    assert!(clear_payload["milestone"].is_null());
    let issue_milestone = service::set_issue_milestone(&state, "alice", "repo-widget", 7, Some(4), &actor).unwrap();
    assert_eq!(issue_milestone.milestone.unwrap().title, "v1.0");
    let (_, issues_after_milestone) = service::list_repository_issues(&state, "alice", "repo-widget", &actor).unwrap();
    assert_eq!(issues_after_milestone[0].milestone.as_ref().unwrap().id, 4);
    let missing_milestone =
        service::set_pull_request_milestone(&state, "alice", "repo-widget", 20, Some(99), &actor).unwrap_err();
    assert_eq!(missing_milestone.0, 400);
    let invalid_milestone =
        service::set_pull_request_milestone(&state, "alice", "repo-widget", 20, Some(0), &actor).unwrap_err();
    assert_eq!(invalid_milestone.0, 400);
    let saved_prompts = service::save_review_prompts(
        &state,
        "alice",
        &[crate::data::ReviewPrompt {
            id: String::new(),
            name: "Focus".to_owned(),
            description: "Review focus".to_owned(),
            prompt: "Check edge cases.".to_owned(),
            budgets: vec![crate::data::PromptBudget {
                currency: "EUR".to_owned(),
                max_micros: 5_000_000,
            }],
            allowed_tools: vec!["Read".to_owned()],
        }],
    )
    .unwrap();
    assert_eq!(saved_prompts.len(), 1);
    assert!(!saved_prompts[0].id.is_empty());
    assert_eq!(saved_prompts[0].budgets[0].currency, "EUR");
    assert_eq!(saved_prompts[0].allowed_tools, vec!["Read".to_owned()]);
    let missing_budget = service::save_review_prompts(
        &state,
        "alice",
        &[crate::data::ReviewPrompt {
            id: String::new(),
            name: "No budget".to_owned(),
            description: String::new(),
            prompt: "Check.".to_owned(),
            budgets: Vec::new(),
            allowed_tools: Vec::new(),
        }],
    )
    .unwrap_err();
    assert!(missing_budget.contains("at least one maximum budget"));
    let prompt_id = saved_prompts[0].id.clone();
    let run =
        service::start_pull_request_internal_review(&state, "alice", "repo-widget", 20, &prompt_id, &actor).unwrap();
    assert_eq!(run.workflow_id, "internal-pr-review");
    assert_eq!(run.inputs.get("prompt_name").map(String::as_str), Some("Focus"));
    assert_eq!(run.inputs.get("pull_request_number").map(String::as_str), Some("20"));
    assert!(!run.inputs.contains_key("diff"));
    let reviews = service::list_pull_request_internal_reviews(&state, "alice", "repo-widget", 20);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].prompt_name, "Focus");
}

#[test]
fn pull_request_limit_keeps_newest_across_target_branches() {
    let item = |number: u64, branch: &str, created_at: &str| PullRequestItem {
        number,
        title: format!("PR {number}"),
        web_url: String::new(),
        author: None,
        labels: Vec::new(),
        milestone: None,
        assignees: Vec::new(),
        assignees_known: true,
        approvals: Vec::new(),
        approvals_known: false,
        is_draft: false,
        target_branch: branch.to_owned(),
        created_at: created_at.to_owned(),
        head_sha: String::new(),
        viewed: false,
        all_files_reviewed: false,
    };
    let mut pull_requests = (0..55)
        .map(|index| item(index + 1, "QA_5_2", &format!("2026-01-01T00:{index:02}:00Z")))
        .collect::<Vec<_>>();
    pull_requests.push(item(100, "master", "2026-12-26T00:00:00Z"));
    service::limit_pull_requests(&mut pull_requests);
    assert_eq!(pull_requests.len(), 50);
    assert!(pull_requests.iter().any(|item| item.target_branch == "master"));
}

#[test]
fn pull_request_list_defers_and_caches_assignees() {
    use std::sync::atomic::AtomicUsize;

    let detail_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&detail_calls);
    let mock = MockServer::start(move |request| {
        let path = request.path.as_str();
        if path.starts_with("/api/v3/repos/acme/widget/pulls?") {
            MockResponse::json(json!([{
                "number": 20, "title": "Deferred assignees", "draft": false,
                "html_url": "https://github.test/acme/widget/pull/20",
                "labels": [], "base": {"ref": "main"},
                "created_at": "2026-01-05T10:00:00Z"
            }]))
        } else if path.starts_with("/api/v3/repos/acme/widget/pulls/20/reviews?") {
            MockResponse::json(json!([{
                "user": {"login": "carol", "name": "Carol", "avatar_url": "https://avatars.test/carol.png"},
                "state": "APPROVED",
                "submitted_at": "2026-01-05T10:00:00Z"
            }]))
        } else if path == "/api/v3/repos/acme/widget/pulls/20" {
            calls.fetch_add(1, Ordering::Relaxed);
            MockResponse::json(json!({
                "assignees": [{"login": "bob", "name": "Bob", "avatar_url": "https://avatars.test/bob.png"}]
            }))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let (_dir, state) = test_support::test_app("pr-assignees-lazy");
    let source = source_for("github", &mock.base_url);
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.sources.push(source.clone());
        user.repositories.push(Repository {
            id: "repo-widget".to_owned(),
            source_id: source.id,
            provider: "github".to_owned(),
            external_id: "101".to_owned(),
            path: "acme/widget".to_owned(),
            name: "widget".to_owned(),
            description: None,
            web_url: "https://github.test/acme/widget".to_owned(),
            pull_requests_url: String::new(),
            default_branch: Some("main".to_owned()),
            archived: false,
            available: true,
            setup: true,
            dismissed: false,
            favorite: false,
            project_id: None,
            counts: RepoCounts::default(),
            last_event_at: None,
            has_issues: None,
            has_pull_requests: None,
            has_actions: None,
            open_issues_count: None,
        });
        data.save().unwrap();
    }
    let actor = AuditActor::user("alice");
    let (_, listing) = service::list_repository_pull_requests(&state, "alice", "repo-widget", &actor).unwrap();
    assert_eq!(listing.len(), 1);
    assert!(!listing[0].assignees_known);
    assert!(listing[0].assignees.is_empty());
    assert!(!listing[0].approvals_known);
    assert!(listing[0].approvals.is_empty());
    assert_eq!(detail_calls.load(Ordering::Relaxed), 0);
    let (_, cached) = service::list_repository_pull_requests(&state, "alice", "repo-widget", &actor).unwrap();
    assert!(!cached[0].assignees_known);
    assert!(!cached[0].approvals_known);
    assert_eq!(detail_calls.load(Ordering::Relaxed), 0);
    let approval_response = service::fetch_pull_request_approvals(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert_eq!(approval_response.approvals[0].username, "carol");
    let response = service::fetch_pull_request_assignees(&state, "alice", "repo-widget", 20, &actor).unwrap();
    assert_eq!(detail_calls.load(Ordering::Relaxed), 1);
    assert_eq!(response.assignees[0].username, "bob");
    let (_, refreshed) = service::list_repository_pull_requests(&state, "alice", "repo-widget", &actor).unwrap();
    assert!(refreshed[0].assignees_known);
    assert_eq!(refreshed[0].assignees[0].username, "bob");
    assert!(refreshed[0].approvals_known);
    assert_eq!(refreshed[0].approvals[0].username, "carol");
    assert_eq!(detail_calls.load(Ordering::Relaxed), 1);
}

#[test]
fn providers_fetch_pull_request_assignees_on_demand() {
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let actor = AuditActor::user("alice");
    let repository = Repository {
        id: "repo-assignees".to_owned(),
        source_id: "source".to_owned(),
        provider: "github".to_owned(),
        external_id: "42".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let github = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v3/repos/acme/widget/pulls/20" {
            MockResponse::json(json!({"assignees": [{"login": "alice", "name": "Alice"}]}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let github_source = source_for("github", &github.base_url);
    assert_eq!(
        registry
            .get("github")
            .unwrap()
            .fetch_pull_request_assignees(&github_source, &repository, 20, &actor)
            .unwrap()[0]
            .username,
        "alice"
    );
    let gitea = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v1/repos/acme/widget/pulls/20" {
            MockResponse::json(json!({"assignees": [{"login": "bob", "full_name": "Bob"}]}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitea_source = source_for("gitea", &gitea.base_url);
    assert_eq!(
        registry
            .get("gitea")
            .unwrap()
            .fetch_pull_request_assignees(&gitea_source, &repository, 20, &actor)
            .unwrap()[0]
            .username,
        "bob"
    );
    let gitlab = MockServer::start(|request| {
        if request.method == "GET" && request.path == "/api/v4/projects/42/merge_requests/20" {
            MockResponse::json(json!({"assignees": [{"username": "carol", "name": "Carol"}]}))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: "{}".to_owned(),
            }
        }
    });
    let gitlab_source = source_for("gitlab", &gitlab.base_url);
    assert_eq!(
        registry
            .get("gitlab")
            .unwrap()
            .fetch_pull_request_assignees(&gitlab_source, &repository, 20, &actor)
            .unwrap()[0]
            .username,
        "carol"
    );
}

#[test]
fn repository_favorites_toggle_and_sort_first() {
    let (_dir, state) = test_support::test_app("repo-favorites");
    let make_repo = |id: &str, path: &str| Repository {
        id: id.to_owned(),
        source_id: "source".to_owned(),
        provider: "github".to_owned(),
        external_id: id.to_owned(),
        path: path.to_owned(),
        name: path.rsplit('/').next().unwrap_or(path).to_owned(),
        description: None,
        web_url: format!("https://github.test/{path}"),
        pull_requests_url: format!("https://github.test/{path}/pulls"),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    {
        let mut data = state.lock_data();
        let user = data.user_mut("alice");
        user.repositories.push(make_repo("repo-a", "acme/alpha"));
        user.repositories.push(make_repo("repo-b", "acme/beta"));
        data.save().unwrap();
    }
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
    let cookie = response
        .headers()
        .get_one("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let (_, list) = request_json(&client, &cookie, Method::Get, "/api/repositories", None);
    let paths = |value: &Value| {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["path"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(paths(&list), vec!["acme/alpha", "acme/beta"]);

    let (status, toggled) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/repositories/repo-b/favorite",
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(toggled["favorite"], true);
    let (_, list) = request_json(&client, &cookie, Method::Get, "/api/repositories", None);
    assert_eq!(paths(&list), vec!["acme/beta", "acme/alpha"]);
    let (_, overview) = request_json(&client, &cookie, Method::Get, "/api/overview", None);
    assert_eq!(paths(&overview["repositories"]), vec!["acme/beta", "acme/alpha"]);

    let (status, toggled) = request_json(
        &client,
        &cookie,
        Method::Post,
        "/api/repositories/repo-b/favorite",
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(toggled["favorite"], false);
    let (_, list) = request_json(&client, &cookie, Method::Get, "/api/repositories", None);
    assert_eq!(paths(&list), vec!["acme/alpha", "acme/beta"]);
}

#[test]
fn provider_rate_limit_403_blocks_repeat_requests() {
    let reset = crate::util::now_unix() + 120;
    let mock = MockServer::start(move |request| {
        if request.path.starts_with("/api/v3/user/repos") {
            MockResponse {
                status: 403,
                headers: vec![
                    ("x-ratelimit-remaining".to_owned(), "0".to_owned()),
                    ("x-ratelimit-reset".to_owned(), reset.to_string()),
                ],
                body: json!({"message":"API rate limit exceeded for user ID 1"}).to_string(),
            }
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: json!({"error":"not found"}).to_string(),
            }
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let source = source_for("github", &mock.base_url);
    let actor = AuditActor::user("alice");
    let provider = registry.get("github").unwrap();

    let first = provider
        .list_repositories(&source, &actor)
        .expect_err("403 rate limit should fail");
    let message = first.to_string();
    assert!(message.contains("rate limit exceeded (HTTP 403)"));
    assert!(message.contains("retry in "));
    assert!(message.contains("API rate limit exceeded for user ID 1"));
    assert_eq!(mock.requests().len(), 1);

    let second = provider
        .list_repositories(&source, &actor)
        .expect_err("cached rate limit should fail before sending");
    assert!(second.to_string().contains("rate limit exceeded"));
    assert!(second.to_string().contains("retry in "));
    assert_eq!(mock.requests().len(), 1);
}

#[test]
fn provider_rate_limit_headers_stop_next_request() {
    let reset = crate::util::now_unix() + 120;
    let mock = MockServer::start(move |request| {
        if request.method == "POST" && request.path == "/api/graphql" {
            MockResponse::json(json!({
                "data": {
                    "repository": {
                        "issues": { "totalCount": 1 },
                        "pullRequests": { "totalCount": 1 }
                    }
                }
            }))
            .with_header("x-ratelimit-limit", "5000")
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", &reset.to_string())
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: json!({"error":"not found"}).to_string(),
            }
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let source = source_for("github", &mock.base_url);
    let actor = AuditActor::user("alice");
    let provider = registry.get("github").unwrap();
    let repo = Repository {
        id: "source-github:101".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "101".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: None,
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    };
    let counts = provider.fetch_counts(&source, &repo, &actor).unwrap();
    assert_eq!(counts, ProviderCounts { issues: 1, open_prs: 1 });
    assert_eq!(mock.requests().len(), 1);
    let error = provider
        .fetch_counts(&source, &repo, &actor)
        .expect_err("exhausted quota should stop next request");
    let message = error.to_string();
    assert!(message.contains("GitHub repository counts"));
    assert!(message.contains("rate limit exceeded"));
    assert!(message.contains("retry in "));
    assert_eq!(mock.requests().len(), 1);
}

#[test]
fn github_zero_open_items_skips_count_requests() {
    let mock = MockServer::start(|_| MockResponse {
        status: 500,
        headers: Vec::new(),
        body: "{\"error\":\"unexpected request\"}".to_owned(),
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let source = source_for("github", &mock.base_url);
    let repo = Repository {
        id: "source-github:102".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "102".to_owned(),
        path: "acme/empty".to_owned(),
        name: "empty".to_owned(),
        description: None,
        web_url: "https://github.test/acme/empty".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: Some(true),
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: Some(0),
    };
    let counts = registry
        .get("github")
        .unwrap()
        .fetch_counts(&source, &repo, &AuditActor::user("alice"))
        .unwrap();
    assert_eq!(counts.issues, 0);
    assert_eq!(counts.open_prs, 0);
    assert!(mock.requests().is_empty());
}

fn scheduler_repository(id: &str, refreshed_at: Option<u64>, last_event_at: Option<u64>) -> Repository {
    Repository {
        id: id.to_owned(),
        source_id: "source-github:1".to_owned(),
        provider: "github".to_owned(),
        external_id: id.to_owned(),
        path: format!("acme/{id}"),
        name: id.to_owned(),
        description: None,
        web_url: format!("https://github.test/acme/{id}"),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts {
            refreshed_at,
            ..RepoCounts::default()
        },
        last_event_at,
        has_issues: Some(true),
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: None,
    }
}

#[test]
fn repository_refresh_prefers_hottest_and_round_robins_cold() {
    use crate::config::RepositoryRefreshConfig;
    let now = 10_000_u64;
    let config = RepositoryRefreshConfig {
        interval: std::time::Duration::from_mins(1),
        hot_window_secs: 3_600,
        hot_interval_secs: 300,
        cold_interval_secs: 1_800,
    };
    let repo_a = scheduler_repository("a", None, Some(now - 60));
    let repo_b = scheduler_repository("b", None, Some(now - 600));
    let repo_cold = scheduler_repository("cold", None, None);
    let candidates = vec![("alice".to_owned(), vec![repo_cold.clone(), repo_b.clone(), repo_a])];
    let selected = crate::service::next_repository_refresh(&candidates, now, &config).unwrap();
    assert_eq!(selected.repository_id, "a");

    // Recently refreshed hot repo is skipped; the next hottest one wins.
    let hot_a = scheduler_repository("a", Some(now - 100), Some(now - 60));
    let candidates = vec![("alice".to_owned(), vec![repo_cold.clone(), repo_b, hot_a])];
    let selected = crate::service::next_repository_refresh(&candidates, now, &config).unwrap();
    assert_eq!(selected.repository_id, "b");

    // With no hot repo due, cold repos round-robin by oldest refresh time.
    let hot_a = scheduler_repository("a", Some(now - 100), Some(now - 60));
    let hot_b = scheduler_repository("b", Some(now - 200), Some(now - 600));
    let cold_due = scheduler_repository("cold-due", Some(now - 2_000), None);
    let candidates = vec![("alice".to_owned(), vec![cold_due.clone(), repo_cold, hot_a, hot_b])];
    let selected = crate::service::next_repository_refresh(&candidates, now, &config).unwrap();
    assert_eq!(selected.repository_id, "cold");
    let cold_updated = scheduler_repository("cold", Some(now), None);
    let candidates = vec![(
        "alice".to_owned(),
        vec![
            cold_due,
            cold_updated,
            scheduler_repository("a", Some(now - 100), Some(now - 60)),
        ],
    )];
    let selected = crate::service::next_repository_refresh(&candidates, now, &config).unwrap();
    assert_eq!(selected.repository_id, "cold-due");
}

#[test]
fn gitea_zero_open_items_skips_count_requests() {
    let mock = MockServer::start(|_| MockResponse {
        status: 500,
        headers: Vec::new(),
        body: "{\"error\":\"unexpected request\"}".to_owned(),
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let source = source_for("gitea", &mock.base_url);
    let repo = Repository {
        id: "repo-gitea:zero".to_owned(),
        source_id: source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "10".to_owned(),
        path: "org/empty".to_owned(),
        name: "empty".to_owned(),
        description: None,
        web_url: "https://gitea.test/org/empty".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: Some(true),
        has_pull_requests: Some(true),
        has_actions: None,
        open_issues_count: Some(0),
    };
    let counts = registry
        .get("gitea")
        .unwrap()
        .fetch_counts(&source, &repo, &AuditActor::user("alice"))
        .unwrap();
    assert_eq!(counts.issues, 0);
    assert_eq!(counts.open_prs, 0);
    assert!(mock.requests().is_empty());
}

#[test]
fn data_store_records_source_quota() {
    let dir = test_support::ScratchDir::new("quota");
    let path = dir.path().join("data.json");
    let mut store = DataStore::load(&path).unwrap();
    let source = Source {
        id: "source-quota".to_owned(),
        provider: "github".to_owned(),
        label: "Work".to_owned(),
        base_url: "https://github.com".to_owned(),
        username: "alice".to_owned(),
        token: "quota-secret-token".to_owned(),
        created_at: 10,
        last_sync_at: None,
        last_error: None,
        token_scopes: crate::data::TokenScopeInfo::default(),
        quota_remaining: None,
        quota_remaining_at: None,
    };
    store.user_mut("alice").sources.push(source);
    assert!(store.record_source_quota(
        "github",
        "api.github.com",
        &["Bearer quota-secret-token".to_owned()],
        42,
        1234,
    ));
    let stored = &store.user("alice").unwrap().sources[0];
    assert_eq!(stored.quota_remaining, Some(42));
    assert_eq!(stored.quota_remaining_at, Some(1234));
    store.save().unwrap();
    let loaded = DataStore::load(&path).unwrap();
    assert_eq!(loaded.user("alice").unwrap().sources[0].quota_remaining, Some(42));
    assert!(!store.record_source_quota(
        "gitlab",
        "api.github.com",
        &["Bearer quota-secret-token".to_owned()],
        41,
        1235,
    ));
}

#[test]
fn provider_quota_sink_observes_response_headers() {
    use crate::providers::{QuotaSink, QuotaUpdate};
    let reset = crate::util::now_unix() + 60;
    let mock = MockServer::start(move |request| {
        if request.path.contains("/issues?") || request.path.contains("/pulls?") {
            MockResponse::json(json!([]))
                .with_header("X-Total-Count", "0")
                .with_header("x-ratelimit-remaining", "17")
                .with_header("x-ratelimit-reset", &reset.to_string())
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: json!({"error":"not found"}).to_string(),
            }
        }
    });
    let updates = std::sync::Arc::new(std::sync::Mutex::new(Vec::<QuotaUpdate>::new()));
    let sink_updates = std::sync::Arc::clone(&updates);
    let sink: QuotaSink = std::sync::Arc::new(move |update| {
        sink_updates.lock().unwrap().push(update);
    });
    let registry = ProviderRegistry::builtin_with_quota(std::sync::Arc::new(AuditLog::memory()), Some(sink));
    let source = source_for("gitea", &mock.base_url);
    let repo = Repository {
        id: "repo-gitea:quota".to_owned(),
        source_id: source.id.clone(),
        provider: "gitea".to_owned(),
        external_id: "11".to_owned(),
        path: "org/tool".to_owned(),
        name: "tool".to_owned(),
        description: None,
        web_url: "https://gitea.test/org/tool".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: Some(true),
        has_pull_requests: Some(true),
        has_actions: None,
        open_issues_count: None,
    };
    let counts = registry
        .get("gitea")
        .unwrap()
        .fetch_counts(&source, &repo, &AuditActor::user("alice"))
        .unwrap();
    assert_eq!(counts.issues, 0);
    assert_eq!(counts.open_prs, 0);
    let updates = updates.lock().unwrap();
    assert!(!updates.is_empty());
    let update = &updates[0];
    assert_eq!(update.provider, "gitea");
    assert_eq!(update.remaining, 17);
    assert!(
        update
            .credential_values
            .iter()
            .any(|value| value.contains(&source.token))
    );
}

#[test]
fn github_action_actor_display_name_is_resolved_and_cached() {
    let mock = MockServer::start(|request| {
        if request.path.starts_with("/api/v3/repos/acme/widget/actions/runs") {
            MockResponse::json(json!({
                "total_count": 1,
                "workflow_runs": [{
                    "id": 77,
                    "run_number": 3,
                    "name": "CI",
                    "display_title": "Build widgets",
                    "status": "completed",
                    "conclusion": "success",
                    "html_url": "https://github.test/acme/widget/actions/runs/77",
                    "actor": {
                        "login": "octocat",
                        "avatar_url": "https://avatars.github.test/u/1"
                    }
                }]
            }))
        } else if request.path == "/api/v3/users/octocat" {
            MockResponse::json(json!({
                "login": "octocat",
                "name": "Mona Octocat",
                "avatar_url": "https://avatars.github.test/u/1"
            }))
        } else {
            MockResponse {
                status: 404,
                headers: Vec::new(),
                body: json!({"error":"not found"}).to_string(),
            }
        }
    });
    let registry = ProviderRegistry::builtin(Arc::new(AuditLog::memory()));
    let source = source_for("github", &mock.base_url);
    let actor = AuditActor::user("alice");
    let provider = registry.get("github").unwrap();
    let repo = Repository {
        id: "source-github:201".to_owned(),
        source_id: source.id.clone(),
        provider: "github".to_owned(),
        external_id: "201".to_owned(),
        path: "acme/widget".to_owned(),
        name: "widget".to_owned(),
        description: None,
        web_url: "https://github.test/acme/widget".to_owned(),
        pull_requests_url: String::new(),
        default_branch: Some("main".to_owned()),
        archived: false,
        available: true,
        setup: true,
        dismissed: false,
        favorite: false,
        project_id: None,
        counts: RepoCounts::default(),
        last_event_at: None,
        has_issues: Some(true),
        has_pull_requests: None,
        has_actions: Some(true),
        open_issues_count: None,
    };
    let page = provider.fetch_action_runs(&source, &repo, &actor, 0, 10).unwrap();
    let person = page.runs[0].actor.as_ref().unwrap();
    assert_eq!(person.username, "octocat");
    assert_eq!(person.name, "Mona Octocat");
    let _ = provider.fetch_action_runs(&source, &repo, &actor, 0, 10).unwrap();
    let profile_requests = mock
        .requests()
        .iter()
        .filter(|request| request.path == "/api/v3/users/octocat")
        .count();
    assert_eq!(profile_requests, 1);
}
