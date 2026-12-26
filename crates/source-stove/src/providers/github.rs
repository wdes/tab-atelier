// SPDX-License-Identifier: MPL-2.0

//! GitHub provider layer, including GitHub Enterprise hosts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::Value;
use url::Url;

use super::http::{self, OutboundHttp, parse_base, with_segments};
use super::{
    EmailHeaders, EmailSignal, IssueItem, Provider, ProviderCounts, ProviderDescriptor, ProviderError,
    PullRequestDetail, PullRequestItem, RemoteRepository, build_pull_request_file, id_string, json_array, optional_str,
    parse_labels, parse_people, parse_person, parse_u64_field, required_str, string_field,
};
use crate::audit::{AuditActor, AuditLog};
use crate::data::{Repository, Source};

pub struct GitHubProvider {
    http: OutboundHttp,
}

impl GitHubProvider {
    pub fn new(audit: Arc<AuditLog>) -> Self {
        Self {
            http: OutboundHttp::new("github", audit),
        }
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

    fn repo_api_url(api: &Url, repository: &Repository, tail: &[&str]) -> Result<Url, ProviderError> {
        let mut segments = vec!["repos"];
        segments.extend(repository.path.split('/'));
        segments.extend_from_slice(tail);
        with_segments(api, &segments)
    }

    fn fetch_approvals(
        &self,
        api: &Url,
        headers: &[(&str, &str)],
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<Vec<super::Person>, ProviderError> {
        let number_text = number.to_string();
        let mut url = Self::repo_api_url(api, repository, &["pulls", &number_text, "reviews"])?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let Some(response) =
            self.http
                .get_optional(&url, headers, actor, "GitHub pull request reviews", &[403, 404])?
        else {
            return Ok(Vec::new());
        };
        let items = json_array(&response.body, "GitHub pull request reviews")?;
        let mut latest: BTreeMap<String, (String, usize, super::Person, bool)> = BTreeMap::new();
        for (index, item) in items.iter().enumerate() {
            let Some(user) = item.get("user") else {
                continue;
            };
            let Some(person) = parse_person(user, &["login"], &["name", "login"]) else {
                continue;
            };
            let submitted = string_field(item, "submitted_at").unwrap_or_default();
            let state = string_field(item, "state").unwrap_or_default().to_ascii_uppercase();
            let replace = match latest.get(&person.username) {
                None => true,
                Some((previous_time, previous_index, _, _)) => {
                    submitted > *previous_time || (submitted == *previous_time && index >= *previous_index)
                }
            };
            if replace {
                latest.insert(person.username.clone(), (submitted, index, person, state == "APPROVED"));
            }
        }
        Ok(latest
            .into_values()
            .filter_map(|(_, _, person, approved)| approved.then_some(person))
            .collect())
    }

    fn search_count(
        &self,
        source: &Source,
        repo_path: &str,
        kind: &str,
        actor: &AuditActor,
    ) -> Result<u64, ProviderError> {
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
        let response = self.http.get(&url, &borrowed, actor, "GitHub search issues")?;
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

    fn list_repositories(&self, source: &Source, actor: &AuditActor) -> Result<Vec<RemoteRepository>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut repositories = Vec::new();
        let mut seen = BTreeSet::new();
        let mut page = 1_u32;
        loop {
            let mut url = with_segments(&api, &["user", "repos"])?;
            url.query_pairs_mut()
                .append_pair("affiliation", "owner,collaborator,organization_member")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string())
                .append_pair("sort", "updated");
            let response = self.http.get(&url, &borrowed, actor, "GitHub list repositories")?;
            let items = json_array(&response.body, "GitHub list repositories")?;
            let count = items.len();
            for item in &items {
                let repository = parse_github_repo(item, source)?;
                if seen.insert(repository.external_id.clone()) {
                    repositories.push(repository);
                }
            }
            let has_next = response.header("link").map_or(count == 100, parse_link_next);
            if !has_next || count == 0 || page >= 1000 {
                break;
            }
            page += 1;
        }

        let mut organizations = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = with_segments(&api, &["user", "orgs"])?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let Some(response) =
                self.http
                    .get_optional(&url, &borrowed, actor, "GitHub list organizations", &[403, 404])?
            else {
                break;
            };
            let items = json_array(&response.body, "GitHub list organizations")?;
            let count = items.len();
            for item in &items {
                if let Some(login) = optional_str(item, "login")
                    && !organizations.contains(&login)
                {
                    organizations.push(login);
                }
            }
            let has_next = response.header("link").map_or(count == 100, parse_link_next);
            if !has_next || count == 0 || page >= 100 {
                break;
            }
            page += 1;
        }

        for organization in organizations {
            let mut page = 1_u32;
            loop {
                let mut url = with_segments(&api, &["orgs", &organization, "repos"])?;
                url.query_pairs_mut()
                    .append_pair("type", "all")
                    .append_pair("per_page", "100")
                    .append_pair("page", &page.to_string())
                    .append_pair("sort", "updated");
                let Some(response) = self.http.get_optional(
                    &url,
                    &borrowed,
                    actor,
                    "GitHub list organization repositories",
                    &[403, 404],
                )?
                else {
                    log::warn!("source-stove: could not list GitHub repositories for organization {organization}");
                    break;
                };
                let items = json_array(&response.body, "GitHub list organization repositories")?;
                let count = items.len();
                for item in &items {
                    let repository = parse_github_repo(item, source)?;
                    if seen.insert(repository.external_id.clone()) {
                        repositories.push(repository);
                    }
                }
                let has_next = response.header("link").map_or(count == 100, parse_link_next);
                if !has_next || count == 0 || page >= 1000 {
                    break;
                }
                page += 1;
            }
        }
        Ok(repositories)
    }

    fn fetch_counts(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<ProviderCounts, ProviderError> {
        let issues = self.search_count(source, &repository.path, "issue", actor)?;
        let open_prs = self.search_count(source, &repository.path, "pr", actor)?;
        Ok(ProviderCounts { issues, open_prs })
    }

    fn api_base_url(&self, source: &Source) -> Result<String, ProviderError> {
        Ok(Self::api_base(source)?.to_string())
    }

    fn list_issues(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<IssueItem>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut issues = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::repo_api_url(&api, repository, &["issues"])?;
            url.query_pairs_mut()
                .append_pair("state", "open")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let response = self.http.get(&url, &borrowed, actor, "GitHub list issues")?;
            let items = json_array(&response.body, "GitHub list issues")?;
            let count = items.len();
            for item in &items {
                if item.get("pull_request").is_some() {
                    continue;
                }
                let Some(number) = parse_u64_field(item, "number") else {
                    continue;
                };
                issues.push(IssueItem {
                    number,
                    title: string_field(item, "title").unwrap_or_default(),
                    web_url: string_field(item, "html_url").unwrap_or_default(),
                    labels: parse_labels(item.get("labels")),
                    assignees: parse_people(item.get("assignees"), &["login"], &["name", "login"]),
                    created_at: string_field(item, "created_at"),
                });
            }
            let has_next = response.header("link").map_or(count == 100, parse_link_next);
            if !has_next || count == 0 || page >= 100 {
                break;
            }
            page += 1;
        }
        Ok(issues)
    }

    fn list_pull_requests(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<PullRequestItem>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut pull_requests = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::repo_api_url(&api, repository, &["pulls"])?;
            url.query_pairs_mut()
                .append_pair("state", "open")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let response = self.http.get(&url, &borrowed, actor, "GitHub list pull requests")?;
            let items = json_array(&response.body, "GitHub list pull requests")?;
            let count = items.len();
            for item in &items {
                let Some(number) = parse_u64_field(item, "number") else {
                    continue;
                };
                let mut assignees = parse_people(item.get("assignees"), &["login"], &["name", "login"]);
                if item.get("assignees").is_none() {
                    let number_text = number.to_string();
                    let detail_url = Self::repo_api_url(&api, repository, &["pulls", &number_text])?;
                    if let Some(detail_response) = self.http.get_optional(
                        &detail_url,
                        &borrowed,
                        actor,
                        "GitHub pull request details",
                        &[403, 404],
                    )? {
                        let detail: Option<Value> = serde_json::from_str(&detail_response.body).ok();
                        assignees = parse_people(
                            detail.as_ref().and_then(|value| value.get("assignees")),
                            &["login"],
                            &["name", "login"],
                        );
                    }
                }
                let approvals = self.fetch_approvals(&api, &borrowed, repository, number, actor)?;
                pull_requests.push(PullRequestItem {
                    number,
                    title: string_field(item, "title").unwrap_or_default(),
                    web_url: string_field(item, "html_url").unwrap_or_default(),
                    labels: parse_labels(item.get("labels")),
                    assignees,
                    approvals,
                    is_draft: item.get("draft").and_then(Value::as_bool).unwrap_or(false),
                    target_branch: item
                        .get("base")
                        .and_then(|base| base.get("ref"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    created_at: string_field(item, "created_at").unwrap_or_default(),
                });
            }
            let has_next = response.header("link").map_or(count == 100, parse_link_next);
            if !has_next || count == 0 || page >= 100 {
                break;
            }
            page += 1;
        }
        Ok(pull_requests)
    }

    fn fetch_pull_request_detail(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<PullRequestDetail, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let number_text = number.to_string();
        let detail_url = Self::repo_api_url(&api, repository, &["pulls", &number_text])?;
        let response = self
            .http
            .get(&detail_url, &borrowed, actor, "GitHub pull request details")?;
        let meta: Value = response.json("GitHub pull request details")?;
        let mut files = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::repo_api_url(&api, repository, &["pulls", &number_text, "files"])?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let response = self.http.get(&url, &borrowed, actor, "GitHub pull request files")?;
            let items = json_array(&response.body, "GitHub pull request files")?;
            let count = items.len();
            for item in &items {
                let Some(path) = string_field(item, "filename") else {
                    continue;
                };
                let old_path = string_field(item, "previous_filename");
                let status = string_field(item, "status").unwrap_or_else(|| "modified".to_owned());
                let additions = parse_u64_field(item, "additions").unwrap_or(0);
                let deletions = parse_u64_field(item, "deletions").unwrap_or(0);
                let hunk_text = string_field(item, "patch");
                let state_token = string_field(item, "sha");
                files.push(build_pull_request_file(
                    &path,
                    old_path.as_deref(),
                    &status,
                    additions,
                    deletions,
                    hunk_text.as_deref(),
                    state_token.as_deref(),
                ));
            }
            let has_next = response.header("link").map_or(count == 100, parse_link_next);
            if !has_next || count == 0 || page >= 30 {
                break;
            }
            page += 1;
        }
        let merged = meta.get("merged_at").is_some_and(|value| !value.is_null())
            || meta.get("merged").and_then(Value::as_bool).unwrap_or(false);
        let state = if merged {
            "merged".to_owned()
        } else {
            string_field(&meta, "state").unwrap_or_else(|| "open".to_owned())
        };
        Ok(PullRequestDetail {
            number,
            title: string_field(&meta, "title").unwrap_or_default(),
            state,
            draft: meta.get("draft").and_then(Value::as_bool).unwrap_or(false),
            author: meta
                .get("user")
                .and_then(|user| parse_person(user, &["login"], &["name", "login"])),
            source_branch: meta
                .get("head")
                .and_then(|head| head.get("ref"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            target_branch: meta
                .get("base")
                .and_then(|base| base.get("ref"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            created_at: string_field(&meta, "created_at"),
            updated_at: string_field(&meta, "updated_at"),
            web_url: string_field(&meta, "html_url").unwrap_or_default(),
            files,
        })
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
        has_issues: None,
        has_pull_requests: None,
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
