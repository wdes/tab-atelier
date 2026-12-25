// SPDX-License-Identifier: MPL-2.0

//! Shared HTTP and URL helpers for provider layers.

use std::time::Duration;

use serde::de::DeserializeOwned;
use url::Url;

use super::ProviderError;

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

pub fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent("source-stove")
        .build();
    ureq::Agent::new_with_config(config)
}

pub fn get_agent(
    agent: &ureq::Agent,
    url: &Url,
    headers: &[(&str, &str)],
    context: &str,
) -> Result<HttpResponse, ProviderError> {
    let mut builder = ureq::http::Request::builder().method("GET").uri(url.as_str());
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(())
        .map_err(|error| ProviderError(format!("{context}: build request: {error}")))?;
    let mut response = agent
        .run(request)
        .map_err(|error| ProviderError(format!("{context}: request failed: {error}")))?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|error| ProviderError(format!("{context}: read response: {error}")))?;
    if status >= 400 {
        let excerpt = body.trim().chars().take(240).collect::<String>();
        return Err(ProviderError(if excerpt.is_empty() {
            format!("{context}: upstream returned HTTP {status}")
        } else {
            format!("{context}: upstream returned HTTP {status}: {excerpt}")
        }));
    }
    Ok(HttpResponse { headers, body })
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
