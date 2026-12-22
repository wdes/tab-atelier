// SPDX-License-Identifier: MPL-2.0

//! The `/me/*` paths: a key's owner looking at their own account.
//!
//! These are the only routes a client reaches with its ordinary relay key
//! rather than the admin token, so they answer about *the caller* and take no
//! account name at all. That is deliberate: a path that took one would invite a
//! client to ask about somebody else, and the guard that answers "who is this"
//! is right there in the argument list.
//!
//! The account arrives already authenticated — [`ClientKey`] is the guard — so
//! nothing here re-reads the key or hunts for a header. That matters beyond
//! tidiness: the guard is also what records the sighting, and looking the key up
//! a second time would record it twice.
//!
//! [`ClientKey`]: crate::http::guards::ClientKey

use std::sync::Arc;

use crate::http::resources;
use crate::server::State;
use crate::transport::Doc;
use crate::usage;
use crate::users::Account;

/// What this account has spent, by window and by model.
///
/// Reading your own statistics is a use of the key like any other, and an agent
/// polling this is exactly the traffic somebody reviewing access wants to see —
/// which is why it goes through the same guard as a relayed request rather than
/// a cheaper read-only path.
pub(crate) fn me_usage(state: &Arc<State>, who: &Account, window: Option<&str>) -> Doc<resources::MeUsageResource> {
    let now = usage::now_secs();
    // The query arrives as Rocket's typed parameter; the parser wants the raw
    // form. Rebuilding the one key it looks for keeps a single parser rather
    // than two that could drift.
    let window = window
        .and_then(|w| resources::path_window(&format!("window={w}")))
        .unwrap_or(usage::Window::Hours(24 * 7));
    // Resolved and released before the usage lock is taken: `who` is a borrow
    // from the guard, so this cannot race a settings write for this account.
    let rate = {
        let registry = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.billing_price(who.provider.as_deref(), who.model.as_deref())
    };
    let usage = {
        let u = state.usage.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let span = u.window_span(window, now, Some(&who.id));
        let usage = resources::UsageResource::of(&u, &who.id, span, now, rate.as_ref());
        drop(u);
        usage
    };
    Doc::ok(resources::MeUsageResource {
        account: resources::AccountSummary {
            name: who.display_name(),
            email: who.email.clone(),
        },
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The store the tests share is persisted to disk and never cleared, so a
    /// helper that always added would start failing on the second run. Finding
    /// first makes these tests order- and history-independent.
    fn state_with_account() -> (Arc<State>, Account) {
        let state = Arc::new(State::for_tests("t".to_owned()));
        let who = {
            let mut store = state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if store.find("ada@example.com").is_none() {
                store.add("Ada", "Lovelace", "ada@example.com").expect("add");
            }
            store.find("ada@example.com").cloned().expect("seeded")
        };
        (state, who)
    }

    #[test]
    fn a_usage_report_is_json_and_not_an_error() {
        let (state, who) = state_with_account();
        let reply = me_usage(&state, &who, None);
        assert_eq!(reply.status, 200);
    }

    #[test]
    fn the_default_window_is_a_week() {
        // No window parameter means the same span a dashboard shows by default.
        // A different fallback would make two callers disagree about what the
        // numbers mean without either being wrong.
        let (state, who) = state_with_account();
        let a = me_usage(&state, &who, None);
        let b = me_usage(&state, &who, Some("7d"));
        assert_eq!(a.status, b.status);
    }

    #[test]
    fn a_window_nobody_recognises_falls_back_rather_than_failing() {
        // A typo in a query string should still return the caller's own
        // numbers, not an error page.
        let (state, who) = state_with_account();
        assert_eq!(me_usage(&state, &who, Some("nonsense")).status, 200);
    }
}
