// SPDX-License-Identifier: MPL-2.0

//! Email event model and a route table that can later filter by event type.
//!
//! The IMAP worker turns each recognised mail header into an [`EmailEvent`] and
//! asks the [`EventRouter`] which actions apply. Today the only action is
//! refreshing repository counts; a future filter can inspect `event_type` or
//! individual headers to route issue/pull-request/comment events differently.

use crate::providers::{EmailEventKind, EmailHeaders, EmailSignal};

/// A repository event extracted from one new email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailEvent {
    pub account_id: String,
    pub folder: String,
    pub uid: u32,
    pub provider: String,
    pub repo_path: String,
    pub instance: String,
    pub event_type: Option<String>,
    pub kind: Option<EmailEventKind>,
    pub number: Option<u64>,
    pub headers: EmailHeaders,
}

impl EmailEvent {
    /// Build an event from an account/folder/UID and a provider match.
    #[must_use]
    pub fn new(account_id: &str, folder: &str, uid: u32, signal: EmailSignal, headers: EmailHeaders) -> Self {
        Self {
            account_id: account_id.to_owned(),
            folder: folder.to_owned(),
            uid,
            provider: signal.provider,
            repo_path: signal.repo_path,
            instance: signal.instance,
            event_type: signal.event_type,
            kind: signal.kind,
            number: signal.number,
            headers,
        }
    }

    /// Stable event kind used by live updates and the UI.
    #[must_use]
    pub fn kind_label(&self) -> &'static str {
        if let Some(kind) = self.kind {
            return kind.as_str();
        }
        let label = self.event_type.as_deref().unwrap_or_default().to_ascii_lowercase();
        if label.contains("pull") || label.contains("merge request") || label.contains("merge_request") {
            "pull_request"
        } else if label.contains("issue") {
            "issue"
        } else {
            "repository"
        }
    }
}

/// An action the background worker can run for a matching event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAction {
    /// Refresh issue and open-PR counts for the matching repository.
    RefreshCounts,
}

/// One route in the event router.
pub struct EventRoute {
    /// Stable name for diagnostics and future configuration.
    pub name: &'static str,
    /// Predicate deciding whether this route accepts an event.
    pub accepts: Box<dyn Fn(&EmailEvent) -> bool + Send + Sync>,
    /// Action dispatched when the predicate matches.
    pub action: EventAction,
}

impl std::fmt::Debug for EventRoute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EventRoute")
            .field("name", &self.name)
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

/// Ordered table of event routes. Additional filters can be inserted with
/// [`EventRouter::add_route`] without touching the mail or provider layers.
#[derive(Debug, Default)]
pub struct EventRouter {
    routes: Vec<EventRoute>,
}

impl EventRouter {
    /// Build the default routing table: every recognised repository email
    /// refreshes counts, regardless of concrete event type.
    #[must_use]
    pub fn default_routes() -> Self {
        let mut router = Self::default();
        router.add_route(EventRoute {
            name: "refresh-counts",
            accepts: Box::new(|_event| true),
            action: EventAction::RefreshCounts,
        });
        router
    }

    /// Append a route. Routes are evaluated in registration order.
    pub fn add_route(&mut self, route: EventRoute) {
        self.routes.push(route);
    }

    /// Return all actions whose route accepts `event`.
    #[must_use]
    pub fn actions_for(&self, event: &EmailEvent) -> Vec<EventAction> {
        self.routes
            .iter()
            .filter(|route| (route.accepts)(event))
            .map(|route| route.action)
            .collect()
    }
}
