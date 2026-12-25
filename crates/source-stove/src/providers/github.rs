// SPDX-License-Identifier: MPL-2.0

//! GitHub provider layer, including GitHub Enterprise hosts.

use serde_json::Value;
use url::Url;

use super::http::{self, parse_base, with_segments};
use super::{
    EmailHeaders, EmailSignal, Provider, ProviderCounts, ProviderDescriptor, ProviderError, RemoteRepository,
    id_string, json_array, optional_str, required_str,
};
use crate::data::{Repository, Source};

pub struct GitHubProvider {
    agent: ureq::Agent,
}

impl GitHubProvider {
    pub fn new() -> Self {
        Self { agent: http::agent() }
    }

    fn headers(source: &Source) -> [(&'static str, String); 4] {
        [
            ("Authorization", format!("Bearer {}", source.token.trim())),
            ("Accept", "application/vnd.github+json".to_owned()),
            ("X-GitHub-Api-Version", "2022-11-28".to_owned()),
            ("User-Agent", "source-stove".to_owned()),
        ]
    }

    fn api_base(source: &Source) -> Result<Url, ProviderError> {
        let base = parse_base(&source.base_url, "GitHub")?;
        if matches!(base.host_str(), Some("github.com" | "www.github.com")) {
            return Url::parse("https://api.github.com")
                .map_err(|error| ProviderError(format!("GitHub API URL: {error}")));
        }
        Ok(http::api_base(&base, "/api/v3"))
    }

    fn search_count(&self, source: &Source, repo_path: &str, kind: &str) -> Result<u64, ProviderError> {
        let api = Self::api_base(source)?;
        let mut url = with_segments(&api, &["search", "issues"])?;
        let query = format!("repo:{repo_path} is:{kind} is:open");
        url.query_pairs_mut()
            .append_pair("q", &query)
            .append_pair("per_page", "1");
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let response = http::get_agent(&self.agent, &url, &borrowed, "GitHub search issues")?;
        let value: Value = response.json("GitHub search issues")?;
        value
            .get("total_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| ProviderError("GitHub search issues: missing total_count".to_owned()))
    }
}

impl Provider for GitHubProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: "github".to_owned(),
            name: "GitHub".to_owned(),
            default_base_url: "https://github.com".to_owned(),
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
        let mut page = 1_u32;
        loop {
            let mut url = with_segments(&api, &["user", "repos"])?;
            url.query_pairs_mut()
                .append_pair("affiliation", "owner,collaborator,organization_member")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string())
                .append_pair("sort", "updated");
            let response = http::get_agent(&self.agent, &url, &borrowed, "GitHub list repositories")?;
            let items = json_array(&response.body, "GitHub list repositories")?;
            let count = items.len();
            for item in &items {
                repositories.push(parse_github_repo(item, source)?);
            }
            let has_next = response.header("link").map_or(count == 100, parse_link_next);
            if !has_next || count == 0 || page >= 1000 {
                break;
            }
            page += 1;
        }
        Ok(repositories)
    }

    fn fetch_counts(&self, source: &Source, repository: &Repository) -> Result<ProviderCounts, ProviderError> {
        let issues = self.search_count(source, &repository.path, "issue")?;
        let open_prs = self.search_count(source, &repository.path, "pr")?;
        Ok(ProviderCounts { issues, open_prs })
    }

    fn api_base_url(&self, source: &Source) -> Result<String, ProviderError> {
        Ok(Self::api_base(source)?.to_string())
    }

    fn match_email(&self, headers: &EmailHeaders) -> Option<EmailSignal> {
        let repo_path = headers.get("list-id").and_then(parse_github_list_id)?;
        Some(EmailSignal {
            provider: "github".to_owned(),
            repo_path,
            event_type: headers.get("x-github-event").map(str::to_owned),
        })
    }
}

fn parse_github_repo(item: &Value, source: &Source) -> Result<RemoteRepository, ProviderError> {
    let context = "GitHub list repositories";
    let path = required_str(item, "full_name", context)?;
    let name = optional_str(item, "name")
        .or_else(|| path.rsplit('/').next().map(str::to_owned))
        .unwrap_or_else(|| path.clone());
    let web_url =
        optional_str(item, "html_url").unwrap_or_else(|| format!("{}/{}", source.base_url.trim_end_matches('/'), path));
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

fn parse_link_next(link: &str) -> bool {
    link.split(',').any(|part| part.contains("rel=\"next\""))
}

/// Parse `List-ID: org/repo <repo.org.github.com>`.
#[must_use]
pub fn parse_github_list_id(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let (before, after) = match trimmed.split_once('<') {
        Some((before, rest)) => (
            before.trim(),
            Some(rest.split_once('>').map_or(rest, |(inside, _)| inside).trim()),
        ),
        None => (trimmed, None),
    };
    let leading = before.trim_matches('"').trim();
    if leading.contains('/') {
        return Some(leading.to_owned());
    }
    let inside = after?;
    let suffix = inside.strip_suffix(".github.com")?;
    let mut parts = suffix.split('.');
    let repo = parts.next()?;
    let org = parts.next()?;
    if parts.next().is_some() || repo.is_empty() || org.is_empty() {
        return None;
    }
    Some(format!("{org}/{repo}"))
}
