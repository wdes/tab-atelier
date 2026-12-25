// SPDX-License-Identifier: MPL-2.0

//! Gitea provider layer, including self-managed Gitea/Forgejo hosts.

use serde_json::Value;
use url::Url;

use super::http::{self, parse_base, with_segments};
use super::{
    EmailHeaders, EmailSignal, Provider, ProviderCounts, ProviderDescriptor, ProviderError, RemoteRepository,
    id_string, json_array, optional_str, required_str,
};
use crate::data::{Repository, Source};

pub struct GiteaProvider {
    agent: ureq::Agent,
}

impl GiteaProvider {
    pub fn new() -> Self {
        Self { agent: http::agent() }
    }

    fn headers(source: &Source) -> [(&'static str, String); 2] {
        [
            ("Authorization", format!("token {}", source.token.trim())),
            ("Accept", "application/json".to_owned()),
        ]
    }

    fn api_base(source: &Source) -> Result<Url, ProviderError> {
        let base = parse_base(&source.base_url, "Gitea")?;
        Ok(http::api_base(&base, "/api/v1"))
    }

    fn open_counts(
        &self,
        source: &Source,
        repository: &Repository,
        kind: &str,
        context: &str,
    ) -> Result<Option<u64>, ProviderError> {
        let api = Self::api_base(source)?;
        let parts = repository.path.split('/').collect::<Vec<_>>();
        if parts.len() != 2 {
            return Err(ProviderError(format!(
                "{context}: repository path `{}` is not owner/repo",
                repository.path
            )));
        }
        let mut url = with_segments(&api, &["repos", parts[0], parts[1], "issues"])?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("type", kind)
            .append_pair("limit", "1");
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let response = http::get_agent(&self.agent, &url, &borrowed, context)?;
        Ok(response
            .header("x-total-count")
            .and_then(|value| value.trim().parse::<u64>().ok()))
    }

    fn repo_field_counts(&self, source: &Source, repository: &Repository) -> Result<ProviderCounts, ProviderError> {
        let api = Self::api_base(source)?;
        let parts = repository.path.split('/').collect::<Vec<_>>();
        if parts.len() != 2 {
            return Err(ProviderError(format!(
                "Gitea count: repository path `{}` is not owner/repo",
                repository.path
            )));
        }
        let url = with_segments(&api, &["repos", parts[0], parts[1]])?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let response = http::get_agent(&self.agent, &url, &borrowed, "Gitea repository details")?;
        let value: Value = response.json("Gitea repository details")?;
        let issues = value
            .get("open_issues_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| ProviderError("Gitea repository details: missing open_issues_count".to_owned()))?;
        let open_prs = value.get("open_pr_counter").and_then(Value::as_u64).unwrap_or(0);
        Ok(ProviderCounts { issues, open_prs })
    }
}

impl Provider for GiteaProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "gitea".to_owned(),
            name: "Gitea".to_owned(),
            default_base_url: "https://gitea.example.com".to_owned(),
            token_label: "Access token".to_owned(),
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
        let mut page = 1_u32;
        loop {
            let mut url = with_segments(&api, &["user", "repos"])?;
            url.query_pairs_mut()
                .append_pair("page", &page.to_string())
                .append_pair("limit", "50");
            let response = http::get_agent(&self.agent, &url, &borrowed, "Gitea list repositories")?;
            let items = json_array(&response.body, "Gitea list repositories")?;
            let count = items.len();
            for item in &items {
                repositories.push(parse_gitea_repo(item, source)?);
            }
            if count < 50 || count == 0 || page >= 1000 {
                break;
            }
            page += 1;
        }
        Ok(repositories)
    }

    fn fetch_counts(&self, source: &Source, repository: &Repository) -> Result<ProviderCounts, ProviderError> {
        let issues = self.open_counts(source, repository, "issues", "Gitea issue count")?;
        let open_prs = self.open_counts(source, repository, "pulls", "Gitea pull request count")?;
        match (issues, open_prs) {
            (Some(issues), Some(open_prs)) => Ok(ProviderCounts { issues, open_prs }),
            _ => self.repo_field_counts(source, repository),
        }
    }

    fn api_base_url(&self, source: &Source) -> Result<String, ProviderError> {
        Ok(Self::api_base(source)?.to_string())
    }

    fn match_email(&self, headers: &EmailHeaders) -> Option<EmailSignal> {
        let repo_path = headers
            .get("x-gitea-repository-path")
            .map(str::trim)
            .filter(|value| !value.is_empty())?
            .to_owned();
        Some(EmailSignal {
            provider: "gitea".to_owned(),
            repo_path,
            event_type: headers.get("x-gitea-event").map(str::to_owned),
        })
    }
}

fn parse_gitea_repo(item: &Value, source: &Source) -> Result<RemoteRepository, ProviderError> {
    let context = "Gitea list repositories";
    let path = required_str(item, "full_name", context)?;
    let name = optional_str(item, "name")
        .or_else(|| path.rsplit('/').next().map(str::to_owned))
        .unwrap_or_else(|| path.clone());
    let web_url =
        optional_str(item, "html_url").unwrap_or_else(|| format!("{}/{}", source.base_url.trim_end_matches('/'), path));
    let archived = item
        .get("archived")
        .and_then(Value::as_bool)
        .or_else(|| item.get("is_archived").and_then(Value::as_bool))
        .unwrap_or(false);
    Ok(RemoteRepository {
        external_id: id_string(item, context)?,
        path,
        name,
        description: optional_str(item, "description"),
        web_url,
        default_branch: optional_str(item, "default_branch"),
        archived,
    })
}
