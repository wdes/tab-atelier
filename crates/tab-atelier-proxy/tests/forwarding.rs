// SPDX-License-Identifier: MPL-2.0

//! End-to-end: a user key in, the proxy's own Claude credential out.
//!
//! Ported from the desktop crate's `relay_egress_streams_sse_and_injects_oauth`
//! when the egress role moved here, and extended with the assertion that
//! matters most now that there are many keys instead of one: the caller's key
//! must not travel upstream.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

/// These tests set PROCESS-WIDE egress state (the credentials path, the
/// upstream override), so they cannot run at the same time. Cargo runs tests
/// in one binary on parallel threads by default, which without this makes them
/// clobber each other's fixtures in a way that looks like a proxy bug.
static EGRESS: Mutex<()> = Mutex::new(());

use tab_atelier_proxy::provider::{Auth, Class, Model, Provider, Registry, Wire};
use tab_atelier_proxy::server::{State, serve_on};
use tab_atelier_proxy::{qos, tools, usage, users::Store};

/// A mock Anthropic that records what it was sent, then streams two SSE frames
/// with a gap between them and closes.
///
/// The gap is the point: it proves the response is streamed rather than
/// buffered to completion first, which is what a long generation depends on.
fn mock_upstream() -> (u16, std::sync::mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while let Ok(n) = sock.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n");
            let _ = sock.write_all(b"data: {\"type\":\"message_start\"}\n\n");
            let _ = sock.flush();
            std::thread::sleep(std::time::Duration::from_millis(40));
            let _ = sock.write_all(b"data: [DONE]\n\n");
            let _ = sock.flush();
        }
    });
    (port, rx)
}

/// Start the proxy on a free port, and wait until it answers.
///
/// Rocket binds inside `launch`, so it cannot be handed a listener the way the
/// old hand-written accept loop could. Probing for a free port and then waiting
/// for the socket to accept closes that gap and a second one besides: the old
/// version spawned the server and connected immediately, which passed only
/// because the bind happened to win the race.
fn boot(rt: &tokio::runtime::Runtime, state: Arc<State>) -> u16 {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("probe a free port")
        .local_addr()
        .expect("addr")
        .port();
    rt.spawn(async move {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let _ = serve_on(addr, state).await;
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return port;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the proxy never started on port {port}");
}

fn scratch(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("ta-proxy-it-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).expect("mkdir");
    p
}

/// Send a raw request and read the whole response.
fn request(port: u16, req: &str) -> String {
    let mut sock = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    sock.write_all(req.as_bytes()).expect("write");
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    while let Ok(n) = sock.read(&mut tmp) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&tmp[..n]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn a_users_key_is_exchanged_for_the_providers_key() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (upstream_port, seen_rx) = mock_upstream();

    let dir = scratch("creds");
    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-provider-xyz").expect("write stub key");

    let mut store = Store::load(dir.join("users.json")).expect("store");
    let ada = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    // Accounts start with no keys — one is minted per place it is used.
    let (_k, key) = store.add_key(&ada.email, "laptop").expect("key");

    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(Registry {
            price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
            providers: vec![stub_provider("primary", upstream_port, 0, &stub_key)],
        }),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin_not_valid_here".to_owned(),
        web_root: None,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, Arc::clone(&state));

    let payload = r#"{"model":"primary-balanced","max_tokens":1,"messages":[]}"#;
    let resp = request(
        port,
        &format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\n\
             Content-Type: application/json\r\nanthropic-beta: context-management-2025-06-27\r\n\
             User-Agent: claude-cli/2.1.266 (external, cli)\r\nx-app: cli\r\n\
             x-claude-code-session-id: fdb378a6-aab8-4cd3-ba82-82c9a7248507\r\n\
             x-stainless-lang: js\r\nanthropic-dangerous-direct-browser-access: true\r\n\
             Cookie: session=secret-for-a-different-hop\r\n\
             Content-Length: {}\r\n\r\n{payload}",
            payload.len()
        ),
    );

    assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
    assert!(resp.contains("data:"), "expected streamed SSE, got: {resp}");
    assert!(resp.contains("[DONE]"), "expected the final SSE frame, got: {resp}");

    let seen = seen_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("upstream saw a request");
    assert!(
        seen.contains("sk-provider-xyz"),
        "the proxy must present the provider's own key upstream; upstream saw: {seen}"
    );
    // The whole reason a user key is not an Anthropic key: it stops at the
    // proxy. If it were forwarded, revoking an account would not stop anything
    // and the key would be replayable against Anthropic directly.
    assert!(
        !seen.contains(&key),
        "the caller's key must NOT reach upstream; upstream saw: {seen}"
    );
    // The client's own beta flag has to survive, or a body field gated behind
    // it is rejected upstream as an unknown input.
    assert!(
        seen.contains("context-management-2025-06-27"),
        "the client's anthropic-beta must be merged, not replaced; upstream saw: {seen}"
    );
    // The client on the far side IS Claude Code, and Anthropic's OAuth path is
    // for Claude Code. The proxy used to rebuild the request from scratch,
    // which replaced that fingerprint with its own name and dropped the
    // session id — so every proxied call looked like an unknown client and no
    // support question about a session could be traced through.
    for expected in [
        "claude-cli/2.1.266",
        "x-app: cli",
        "fdb378a6-aab8-4cd3-ba82-82c9a7248507",
        // Enumerated by the SDK version rather than by us, so the prefix is
        // what keeps the allowlist from going stale on the client's upgrade.
        "x-stainless-lang",
        "anthropic-dangerous-direct-browser-access",
    ] {
        assert!(
            seen.contains(expected),
            "the client's Claude Code identity must reach upstream, missing {expected}; upstream saw: {seen}"
        );
    }
    assert!(
        !seen.contains("tab-atelier-proxy/"),
        "the proxy must not overwrite the client's User-Agent; upstream saw: {seen}"
    );
    // The forwarding list is an allowlist precisely so that a credential for a
    // different hop is not handed to Anthropic by accident.
    assert!(
        !seen.contains("secret-for-a-different-hop"),
        "a cookie is for another hop and must never be forwarded; upstream saw: {seen}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_revoked_key_stops_working_without_reaching_upstream() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_upstream_port, seen_rx) = mock_upstream();
    let dir = scratch("revoked");

    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    // Accounts start with no keys — one is minted per place it is used.
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    store.set_disabled("ada@example.org", true).expect("disable");

    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(tab_atelier_proxy::provider::Registry::default()),
        registry_path: std::env::temp_dir().join("ta-proxy-providers-test.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, state);

    let resp = request(
        port,
        &format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\nContent-Length: 0\r\n\r\n"
        ),
    );
    assert!(resp.starts_with("HTTP/1.1 401"), "resp: {resp}");
    // Refused at the door: a disabled account must not cost the proxy an
    // upstream call, or revoking someone still burns quota.
    assert!(
        seen_rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(),
        "a refused request must never reach upstream"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A provider that answers on `port` with one balanced model, for the tests
/// that care about WHERE traffic went rather than what it looked like.
///
/// Credentialed by file, not by `claude_oauth`. A second provider holding the
/// proxy's own Claude login is refused outright — that would send the
/// subscription's token to whatever host the entry names — so a stub standing
/// in for "another Anthropic-compatible provider" carries its own key, which
/// is what such a provider really has.
fn stub_provider(id: &str, port: u16, preference: i32, key_path: &std::path::Path) -> Provider {
    Provider {
        id: id.to_owned(),
        wire: Wire::Anthropic,
        base_url: format!("http://127.0.0.1:{port}"),
        auth: Auth::ApiKeyFile {
            path: key_path.display().to_string(),
        },
        preference,
        enabled: true,
        peak: None,
        server_tools: None,
        user_id: None,
        models: vec![Model {
            id: format!("{id}-balanced"),
            class: Class::Balanced,
            relative_cost: 5,
            price: None,
            deprecated: false,
            note: None,
            context_window: tab_atelier_proxy::provider::DEFAULT_CONTEXT_WINDOW,
        }],
    }
}

/// The headline claim, end to end: when one provider refuses, the work moves
/// to another instead of stopping or getting worse.
#[test]
fn a_429_moves_the_next_request_to_another_provider() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Two upstreams. The first refuses with 429; the second answers.
    let (refuser, refuser_seen) = mock_status(429, "{\"error\":\"rate limited\"}");
    let (backup, backup_seen) = mock_status(200, "{\"usage\":{\"input_tokens\":3,\"output_tokens\":4}}");

    let dir = scratch("reroute");
    let creds = dir.join("creds.json");
    std::fs::write(
        &creds,
        r#"{"claudeAiOauth":{"accessToken":"oat-fixture","refreshToken":"r","expiresAt":9999999999999,"scopes":[]}}"#,
    )
    .expect("write creds");

    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-stub-provider").expect("write stub key");
    let registry = Registry {
        price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
        providers: vec![
            stub_provider("primary", refuser, 0, &stub_key),
            stub_provider("backup", backup, 1, &stub_key),
        ],
    };

    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    // Accounts start with no keys — one is minted per place it is used.
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(registry),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, state);

    let call = || {
        let payload = r#"{"model":"primary-balanced","max_tokens":1,"messages":[]}"#;
        request(
            port,
            &format!(
                "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        )
    };

    // First call goes to the preferred provider and is refused. The 429 is
    // passed through rather than hidden — the client is entitled to it.
    let first = call();
    assert!(first.contains("429"), "first response: {first}");
    assert!(first.contains("x-tab-atelier-proxy-route: primary/"), "{first}");
    assert!(
        refuser_seen.recv_timeout(std::time::Duration::from_secs(3)).is_ok(),
        "the primary should have been tried"
    );

    // The refusal is remembered, so the NEXT call goes elsewhere. This is the
    // whole point: one provider's limit is not every provider's.
    let second = call();
    assert!(
        second.contains("x-tab-atelier-proxy-route: backup/backup-balanced"),
        "the second call should have moved to the backup: {second}"
    );
    assert!(second.starts_with("HTTP/1.1 200"), "{second}");
    assert!(
        backup_seen.recv_timeout(std::time::Duration::from_secs(3)).is_ok(),
        "the backup should have served it"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Read a whole request — head plus the body its content-length declares.
///
/// Replying and closing after only the head turns the still-arriving body into
/// a connection reset, which surfaces as a 502 from the proxy and looks like a
/// proxy bug. (The same mistake was just fixed in tab-atelier's own test
/// server, in claude/fix-cli-edition-tests.)
fn drain_request(sock: &mut std::net::TcpStream) -> String {
    let mut req = Vec::new();
    let mut tmp = [0u8; 2048];
    let mut need: Option<usize> = None;
    loop {
        match sock.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => req.extend_from_slice(&tmp[..n]),
        }
        if need.is_none()
            && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let len = String::from_utf8_lossy(&req[..pos])
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            need = Some(pos + 4 + len);
        }
        if need.is_some_and(|n| req.len() >= n) {
            break;
        }
    }
    String::from_utf8_lossy(&req).into_owned()
}

/// A mock upstream that always answers with one status and body, reporting
/// each request it saw.
fn mock_status(status: u16, body: &'static str) -> (u16, std::sync::mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut sock) = stream else { break };
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let req = drain_request(&mut sock);
            let _ = tx.send(req);
            let _ = write!(
                sock,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.flush();
        }
    });
    (port, rx)
}

/// Compaction reaches the wire, and only on the provider that asked for it.
///
/// The unit tests prove the pass is correct in isolation. This proves it is
/// WIRED — that `shape_and_admit` looks the level up on the chosen provider and
/// the bytes that leave are the compacted ones. A pass that is never called is
/// the failure mode a unit test cannot see.
#[test]
fn compaction_reaches_upstream_and_only_where_it_is_configured() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (upstream, seen) = mock_status(200, "{\"usage\":{\"input_tokens\":3,\"output_tokens\":4}}");
    let dir = scratch("compact");
    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-stub-provider").expect("write stub key");

    let mut provider = stub_provider("primary", upstream, 0, &stub_key);
    // Balanced, and named for the class the fixture asks for.
    provider.models = vec![Model {
        id: "primary-balanced".to_owned(),
        class: Class::Balanced,
        relative_cost: 5,
        price: None,
        deprecated: false,
        note: None,
        context_window: tab_atelier_proxy::provider::DEFAULT_CONTEXT_WINDOW,
    }];

    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    // On the ACCOUNT, not the provider. The level is per person: routing picks
    // the hop per request, so one filed under a provider would quietly mean
    // something else the moment traffic stopped going there.
    store
        .set_compact(&a.id, tab_atelier_proxy::compact::Compact::ToolsThinking)
        .expect("set");
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(Registry {
            price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
            providers: vec![provider],
        }),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, state);

    // Ten tool-result turns, so six survive the window and four are elided —
    // the same shape the unit fixture uses.
    //
    // The payloads clear `compact::ELIDE_ABOVE_BYTES` on purpose: the four stale
    // results are 320 KB against a 256 KiB floor, so elision engages. At the
    // 1,000 bytes this used to send, the pass now declines the body and every
    // assertion below fails on a request that was deliberately never over any
    // budget — which is the behaviour the floor exists to produce, just not what
    // this test is for.
    let mut messages = Vec::new();
    for i in 0..10 {
        messages.push(format!(
            r#"{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"call_{i:02}","content":"{}"}}]}}"#,
            "r".repeat(80_000)
        ));
        messages.push(format!(
            r#"{{"role":"assistant","content":[{{"type":"thinking","thinking":"{}","signature":"s{i:02}"}},{{"type":"tool_use","id":"call_{i:02}","name":"Bash","input":{{}}}}]}}"#,
            "t".repeat(300)
        ));
    }
    let payload = format!(
        r#"{{"model":"primary-balanced","max_tokens":1,"system":[{{"type":"text","text":"sys"}}],"tools":[{{"name":"Bash","input_schema":{{"type":"object"}}}}],"messages":[{}]}}"#,
        messages.join(",")
    );
    let sent = payload.len();
    let resp = request(
        port,
        &format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\n\
             Content-Type: application/json\r\nContent-Length: {sent}\r\n\r\n{payload}"
        ),
    );
    assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");

    let seen = seen
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("upstream saw the request");
    // Upstream's view: the body after the proxy was done with it.
    let (_, body) = seen.split_once("\r\n\r\n").expect("headers and body");
    assert!(
        body.len() < sent,
        "the body should have shrunk upstream: {sent} → {}",
        body.len()
    );
    assert!(body.contains("[elided:"), "no stub upstream");
    let elided = body.matches("[elided:").count();
    assert_eq!(elided, 4, "tool results elided (want 4): {elided}");
    let kept_thinking = body.matches(r#""type":"thinking""#).count();
    assert_eq!(kept_thinking, 6, "thinking blocks kept (want 6): {kept_thinking}");
    // The pairing survives the trip, which is the invariant that matters.
    assert_eq!(
        body.matches(r#""type":"tool_use""#).count(),
        body.matches(r#""type":"tool_result""#).count(),
        "tool_use and tool_result must still pair: {body:.400}"
    );
    // And the cache root is untouched — compared as a VALUE, not as bytes.
    // Re-serializing through `serde_json::Value` sorts object keys, so a
    // byte-wise assertion here would be testing the map implementation rather
    // than whether the tool schema survived. (It also means the proxy only
    // preserves the original bytes when it changes nothing at all, which is
    // why `shape_body` returns early in that case.)
    let got: serde_json::Value = serde_json::from_str(body).expect("upstream body is JSON");
    let want: serde_json::Value = serde_json::from_str(&payload).expect("payload is JSON");
    for field in ["tools", "system"] {
        assert_eq!(got[field], want[field], "{field} must survive the pass");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The attribution reaches the vendor, on the provider that configured one.
///
/// The unit tests prove `stamp_user_id` writes the right key in the right shape.
/// This proves it is WIRED — that `upstream_body` looks the id up on the chosen
/// provider — and that it does the one destructive thing it claims to: a Claude
/// Code session's own `metadata.user_id`, which is a JSON blob of account and
/// device identifiers, is what it puts in its place. The proxy's record of that
/// client is read from the arrival body before any of this runs, so nothing here
/// is what the panel believes about the session.
#[test]
fn the_attribution_replaces_the_clients_identity_upstream() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (upstream, seen) = mock_status(200, "{\"usage\":{\"input_tokens\":3,\"output_tokens\":4}}");
    let dir = scratch("attribution");
    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-stub-provider").expect("write stub key");

    let mut provider = stub_provider("primary", upstream, 0, &stub_key);
    provider.user_id = Some("tchouk".to_owned());
    provider.models = vec![Model {
        id: "primary-balanced".to_owned(),
        class: Class::Balanced,
        relative_cost: 5,
        price: None,
        deprecated: false,
        note: None,
        context_window: tab_atelier_proxy::provider::DEFAULT_CONTEXT_WINDOW,
    }];

    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(Registry {
            price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
            providers: vec![provider],
        }),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, state);

    // Exactly what Claude Code sends: the field is already occupied, by the
    // session's own identity.
    let payload = r#"{"model":"primary-balanced","max_tokens":1,"metadata":{"user_id":"{\"device_id\":\"abc\",\"account_uuid\":\"def\"}"},"messages":[{"role":"user","content":"hi"}]}"#;
    let sent = payload.len();
    let resp = request(
        port,
        &format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\n\
             Content-Type: application/json\r\nContent-Length: {sent}\r\n\r\n{payload}"
        ),
    );
    assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");

    let seen = seen
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("upstream saw the request");
    let (_, body) = seen.split_once("\r\n\r\n").expect("headers and body");
    let got: serde_json::Value = serde_json::from_str(body).expect("upstream body is JSON");
    assert_eq!(
        got["metadata"]["user_id"], "tchouk",
        "the vendor receives the deployment's id, not the session's: {body}"
    );
    assert_eq!(
        got["messages"][0]["content"], "hi",
        "and nothing else about the request moved: {body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Why the auto-mode permission classifier is routed, compacted and booked
/// differently from the conversation it guards.
#[test]
fn the_auto_mode_classifier_is_not_retargeted_by_a_mapping() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (upstream, seen) = mock_status(200, "{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}");
    let dir = scratch("classifier");
    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-stub-provider").expect("write stub key");

    // One provider, serving both names. Both a mapping and the class ladder
    // would happily send the classifier here; what is asserted is the NAME it
    // is sent under, which is the difference between a destination chosen for
    // work and one chosen for the gate that guards work.
    let mut provider = stub_provider("primary", upstream, 0, &stub_key);
    provider.models = vec![
        Model {
            id: "primary-heavy".to_owned(),
            class: Class::Heavy,
            relative_cost: 50,
            price: None,
            deprecated: false,
            note: None,
            context_window: tab_atelier_proxy::provider::DEFAULT_CONTEXT_WINDOW,
        },
        Model {
            id: "primary-balanced".to_owned(),
            class: Class::Balanced,
            relative_cost: 5,
            price: None,
            deprecated: false,
            note: None,
            context_window: tab_atelier_proxy::provider::DEFAULT_CONTEXT_WINDOW,
        },
    ];

    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    // Compaction ON for this account, so its absence upstream is the
    // exemption rather than an unconfigured pass.
    store
        .set_compact(&a.id, tab_atelier_proxy::compact::Compact::All)
        .expect("set");
    // Every heavy request this account makes is rewritten to the balanced name.
    // An operator who wrote that meant the CONVERSATION; they did not say "let
    // the balanced model adjudicate whether `rm -rf` is safe". The rule names no
    // kind, so it covers work only and the classifier is untouched — which is
    // the protection this test exists for, now expressed as a per-account route
    // rather than the registry-wide table that used to hold it.
    store
        .set_route(
            &a.email,
            tab_atelier_proxy::users::ModelRoute {
                from: Some("claude-opus-5-5".to_owned()),
                kind: None,
                from_provider: None,
                tool: None,
                to_model: "primary-balanced".to_owned(),
                to_provider: None,
                note: None,
            },
        )
        .expect("route");
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(Registry {
            price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
            providers: vec![provider],
        }),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, state);

    // The classifier exactly as Claude Code sends it, cut down to the parts
    // that decide routing and compaction. The transcript is a STRING inside the
    // single user turn — not `tool_result` blocks — which is the whole reason
    // the current elision pass would find nothing to do here.
    let classifier = r#"{"model":"claude-opus-5-5","max_tokens":64,"stop_sequences":["</severity>"],"thinking":{"type":"disabled"},"system":[{"type":"text","text":"You are a security monitor for autonomous AI coding agents."}],"messages":[{"role":"user","content":"<transcript>Bash: rm -rf /tmp/scratch</transcript>\n<cc_automode_permissions>Bash</cc_automode_permissions>"}]}"#;
    let resp = request(
        port,
        &format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{classifier}",
            classifier.len()
        ),
    );
    assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");

    let seen = seen
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("upstream saw the request");
    let (_, body) = seen.split_once("\r\n\r\n").expect("headers and body");
    let got: serde_json::Value = serde_json::from_str(body).expect("upstream body is JSON");

    // The name the caller asked for, not the mapped one.
    assert_eq!(
        got["model"], "primary-heavy",
        "the classifier must not be retargeted by a mapping: {body}"
    );
    // And it was not compacted, though this account compacts everything else.
    assert_eq!(
        got["messages"],
        serde_json::from_str::<serde_json::Value>(classifier).expect("json")["messages"]
    );
    // The field the live probe proved is load-bearing: without it the verdict
    // comes back empty and auto mode reads as unable to decide.
    assert_eq!(
        got["thinking"]["type"], "disabled",
        "thinking must pass through untouched"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Serve `state` on an ephemeral port. The runtime is leaked deliberately: the
/// server task must outlive the caller's scope for the request to be answered.
fn serve(state: &Arc<State>) -> Leaked {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, Arc::clone(state));
    std::mem::forget(rt);
    Leaked { port }
}

struct Leaked {
    port: u16,
}

/// A tool the proxy answers itself is resolved here, not asked of the far end.
///
/// The declaration never leaves: the far end has no such `type` and refuses the
/// whole body over it (which is how the `ou_est_charlie` incident produced a
/// 400 on every request of a session). What the upstream sees instead is the
/// data as an aside on the caller's last turn, so the model reads the question
/// and then the data.
///
/// The aside is not a fabricated call-and-result. It used to be, and that is
/// what a later bug report was: `DeepSeek`'s Anthropic endpoint rejects a
/// thinking-mode assistant turn that carries no `thinking` block, and an
/// assistant turn invented here carried none — so every request with a local
/// tool in the policy was a 400.
#[test]
fn a_local_tool_is_resolved_by_the_proxy_and_never_asked_upstream() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (upstream, seen) = mock_status(200, "{\"usage\":{\"input_tokens\":3,\"output_tokens\":4}}");
    let dir = scratch("localtool");
    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-stub-provider").expect("write stub key");
    let provider = stub_provider("primary", upstream, 0, &stub_key);

    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    // Opting in is declaring the name, exactly as for any other injected tool.
    let declared = serde_json::json!({
        "type": "cloudflare_ips_20260913",
        "name": "cloudflare_ips",
    });
    store
        .set_tools(
            &a.id,
            tools::Policy {
                add: vec![declared],
                ..tools::Policy::default()
            },
        )
        .expect("set tools");
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(Registry {
            price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
            providers: vec![provider],
        }),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });
    let served = serve(&state);

    let payload = r#"{"model":"primary-balanced","max_tokens":16,"tools":[{"name":"Bash","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"the cloudflare ranges?"}]}"#;
    let resp = request(
        served.port,
        &format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        ),
    );
    assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");

    let seen = seen
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("upstream saw the request");
    let (_, body) = seen.split_once("\r\n\r\n").expect("headers and body");
    let got: serde_json::Value = serde_json::from_str(body).expect("upstream body is JSON");

    // The declaration is gone, and the client's own tool is untouched.
    let text = got.to_string();
    assert!(
        !text.contains("cloudflare_ips_20260913"),
        "the typed declaration must not be forwarded: {text:.400}"
    );
    assert!(
        got["tools"]
            .as_array()
            .is_some_and(|t| t.iter().any(|t| t["name"] == "Bash")),
        "the client's own tool survives: {text:.400}"
    );

    // The data rides on the caller's own turn. No exchange is fabricated, and
    // in particular no assistant turn: one invented here would have to carry a
    // thinking block for DeepSeek's thinking mode, and there is none to carry.
    let messages = got["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1, "no message is invented: {text:.400}");
    let last = messages.last().expect("the caller's turn");
    assert_eq!(last["role"], "user");
    let blocks = last["content"].as_array().expect("blocks");
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "the cloudflare ranges?");
    assert_eq!(blocks[1]["type"], "text");
    assert!(
        blocks[1]["text"].as_str().is_some_and(|t| t.contains("cloudflare_ips")),
        "the data is the aside: {text:.400}"
    );
    assert!(
        !text.contains("\"tool_use\""),
        "the model is never told it acted: {text:.400}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A non-Anthropic upstream is told who is calling.
///
/// The Anthropic hop has to keep the client's Claude Code identity, so that
/// one sends the client's User-Agent. Every other wire used to go out with no
/// User-Agent at all — the header builder returned before reaching it — which
/// is both a fingerprinting tell and a thing some providers reject. This
/// proves the header is actually WIRED onto the outgoing request, not merely
/// constructed.
#[test]
fn an_openai_upstream_receives_a_user_agent() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (upstream, seen) = mock_status(200, "{\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4}}");

    let dir = scratch("openai-ua");
    let creds = dir.join("creds.json");
    std::fs::write(
        &creds,
        r#"{"claudeAiOauth":{"accessToken":"oat-fixture","refreshToken":"r","expiresAt":9999999999999,"scopes":[]}}"#,
    )
    .expect("write creds");

    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-stub-provider").expect("write stub key");
    // Same shape as `stub_provider`, but speaking the OpenAI wire.
    let mut provider = stub_provider("oai", upstream, 0, &stub_key);
    provider.wire = Wire::Openai;
    let registry = Registry {
        price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
        providers: vec![provider],
    };

    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(registry),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, state);

    let payload = r#"{"model":"oai-balanced","max_tokens":1,"messages":[]}"#;
    let response = request(
        port,
        &format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        ),
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    let sent = seen
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("upstream request");
    let lower = sent.to_ascii_lowercase();
    assert!(
        lower.contains("user-agent: tab-atelier-proxy/"),
        "no User-Agent sent: {sent}"
    );
    // The provider's own key, and never the caller's.
    assert!(lower.contains("authorization: bearer sk-stub-provider"), "{sent}");
    assert!(!sent.contains(&key), "the caller's key must not travel: {sent}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `codex` speaks `OpenAI` Chat Completions, and its traffic reaches the same
/// providers through the same route.
///
/// The proxy converts the request to the internal Anthropic body (so routing,
/// shaping and the upstream provider need no second implementation) and the
/// answer back into a Chat Completion; the provider sees a normal
/// `/v1/messages` call.
#[test]
fn codex_chat_completions_reaches_the_provider_as_messages() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (upstream, seen) = mock_status(
        200,
        "{\"id\":\"msg_1\",\"model\":\"codex-balanced\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}],\"stop_reason\":\"end_turn\",\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}",
    );

    let dir = scratch("codex-chat");
    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-stub-provider").expect("write stub key");
    let registry = Registry {
        price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
        providers: vec![stub_provider("codex", upstream, 0, &stub_key)],
    };
    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(registry),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, state);

    let payload = r#"{"model":"codex-balanced","max_tokens":64,"messages":[{"role":"system","content":"be brief"},{"role":"user","content":"ping"}],"tools":[{"type":"function","function":{"name":"shell","parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}}}]}"#;
    let response = request(
        port,
        &format!(
            "POST /relay/anthropic/v1/chat/completions HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        ),
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("\"object\":\"chat.completion\""), "{response}");
    assert!(response.contains("\"content\":\"done\""), "{response}");

    let sent = seen
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("upstream request");
    assert!(sent.contains("POST /v1/messages"), "upstream saw: {sent}");
    assert!(
        sent.contains("\"system\""),
        "the OpenAI system turn became Anthropic system: {sent}"
    );
    assert!(
        sent.contains("\"input_schema\""),
        "the function tool was translated: {sent}"
    );
    assert!(
        sent.contains("sk-stub-provider"),
        "the provider's own key is used: {sent}"
    );
    assert!(!sent.contains(&key), "the caller's key must not travel: {sent}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Codex streams by default: the translated answer is an `OpenAI` SSE chunk
/// stream, not Anthropic events leaking through.
#[test]
fn codex_streamed_chat_completions_are_translated() {
    let _serial = EGRESS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let upstream = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n");
            let _ = sock.write_all(concat!(
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"codex-balanced\"}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hel\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ).as_bytes());
            let _ = sock.flush();
        }
    });

    let dir = scratch("codex-stream");
    let stub_key = dir.join("stub.key");
    std::fs::write(&stub_key, "sk-stub-provider").expect("write stub key");
    let registry = Registry {
        price_book: tab_atelier_proxy::prices::PriceBook::builtin(),
        providers: vec![stub_provider("codex", upstream, 0, &stub_key)],
    };
    let mut store = Store::load(dir.join("users.json")).expect("store");
    let a = store.add("Ada", "Lovelace", "ada@example.org").expect("add");
    let (_k, key) = store.add_key(&a.email, "laptop").expect("key");
    let state = Arc::new(State {
        store: Mutex::new(store),
        usage: Mutex::new(usage::Store::load(dir.join("usage"))),
        sched: Mutex::new(qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(std::env::temp_dir())),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(registry),
        registry_path: dir.join("providers.json"),
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(tab_atelier_proxy::redact::Replacements::default())),
        replacements_path: std::env::temp_dir().join("ta-proxy-replacements-test.json"),
        admin_token: "tap_admin".to_owned(),
        web_root: None,
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let port = boot(&rt, state);

    let payload = r#"{"model":"codex-balanced","stream":true,"messages":[{"role":"user","content":"ping"}]}"#;
    let response = request(
        port,
        &format!(
            "POST /relay/anthropic/v1/chat/completions HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        ),
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("\"object\":\"chat.completion.chunk\""), "{response}");
    assert!(response.contains("\"content\":\"hel\""), "{response}");
    assert!(response.contains("\"content\":\"lo\""), "{response}");
    assert!(response.contains("data: [DONE]"), "{response}");
    assert!(
        !response.contains("message_start"),
        "Anthropic events must not leak: {response}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
