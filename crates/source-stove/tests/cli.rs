// SPDX-License-Identifier: MPL-2.0

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write as _;
use std::process::{Command, Stdio};

fn temp_state(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("source-stove-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn run(state: &std::path::Path, args: &[&str], stdin: Option<&str>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_source-stove"));
    command.arg("--state").arg(state).args(args);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin {
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    }
    child.wait_with_output().unwrap()
}

#[test]
fn cli_manages_user_accounts() {
    let state = temp_state("users");
    let output = run(
        &state,
        &["user", "add", "alice", "--password-stdin"],
        Some("password123\n"),
    );
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("created user alice"));

    let output = run(&state, &["user", "list"], None);
    assert!(output.status.success());
    let listing = String::from_utf8_lossy(&output.stdout);
    assert!(listing.contains("alice\tactive"), "{listing}");

    let output = run(&state, &["user", "disable", "alice"], None);
    assert!(output.status.success());
    let output = run(&state, &["user", "list"], None);
    assert!(String::from_utf8_lossy(&output.stdout).contains("alice\tdisabled"));

    let output = run(&state, &["user", "enable", "alice"], None);
    assert!(output.status.success());

    let output = run(
        &state,
        &["user", "passwd", "alice", "--password-stdin"],
        Some("newpassword\n"),
    );
    assert!(output.status.success());

    let users = source_stove::users::UserStore::load(&state.join("users.json")).unwrap();
    assert!(users.verify("alice", "newpassword").is_some());
    assert!(users.verify("alice", "password123").is_none());

    let output = run(&state, &["user", "remove", "alice"], None);
    assert!(output.status.success());
    let output = run(&state, &["user", "list"], None);
    assert!(String::from_utf8_lossy(&output.stdout).contains("no users"));

    let _ = std::fs::remove_dir_all(&state);
}
