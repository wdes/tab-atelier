// SPDX-License-Identifier: MPL-2.0

//! What `--dry-run` reports about the request a real call would send.
//!
//! Only the sizing and its rendering live here: the body itself is built by
//! the same code the live calls use ([`crate::agent`]), so the numbers cannot
//! drift from the bytes that would go on the wire. Every size is measured on
//! the serialised request, not estimated from the text.

use std::fmt::Write as _;

use serde_json::Value;

use crate::cache::PruneReport;

/// Sizes and counts of one built request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestSummary {
    /// UTF-8 bytes of the system prompt text.
    pub system_bytes: usize,
    /// Number of system blocks in the `system` array.
    pub system_blocks: usize,
    /// Tool definitions offered to the model.
    pub tools: usize,
    /// Serialised bytes of the tool definitions.
    pub tools_bytes: usize,
    /// Messages in the body, after shaping and the environment turn.
    pub messages: usize,
    /// What the anti-400 pass removed or filled in.
    pub pruned: PruneReport,
    /// Exact serialised body size in bytes — the payload, not an estimate.
    pub body_bytes: usize,
}

impl RequestSummary {
    /// Read the sizes off the body that is about to be serialised.
    ///
    /// `body_bytes` is the length of the serialised payload, measured by the
    /// caller on the bytes it sends; re-serialising here could only disagree.
    #[must_use]
    pub fn from_body(body: &Value, body_bytes: usize, pruned: PruneReport) -> Self {
        let (system_bytes, system_blocks) = match body.get("system") {
            Some(Value::Array(blocks)) => (
                blocks
                    .iter()
                    .map(|block| block.get("text").and_then(Value::as_str).map_or(0, str::len))
                    .sum(),
                blocks.len(),
            ),
            _ => (0, 0),
        };
        let tools = body
            .get("tools")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let tools_bytes = serde_json::to_vec(tools).map_or(0, |bytes| bytes.len());
        let messages = body.get("messages").and_then(Value::as_array).map_or(0, Vec::len);
        Self {
            system_bytes,
            system_blocks,
            tools: tools.len(),
            tools_bytes,
            messages,
            pruned,
            body_bytes,
        }
    }

    /// The readable summary `--dry-run` prints, one fact per line.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push("dry run: relay wire, nothing sent".to_owned());
        lines.push(format!(
            "system: {} bytes in {} blocks",
            self.system_bytes, self.system_blocks
        ));
        lines.push(format!("tools: {} tools, {} bytes", self.tools, self.tools_bytes));
        let mut messages = format!("messages: {}", self.messages);
        if let Some(removed) = self.pruned.describe_removed() {
            let _ = write!(messages, ", {} removed ({removed})", self.pruned.removed());
        }
        if let Some(filled) = self.pruned.describe_filled() {
            let _ = write!(messages, ", {filled}");
        }
        lines.push(messages);
        lines.push(format!("body: {} bytes", self.body_bytes));
        lines.push("dry run: nothing sent".to_owned());
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_reports_system_blocks() {
        let relay = serde_json::json!({
            "system": [{"type": "text", "text": "abc"}, {"type": "text", "text": "de"}],
            "tools": [{"name": "bash"}],
            "messages": [{"role": "user", "content": "hi"}],
        });
        let summary = RequestSummary::from_body(&relay, 99, PruneReport::default());
        let lines = summary.lines();
        assert_eq!(lines[1], "system: 5 bytes in 2 blocks");
        assert!(lines.iter().all(|line| line.is_ascii()), "{lines:?}");
        assert!(lines.last().unwrap().contains("dry run"));
    }

    #[test]
    fn the_message_line_names_what_the_anti_400_pass_removed() {
        let pruned = PruneReport {
            thinking_turns: 2,
            filled_tool_results: 1,
            ..PruneReport::default()
        };
        let body = serde_json::json!({"system": [], "tools": [], "messages": []});
        let summary = RequestSummary::from_body(&body, 10, pruned);
        let line = &summary.lines()[3];
        assert_eq!(
            line,
            "messages: 0, 2 removed (2 thinking-only turns), 1 empty tool result filled with (no output)"
        );
    }
}
