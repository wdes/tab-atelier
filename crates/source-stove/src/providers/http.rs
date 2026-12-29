// SPDX-License-Identifier: MPL-2.0

//! Shared HTTP and URL helpers for provider layers.
//!
//! All provider outbound HTTP goes through [`OutboundHttp`], which records an
//! audit entry for every request.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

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
const INLINE_RATE_LIMIT_WAIT_SECS: u64 = 2;
const DEFAULT_RATE_LIMIT_WAIT_SECS: u64 = 60;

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

#[derive(Default)]
struct RateLimitBucket {
    limit: Option<u64>,
    remaining: Option<u64>,
    reset_at: Option<u64>,
    blocked_until: Option<u64>,
}

fn is_auth_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "authorization" || lower == "cookie" || lower.contains("token")
}

fn rate_limit_key(provider: &str, url: &Url, headers: &[(&str, &str)]) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (name, value) in headers {
        if is_auth_header(name) {
            name.to_ascii_lowercase().hash(&mut hasher);
            value.hash(&mut hasher);
        }
    }
    let credential = hasher.finish();
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or(443);
    let resource = if provider == "github" {
        let path = url.path();
        if path.contains("/search/") || path.ends_with("/search") {
            "search"
        } else if path.contains("graphql") {
            "graphql"
        } else {
            "core"
        }
    } else {
        "default"
    };
    format!("{provider}|{host}:{port}|{resource}|{credential:016x}")
}

fn header_text<'a>(headers: &'a HeaderMap, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|name| headers.get(*name).and_then(|value| value.to_str().ok()))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn header_u64(headers: &HeaderMap, names: &[&str]) -> Option<u64> {
    header_text(headers, names).and_then(|value| value.parse::<u64>().ok())
}

fn parse_reset_at(raw: &str, now: u64) -> Option<u64> {
    let value = raw.parse::<u64>().ok()?;
    if value > 1_000_000_000 {
        Some(value)
    } else {
        Some(now.saturating_add(value))
    }
}

fn parse_retry_after(raw: &str, now: u64) -> Option<u64> {
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(now.saturating_add(seconds));
    }
    let time = httpdate::parse_http_date(raw).ok()?;
    let elapsed = time.duration_since(UNIX_EPOCH).ok()?;
    Some(elapsed.as_secs())
}

fn is_rate_limited_response(status: u16, headers: &HeaderMap, body: &str) -> bool {
    if status == 429 {
        return true;
    }
    if status != 403 {
        return false;
    }
    if header_text(headers, &["retry-after"]).is_some() {
        return true;
    }
    if header_u64(headers, &["x-ratelimit-remaining", "ratelimit-remaining"]) == Some(0) {
        return true;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("rate limit") || lower.contains("ratelimit") || lower.contains("too many requests")
}

fn format_unix_utc(timestamp: u64) -> Option<String> {
    let time = UNIX_EPOCH.checked_add(Duration::from_secs(timestamp))?;
    Some(httpdate::fmt_http_date(time))
}

fn rate_limit_message(context: &str, status: Option<u16>, detail: Option<&str>, retry_at: u64) -> String {
    let now = now_unix();
    let wait = retry_at.saturating_sub(now);
    let when = format_unix_utc(retry_at).unwrap_or_else(|| format!("unix {retry_at}"));
    let prefix = status.map_or_else(
        || format!("{context}: rate limit exceeded; retry in {wait}s at {when}"),
        |status| format!("{context}: rate limit exceeded (HTTP {status}); retry in {wait}s at {when}"),
    );
    match detail {
        Some(detail) if !detail.trim().is_empty() => format!("{prefix}: {detail}"),
        _ => prefix,
    }
}

/// Last observed provider quota for one HTTP response, forwarded to persistence.
#[derive(Debug, Clone)]
pub struct QuotaUpdate {
    pub provider: &'static str,
    pub host: String,
    pub credential_values: Vec<String>,
    pub remaining: u64,
    pub observed_at: u64,
}

/// Callback invoked whenever a provider response includes quota information.
pub type QuotaSink = Arc<dyn Fn(QuotaUpdate) + Send + Sync>;

/// The single class used for provider outbound HTTP traffic.
#[derive(Clone)]
pub struct OutboundHttp {
    client: Client,
    http3_hosts: Arc<Mutex<HashSet<String>>>,
    rate_limits: Arc<Mutex<HashMap<String, RateLimitBucket>>>,
    quota_sink: Option<QuotaSink>,
    provider: &'static str,
    audit: Arc<AuditLog>,
}

impl OutboundHttp {
    /// Build the shared HTTP client for one provider layer.
    #[must_use]
    pub fn new(provider: &'static str, audit: Arc<AuditLog>, quota_sink: Option<QuotaSink>) -> Self {
        Self {
            client: new_client(),
            http3_hosts: Arc::new(Mutex::new(HashSet::new())),
            rate_limits: Arc::new(Mutex::new(HashMap::new())),
            quota_sink,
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
            let message = self.response_error(url, headers, context, raw.status, &raw.headers, &body);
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

    fn acquire_rate_limit(&self, url: &Url, headers: &[(&str, &str)]) -> Result<Option<Duration>, u64> {
        let key = rate_limit_key(self.provider, url, headers);
        let now = now_unix();
        let mut limits = self
            .rate_limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bucket = limits.entry(key).or_default();
        if bucket.blocked_until.is_some_and(|until| until <= now) {
            bucket.blocked_until = None;
        }
        if bucket.reset_at.is_some_and(|reset| reset <= now) {
            bucket.remaining = None;
            bucket.reset_at = None;
        }
        if let Some(retry_at) = bucket.blocked_until.filter(|until| *until > now) {
            let wait = retry_at - now;
            if wait <= INLINE_RATE_LIMIT_WAIT_SECS {
                return Ok(Some(Duration::from_secs(wait)));
            }
            return Err(retry_at);
        }
        match bucket.remaining {
            Some(0) => {
                if let Some(retry_at) = bucket.reset_at.filter(|reset| *reset > now) {
                    let wait = retry_at - now;
                    if wait <= INLINE_RATE_LIMIT_WAIT_SECS {
                        return Ok(Some(Duration::from_secs(wait)));
                    }
                    return Err(retry_at);
                }
                bucket.remaining = None;
            }
            Some(remaining) => {
                let next = remaining - 1;
                bucket.remaining = Some(next);
                if next == 0
                    && let Some(reset) = bucket.reset_at.filter(|reset| *reset > now)
                {
                    bucket.blocked_until = Some(bucket.blocked_until.map_or(reset, |existing| existing.max(reset)));
                }
            }
            None => {}
        }
        drop(limits);
        Ok(None)
    }

    fn update_rate_limit(
        &self,
        url: &Url,
        request_headers: &[(&str, &str)],
        status: u16,
        response_headers: &HeaderMap,
        body: &[u8],
    ) {
        let key = rate_limit_key(self.provider, url, request_headers);
        let now = now_unix();
        let limit = header_u64(response_headers, &["x-ratelimit-limit", "ratelimit-limit"]);
        let remaining = header_u64(response_headers, &["x-ratelimit-remaining", "ratelimit-remaining"]);
        let reset_at = header_text(response_headers, &["x-ratelimit-reset", "ratelimit-reset"])
            .and_then(|raw| parse_reset_at(raw, now));
        let retry_at = header_text(response_headers, &["retry-after"]).and_then(|raw| parse_retry_after(raw, now));
        let body_text = String::from_utf8_lossy(body);
        let rate_limited = is_rate_limited_response(status, response_headers, &body_text);
        let mut limits = self
            .rate_limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bucket = limits.entry(key).or_default();
        if let Some(limit) = limit {
            bucket.limit = Some(limit);
        }
        if let Some(reset_at) = reset_at {
            bucket.reset_at = Some(reset_at);
        }
        if let Some(remaining) = remaining {
            bucket.remaining = Some(remaining);
            if remaining == 0 {
                if let Some(reset_at) = reset_at.or(bucket.reset_at).filter(|reset| *reset > now) {
                    bucket.blocked_until =
                        Some(bucket.blocked_until.map_or(reset_at, |existing| existing.max(reset_at)));
                }
            } else {
                bucket.blocked_until = None;
            }
        }
        if rate_limited {
            let retry_at = retry_at
                .or_else(|| {
                    if remaining == Some(0) {
                        reset_at.or(bucket.reset_at).filter(|reset| *reset > now)
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| now.saturating_add(DEFAULT_RATE_LIMIT_WAIT_SECS));
            bucket.blocked_until = Some(bucket.blocked_until.map_or(retry_at, |existing| existing.max(retry_at)));
            bucket.remaining = Some(0);
            if bucket.reset_at.is_none_or(|reset| reset < retry_at) {
                bucket.reset_at = Some(retry_at);
            }
        }
        let observed_remaining = remaining.or_else(|| rate_limited.then_some(0));
        drop(limits);
        if let Some(remaining) = observed_remaining
            && let Some(sink) = &self.quota_sink
        {
            let credential_values = request_headers
                .iter()
                .filter(|(name, _)| is_auth_header(name))
                .map(|(_, value)| (*value).to_owned())
                .collect();
            sink(QuotaUpdate {
                provider: self.provider,
                host: url.host_str().unwrap_or_default().to_owned(),
                credential_values,
                remaining,
                observed_at: now,
            });
        }
    }

    fn rate_limit_retry_at(&self, url: &Url, request_headers: &[(&str, &str)]) -> Option<u64> {
        let key = rate_limit_key(self.provider, url, request_headers);
        let limits = self
            .rate_limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        limits
            .get(&key)
            .and_then(|bucket| bucket.blocked_until.or(bucket.reset_at))
    }

    pub(crate) fn rate_limit_error(
        &self,
        url: &Url,
        request_headers: &[(&str, &str)],
        context: &str,
        detail: &str,
    ) -> String {
        let retry_at = self
            .rate_limit_retry_at(url, request_headers)
            .unwrap_or_else(|| now_unix().saturating_add(DEFAULT_RATE_LIMIT_WAIT_SECS));
        rate_limit_message(context, None, Some(detail), retry_at)
    }

    fn response_error(
        &self,
        url: &Url,
        request_headers: &[(&str, &str)],
        context: &str,
        status: u16,
        response_headers: &HeaderMap,
        body: &str,
    ) -> String {
        let detail = provider_error_detail(self.provider, body);
        if is_rate_limited_response(status, response_headers, body) {
            let retry_at = self
                .rate_limit_retry_at(url, request_headers)
                .unwrap_or_else(|| now_unix().saturating_add(DEFAULT_RATE_LIMIT_WAIT_SECS));
            return rate_limit_message(context, Some(status), detail.as_deref(), retry_at);
        }
        detail.map_or_else(
            || format!("{context}: upstream returned HTTP {status}"),
            |detail| format!("{context}: upstream returned HTTP {status}: {detail}"),
        )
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
        if status >= 400 && is_rate_limited_response(status, &raw.headers, &body) {
            let message = self.response_error(url, headers, context, status, &raw.headers, &body);
            self.record(actor, route, Some(status), "error", Some(message.clone()));
            return Err(ProviderError(message));
        }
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
            let message = self.response_error(url, headers, context, status, &raw.headers, &body);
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
        let mut rate_wait_attempts = 0_u8;
        loop {
            match self.acquire_rate_limit(url, headers) {
                Ok(None) => break,
                Ok(Some(wait)) => {
                    if rate_wait_attempts >= 2 {
                        let retry_at = now_unix().saturating_add(wait.as_secs().max(1));
                        let message = rate_limit_message(context, None, None, retry_at);
                        self.record(actor, route, None, "error", Some(message.clone()));
                        return Err(ProviderError(message));
                    }
                    std::thread::sleep(wait);
                    rate_wait_attempts += 1;
                }
                Err(retry_at) => {
                    let message = rate_limit_message(context, None, None, retry_at);
                    self.record(actor, route, None, "error", Some(message.clone()));
                    return Err(ProviderError(message));
                }
            }
        }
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
        let response_headers = response.headers().clone();
        let body = match read_limited_body(response, context) {
            Ok(body) => body,
            Err(message) => {
                self.record(actor, route, Some(status), "error", Some(message.clone()));
                return Err(ProviderError(message));
            }
        };
        self.update_rate_limit(url, headers, status, &response_headers, &body);
        Ok(RawHttpResponse {
            status,
            headers: response_headers,
            body,
        })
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
    use super::*;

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
    #[test]
    fn parses_rate_limit_headers_and_retry_after() {
        let now = 1_700_000_000_u64;
        assert_eq!(parse_reset_at("1700000060", now), Some(1_700_000_060));
        assert_eq!(parse_reset_at("60", now), Some(now + 60));
        assert_eq!(parse_retry_after("12", now), Some(now + 12));
        let date = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(now + 30));
        assert_eq!(parse_retry_after(&date, now), Some(now + 30));
    }

    #[test]
    fn detects_rate_limit_responses() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", reqwest::header::HeaderValue::from_static("0"));
        assert!(is_rate_limited_response(403, &headers, ""));
        let empty = HeaderMap::new();
        assert!(!is_rate_limited_response(403, &empty, "Forbidden"));
        assert!(is_rate_limited_response(
            403,
            &empty,
            "API rate limit exceeded for user ID 1"
        ));
        assert!(is_rate_limited_response(429, &empty, ""));
    }

    #[test]
    fn rate_limit_keys_isolate_resources_and_credentials() {
        let url = Url::parse("https://api.example.test/search/issues").unwrap();
        let search = rate_limit_key("github", &url, &[("Authorization", "Bearer a")]);
        let core = rate_limit_key(
            "github",
            &Url::parse("https://api.example.test/user").unwrap(),
            &[("Authorization", "Bearer a")],
        );
        assert_ne!(search, core);
        let other = rate_limit_key("github", &url, &[("Authorization", "Bearer b")]);
        assert_ne!(search, other);
    }

    #[test]
    fn formats_rate_limit_message_with_retry_time() {
        let retry_at = now_unix() + 65;
        let message = rate_limit_message(
            "GitHub search issues",
            Some(403),
            Some("API rate limit exceeded"),
            retry_at,
        );
        assert!(message.starts_with("GitHub search issues: rate limit exceeded (HTTP 403)"));
        assert!(message.contains("retry in "));
        assert!(message.ends_with("API rate limit exceeded"));
    }
}
