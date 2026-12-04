// SPDX-License-Identifier: MPL-2.0

// Integration test crate — unwrap/expect are idiomatic here.
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! End-to-end tests of the OpenAI-compatible backend: spawn the real
//! `catbus-agent` binary in `--no-tui` mode, point `--openai-url` at a
//! mock chat-completions server on localhost, drive a prompt through
//! the UNIX socket, and assert on both the HTTP requests the agent
//! sent and the reply it returned.
//!
//! The mock server answers each connection with one canned response
//! and `Connection: close`, so reqwest opens a fresh connection per
//! API round and the responses pair up with rounds in order.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Round 1: the model asks to Read `hello.txt` (empty content string
/// alongside the call, the way Grok / Mistral-family models emit it).
const TOOL_CALL_ROUND: &str = r#"{
    "id": "cmpl-1",
    "model": "test-model",
    "choices": [{
        "index": 0,
        "message": {
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": { "name": "Read", "arguments": "{\"path\":\"hello.txt\"}" }
            }]
        },
        "finish_reason": "tool_calls"
    }],
    "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
}"#;

/// Round 2: the model answers with text and ends the turn.
const FINAL_ROUND: &str = r#"{
    "id": "cmpl-2",
    "model": "test-model",
    "choices": [{
        "index": 0,
        "message": { "role": "assistant", "content": "The file says: mock says hi" },
        "finish_reason": "stop"
    }],
    "usage": { "prompt_tokens": 20, "completion_tokens": 7 }
}"#;

/// Serve one canned `(status line, JSON body)` per connection, in
/// order. Each raw request (headers + body) is pushed through the
/// returned channel for the test to assert on.
fn spawn_mock_server(responses: Vec<(&'static str, &'static str)>) -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for (status_line, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            let raw = read_http_request(&mut stream);
            tx.send(raw).unwrap();
            let resp = format!(
                "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });
    (port, rx)
}

/// Read one HTTP/1.1 request (headers + `Content-Length` body).
fn read_http_request(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "connection closed mid-request");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let content_length: usize = String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .find_map(|l| {
            let (key, value) = l.split_once(':')?;
            if key.eq_ignore_ascii_case("content-length") {
                value.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "connection closed mid-body");
        buf.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8_lossy(&buf).to_string()
}

/// Stop the agent when the test ends, pass or fail. SIGTERM first —
/// the agent exits cleanly on it (socket.rs installs a handler), and
/// a clean exit is what lets a coverage-instrumented binary flush its
/// profile to disk. SIGKILL only if it hasn't exited within 5 s.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // kill(2), not kill(1): a slim image has `kill` only as a shell builtin, so
        // the external binary is missing and this would be a silent no-op.
        if let Some(pid) = rustix::process::Pid::from_raw(i32::try_from(self.0.id()).unwrap_or(0)) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        for _ in 0..100 {
            match self.0.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Base command for the agent binary with the test environment set up:
/// $HOME inside the tempdir (sessions + transcripts never touch the
/// real one), no proxies (the agent must talk to the mock directly),
/// no stray backend config from the environment, and coverage profiles
/// redirected to the target tmpdir (an instrumented child would
/// otherwise write ./default.profraw into the deleted tempdir).
fn agent_command(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_catbus-agent"));
    cmd.env("HOME", dir)
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env_remove("CATBUS_OPENAI_URL")
        .env_remove("CATBUS_OPENAI_TOKEN")
        .env_remove("CATBUS_OPENAI_MODEL")
        .env_remove("INFOMANIAK_PRODUCT_ID")
        .env_remove("INFOMANIAK_API_TOKEN")
        .env_remove("CATBUS_RELAY_URL")
        .env_remove("CATBUS_RELAY_TOKEN")
        .env_remove("CATBUS_PREFERENCES")
        .env_remove("XDG_CONFIG_HOME")
        // Reply formatting is steered by these; cleared so the suite does not
        // depend on the shell that launched it.
        .env_remove("CATBUS_ANSI")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env(
            "LLVM_PROFILE_FILE",
            format!("{}/catbus-e2e-%p.profraw", env!("CARGO_TARGET_TMPDIR")),
        );
    cmd
}

fn spawn_agent(dir: &Path, socket: &Path, port: u16) -> KillOnDrop {
    let child = agent_command(dir)
        .args([
            "--no-tui",
            "--new-session",
            "--cwd",
            dir.to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--openai-url",
            &format!("http://127.0.0.1:{port}/v1"),
            "--openai-token",
            "test-token",
            "--openai-model",
            "test-model",
        ])
        .spawn()
        .unwrap();
    KillOnDrop(child)
}

/// Poll until the agent's socket accepts, then complete the
/// `{"kind":"started"}` handshake.
fn connect_socket(path: &Path) -> (BufReader<UnixStream>, UnixStream) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let stream = loop {
        if let Ok(s) = UnixStream::connect(path) {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "agent socket never appeared at {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    stream.set_read_timeout(Some(Duration::from_mins(1))).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let started: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(started["kind"], "started");
    (reader, stream)
}

fn send_prompt(stream: &mut UnixStream, reader: &mut BufReader<UnixStream>, text: &str) -> serde_json::Value {
    let req = serde_json::json!({ "kind": "prompt", "text": text });
    stream.write_all(format!("{req}\n").as_bytes()).unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn body_of(raw_request: &str) -> serde_json::Value {
    let body = raw_request.split("\r\n\r\n").nth(1).unwrap();
    serde_json::from_str(body).unwrap()
}

#[test]
fn openai_backend_runs_a_tool_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "mock says hi\n").unwrap();
    let (port, rx) = spawn_mock_server(vec![
        ("HTTP/1.1 200 OK", TOOL_CALL_ROUND),
        ("HTTP/1.1 200 OK", FINAL_ROUND),
    ]);
    let socket = dir.path().join("agent.sock");
    let _agent = spawn_agent(dir.path(), &socket, port);

    let (mut reader, mut stream) = connect_socket(&socket);
    let reply = send_prompt(&mut stream, &mut reader, "read hello.txt please");
    assert_eq!(reply["kind"], "done", "unexpected reply: {reply}");
    assert_eq!(reply["text"], "The file says: mock says hi");

    // Round 1 on the wire: endpoint path, Bearer token, system-first
    // message list, converted tool specs.
    let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(first.starts_with("POST /v1/chat/completions "), "request line: {first}");
    assert!(
        first.to_lowercase().contains("authorization: bearer test-token"),
        "missing bearer token:\n{first}"
    );
    let req = body_of(&first);
    assert_eq!(req["model"], "test-model");
    // The output ceiling goes out under the name every service reads. This is the
    // end-to-end half of the fix in `openai.rs`: a model from the gpt-5/gpt-6 or
    // o-series generation fails the whole request with `400 Unsupported
    // parameter: 'max_tokens'`, so a body still carrying the legacy key would
    // make those models unreachable however correct the rest of the request is.
    assert_eq!(req["max_completion_tokens"], 8192);
    assert!(
        req.get("max_tokens").is_none(),
        "the legacy field must not be sent at all: {}",
        req["max_tokens"]
    );
    assert_eq!(req["messages"][0]["role"], "system");
    assert_eq!(req["messages"][1]["role"], "user");
    assert_eq!(req["messages"][1]["content"], "read hello.txt please");
    let tools = req["tools"].as_array().unwrap();
    assert!(
        tools.iter().any(|t| t["function"]["name"] == "Read"),
        "Read tool spec missing"
    );

    // Round 2 must feed the tool output back as a `tool` message tied
    // to the call id, preceded by the assistant tool-call turn.
    //
    // The state turn is appended after all of it, so the last message is the
    // env block rather than the tool result. That ordering is deliberate and
    // also what this wire requires: OpenAI is strict that a `tool` message
    // directly follows the assistant turn carrying its `tool_calls`, so the
    // state turn must not land between them.
    let second = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let req = body_of(&second);
    let messages = req["messages"].as_array().unwrap();
    let last = messages.len() - 1;

    let assistant = &messages[last - 2];
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
    let tool_msg = &messages[last - 1];
    assert_eq!(
        tool_msg["role"], "tool",
        "a tool result must immediately follow its call"
    );
    assert_eq!(tool_msg["tool_call_id"], "call_1");
    let state = &messages[last];
    assert_eq!(state["role"], "user");
    assert!(
        state["content"].as_str().unwrap_or_default().starts_with("<env "),
        "the state turn goes last, got: {}",
        state["content"]
    );
    assert!(
        tool_msg["content"].as_str().unwrap().contains("mock says hi"),
        "tool result should carry the file contents: {tool_msg}"
    );
}

/// A brief for the working directory reaches the model without anyone injecting
/// it: the agent finds it the way a Claude tab does, through the shared rule.
///
/// This is the end-to-end half of the brief wiring. The file is written into the
/// agent's own `HOME`, and named by no flag — so if the selection rule, the
/// parsing, or the system-block assembly regress, the model simply never sees it
/// and this fails.
#[test]
fn a_project_brief_for_the_working_directory_reaches_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let briefs = dir.path().join(".config/tab-atelier/briefs");
    std::fs::create_dir_all(&briefs).unwrap();
    std::fs::write(
        briefs.join("project.md"),
        format!(
            "---\nbaseDir: {}\n---\nRead the tree before you write in it.\n",
            dir.path().display()
        ),
    )
    .unwrap();

    let (port, rx) = spawn_mock_server(vec![("HTTP/1.1 200 OK", FINAL_ROUND)]);
    let socket = dir.path().join("agent.sock");
    let _agent = spawn_agent(dir.path(), &socket, port);

    let (mut reader, mut stream) = connect_socket(&socket);
    let reply = send_prompt(&mut stream, &mut reader, "hello");
    assert_eq!(reply["kind"], "done", "unexpected reply: {reply}");

    let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let req = body_of(&first);
    let system = req["messages"][0]["content"].as_str().unwrap_or_default();
    assert!(
        system.contains("Read the tree before you write in it."),
        "the brief must reach the model as a system block, got: {system}"
    );
    // Sent as its own statement about the project rather than merged into the
    // rendering rules, which describe the terminal and are not the project's.
    assert!(
        system.contains("<env") || system.len() > 100,
        "the rendering instructions should still be sent alongside it: {system}"
    );
    assert_eq!(req["messages"][0]["role"], "system");
}

/// The operator's identity reaches the model on this wire, and the Claude line
/// does not.
///
/// Both halves guard the same past defect: this path built its system string from
/// the brief and the rendering rules alone, dropping the identity entirely. An
/// operator's `identity.md` was read and resolved and never sent, so an agent on
/// any OpenAI-compatible endpoint answered "who are you" out of its own training
/// data. Asserted on the captured request, because a reply cannot show what was
/// sent — a model that invents an identity says so just as confidently as one
/// that was told.
#[test]
fn the_openai_wire_sends_the_operators_identity_and_not_the_claude_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".catbus")).unwrap();
    std::fs::write(
        dir.path().join(".catbus/identity.md"),
        "You are the Parrot. Never claim to be another vendor's model.\n",
    )
    .unwrap();

    let (port, rx) = spawn_mock_server(vec![("HTTP/1.1 200 OK", FINAL_ROUND)]);
    let socket = dir.path().join("agent.sock");
    let _agent = spawn_agent(dir.path(), &socket, port);

    let (mut reader, mut stream) = connect_socket(&socket);
    let reply = send_prompt(&mut stream, &mut reader, "who are you?");
    assert_eq!(reply["kind"], "done", "unexpected reply: {reply}");

    let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let req = body_of(&first);
    let system = req["messages"][0]["content"].as_str().unwrap_or_default();
    assert!(
        system.contains("Parrot"),
        "the operator's identity must reach the model: {system}"
    );
    // `--openai-model test-model` is not an Anthropic name, and this wire names
    // its model at startup rather than learning it from a relay's reply, so the
    // very first turn already knows the Claude line would be a lie.
    assert!(
        !system.contains("You are Claude Code"),
        "a non-Anthropic model must not be told it is Claude: {system}"
    );
}

#[test]
fn api_error_is_reported_over_the_socket() {
    let dir = tempfile::tempdir().unwrap();
    // Four responses, because a 500 is retryable and the agent now sends up to
    // four attempts before giving up. One response would leave the second
    // connection refused — a transport error rather than the status the test is
    // about — so the mock has to answer every attempt for the assertion below
    // to be testing error reporting rather than connection handling.
    let (port, _rx) = spawn_mock_server(vec![
        ("HTTP/1.1 500 Internal Server Error", r#"{"error":"mock exploded"}"#),
        ("HTTP/1.1 500 Internal Server Error", r#"{"error":"mock exploded"}"#),
        ("HTTP/1.1 500 Internal Server Error", r#"{"error":"mock exploded"}"#),
        ("HTTP/1.1 500 Internal Server Error", r#"{"error":"mock exploded"}"#),
    ]);
    let socket = dir.path().join("agent.sock");
    let _agent = spawn_agent(dir.path(), &socket, port);

    let (mut reader, mut stream) = connect_socket(&socket);

    // Flip to plan mode over the socket first, so the failing request is
    // also built with the plan gate in its environment turn. The reply text
    // changed from `plan-mode = true` when the two-state boolean became a
    // three-state gate; the message is presentation, and nothing parses it.
    stream.write_all(b"{\"kind\":\"set_plan_mode\",\"on\":true}\n").unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("gate = plan"), "unexpected reply: {line}");

    // Retries make this take a few seconds: the backoff is 1s, 2s and 4s
    // between four attempts. The socket read timeout is 30s, so it fits, but
    // the wait is real and this test is the slowest here because of it.
    let reply = send_prompt(&mut stream, &mut reader, "hello?");
    assert_eq!(reply["kind"], "error", "unexpected reply: {reply}");
    let message = reply["message"].as_str().unwrap();
    assert!(
        message.contains("500") && message.contains("mock exploded"),
        "error should surface status and body after the retries are exhausted: {message}"
    );
}

#[test]
fn print_socket_works_with_the_infomaniak_shortcut() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agent.sock");
    // --print-socket exits before any HTTP, so the Infomaniak backend
    // config is constructed but never contacted.
    let out = agent_command(dir.path())
        .args([
            "--new-session",
            "--cwd",
            dir.path().to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--infomaniak-product-id",
            "12345",
            "--infomaniak-token",
            "test-token",
            "--print-socket",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), socket.to_str().unwrap());
}

#[test]
fn the_relay_is_resolved_from_preferences_when_no_flags_are_given() {
    let dir = tempfile::tempdir().unwrap();
    let prefs = dir.path().join("preferences.json");
    std::fs::write(
        &prefs,
        r#"{
            "relay_endpoint_id": "relay-id",
            "remote_endpoints": [
                { "id": "other", "url": "https://ignored.example", "relay_token": "tap_ignored" },
                { "id": "relay-id", "url": "https://relay.example", "relay_token": "tap_chosen" }
            ]
        }"#,
    )
    .unwrap();
    let socket = dir.path().join("agent.sock");
    // --print-socket exits before any HTTP, so the relay is resolved but
    // never contacted.
    let out = agent_command(dir.path())
        .env("CATBUS_PREFERENCES", &prefs)
        .args([
            "--new-session",
            "--cwd",
            dir.path().to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--print-socket",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), socket.to_str().unwrap());
}

#[test]
fn a_local_claude_login_alone_is_not_enough() {
    // The regression this guards: catbus used to read the operator's own
    // ~/.claude OAuth credential and call Anthropic directly. The login
    // lives on the proxy now, so a machine with those credentials but no
    // relay configured must fail with the relay's own advice rather than
    // quietly going direct.
    let dir = tempfile::tempdir().unwrap();
    let claude_dir = dir.path().join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(
        claude_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"sk-test","refreshToken":"sk-r","expiresAt":9999999999999,"scopes":["user:inference"]}}"#,
    )
    .unwrap();
    let out = agent_command(dir.path())
        .args([
            "--new-session",
            "--cwd",
            dir.path().to_str().unwrap(),
            "--socket",
            dir.path().join("agent.sock").to_str().unwrap(),
            "--print-socket",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "credentials alone must not be enough");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no relay configured"), "stderr: {stderr}");
}
