// SPDX-License-Identifier: MPL-2.0

//! Shared HTTP and URL helpers for provider layers.
//!
//! All provider outbound HTTP goes through [`OutboundHttp`], which records an
//! audit entry for every request.

use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use url::Url;

use super::ProviderError;
use crate::audit::{AuditActor, AuditEntry, AuditLog};
use crate::util::now_unix;

pub struct HttpResponse {
    pub headers: ureq::http::HeaderMap,
    pub body: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    pub fn json<T: DeserializeOwned>(&self, context: &str) -> Result<T, ProviderError> {
        serde_json::from_str(&self.body).map_err(|error| ProviderError(format!("{context}: invalid JSON: {error}")))
    }
}

fn new_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent("source-stove")
        .build();
    ureq::Agent::new_with_config(config)
}

/// The single class used for provider outbound HTTP traffic.
#[derive(Clone)]
pub struct OutboundHttp {
    agent: ureq::Agent,
    provider: &'static str,
    audit: Arc<AuditLog>,
}

impl OutboundHttp {
    /// Build the shared HTTP client for one provider layer.
    #[must_use]
    pub fn new(provider: &'static str, audit: Arc<AuditLog>) -> Self {
        Self {
            agent: new_agent(),
            provider,
            audit,
        }
    }

    /// Perform a GET request and return its response.
    ///
    /// # Errors
    ///
    /// Returns a provider error for transport or non-2xx responses.
    pub fn get(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        actor: &AuditActor,
        context: &str,
    ) -> Result<HttpResponse, ProviderError> {
        self.request(url, headers, actor, context, &[])?.map_or_else(
            || Err(ProviderError(format!("{context}: unexpected empty response"))),
            Ok,
        )
    }

    /// Perform a GET request and treat listed statuses as absent responses.
    ///
    /// # Errors
    ///
    /// Returns a provider error for transport or unexpected error responses.
    pub fn get_optional(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        actor: &AuditActor,
        context: &str,
        optional_statuses: &[u16],
    ) -> Result<Option<HttpResponse>, ProviderError> {
        self.request(url, headers, actor, context, optional_statuses)
    }

    fn record(&self, actor: &AuditActor, route: String, status: Option<u16>, outcome: &str, error: Option<String>) {
        self.audit.record(AuditEntry {
            id: uuid::Uuid::new_v4().to_string(),
            provider: self.provider.to_owned(),
            route,
            actor: actor.clone(),
            status,
            outcome: outcome.to_owned(),
            error,
            last_action_at: now_unix(),
        });
    }

    fn request(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        actor: &AuditActor,
        context: &str,
        optional_statuses: &[u16],
    ) -> Result<Option<HttpResponse>, ProviderError> {
        let route = format!("GET {}", url.path());
        let mut builder = ureq::http::Request::builder().method("GET").uri(url.as_str());
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = match builder.body(()) {
            Ok(request) => request,
            Err(error) => {
                let message = format!("{context}: build request: {error}");
                self.record(actor, route, None, "error", Some(message.clone()));
                return Err(ProviderError(message));
            }
        };
        let mut response = match self.agent.run(request) {
            Ok(response) => response,
            Err(error) => {
                let message = format!("{context}: request failed: {error}");
                self.record(actor, route, None, "error", Some(message.clone()));
                return Err(ProviderError(message));
            }
        };
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = match response
            .body_mut()
            .with_config()
            .limit(8 * 1024 * 1024)
            .read_to_string()
        {
            Ok(body) => body,
            Err(error) => {
                let message = format!("{context}: read response: {error}");
                self.record(actor, route, Some(status), "error", Some(message.clone()));
                return Err(ProviderError(message));
            }
        };
        if optional_statuses.contains(&status) {
            self.record(actor, route, Some(status), "ok", None);
            return Ok(None);
        }
        if status >= 400 {
            let message = format!("{context}: upstream returned HTTP {status}");
            self.record(actor, route, Some(status), "error", Some(message.clone()));
            return Err(ProviderError(message));
        }
        self.record(actor, route, Some(status), "ok", None);
        Ok(Some(HttpResponse { headers, body }))
    }
}

pub fn parse_base(base_url: &str, context: &str) -> Result<Url, ProviderError> {
    super::validate_base_url(base_url).map_err(|error| ProviderError(format!("{context}: {error}")))
}

pub fn with_segments(base: &Url, segments: &[&str]) -> Result<Url, ProviderError> {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    let mut path = url
        .path_segments_mut()
        .map_err(|()| ProviderError(format!("URL {} cannot have path segments", base.as_str())))?;
    path.pop_if_empty();
    for segment in segments {
        path.push(segment);
    }
    drop(path);
    Ok(url)
}

pub fn api_base(base: &Url, suffix: &str) -> Url {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/');
    if !path.ends_with(suffix) {
        let next = format!("{path}{suffix}");
        url.set_path(&next);
    }
    url
}
