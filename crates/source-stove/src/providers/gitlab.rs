// SPDX-License-Identifier: MPL-2.0

//! GitLab provider layer, including self-managed GitLab hosts.

use serde_json::Value;
use url::Url;

use super::http::{self, parse_base, with_segments};
use super::{
    EmailHeaders, EmailSignal, Provider, ProviderCounts, ProviderDescriptor, ProviderError, RemoteRepository,
    id_string, json_array, optional_str, required_str,
};
use crate::data::{Repository, Source};

pub struct GitLabProvider {
    agent: ureq::Agent,
}

impl GitLabProvider {
    pub fn new() -> Self {
        Self { agent: http::agent() }
    }

    fn headers(source: &Source) -> [(&'static str, String); 2] {
        [
            ("PRIVATE-TOKEN", source.token.trim().to_owned()),
            ("Accept", "application/json".to_owned()),
        ]
    }

    fn api_base(source: &Source) -> Result<Url, ProviderError> {
        let base = parse_base(&source.base_url, "GitLab")?;
        Ok(http::api_base(&base, "/api/v4"))
    }

    fn count_from_header(
        &self,
        source: &Source,
        repository: &Repository,
        resource: &str,
        context: &str,
    ) -> Result<u64, ProviderError> {
        let api = Self::api_base(source)?;
        let mut url = with_segments(&api, &["projects", &repository.external_id, resource])?;
        url.query_pairs_mut()
            .append_pair("state", "opened")
            .append_pair("per_page", "1");
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let response = http::get_agent(&self.agent, &url, &borrowed, context)?;
        response
            .header("x-total")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .ok_or_else(|| ProviderError(format!("{context}: missing X-Total header")))
    }
}

impl Provider for GitLabProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "gitlab".to_owned(),
            name: "GitLab".to_owned(),
            default_base_url: "https://gitlab.com".to_owned(),
            token_label: "Personal access token".to_owned(),
            supports_email: true,
        }
    }

    fn list_repositories(&self, source: &Source) -> Result<Vec<RemoteRepository>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut repositories = Vec::new();
        let mut page = "1".to_owned();
        loop {
            let mut url = with_segments(&api, &["projects"])?;
            url.query_pairs_mut()
                .append_pair("membership", "true")
                .append_pair("archived", "false")
                .append_pair("per_page", "100")
                .append_pair("page", &page)
                .append_pair("order_by", "updated_at")
                .append_pair("sort", "desc");
            let response = http::get_agent(&self.agent, &url, &borrowed, "GitLab list projects")?;
            let items = json_array(&response.body, "GitLab list projects")?;
            let count = items.len();
            for item in &items {
                repositories.push(parse_gitlab_project(item, source)?);
            }
            let next = response
                .header("x-next-page")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let Some(next_page) = next else {
                if count < 100 || count == 0 {
                    break;
                }
                page = page
                    .parse::<u32>()
                    .ok()
                    .and_then(|value| value.checked_add(1))
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                if page.is_empty() || page.parse::<u32>().is_ok_and(|value| value > 1000) {
                    break;
                }
                continue;
            };
            let valid = next_page.parse::<u32>().is_ok_and(|value| value <= 1000);
            if !valid || count == 0 {
                break;
            }
            page = next_page;
        }
        Ok(repositories)
    }

    fn fetch_counts(&self, source: &Source, repository: &Repository) -> Result<ProviderCounts, ProviderError> {
        let issues = self.count_from_header(source, repository, "issues", "GitLab issue count")?;
        let open_prs = self.count_from_header(source, repository, "merge_requests", "GitLab merge request count")?;
        Ok(ProviderCounts { issues, open_prs })
    }

    fn api_base_url(&self, source: &Source) -> Result<String, ProviderError> {
        Ok(Self::api_base(source)?.to_string())
    }

    fn match_email(&self, headers: &EmailHeaders) -> Option<EmailSignal> {
        let repo_path = headers
            .get("x-gitlab-project-path")
            .map(str::trim)
            .filter(|value| !value.is_empty())?
            .to_owned();
        Some(EmailSignal {
            provider: "gitlab".to_owned(),
            repo_path,
            event_type: headers.get("x-gitlab-event").map(str::to_owned),
        })
    }
}

fn parse_gitlab_project(item: &Value, source: &Source) -> Result<RemoteRepository, ProviderError> {
    let context = "GitLab list projects";
    let path = required_str(item, "path_with_namespace", context)?;
    let name = optional_str(item, "name")
        .or_else(|| path.rsplit('/').next().map(str::to_owned))
        .unwrap_or_else(|| path.clone());
    let web_url =
        optional_str(item, "web_url").unwrap_or_else(|| format!("{}/{}", source.base_url.trim_end_matches('/'), path));
    Ok(RemoteRepository {
        external_id: id_string(item, context)?,
        path,
        name,
        description: optional_str(item, "description"),
        web_url,
        default_branch: optional_str(item, "default_branch"),
        archived: item.get("archived").and_then(Value::as_bool).unwrap_or(false),
    })
}
