// SPDX-License-Identifier: MPL-2.0

//! Central outbound HTTP audit log.
//!
//! Every provider HTTP request is recorded with its route, provider, actor
//! (end user with user id, or automation), status and timestamp. The log is
//! persisted to `audit.json` and capped so it cannot grow without bound.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::util::write_private_atomic;

const MAX_STORED_ENTRIES: usize = 1_000;

/// Who initiated an outbound HTTP request.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AuditActorKind {
    User,
    Automation,
}

/// Actor attached to an audit entry. End-user actions store the user id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct AuditActor {
    pub kind: AuditActorKind,
    #[serde(default)]
    pub user_id: Option<String>,
}

impl AuditActor {
    #[must_use]
    pub fn user(user_id: &str) -> Self {
        Self {
            kind: AuditActorKind::User,
            user_id: Some(user_id.to_owned()),
        }
    }

    #[must_use]
    pub const fn automation() -> Self {
        Self {
            kind: AuditActorKind::Automation,
            user_id: None,
        }
    }
}

/// One logged outbound provider HTTP request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct AuditEntry {
    pub id: String,
    pub provider: String,
    /// Human-readable method and path, e.g. `GET /repos/acme/widget/issues`.
    pub route: String,
    pub actor: AuditActor,
    #[serde(default)]
    pub status: Option<u16>,
    /// `ok` or `error`.
    pub outcome: String,
    #[serde(default)]
    pub error: Option<String>,
    /// Unix timestamp (seconds) when the request was sent.
    pub last_action_at: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct AuditFile {
    #[serde(default)]
    entries: Vec<AuditEntry>,
}

/// Thread-safe audit log with optional JSON persistence.
#[derive(Clone)]
pub struct AuditLog {
    path: Option<PathBuf>,
    entries: Arc<Mutex<Vec<AuditEntry>>>,
}

impl AuditLog {
    /// Load the audit log from `path`, treating a missing file as empty.
    ///
    /// # Errors
    ///
    /// Returns an error when the file exists but cannot be read or parsed.
    pub fn load(path: &PathBuf) -> Result<Self, String> {
        let entries = match fs::read_to_string(path) {
            Ok(contents) => {
                let parsed: AuditFile =
                    serde_json::from_str(&contents).map_err(|error| format!("parse {}: {error}", path.display()))?;
                parsed.entries
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        Ok(Self {
            path: Some(path.clone()),
            entries: Arc::new(Mutex::new(entries)),
        })
    }

    /// Build an in-memory audit log (used by tests and provider unit tests).
    #[must_use]
    pub fn memory() -> Self {
        Self {
            path: None,
            entries: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<AuditEntry>> {
        self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record one entry, trimming the log to its storage cap.
    #[allow(clippy::significant_drop_tightening)]
    pub fn record(&self, entry: AuditEntry) {
        let mut entries = self.lock();
        entries.push(entry);
        if entries.len() > MAX_STORED_ENTRIES {
            let excess = entries.len() - MAX_STORED_ENTRIES;
            entries.drain(0..excess);
        }
        let Some(path) = &self.path else {
            return;
        };
        let rendered = match serde_json::to_string_pretty(&AuditFile {
            entries: entries.clone(),
        }) {
            Ok(rendered) => rendered,
            Err(error) => {
                log::warn!("source-stove: serialize audit log: {error}");
                return;
            }
        };
        if let Err(error) = write_private_atomic(path, rendered.as_bytes()) {
            log::warn!("source-stove: save audit log: {error}");
        }
    }

    /// Return the newest `limit` entries sorted by last action timestamp.
    #[must_use]
    pub fn recent(&self, limit: usize) -> Vec<AuditEntry> {
        let mut entries = self.lock().clone();
        entries.sort_by(|left, right| {
            right
                .last_action_at
                .cmp(&left.last_action_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        entries.truncate(limit);
        entries
    }
}
