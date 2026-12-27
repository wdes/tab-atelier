// SPDX-License-Identifier: MPL-2.0

//! Structured runtime events for a supervising caller.
//!
//! Headless callers need to know what the agent is doing while a long prompt
//! runs. This module serializes typed event data as one JSON line on stderr
//! when `CATBUS_EVENT_STREAM=1` is set, leaving stdout exclusively for the
//! answer. The `@@CATBUS_EVENT ` prefix lets a parent split these lines from
//! ordinary diagnostics without parsing log timestamps.

use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Spend for one currency in a cumulative cost snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct CostAmount {
    pub currency: String,
    pub amount: f64,
}

/// Structured event emitted while a prompt or tool turn runs.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    Request {
        label: String,
        attempt: u32,
    },
    Response {
        status: u16,
        content_type: String,
        attempt: u32,
    },
    SseMessageStart {
        model: String,
        input_tokens: u64,
    },
    SseBlockStart {
        block: String,
        tool: Option<String>,
    },
    SseDelta {
        block: String,
        text: String,
    },
    SseBlockStop,
    SseMessageDelta {
        stop_reason: String,
        output_tokens: u64,
    },
    SseMessageStop,
    Tool {
        label: String,
    },
    ToolResult {
        label: String,
        ok: bool,
        bytes: usize,
    },
    Retry {
        status: u16,
        wait_ms: u64,
        next_attempt: u32,
    },
    Cost {
        amounts: Vec<CostAmount>,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default)]
        cache_read_tokens: u64,
        #[serde(default)]
        cache_write_tokens: u64,
    },
    Answer {
        answer_chars: usize,
        reasoning_chars: usize,
        streamed_bytes: u64,
    },
    Error {
        message: String,
    },
}

/// Enable event streaming from the process environment.
pub fn enable_from_env() {
    let enabled = std::env::var("CATBUS_EVENT_STREAM")
        .ok()
        .is_some_and(|value| !value.is_empty() && value != "0");
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether structured event streaming is enabled.
#[must_use]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Serialize and emit one event line to stderr.
pub fn emit(event: &AgentEvent) {
    if !enabled() {
        return;
    }
    if let Ok(line) = serde_json::to_string(event) {
        eprintln!("@@CATBUS_EVENT {line}");
    }
}
