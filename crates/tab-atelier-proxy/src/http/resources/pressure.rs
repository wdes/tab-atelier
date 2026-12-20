// SPDX-License-Identifier: MPL-2.0

//! Shared-quota pressure, for the dashboard.
//!
//! There is no shared subscription any more — every provider is billed on its
//! own key — so the plan section is always unavailable and the dashboard draws
//! no plan panel. The endpoint stays because the scheduler and provider
//! summary still have a reader.

use std::sync::Arc;

use serde::Serialize;
use tab_atelier_api::schemars;

use crate::routing;
use crate::server::State;

/// Upstream's own report about the shared plan, plus our scheduler's response.
#[derive(Serialize, tab_atelier_api::schemars::JsonSchema)]
pub(crate) struct PressureResource {
    pub plan: PlanResource,
    pub scheduler: crate::qos::SchedSnapshot,
    /// The point above which a provider stops being first choice. Routing
    /// prefers moving the work to another provider at this level; only when
    /// none is left does the class step down.
    pub strained_above: f64,
    pub providers: std::collections::BTreeMap<String, usize>,
}

/// There is no subscription plan to report on.
#[derive(Serialize, tab_atelier_api::schemars::JsonSchema)]
pub(crate) struct PlanResource {
    pub available: bool,
}

impl PressureResource {
    /// Read the current pressure out of the live state.
    ///
    /// One small scope per lock, none held across another and none held while
    /// the value is serialized: this is on the request path of the dashboard,
    /// and a lock held across a socket write is how a reader of the registry
    /// ends up waiting on someone's slow connection.
    #[must_use]
    pub(crate) fn of(state: &Arc<State>, now: u64) -> Self {
        let scheduler = {
            let sched = state.sched.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            sched.snapshot(now)
        };
        let providers = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .summary();
        Self {
            plan: PlanResource { available: false },
            scheduler,
            strained_above: routing::STRAINED_ABOVE,
            providers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Arc<State> {
        Arc::new(State::for_tests("t".to_owned()))
    }

    #[test]
    fn the_report_publishes_the_threshold_the_router_actually_uses() {
        // If these ever diverge the dashboard draws a line the proxy does not
        // follow, and the operator reads it as fact.
        let report = PressureResource::of(&state(), 1_700_000_000_000);
        assert!(
            (report.strained_above - routing::STRAINED_ABOVE).abs() < f64::EPSILON,
            "the report says {} and the router uses {}",
            report.strained_above,
            routing::STRAINED_ABOVE
        );
    }

    #[test]
    fn the_scheduler_section_is_present_even_with_no_traffic() {
        // The panel is drawn from this, so an absent section is a broken page
        // rather than a quiet one.
        let report = PressureResource::of(&state(), 1_700_000_000_000);
        assert_eq!(report.scheduler.admitted, 0);
        assert_eq!(report.scheduler.rejected, 0);
        assert!(report.scheduler.accounts.is_empty());
    }

    #[test]
    fn the_providers_section_is_keyed_by_provider_id() {
        // The UI looks providers up by id, so a positional list would silently
        // mislabel every row when one is added or removed.
        let report = PressureResource::of(&state(), 1_700_000_000_000);
        let json = serde_json::to_string(&report).expect("serialize");
        assert!(json.contains("\"providers\""), "{json}");
        assert!(json.contains("\"plan\""), "{json}");
        assert!(json.contains("\"scheduler\""), "{json}");
    }

    /// The dashboard keys the whole panel on this, so it must reach the wire
    /// under a name the UI reads.
    #[test]
    fn the_plan_says_there_is_no_subscription_to_report_on() {
        let report = PressureResource::of(&state(), 1_700_000_000_000);
        assert!(!report.plan.available);
        assert!(
            serde_json::to_string(&report)
                .expect("serialize")
                .contains("\"available\":false"),
            "the flag has to be on the wire for the panel to hide"
        );
    }
}
