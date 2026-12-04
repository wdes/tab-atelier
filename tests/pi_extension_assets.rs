// SPDX-License-Identifier: MPL-2.0

// Integration test crate — `.unwrap()` is idiomatic here (the crate-wide deny
// in Cargo.toml also covers `tests/`, which never sets `cfg(test)`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Shape tests for `assets/pi-extension.js` — the bridge we ship at
//! `/usr/share/tab-atelier/pi-extension.js` and hand to pi with `--extension`
//! from `tab-atelier pi`.
//!
//! The file is JavaScript, so nothing here executes it; the guard is that the
//! pieces tab-atelier depends on are still spelled the way it expects. A pi
//! upgrade that renames an event silently costs the LED and the resume, which
//! is exactly the kind of drift a text assertion catches cheaply.

const EXTENSION: &str = include_str!("../assets/pi-extension.js");

#[test]
fn exports_a_default_handler() {
    assert!(
        EXTENSION.contains("export default function"),
        "pi loads the file as a module with a default export"
    );
}

#[test]
fn every_hooked_event_is_subscribed() {
    // The pi events the status mapping stands on. `agent_settled` is the one
    // that matters most: without it a tab never goes back to "waiting".
    for event in [
        "session_start",
        "session_shutdown",
        "before_agent_start",
        "input",
        "tool_execution_start",
        "tool_execution_end",
        "agent_settled",
        "ui_prompt_start",
        "ui_prompt_end",
    ] {
        assert!(
            EXTENSION.contains(&format!("pi.on(\"{event}\"")),
            "pi.on(\"{event}\") is missing — that status edge is dead"
        );
    }
}

#[test]
fn uses_esm_imports_not_require() {
    // pi loads the file as an ES module, where `require` is undefined. The
    // trace is written inside a `try`, so a `require` here would be swallowed
    // and the log would silently never appear - the exact failure mode the
    // trace exists to diagnose.
    assert!(
        EXTENSION.contains("from \"node:fs\""),
        "the debug trace needs static node: imports"
    );
    assert!(
        !EXTENSION.contains("require("),
        "`require` is not defined in an ES module; use a static import"
    );
}

#[test]
fn reports_over_the_cli_channel() {
    // Same channel Claude's hooks use, so the server side needs no new verb.
    for arg in [
        "\"set-status\"",
        "\"set-context\"",
        "\"--kind\"",
        "\"pi\"",
        "\"--session\"",
    ] {
        assert!(EXTENSION.contains(arg), "missing {arg} in the status call");
    }
    assert!(
        EXTENSION.contains("__clear__"),
        "a finished pi must clear its label, like a finished claude"
    );
}

#[test]
fn reads_the_binary_this_daemon_runs() {
    // The two editions install different names, so guessing `tab-atelier`
    // alone breaks every pi tab on a headless box.
    assert!(EXTENSION.contains("TAB_ATELIER_BIN"));
    assert!(EXTENSION.contains("tab-atelier-headless"));
}

#[test]
fn routes_the_anthropic_provider_at_the_gateway() {
    // Both relay mode and tab-atelier-proxy work through this one variable;
    // claude honours it natively, pi only through here.
    assert!(EXTENSION.contains("ANTHROPIC_BASE_URL"));
    assert!(EXTENSION.contains("registerProvider(\"anthropic\""));
    // Pinning the key keeps a stored pi login from racing the relay token.
    assert!(EXTENSION.contains("ANTHROPIC_API_KEY"));
}

#[test]
fn stays_inert_outside_a_tab() {
    // The gateway half is allowed to run anywhere (a user may export the
    // variable), but status reporting must not fire from a plain shell.
    // Whatever the block looks like, the gate must exist and must come before
    // any pi.on("...") status subscription.
    let gate = EXTENSION
        .find("if (!IN_TAB)")
        .expect("status hooks must be gated on being inside a tab");
    let first_hook = EXTENSION.find("pi.on(").expect("the extension subscribes to events");
    assert!(
        gate < first_hook,
        "the IN_TAB gate must run before any hook is subscribed"
    );
}
