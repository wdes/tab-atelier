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
fn reports_what_each_response_cost() {
    // pi knows the tokens, not the price: what a response costs depends on the
    // backend the gateway routed to. The rates therefore come from the price
    // list the gateway publishes, not from pi's own table.
    assert!(EXTENSION.contains("\"/v1/models\"") || EXTENSION.contains("/v1/models"));
    assert!(EXTENSION.contains("message_end"));
    // Every message fires message_end (user, tool-result, custom), so the role
    // guard is what keeps the figure per-response.
    assert!(EXTENSION.contains("role !== \"assistant\""));
    // Currencies differ per price line and must not be summed together.
    assert!(EXTENSION.contains("sessionCost"));
}

#[test]
fn the_window_is_sized_for_the_gateway_not_for_128k() {
    // The deepseek names carry OpenAI-era limits. Declaring 128k made pi
    // compact a healthy session at ~112k and then cut the summary short at an
    // 8k output cap ("generation hit the token cap and the summary is
    // incomplete"). The window and the cap are both the gateway's to fill.
    assert!(EXTENSION.contains("contextWindow: 1_000_000"));
    assert!(EXTENSION.contains("maxTokens: 64_000"));
    assert!(!EXTENSION.contains("contextWindow: 128_000"));
}

#[test]
fn a_response_is_priced_at_its_own_model_rate() {
    // The gateway publishes one entry per model, each already resolved to the
    // rate in force now. Summing every entry quoted the whole catalogue for a
    // single request: 1035 input tokens billed at 0.0233 USD when the model's
    // own rate made it 0.00004. Cached tokens were never the problem - pi keeps
    // `input` and `cacheRead` apart - the rate lookup was.
    assert!(EXTENSION.contains("function entryFor"));
    assert!(EXTENSION.contains("responseCost(usage, event.message.model)"));
    assert!(
        EXTENSION.contains("entryFor(model)"),
        "the rate must be looked up for the served model"
    );
    assert!(
        EXTENSION.contains("entries.length === 1 ? entries[0] : undefined"),
        "never price against the whole list"
    );
}

#[test]
fn money_is_formatted_per_currency() {
    // A symbol only where it is unambiguous; anything else shows its code, so a
    // sterling figure reads "0.0035 GBP" rather than borrowing a glyph.
    //
    // The euro sign is written as a `\u20ac` escape in the source, because the
    // push check refuses non-ASCII in an added line. Asserting the escape keeps
    // this test in step with the file; the escaping is what a reader sees, and
    // the rendered output is the same either way.
    assert!(EXTENSION.contains("USD: \"$\""));
    assert!(
        EXTENSION.contains("EUR: \"\\u20ac\""),
        "the euro symbol must be written as an ASCII escape"
    );
    assert!(
        EXTENSION.contains("${value} ${currency}"),
        "a currency without a symbol must fall back to its code"
    );
}

#[test]
fn the_extension_source_is_ascii() {
    // Not style: the repository's push check refuses non-ASCII in added lines,
    // so a literal glyph here breaks the push rather than the code. Keeping the
    // file ASCII is what makes that check a no-op for this asset.
    assert!(
        EXTENSION.is_ascii(),
        "assets/pi-extension.js carries a non-ASCII byte; write it as an escape"
    );
}

#[test]
fn the_prompt_line_carries_a_marker() {
    // pi renders user messages through its markdown pipeline and exposes that
    // as a hook; there is no setting for the composer's glyph.
    assert!(EXTENSION.contains("registerMarkdownTransformer"));
    assert!(EXTENSION.contains("PROMPT_PREFIX"));
    assert!(EXTENSION.contains("\"> \""));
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
fn deepseek_model_names_resolve_through_the_gateway() {
    // pi's built-in `deepseek` provider has its own catalog and asks DeepSeek
    // for a key, so `--model deepseek-flash` used to die with "No API key found
    // for deepseek" even though the tab holds a gateway token. Pointing that
    // provider at the same Anthropic-wire endpoint is what makes the native
    // names usable. The model id is only a label: the gateway decides what it
    // maps to, so no model is pinned here.
    assert!(
        EXTENSION.contains("registerProvider(\"deepseek\""),
        "the built-in deepseek provider must be redirected at the gateway"
    );
    assert!(EXTENSION.contains("\"deepseek-flash\""));
    assert!(EXTENSION.contains("api: \"anthropic-messages\""));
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
