// SPDX-License-Identifier: MPL-2.0

//! The replies that carry no fields of their own.
//!
//! The two every API needs — a refusal and an acknowledgement — are
//! `tab-atelier-api`'s, shared with the kiosk, and re-exported here so the
//! controllers keep naming one module. What is left in this file is the
//! proxy's own: a creation that returns the id it was assigned.
//!
//! They are structs rather than `json!` literals so the shape is one
//! definition that okapi can read, and so a route that returns one is not the
//! only place its field names are written down.

use serde::Serialize;
use tab_atelier_api::schemars;

pub(crate) use tab_atelier_api::resource::{OkResource, ProblemResource};

/// `{"id": "…"}`, for a creation that has nothing else worth returning.
///
/// The id is echoed rather than the object because the caller already has the
/// object — it just sent it. What it does not know is what the server named the
/// thing.
#[derive(Serialize, tab_atelier_api::schemars::JsonSchema)]
pub(crate) struct IdResource {
    pub id: String,
}

impl IdResource {
    /// The body for a creation.
    #[must_use]
    pub fn of(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_names_the_error_and_nothing_else() {
        // Compared as the exact bytes that go on the wire, not as a parsed
        // value: a `serde_json::Value` comparison ignores key order and would
        // pass for a body with the fields in a different order than the one
        // every client is written against.
        assert_eq!(
            serde_json::to_string(&ProblemResource::of("no such user")).expect("serializes"),
            r#"{"error":"no such user"}"#
        );
    }

    #[test]
    fn an_acknowledgement_says_ok() {
        assert_eq!(
            serde_json::to_string(&OkResource::yes()).expect("serializes"),
            r#"{"ok":true}"#
        );
    }
}
