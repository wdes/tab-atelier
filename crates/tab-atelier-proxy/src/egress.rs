// SPDX-License-Identifier: MPL-2.0

//! Wire headers and probes for provider egress.
//!
//! The proxy no longer holds a Claude subscription login: every upstream is a
//! configured provider with its own credential (see [`crate::provider`]), and
//! provider switching is the proxy's job. What remains here is the shape of an
//! Anthropic-wire request (so provider switching stays wire-correct) and the
//! connectivity probe an operator runs when adding a provider.

use std::time::Duration;

pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const CLAUDE_CODE_VERSION: &str = "2.1.266";
pub const ANTHROPIC_BETA: &str = "claude-code-20250219";

/// A version and a project URL, which is what an operator on the other side of
/// a log line or an abuse report needs in order to know who is calling.
///
/// Sent to every non-Anthropic upstream. On an Anthropic-wire hop the request has
/// to keep wearing the client's Claude Code identity, so this one is not used
/// there.
pub const USER_AGENT: &str = concat!(
    "tab-atelier-proxy/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/wdes/tab-atelier)"
);

/// The Claude Code identity User-Agent an Anthropic-wire upstream expects.
#[must_use]
pub fn user_agent() -> String {
    let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_else(|_| "cli".to_owned());
    let sdk = std::env::var("CLAUDE_AGENT_SDK_VERSION").map_or_else(|_| String::new(), |v| format!(", agent-sdk/{v}"));
    let app =
        std::env::var("CLAUDE_AGENT_SDK_CLIENT_APP").map_or_else(|_| String::new(), |v| format!(", client-app/{v}"));
    format!("claude-cli/{CLAUDE_CODE_VERSION} (external, {entrypoint}{sdk}{app})")
}

/// Headers an Anthropic-wire client puts on every inference-path request.
///
/// Deliberately does NOT include `Authorization`/`x-api-key` (the caller knows
/// which credential it holds) or `anthropic-beta` (merged with the client's).
#[must_use]
pub fn api_headers(session_id: Option<&str>) -> Vec<(&'static str, String)> {
    let mut h = vec![
        ("User-Agent", user_agent()),
        ("x-app", "cli".to_owned()),
        ("anthropic-version", ANTHROPIC_VERSION.to_owned()),
    ];
    if let Some(id) = session_id {
        h.push(("X-Claude-Code-Session-Id", id.to_owned()));
    }
    h
}

/// Union the client's `anthropic-beta` with flags the hop needs, keeping the
/// client's order and deduplicating case-insensitively.
#[must_use]
pub fn merge_beta(client: Option<&str>, required: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for flag in client
        .unwrap_or("")
        .split(',')
        .chain(required.split(','))
        .map(str::trim)
        .filter(|f| !f.is_empty())
    {
        if !out.iter().any(|k| k.eq_ignore_ascii_case(flag)) {
            out.push(flag);
        }
    }
    out.join(",")
}

/// A ureq agent for egress calls.
#[must_use]
pub fn relay_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        // A connect timeout alone is not enough: a proxy or an overloaded
        // upstream can accept the TCP connection and then say nothing at all.
        // Bounds the HEADERS only; a streaming completion legitimately runs
        // for minutes.
        .timeout_recv_response(Some(Duration::from_mins(2)))
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// One timed probe of the upstream API.
#[derive(Debug, Clone)]
pub struct Probe {
    pub label: &'static str,
    pub status: Option<u16>,
    pub elapsed: Duration,
    pub note: String,
}

/// One probe of a configured provider, using that provider's own credential.
///
/// A provider that is configured, enabled, and silently unable to authenticate
/// is invisible until real work is routed to it — and by then a reroute has
/// already failed mid-turn.
#[must_use]
pub fn probe_provider(provider: &crate::provider::Provider, model: &str) -> Probe {
    let started = std::time::Instant::now();
    let secret = provider.auth.secret();
    let key = match secret {
        Ok(k) => k,
        Err(e) => {
            return Probe {
                label: "credential",
                status: None,
                elapsed: started.elapsed(),
                note: format!("FAILED: {e}"),
            };
        }
    };

    let base = provider.base_url.trim_end_matches('/');
    let body = serde_json::json!({
        "model": model,
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "ping"}],
    });
    let mut rb = relay_agent().post(&format!("{base}/v1/messages"));
    for (k, v) in api_headers(None) {
        rb = rb.header(k, &v);
    }
    // Started BEFORE the send: `send_json` performs the request, so a timer
    // taken after it measures the body read and reports a round trip as 0 ms.
    let started = std::time::Instant::now();
    let sent = rb
        .header("Content-Type", "application/json")
        // A provider key goes in x-api-key, the convention Anthropic's own
        // SDKs use and what every Anthropic-compatible endpoint expects.
        .header("x-api-key", &key)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("anthropic-beta", ANTHROPIC_BETA)
        .send_json(&body);

    match sent {
        Ok(mut r) => {
            let status = r.status().as_u16();
            let text = r.body_mut().read_to_string().unwrap_or_default();
            let note = if (200..300).contains(&status) {
                format!("{model} answered")
            } else {
                // The body is where the far end says WHY — a wrong key, a
                // model name it does not have, and a suspended account need
                // different responses from the operator.
                text.chars().take(160).collect::<String>()
            };
            Probe {
                label: "round trip",
                status: Some(status),
                elapsed: started.elapsed(),
                note,
            }
        }
        Err(e) => Probe {
            label: "round trip",
            status: None,
            elapsed: started.elapsed(),
            note: format!("FAILED: {e}"),
        },
    }
}
