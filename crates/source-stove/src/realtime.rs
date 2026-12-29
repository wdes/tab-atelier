// SPDX-License-Identifier: MPL-2.0

//! Authenticated live-update fanout for browser WebSocket connections.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use serde::Serialize;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

/// One message sent from the server to a signed-in browser over `/api/ws`.
#[derive(Debug, Clone, Serialize)]
#[allow(clippy::large_enum_variant)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RealtimeMessage {
    /// Sent once after a successful WebSocket authentication.
    Connected {
        /// Current Unix timestamp in seconds.
        at: u64,
    },
    /// Application-level heartbeat shown in the browser WebSocket console.
    Ping {
        /// Current Unix timestamp in seconds.
        at: u64,
    },
    /// Watched workflow runs/pipelines changed state.
    ActionsUpdate {
        /// Current Unix timestamp in seconds.
        at: u64,
        /// Internal repository identifier.
        repository_id: String,
        /// Updated workflow runs.
        runs: Vec<crate::providers::ActionRun>,
        /// Jobs for the updated runs, keyed by run id.
        jobs: std::collections::BTreeMap<String, Vec<crate::providers::ActionJob>>,
    },
    /// A provider notification email produced a repository update.
    EmailEvent {
        /// Unique event identifier.
        id: String,
        /// Current Unix timestamp in seconds.
        at: u64,
        /// Internal repository identifier.
        repository_id: String,
        /// Repository path such as `owner/name`.
        repository_path: String,
        /// Repository display name.
        repository_name: String,
        /// Provider slug (`github`, `gitea`, `gitlab`).
        provider: String,
        /// Provider instance host that produced the email.
        instance: String,
        /// `issue`, `pull_request` or `repository`.
        event_kind: String,
        /// Issue or pull/merge request number when the provider supplied one.
        number: Option<u64>,
        /// Provider-specific event type header when present.
        event_type: Option<String>,
    },
}

impl RealtimeMessage {
    /// Serialize the message to the JSON text sent on the wire.
    #[must_use]
    pub fn json_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"type\":\"error\"}".to_owned())
    }
}

struct Subscriber {
    id: u64,
    sender: UnboundedSender<String>,
}

/// Per-user WebSocket subscriber registry shared by the HTTP and IMAP layers.
#[derive(Default)]
pub struct RealtimeHub {
    next_id: AtomicU64,
    subscribers: Mutex<HashMap<String, Vec<Subscriber>>>,
}

impl RealtimeHub {
    fn lock_subscribers(&self) -> MutexGuard<'_, HashMap<String, Vec<Subscriber>>> {
        self.subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Register a new WebSocket listener for `username`.
    #[must_use]
    pub fn subscribe(&self, username: &str) -> (u64, UnboundedReceiver<String>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.lock_subscribers()
            .entry(username.to_owned())
            .or_default()
            .push(Subscriber { id, sender });
        (id, receiver)
    }

    /// Remove a listener when its WebSocket closes.
    pub fn unsubscribe(&self, username: &str, id: u64) {
        let mut subscribers = self.lock_subscribers();
        let remove_user = subscribers.get_mut(username).is_some_and(|list| {
            list.retain(|subscriber| subscriber.id != id);
            list.is_empty()
        });
        if remove_user {
            subscribers.remove(username);
        }
    }

    /// Send a live message to every open socket for `username`.
    pub fn publish(&self, username: &str, message: &RealtimeMessage) {
        let text = message.json_text();
        let mut subscribers = self.lock_subscribers();
        let remove_user = subscribers.get_mut(username).is_some_and(|list| {
            list.retain(|subscriber| subscriber.sender.send(text.clone()).is_ok());
            list.is_empty()
        });
        if remove_user {
            subscribers.remove(username);
        }
    }
}
