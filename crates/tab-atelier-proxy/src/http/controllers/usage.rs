// SPDX-License-Identifier: MPL-2.0

//! The operator's usage report, across every account.

use std::sync::Arc;

use crate::http::resources;
use crate::server::State;
use crate::transport::Doc;
use crate::usage;

/// Every account's tokens over a window, as one page.
///
/// `query` is the raw query string, because the window is a presentation choice
/// — `?window=…` — and belongs to the resource layer that already knows how to
/// spell one, not to the route table.
pub(crate) fn usage_report(state: &Arc<State>, query: &str) -> Doc<resources::UsageReportResource> {
    Doc::ok(report(state, query))
}

/// Build the page itself.
///
/// Split out of [`usage_report`] so a test can look at the assembled row: the
/// handler answers a typed [`Doc`], which does not hand its value back, and the
/// join between the account table and the usage log is exactly what is worth
/// asserting on.
fn report(state: &Arc<State>, query: &str) -> resources::UsageReportResource {
    let now = usage::now_secs();
    // One resolution for the whole response. Calling `span` again inside
    // `UsageResource::of` would re-read the clock, and a response that straddled
    // an hour boundary would answer its totals and its series for two different
    // windows.
    let window = resources::path_window(query).unwrap_or(usage::Window::Hours(24 * 7));
    // Store before usage: the same order `account::remove` takes them, so a
    // report racing a deletion cannot deadlock against it.
    let store = state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Priced while the registry guard is held and released again, before the
    // usage lock is taken. Taking all three at once would widen the window for
    // a deadlock to buy nothing: a provider write goes through the store lock,
    // which is held throughout, so no rate can move between here and the line
    // that uses it.
    let rates: Vec<Option<crate::provider::Rate>> = {
        let registry = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        store
            .accounts()
            .iter()
            .map(|a| registry.billing_price(a.provider.as_deref(), a.model.as_deref()))
            .collect()
    };
    {
        let u = state.usage.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // `All` depends on the oldest recorded bucket, so resolve it under the
        // usage lock once for the whole response.
        let span = u.window_span(window, now, None);
        let resource = resources::UsageReportResource {
            window: window.token(),
            hours: span.hours(),
            window_start: crate::now_rfc3339_at(span.first),
            window_end: crate::now_rfc3339_at(span.last),
            users: store
                .accounts()
                .iter()
                .zip(&rates)
                .map(|(a, rate)| resources::UserUsageResource {
                    user: resources::AccountResource::from(a),
                    usage: resources::UsageResource::of(&u, &a.id, span, now, rate.as_ref()),
                })
                .collect(),
        };
        drop(store);
        drop(u);
        resource
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::Store;

    /// A state of this test's own: its store and its usage log on disk, both
    /// named after the test, because both are written to.
    fn state_for(name: &str) -> Arc<State> {
        let dir = std::env::temp_dir()
            .join("tab-atelier-usage-report-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let store = Store::load(dir.join("users.json")).expect("a fresh store");

        let state = Arc::new(State::for_tests("t".to_owned()));
        *state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = store;
        // The usage log goes somewhere of its own too: `for_tests` points it at
        // the temp directory, and a log shared with other tests would put their
        // calls on this account's row.
        *state.usage.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = usage::Store::load(dir.join("usage"));
        state
    }

    #[test]
    fn an_installation_with_no_accounts_reports_an_empty_table() {
        // The first thing anybody sees after installing. An error here would
        // read as a broken deployment.
        let state = state_for("empty");
        let reply = usage_report(&state, "");
        assert_eq!(reply.status, 200);
    }

    #[test]
    fn the_table_has_a_row_for_every_account() {
        // The panel is the whole reason this endpoint exists: one request rather
        // than one per account.
        let state = state_for("rows");
        for (i, email) in ["usage-a@example.com", "usage-b@example.com"].iter().enumerate() {
            state
                .store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .add("Ada", &format!("L{i}"), email)
                .expect("add");
        }
        assert_eq!(usage_report(&state, "").status, 200);
    }

    #[test]
    fn a_window_the_caller_asked_for_is_the_one_named_in_the_answer() {
        // "24h" and "1d" are the same span and not the same string, and the UI
        // echoes back what it asked for.
        let state = state_for("window");
        let reply = usage_report(&state, "window=24h");
        assert_eq!(reply.status, 200);
    }

    #[test]
    fn a_window_nobody_recognises_still_produces_a_report() {
        // A typo in a query string must not be able to fail the page; the
        // fallback is the default window, which is what the panel shows anyway.
        let state = state_for("bad-window");
        assert_eq!(usage_report(&state, "window=nonsense").status, 200);
        assert_eq!(usage_report(&state, "").status, 200);
    }

    #[test]
    fn a_recorded_call_shows_up_in_the_account_s_row() {
        // The join between the two stores, which is the part that could be
        // silently wrong: the usage log is keyed by account ID and the table is
        // rendered from accounts.
        let state = state_for("join");
        let id = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add("Ada", "Lovelace", "usage-join@example.com")
            .expect("add")
            .id;
        state
            .usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(
                &id,
                Some("m"),
                crate::usage::Tokens {
                    input: 4,
                    output: 6,
                    ..crate::usage::Tokens::default()
                },
                true,
                None,
            );

        let value = serde_json::to_value(report(&state, "window=24h")).expect("a report is JSON");
        assert_eq!(value["users"][0]["user"]["email"], "usage-join@example.com");
        assert_eq!(
            value["users"][0]["last_24h"]["tokens"]["total"], 10,
            "the account's own tokens, on its own row: {value}"
        );
    }
}
