// SPDX-License-Identifier: MPL-2.0

//! Shared HTTP and URL helpers for provider layers.
//!
//! All provider outbound HTTP goes through [`OutboundHttp`], which records an
//! audit entry for every request.

use std::collections::HashSet;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Version;
use reqwest::blocking::Client;
use reqwest::header::HeaderMap;
use reqwest::redirect::Policy;
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use super::ProviderError;
use crate::audit::{AuditActor, AuditEntry, AuditLog};
use crate::util::now_unix;

const MAX_ERROR_DETAIL_CHARS: usize = 500;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// User-Agent sent to every provider API.
pub const USER_AGENT: &str = concat!(
    "source-stove/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/wdes/tab-atelier)"
);

pub struct HttpResponse {
    pub status: u16,
    pub headers: HeaderMap,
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

struct RawHttpResponse {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

fn new_client() -> Client {
    let builder = Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(20))
        .redirect(Policy::none())
        .gzip(true)
        .brotli(true)
        .http3_max_idle_timeout(Duration::from_secs(5));
    builder.build().unwrap_or_else(|error| {
        log::warn!("source-stove: HTTP client build failed ({error}); using default client");
        Client::new()
    })
}

fn http3_host_key(url: &Url) -> Option<String> {
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    Some(format!("{host}:{}", url.port_or_known_default().unwrap_or(443)))
}

fn alt_svc_supports_http3(value: &str) -> bool {
    value.split(',').any(|part| {
        let part = part.trim().to_ascii_lowercase();
        part.starts_with("h3=") || part.starts_with("h3-")
    })
}

fn read_limited_body(response: reqwest::blocking::Response, context: &str) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    response
        .take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|error| format!("{context}: read response: {error}"))?;
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(format!("{context}: response exceeds 16 MiB limit"));
    }
    Ok(body)
}

/// Extract the human-readable error from GitHub, GitLab and Gitea JSON error
/// payloads.
fn provider_error_detail(provider: &str, body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let object = match &value {
        Value::Object(map) => map,
        Value::Array(items) => items.first()?.as_object()?,
        _ => return None,
    };
    let keys: &[&str] = if matches!(provider, "github" | "gitlab" | "gitea") {
        &["message", "errors", "error_description", "error"]
    } else {
        &["message", "errors", "error_description", "error", "detail"]
    };
    let mut parts = Vec::new();
    for key in keys {
        if *key == "error" && object.contains_key("error_description") {
            continue;
        }
        if let Some(value) = object.get(*key) {
            flatten_error_value(&mut parts, None, value);
        }
    }
    sanitize_error_detail(&parts)
}

fn flatten_error_value(parts: &mut Vec<String>, label: Option<&str>, value: &Value) {
    match value {
        Value::String(text) => push_error_part(parts, label, text),
        Value::Number(number) => push_error_part(parts, label, &number.to_string()),
        Value::Bool(flag) => push_error_part(parts, label, if *flag { "true" } else { "false" }),
        Value::Array(items) => {
            for item in items {
                flatten_error_value(parts, label, item);
            }
        }
        Value::Object(map) => {
            if let Some(field) = map.get("field").and_then(Value::as_str) {
                let mut detail = field.to_owned();
                if let Some(code) = map.get("code").and_then(Value::as_str) {
                    detail.push_str(": ");
                    detail.push_str(code);
                }
                push_error_part(parts, label, &detail);
                if let Some(message) = map.get("message").and_then(Value::as_str) {
                    push_error_part(parts, label, message);
                }
                return;
            }
            if let Some(message) = map.get("message") {
                flatten_error_value(parts, None, message);
            }
            for (key, child) in map {
                if matches!(
                    key.as_str(),
                    "message" | "resource" | "field" | "code" | "documentation_url" | "url" | "status" | "type"
                ) {
                    continue;
                }
                flatten_error_value(parts, Some(key), child);
            }
        }
        Value::Null => {}
    }
}

fn push_error_part(parts: &mut Vec<String>, label: Option<&str>, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let entry = match label {
        Some(label) if !label.is_empty() => format!("{label}: {text}"),
        _ => text.to_owned(),
    };
    if !parts.iter().any(|part| part == &entry) {
        parts.push(entry);
    }
}

fn sanitize_error_detail(parts: &[String]) -> Option<String> {
    let joined = parts.join("; ");
    let words: Vec<String> = joined
        .split_whitespace()
        .map(|word| word.chars().filter(|ch| !ch.is_control()).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect();
    let normalized = words.join(" ");
    if normalized.is_empty() {
        return None;
    }
    let mut chars = normalized.chars();
    let head: String = chars.by_ref().take(MAX_ERROR_DETAIL_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{head}..."))
    } else {
        Some(head)
    }
}

/// The single class used for provider outbound HTTP traffic.
#[derive(Clone)]
pub struct OutboundHttp {
    client: Client,
    http3_hosts: Arc<Mutex<HashSet<String>>>,
    provider: &'static str,
    audit: Arc<AuditLog>,
}

impl OutboundHttp {
    /// Build the shared HTTP client for one provider layer.
    #[must_use]
    pub fn new(provider: &'static str, audit: Arc<AuditLog>) -> Self {
        Self {
            client: new_client(),
            http3_hosts: Arc::new(Mutex::new(HashSet::new())),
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
        self.request("GET", url, headers, None, actor, context, &[], &[])?
            .map_or_else(
                || Err(ProviderError(format!("{context}: unexpected empty response"))),
                Ok,
            )
    }

    /// Perform a GET request and return raw bytes for binary files.
    ///
    /// # Errors
    ///
    /// Returns a provider error for transport or non-2xx responses.
    pub fn get_bytes(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        actor: &AuditActor,
        context: &str,
    ) -> Result<Vec<u8>, ProviderError> {
        let raw = self.send("GET", url, headers, None, actor, context)?;
        let route = format!("GET {}", url.path());
        if raw.status >= 400 {
            let body = String::from_utf8_lossy(&raw.body);
            let message = provider_error_detail(self.provider, &body).map_or_else(
                || format!("{context}: upstream returned HTTP {}", raw.status),
                |detail| format!("{context}: upstream returned HTTP {}: {detail}", raw.status),
            );
            self.record(actor, route, Some(raw.status), "error", Some(message.clone()));
            return Err(ProviderError(message));
        }
        self.record(actor, route, Some(raw.status), "ok", None);
        Ok(raw.body)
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
        self.request("GET", url, headers, None, actor, context, optional_statuses, &[])
    }

    /// Perform a JSON POST request and return listed error statuses instead of
    /// treating them as transport failures.
    ///
    /// # Errors
    ///
    /// Returns a provider error for transport or unexpected error responses.
    pub fn post_json_accepted(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        payload: &Value,
        actor: &AuditActor,
        context: &str,
        accepted_statuses: &[u16],
    ) -> Result<HttpResponse, ProviderError> {
        self.request(
            "POST",
            url,
            headers,
            Some(payload),
            actor,
            context,
            &[],
            accepted_statuses,
        )?
        .ok_or_else(|| ProviderError(format!("{context}: unexpected empty response")))
    }

    /// Perform a JSON PUT request and return the response.
    ///
    /// # Errors
    ///
    /// Returns a provider error for transport or unexpected error responses.
    pub fn put_json_accepted(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        payload: &Value,
        actor: &AuditActor,
        context: &str,
        accepted_statuses: &[u16],
    ) -> Result<HttpResponse, ProviderError> {
        self.request(
            "PUT",
            url,
            headers,
            Some(payload),
            actor,
            context,
            &[],
            accepted_statuses,
        )?
        .ok_or_else(|| ProviderError(format!("{context}: unexpected empty response")))
    }

    /// Perform a JSON PATCH request and return the response.
    ///
    /// # Errors
    ///
    /// Returns a provider error for transport or unexpected error responses.
    pub fn patch_json_accepted(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
        payload: &Value,
        actor: &AuditActor,
        context: &str,
        accepted_statuses: &[u16],
    ) -> Result<HttpResponse, ProviderError> {
        self.request(
            "PATCH",
            url,
            headers,
            Some(payload),
            actor,
            context,
            &[],
            accepted_statuses,
        )?
        .ok_or_else(|| ProviderError(format!("{context}: unexpected empty response")))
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

    #[allow(clippy::too_many_arguments)]
    fn request(
        &self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        payload: Option<&Value>,
        actor: &AuditActor,
        context: &str,
        optional_statuses: &[u16],
        accepted_statuses: &[u16],
    ) -> Result<Option<HttpResponse>, ProviderError> {
        let raw = self.send(method, url, headers, payload, actor, context)?;
        let route = format!("{method} {}", url.path());
        let status = raw.status;
        let body = match String::from_utf8(raw.body) {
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
        if status >= 400 && accepted_statuses.contains(&status) {
            self.record(actor, route, Some(status), "ok", None);
            return Ok(Some(HttpResponse {
                status,
                headers: raw.headers,
                body,
            }));
        }
        if status >= 400 {
            let message = provider_error_detail(self.provider, &body).map_or_else(
                || format!("{context}: upstream returned HTTP {status}"),
                |detail| format!("{context}: upstream returned HTTP {status}: {detail}"),
            );
            self.record(actor, route, Some(status), "error", Some(message.clone()));
            return Err(ProviderError(message));
        }
        self.record(actor, route, Some(status), "ok", None);
        Ok(Some(HttpResponse {
            status,
            headers: raw.headers,
            body,
        }))
    }

    fn remember_http3_host(&self, url: &Url, response: &reqwest::blocking::Response) {
        let Some(key) = http3_host_key(url) else {
            return;
        };
        let mut hosts = self
            .http3_hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if response.version() == Version::HTTP_3 {
            hosts.insert(key);
            return;
        }
        let Some(alt_svc) = response.headers().get("alt-svc").and_then(|value| value.to_str().ok()) else {
            return;
        };
        if alt_svc.trim().eq_ignore_ascii_case("clear") {
            hosts.remove(&key);
        } else if alt_svc_supports_http3(alt_svc) {
            hosts.insert(key);
        }
    }

    fn send_http_request(
        &self,
        method: reqwest::Method,
        url: &Url,
        headers: &[(&str, &str)],
        payload: Option<&Value>,
        version: Option<Version>,
    ) -> Result<reqwest::blocking::Response, reqwest::Error> {
        let mut builder = self.client.request(method, url.clone());
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        if let Some(payload) = payload {
            builder = builder.json(payload);
        }
        if let Some(version) = version {
            builder = builder.version(version);
        }
        builder.send()
    }

    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        payload: Option<&Value>,
        actor: &AuditActor,
        context: &str,
    ) -> Result<RawHttpResponse, ProviderError> {
        let route = format!("{method} {}", url.path());
        let http_method = match reqwest::Method::from_bytes(method.as_bytes()) {
            Ok(value) => value,
            Err(error) => {
                let message = format!("{context}: build request: {error}");
                self.record(actor, route, None, "error", Some(message.clone()));
                return Err(ProviderError(message));
            }
        };
        let host_key = http3_host_key(url);
        let http3_known = host_key.as_ref().is_some_and(|key| {
            self.http3_hosts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(key)
        });
        let response = if http3_known {
            match self.send_http_request(http_method.clone(), url, headers, payload, Some(Version::HTTP_3)) {
                Ok(response) => Ok(response),
                Err(error) => {
                    log::warn!(
                        "source-stove: HTTP/3 request to {} failed, falling back to HTTP/2: {error}",
                        url.host_str().unwrap_or("provider")
                    );
                    if let Some(key) = host_key.as_ref() {
                        self.http3_hosts
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(key);
                    }
                    self.send_http_request(http_method, url, headers, payload, None)
                }
            }
        } else {
            self.send_http_request(http_method, url, headers, payload, None)
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                let message = format!("{context}: request failed: {error}");
                self.record(actor, route, None, "error", Some(message.clone()));
                return Err(ProviderError(message));
            }
        };
        self.remember_http3_host(url, &response);
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = match read_limited_body(response, context) {
            Ok(body) => body,
            Err(message) => {
                self.record(actor, route, Some(status), "error", Some(message.clone()));
                return Err(ProviderError(message));
            }
        };
        Ok(RawHttpResponse { status, headers, body })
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

#[cfg(test)]
mod tests {
    use super::provider_error_detail;

    #[test]
    fn extracts_github_rest_error_message() {
        let body = r#"{"message":"Resource not accessible by personal access token","documentation_url":"https://docs.github.com"}"#;
        assert_eq!(
            provider_error_detail("github", body).as_deref(),
            Some("Resource not accessible by personal access token")
        );
    }

    #[test]
    fn extracts_github_validation_errors() {
        let body =
            r#"{"message":"Validation Failed","errors":[{"resource":"PullRequest","field":"head","code":"invalid"}]}"#;
        assert_eq!(
            provider_error_detail("github", body).as_deref(),
            Some("Validation Failed; head: invalid")
        );
    }

    #[test]
    fn extracts_gitlab_message_objects_and_oauth_errors() {
        let body = r#"{"message":{"base":["Route not found"]}}"#;
        assert_eq!(
            provider_error_detail("gitlab", body).as_deref(),
            Some("base: Route not found")
        );
        let body = r#"{"error":"invalid_token","error_description":"The access token is invalid"}"#;
        assert_eq!(
            provider_error_detail("gitlab", body).as_deref(),
            Some("The access token is invalid")
        );
    }

    #[test]
    fn extracts_gitea_error_messages() {
        let body = r#"{"message":"token does not have required scope","url":"https://gitea.example/api/swagger"}"#;
        assert_eq!(
            provider_error_detail("gitea", body).as_deref(),
            Some("token does not have required scope")
        );
    }

    #[test]
    fn ignores_non_json_error_bodies() {
        assert_eq!(
            provider_error_detail("github", "<html><body>Forbidden</body></html>"),
            None
        );
    }

    #[test]
    fn sanitizes_and_truncates_error_details() {
        let body = format!(r#"{{"message":"line one\nline two {}"}}"#, "x".repeat(600));
        let detail = provider_error_detail("github", &body).unwrap();
        assert!(!detail.contains('\n'));
        assert!(detail.ends_with("..."));
        assert!(detail.chars().count() <= 503);
    }
}
