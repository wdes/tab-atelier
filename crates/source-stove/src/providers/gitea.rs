// SPDX-License-Identifier: MPL-2.0

//! Gitea provider layer, including self-managed Gitea/Forgejo hosts.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use url::Url;

use super::http::{self, OutboundHttp, parse_base, with_segments};
use super::{
    EmailEventKind, EmailHeaders, EmailSignal, IssueItem, LabelItem, MilestoneItem, Person, Provider, ProviderCounts,
    ProviderDescriptor, ProviderError, PullRequestComment, PullRequestDetail, PullRequestItem, PullRequestThread,
    RemoteRepository, build_pull_request_file, format_scopes, host_from_list_id, host_from_value, id_string,
    json_array, optional_id_string, optional_str, parse_labels, parse_milestone, parse_milestones, parse_people,
    parse_person, parse_scopes_field, parse_u64_field, render_comment_html, require_known_scopes, required_str,
    sort_pull_request_comments, sort_pull_request_threads, string_field, trailing_path_number,
};
use crate::audit::{AuditActor, AuditLog};
use crate::data::{Repository, Source, TokenScopeInfo};

pub struct GiteaProvider {
    http: OutboundHttp,
}

impl GiteaProvider {
    pub fn new(audit: Arc<AuditLog>, quota_sink: Option<http::QuotaSink>) -> Self {
        Self {
            http: OutboundHttp::new("gitea", audit, quota_sink),
        }
    }

    fn headers(source: &Source) -> [(&'static str, String); 2] {
        [
            ("Authorization", format!("token {}", source.token.trim())),
            ("Accept", "application/json".to_owned()),
        ]
    }

    fn repo_api_url(api: &Url, repository: &Repository, tail: &[&str]) -> Result<Url, ProviderError> {
        let parts = repository.path.split('/').collect::<Vec<_>>();
        if parts.len() != 2 {
            return Err(ProviderError(format!(
                "Gitea repository path `{}` is not owner/repo",
                repository.path
            )));
        }
        let mut segments = vec!["repos", parts[0], parts[1]];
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
        let url = Self::repo_api_url(api, repository, &["pulls", &number_text, "reviews"])?;
        let Some(response) = self
            .http
            .get_optional(&url, headers, actor, "Gitea pull request reviews", &[403, 404])?
        else {
            return Ok(Vec::new());
        };
        let items = json_array(&response.body, "Gitea pull request reviews")?;
        let mut latest: BTreeMap<String, (String, usize, super::Person, bool)> = BTreeMap::new();
        for (index, item) in items.iter().enumerate() {
            let Some(user) = item.get("user") else {
                continue;
            };
            let Some(person) = parse_person(user, &["login", "username"], &["full_name", "login", "username"]) else {
                continue;
            };
            let submitted = string_field(item, "submitted_at")
                .or_else(|| string_field(item, "created_at"))
                .unwrap_or_default();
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
        actor: &AuditActor,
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
        let Some(response) = self.http.get_optional(&url, &borrowed, actor, context, &[403, 404])? else {
            return Ok(None);
        };
        Ok(response
            .header("x-total-count")
            .and_then(|value| value.trim().parse::<u64>().ok()))
    }

    fn repo_field_counts(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<ProviderCounts, ProviderError> {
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
        let response = self.http.get(&url, &borrowed, actor, "Gitea repository details")?;
        let value: Value = response.json("Gitea repository details")?;
        let has_issues = value.get("has_issues").and_then(Value::as_bool).unwrap_or(true);
        let issues = match value.get("open_issues_count").and_then(Value::as_u64) {
            Some(count) => count,
            None if !has_issues => 0,
            None => {
                return Err(ProviderError(
                    "Gitea repository details: missing open_issues_count".to_owned(),
                ));
            }
        };
        let has_pulls = value.get("has_pull_requests").and_then(Value::as_bool).unwrap_or(true);
        let open_prs = if has_pulls {
            value.get("open_pr_counter").and_then(Value::as_u64).unwrap_or(0)
        } else {
            0
        };
        Ok(ProviderCounts { issues, open_prs })
    }
}

impl GiteaProvider {
    fn fetch_current_user(&self, api: &Url, headers: &[(&str, &str)], actor: &AuditActor) -> Option<Person> {
        let url = with_segments(api, &["user"]).ok()?;
        let response = self
            .http
            .get_optional(&url, headers, actor, "Gitea current user", &[403, 404])
            .ok()
            .flatten()?;
        let value = response.json::<Value>("Gitea current user").ok()?;
        parse_person(&value, &["login", "username"], &["full_name", "name", "login"])
    }

    fn fetch_gitea_pages(
        &self,
        api: &Url,
        repository: &Repository,
        tail: &[&str],
        context: &str,
        headers: &[(&str, &str)],
        actor: &AuditActor,
    ) -> Result<Vec<Value>, ProviderError> {
        let mut items = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::repo_api_url(api, repository, tail)?;
            url.query_pairs_mut()
                .append_pair("limit", "50")
                .append_pair("page", &page.to_string());
            let Some(response) = self.http.get_optional(&url, headers, actor, context, &[403, 404])? else {
                break;
            };
            let page_items = json_array(&response.body, context)?;
            let count = page_items.len();
            items.extend(page_items);
            if count < 50 || page >= 30 {
                break;
            }
            page += 1;
        }
        Ok(items)
    }

    fn fetch_gitea_threads(
        &self,
        api: &Url,
        repository: &Repository,
        number: u64,
        reviews: &[Value],
        headers: &[(&str, &str)],
        actor: &AuditActor,
    ) -> Result<Vec<PullRequestThread>, ProviderError> {
        let number_text = number.to_string();
        let mut groups = BTreeMap::<String, PullRequestThread>::new();
        for review in reviews {
            let Some(review_id) = optional_id_string(review) else {
                continue;
            };
            if review.get("comments_count").and_then(Value::as_u64) == Some(0) {
                continue;
            }
            let items = self.fetch_gitea_pages(
                api,
                repository,
                &["pulls", &number_text, "reviews", &review_id, "comments"],
                "Gitea pull request review comments",
                headers,
                actor,
            )?;
            for item in &items {
                let Some(path) = string_field(item, "path").filter(|path| !path.is_empty()) else {
                    continue;
                };
                let Some(comment) = parse_gitea_comment(item, "review_comment", None) else {
                    continue;
                };
                let position = parse_u64_field(item, "position");
                let original_position = parse_u64_field(item, "original_position");
                let line = position
                    .filter(|line| *line > 0)
                    .or_else(|| original_position.filter(|line| *line > 0));
                let resolved = item.get("resolver").is_some_and(|value| !value.is_null())
                    || item.get("resolved").and_then(Value::as_bool).unwrap_or(false);
                let outdated =
                    position.is_none_or(|value| value == 0) && original_position.is_some_and(|value| value > 0);
                let key = format!("gitea-{review_id}-{path}-{line:?}");
                let thread = groups.entry(key.clone()).or_insert_with(|| PullRequestThread {
                    id: key,
                    resolved,
                    outdated,
                    path,
                    line,
                    side: line.map(|_| "new".to_owned()),
                    diff_hunk: string_field(item, "diff_hunk"),
                    diff_hunk_html: String::new(),
                    comments: Vec::new(),
                });
                thread.resolved |= resolved;
                thread.outdated |= outdated;
                if thread.diff_hunk.is_none() {
                    thread.diff_hunk = string_field(item, "diff_hunk");
                }
                thread.comments.push(comment);
            }
        }
        let mut threads = groups.into_values().collect::<Vec<_>>();
        for thread in &mut threads {
            sort_pull_request_comments(&mut thread.comments);
        }
        sort_pull_request_threads(&mut threads);
        Ok(threads)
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

    fn list_repositories(&self, source: &Source, actor: &AuditActor) -> Result<Vec<RemoteRepository>, ProviderError> {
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
            let response = self.http.get(&url, &borrowed, actor, "Gitea list repositories")?;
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

    fn fetch_counts(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<ProviderCounts, ProviderError> {
        if repository.open_issues_count == Some(0) {
            return Ok(ProviderCounts { issues: 0, open_prs: 0 });
        }
        let issues = if repository.has_issues == Some(false) {
            Some(0)
        } else {
            self.open_counts(source, repository, "issues", "Gitea issue count", actor)?
        };
        let open_prs = if repository.has_pull_requests == Some(false) {
            Some(0)
        } else {
            self.open_counts(source, repository, "pulls", "Gitea pull request count", actor)?
        };
        if let (Some(issues), Some(open_prs)) = (issues, open_prs) {
            return Ok(ProviderCounts { issues, open_prs });
        }
        let fallback = self.repo_field_counts(source, repository, actor)?;
        Ok(ProviderCounts {
            issues: issues.unwrap_or(fallback.issues),
            open_prs: open_prs.unwrap_or(fallback.open_prs),
        })
    }

    fn api_base_url(&self, source: &Source) -> Result<String, ProviderError> {
        Ok(Self::api_base(source)?.to_string())
    }

    fn fetch_token_scopes(&self, source: &Source, actor: &AuditActor) -> Result<TokenScopeInfo, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let url = with_segments(&api, &["token"])?;
        let response = self.http.get(&url, &borrowed, actor, "Gitea token scopes")?;
        let value: Value = response.json("Gitea token scopes")?;
        Ok(TokenScopeInfo {
            kind: Some("access token".to_owned()),
            scopes: parse_scopes_field(&value, "Gitea token scopes")?,
            ..TokenScopeInfo::default()
        })
    }

    fn validate_write_scopes(&self, source: &Source, _needs_workflow_write: bool) -> Result<(), String> {
        require_known_scopes("Gitea", source)?;
        let info = &source.token_scopes;
        if !info.contains("all") && !info.contains("write:repository") {
            return Err(format!(
                "Gitea token for source {:?} is missing the `write:repository` scope. Current scopes: {}. Update the token and refresh token scopes.",
                source.label,
                format_scopes(&info.scopes)
            ));
        }
        Ok(())
    }

    fn list_issues(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<IssueItem>, ProviderError> {
        if repository.has_issues == Some(false) {
            return Ok(Vec::new());
        }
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
                .append_pair("type", "issues")
                .append_pair("limit", "50")
                .append_pair("page", &page.to_string());
            let Some(response) = self
                .http
                .get_optional(&url, &borrowed, actor, "Gitea list issues", &[403, 404])?
            else {
                break;
            };
            let items = json_array(&response.body, "Gitea list issues")?;
            let count = items.len();
            for item in &items {
                let Some(number) = parse_u64_field(item, "number") else {
                    continue;
                };
                issues.push(IssueItem {
                    number,
                    title: string_field(item, "title").unwrap_or_default(),
                    web_url: string_field(item, "html_url").unwrap_or_default(),
                    labels: parse_labels(item.get("labels")),
                    milestone: parse_milestone(item.get("milestone")),
                    assignees: parse_people(
                        item.get("assignees"),
                        &["login", "username"],
                        &["full_name", "login", "username"],
                    ),
                    created_at: string_field(item, "created_at"),
                });
            }
            if count < 50 || count == 0 || page >= 100 {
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
        if repository.has_pull_requests == Some(false) {
            return Ok(Vec::new());
        }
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
                .append_pair("limit", "50")
                .append_pair("page", &page.to_string());
            let Some(response) =
                self.http
                    .get_optional(&url, &borrowed, actor, "Gitea list pull requests", &[403, 404])?
            else {
                break;
            };
            let items = json_array(&response.body, "Gitea list pull requests")?;
            let count = items.len();
            for item in &items {
                let Some(number) = parse_u64_field(item, "number") else {
                    continue;
                };
                let assignees_known = item.get("assignees").is_some();
                let assignees = parse_people(
                    item.get("assignees"),
                    &["login", "username"],
                    &["full_name", "login", "username"],
                );
                pull_requests.push(PullRequestItem {
                    number,
                    title: string_field(item, "title").unwrap_or_default(),
                    web_url: string_field(item, "html_url").unwrap_or_default(),
                    author: item.get("user").and_then(|user| {
                        parse_person(
                            user,
                            &["login", "username"],
                            &["full_name", "name", "login", "username"],
                        )
                    }),
                    labels: parse_labels(item.get("labels")),
                    milestone: parse_milestone(item.get("milestone")),
                    assignees,
                    assignees_known,
                    approvals: Vec::new(),
                    approvals_known: false,
                    is_draft: item
                        .get("draft")
                        .and_then(Value::as_bool)
                        .or_else(|| item.get("work_in_progress").and_then(Value::as_bool))
                        .unwrap_or(false),
                    target_branch: item
                        .get("base")
                        .and_then(|base| base.get("ref"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| string_field(item, "base_branch"))
                        .unwrap_or_default(),
                    created_at: string_field(item, "created_at").unwrap_or_default(),
                    head_sha: item
                        .get("head")
                        .and_then(|head| string_field(head, "sha"))
                        .unwrap_or_default(),
                    viewed: false,
                    all_files_reviewed: false,
                });
            }
            if count < 50 || count == 0 || page >= 100 {
                break;
            }
            page += 1;
        }
        Ok(pull_requests)
    }

    #[allow(clippy::too_many_lines)]
    fn fetch_pull_request_approvals(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<Vec<Person>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        self.fetch_approvals(&api, &borrowed, repository, number, actor)
    }

    fn fetch_pull_request_assignees(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<Vec<Person>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["pulls", &number_text])?;
        let response = self.http.get(&url, &borrowed, actor, "Gitea pull request assignees")?;
        let value: Value = response.json("Gitea pull request assignees")?;
        Ok(parse_people(
            value.get("assignees"),
            &["login", "username"],
            &["full_name", "login", "username"],
        ))
    }

    #[allow(clippy::too_many_lines)]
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
            .get(&detail_url, &borrowed, actor, "Gitea pull request details")?;
        let meta: Value = response.json("Gitea pull request details")?;
        let mut items = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::repo_api_url(&api, repository, &["pulls", &number_text, "files"])?;
            url.query_pairs_mut()
                .append_pair("limit", "50")
                .append_pair("page", &page.to_string());
            let response = self.http.get(&url, &borrowed, actor, "Gitea pull request files")?;
            let page_items = json_array(&response.body, "Gitea pull request files")?;
            let count = page_items.len();
            items.extend(page_items);
            if count < 50 || page >= 50 {
                break;
            }
            page += 1;
        }
        // Gitea's changed-files endpoint returns metadata without patches. Fetch
        // the raw unified diff endpoint when any file lacks an inline patch.
        let mut diff_sections = BTreeMap::new();
        if items.iter().any(|item| string_field(item, "patch").is_none()) {
            let diff_name = format!("{number_text}.diff");
            let diff_url = Self::repo_api_url(&api, repository, &["pulls", &diff_name])?;
            match self.http.get(&diff_url, &borrowed, actor, "Gitea pull request diff") {
                Ok(diff_response) => diff_sections = parse_gitea_diff(&diff_response.body),
                Err(error) => log::warn!("source-stove: Gitea pull request diff unavailable: {error}"),
            }
        }
        let mut files = Vec::new();
        for item in &items {
            let Some(path) = string_field(item, "filename") else {
                continue;
            };
            let old_path = string_field(item, "previous_filename");
            let status = string_field(item, "status").unwrap_or_else(|| "modified".to_owned());
            let additions = parse_u64_field(item, "additions").unwrap_or(0);
            let deletions = parse_u64_field(item, "deletions").unwrap_or(0);
            let hunk_text = string_field(item, "patch");
            let raw_section = diff_sections
                .get(&path)
                .or_else(|| old_path.as_ref().and_then(|old| diff_sections.get(old)));
            let resolved_patch = if hunk_text.is_some() {
                hunk_text
            } else if let Some(section) = raw_section {
                if section.binary {
                    None
                } else {
                    Some(section.patch.clone())
                }
            } else {
                None
            };
            let state_token = string_field(item, "sha");
            files.push(build_pull_request_file(
                &path,
                old_path.as_deref(),
                &status,
                additions,
                deletions,
                resolved_patch.as_deref(),
                state_token.as_deref(),
            ));
        }
        let merged = meta.get("merged_at").is_some_and(|value| !value.is_null())
            || meta.get("merged").and_then(Value::as_bool).unwrap_or(false);
        let state = if merged {
            "merged".to_owned()
        } else {
            string_field(&meta, "state").unwrap_or_else(|| "open".to_owned())
        };
        let number_text = number.to_string();
        let reviews = self.fetch_gitea_pages(
            &api,
            repository,
            &["pulls", &number_text, "reviews"],
            "Gitea pull request reviews",
            &borrowed,
            actor,
        )?;
        let issue_comments = self.fetch_gitea_pages(
            &api,
            repository,
            &["issues", &number_text, "comments"],
            "Gitea pull request comments",
            &borrowed,
            actor,
        )?;
        let comments = build_gitea_comments(&issue_comments, &reviews);
        let threads = self.fetch_gitea_threads(&api, repository, number, &reviews, &borrowed, actor)?;
        let viewer = self.fetch_current_user(&api, &borrowed, actor);
        Ok(PullRequestDetail {
            number,
            title: string_field(&meta, "title").unwrap_or_default(),
            description: string_field(&meta, "body").unwrap_or_default(),
            description_html: String::new(),
            state,
            draft: meta.get("draft").and_then(Value::as_bool).unwrap_or(false),
            author: meta
                .get("user")
                .and_then(|user| parse_person(user, &["login"], &["full_name", "login"])),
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
            base_sha: meta
                .get("base")
                .and_then(|value| string_field(value, "sha"))
                .unwrap_or_default(),
            head_sha: meta
                .get("head")
                .and_then(|value| string_field(value, "sha"))
                .unwrap_or_default(),
            files,
            comments,
            threads,
            labels: parse_labels(meta.get("labels")),
            available_labels: Vec::new(),
            milestone: parse_milestone(meta.get("milestone")),
            available_milestones: Vec::new(),
            assignees: parse_people(meta.get("assignees"), &["login"], &["full_name", "login"]),
            viewer,
        })
    }

    fn fetch_repository_milestones(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<MilestoneItem>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let items = self.fetch_gitea_pages(
            &api,
            repository,
            &["milestones"],
            "Gitea repository milestones",
            &borrowed,
            actor,
        )?;
        let value = Value::Array(items);
        Ok(parse_milestones(Some(&value)))
    }

    fn update_pull_request_milestone(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        milestone_id: Option<u64>,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        self.set_gitea_issue_milestone(source, repository, number, milestone_id, actor)
    }

    fn update_issue_milestone(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        milestone_id: Option<u64>,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        self.set_gitea_issue_milestone(source, repository, number, milestone_id, actor)
    }

    fn fetch_action_runs(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
        offset: usize,
        limit: usize,
    ) -> Result<super::ActionRunsPage, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let want = offset.saturating_add(limit).clamp(1, 100);
        let mut url = Self::repo_api_url(&api, repository, &["actions", "runs"])?;
        url.query_pairs_mut()
            .append_pair("limit", &want.to_string())
            .append_pair("page", "1");
        let Some(response) = self
            .http
            .get_optional(&url, &borrowed, actor, "Gitea workflow runs", &[403, 404])?
        else {
            return Ok(super::ActionRunsPage {
                runs: Vec::new(),
                total: Some(0),
                has_more: false,
            });
        };
        let value: Value = response.json("Gitea workflow runs")?;
        let total = value.get("total_count").and_then(Value::as_u64);
        let all = value
            .get("workflow_runs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(parse_gitea_action_run)
            .collect::<Vec<_>>();
        let start = offset.min(all.len());
        let end = offset.saturating_add(limit).min(all.len());
        let has_more = total.map_or(all.len() > end, |total| total > end as u64);
        Ok(super::ActionRunsPage {
            runs: all[start..end].to_vec(),
            total,
            has_more,
        })
    }

    fn fetch_action_jobs(
        &self,
        source: &Source,
        repository: &Repository,
        run_id: &str,
        actor: &AuditActor,
    ) -> Result<Vec<super::ActionJob>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut url = Self::repo_api_url(&api, repository, &["actions", "runs", run_id, "jobs"])?;
        url.query_pairs_mut()
            .append_pair("limit", "100")
            .append_pair("page", "1");
        let Some(response) = self
            .http
            .get_optional(&url, &borrowed, actor, "Gitea workflow jobs", &[403, 404])?
        else {
            return Ok(Vec::new());
        };
        let value: Value = response.json("Gitea workflow jobs")?;
        Ok(value
            .get("jobs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(parse_gitea_action_job)
            .collect())
    }

    fn retry_action_run(
        &self,
        source: &Source,
        repository: &Repository,
        run_id: &str,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let url = Self::repo_api_url(&api, repository, &["actions", "runs", run_id, "rerun-failed-jobs"])?;
        self.http.post_json_accepted(
            &url,
            &borrowed,
            &serde_json::json!({}),
            actor,
            "Gitea rerun failed workflow jobs",
            &[],
        )?;
        Ok(())
    }

    fn retry_action_job(
        &self,
        source: &Source,
        repository: &Repository,
        run_id: &str,
        job_id: &str,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let url = Self::repo_api_url(&api, repository, &["actions", "runs", run_id, "jobs", job_id, "rerun"])?;
        self.http.post_json_accepted(
            &url,
            &borrowed,
            &serde_json::json!({}),
            actor,
            "Gitea rerun workflow job",
            &[],
        )?;
        Ok(())
    }

    fn fetch_repository_labels(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<LabelItem>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let items = self.fetch_gitea_pages(
            &api,
            repository,
            &["labels"],
            "Gitea repository labels",
            &borrowed,
            actor,
        )?;
        let value = Value::Array(items);
        Ok(parse_labels(Some(&value)))
    }

    fn update_pull_request_labels(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        labels: &[String],
        actor: &AuditActor,
    ) -> Result<Vec<LabelItem>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["issues", &number_text, "labels"])?;
        let payload = serde_json::json!({"labels": labels});
        let response = self.http.put_json_accepted(
            &url,
            &borrowed,
            &payload,
            actor,
            "Gitea update pull request labels",
            &[],
        )?;
        let value: Value = response.json("Gitea update pull request labels")?;
        Ok(parse_labels(Some(&value)))
    }

    fn update_issue_labels(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        labels: &[String],
        actor: &AuditActor,
    ) -> Result<Vec<LabelItem>, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["issues", &number_text, "labels"])?;
        let payload = serde_json::json!({"labels": labels});
        let response =
            self.http
                .put_json_accepted(&url, &borrowed, &payload, actor, "Gitea update issue labels", &[])?;
        let value: Value = response.json("Gitea update issue labels")?;
        Ok(parse_labels(Some(&value)))
    }

    fn update_pull_request_title(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        title: &str,
        actor: &AuditActor,
    ) -> Result<String, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["pulls", &number_text])?;
        let payload = serde_json::json!({"title": title});
        let response =
            self.http
                .patch_json_accepted(&url, &borrowed, &payload, actor, "Gitea update pull request title", &[])?;
        let value: Value = response.json("Gitea update pull request title")?;
        Ok(string_field(&value, "title").unwrap_or_else(|| title.to_owned()))
    }

    fn update_issue_title(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        title: &str,
        actor: &AuditActor,
    ) -> Result<String, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["issues", &number_text])?;
        let payload = serde_json::json!({"title": title});
        let response =
            self.http
                .patch_json_accepted(&url, &borrowed, &payload, actor, "Gitea update issue title", &[])?;
        let value: Value = response.json("Gitea update issue title")?;
        Ok(string_field(&value, "title").unwrap_or_else(|| title.to_owned()))
    }

    fn fetch_file_bytes(
        &self,
        source: &Source,
        repository: &Repository,
        path: &str,
        git_ref: &str,
        actor: &AuditActor,
    ) -> Result<Vec<u8>, ProviderError> {
        let api = Self::api_base(source)?;
        let mut headers = Self::headers(source);
        headers[1] = ("Accept", "*/*".to_owned());
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut tail = vec!["raw"];
        tail.extend(path.split('/'));
        let mut url = Self::repo_api_url(&api, repository, &tail)?;
        url.query_pairs_mut().append_pair("ref", git_ref);
        let bytes = self.http.get_bytes(&url, &borrowed, actor, "Gitea repository file")?;
        if !bytes.is_empty() {
            return Ok(bytes);
        }
        self.fetch_file_contents_fallback(&api, repository, path, git_ref, &borrowed, actor)
    }

    fn assign_pull_request_to_self(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let viewer = self
            .fetch_current_user(&api, &borrowed, actor)
            .ok_or_else(|| ProviderError("Gitea current user: unavailable".to_owned()))?;
        if viewer.username.is_empty() {
            return Err(ProviderError("Gitea current user: missing login".to_owned()));
        }
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["issues", &number_text, "assignees"])?;
        let payload = serde_json::json!({"assignees": [viewer.username]});
        self.http
            .post_json_accepted(&url, &borrowed, &payload, actor, "Gitea assign pull request", &[])?;
        Ok(())
    }

    fn submit_pull_request_review(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        action: &str,
        body: &str,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["pulls", &number_text, "reviews"])?;
        let event = match action {
            "approve" => "APPROVED",
            "comment" => "COMMENT",
            "reject" => "REQUEST_CHANGES",
            _ => return Err(ProviderError(format!("invalid review action `{action}`"))),
        };
        let payload = serde_json::json!({ "body": body, "event": event });
        let result = self.http.post_json_accepted(
            &url,
            &borrowed,
            &payload,
            actor,
            "Gitea submit pull request review",
            &[],
        );
        if let Err(error) = result {
            let message = error.to_string();
            if message.contains("can't submit review for a closed or merged PR") {
                return Err(ProviderError(
                    "Gitea only accepts comment reviews on a closed or merged pull request".to_owned(),
                ));
            }
            return Err(error);
        }
        Ok(())
    }

    fn match_email(&self, headers: &EmailHeaders) -> Option<EmailSignal> {
        let repo_path = headers
            .get("x-gitea-repository-path")
            .map(str::trim)
            .filter(|value| !value.is_empty())?
            .to_owned();
        let issue_link = headers.get("x-gitea-issue-link");
        let event_header = headers.get("x-gitea-event").map(str::to_owned);
        let reason = headers.get("x-gitea-reason").map(str::to_owned);
        let kind = issue_link.and_then(gitea_link_kind).or_else(|| {
            let label = event_header.as_deref().or(reason.as_deref())?.to_ascii_lowercase();
            if label == "pull" || label.contains("pull_request") || label.contains("pull request") {
                Some(EmailEventKind::PullRequest)
            } else if label.contains("issue") {
                Some(EmailEventKind::Issue)
            } else {
                None
            }
        });
        let number = issue_link.and_then(trailing_path_number).or_else(|| {
            headers
                .get("x-gitea-issue-id")
                .and_then(|value| value.trim().parse::<u64>().ok())
        });
        let instance = headers
            .get("x-gitea-repository-link")
            .and_then(host_from_value)
            .or_else(|| issue_link.and_then(host_from_value))
            .or_else(|| headers.get("list-id").and_then(host_from_list_id))
            .unwrap_or_default();
        let event_type = event_header.or(reason);
        Some(EmailSignal {
            provider: "gitea".to_owned(),
            repo_path,
            instance,
            event_type,
            kind,
            number,
        })
    }
}

impl GiteaProvider {
    fn fetch_file_contents_fallback(
        &self,
        api: &Url,
        repository: &Repository,
        path: &str,
        git_ref: &str,
        headers: &[(&str, &str)],
        actor: &AuditActor,
    ) -> Result<Vec<u8>, ProviderError> {
        use base64::Engine as _;

        let mut tail = vec!["contents"];
        tail.extend(path.split('/'));
        let mut url = Self::repo_api_url(api, repository, &tail)?;
        url.query_pairs_mut().append_pair("ref", git_ref);
        let response = self.http.get(&url, headers, actor, "Gitea repository file content")?;
        let value: serde_json::Value = response.json("Gitea repository file content")?;
        let encoded = string_field(&value, "content")
            .ok_or_else(|| ProviderError("Gitea repository file content: missing content field".to_owned()))?;
        let compact = encoded
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect::<String>();
        base64::engine::general_purpose::STANDARD
            .decode(compact.as_bytes())
            .map_err(|error| ProviderError(format!("Gitea repository file content: invalid base64: {error}")))
    }
}

fn build_gitea_comments(issue_comments: &[Value], reviews: &[Value]) -> Vec<PullRequestComment> {
    let mut comments = Vec::new();
    for item in issue_comments {
        if let Some(comment) = parse_gitea_comment(item, "comment", None) {
            comments.push(comment);
        }
    }
    for item in reviews {
        let state = string_field(item, "state").unwrap_or_default();
        if state.eq_ignore_ascii_case("PENDING") {
            continue;
        }
        if string_field(item, "body").is_none_or(|body| body.trim().is_empty()) {
            continue;
        }
        if let Some(comment) = parse_gitea_comment(item, "review", Some(state.to_ascii_lowercase())) {
            comments.push(comment);
        }
    }
    sort_pull_request_comments(&mut comments);
    comments
}

fn parse_gitea_comment(item: &Value, kind: &str, state: Option<String>) -> Option<PullRequestComment> {
    let id = optional_id_string(item)?;
    let body = string_field(item, "body").unwrap_or_default();
    if body.trim().is_empty() {
        return None;
    }
    Some(PullRequestComment {
        id,
        author: item
            .get("user")
            .and_then(|user| parse_person(user, &["login"], &["full_name", "login"])),
        body_html: render_comment_html(&body, None),
        body,
        created_at: string_field(item, "submitted_at").or_else(|| string_field(item, "created_at")),
        updated_at: string_field(item, "updated_at"),
        web_url: string_field(item, "html_url"),
        kind: kind.to_owned(),
        state,
        reply_to_id: None,
    })
}

fn gitea_link_kind(link: &str) -> Option<EmailEventKind> {
    let url = Url::parse(link.trim().trim_matches(['<', '>'])).ok()?;
    for segment in url.path_segments()? {
        match segment.to_ascii_lowercase().as_str() {
            "pulls" | "pull" => return Some(EmailEventKind::PullRequest),
            "issues" | "issue" => return Some(EmailEventKind::Issue),
            _ => {}
        }
    }
    None
}

#[derive(Clone)]
struct GiteaDiffSection {
    patch: String,
    binary: bool,
}

fn gitea_diff_path(raw: &str) -> Option<String> {
    let raw = raw.split('\t').next().unwrap_or(raw).trim();
    if raw == "/dev/null" || raw.is_empty() {
        return None;
    }
    let raw = raw.trim_matches('"');
    let raw = raw.strip_prefix("a/").or_else(|| raw.strip_prefix("b/")).unwrap_or(raw);
    Some(raw.to_owned())
}

fn parse_gitea_diff(text: &str) -> BTreeMap<String, GiteaDiffSection> {
    let mut result = BTreeMap::new();
    let mut section: Vec<&str> = Vec::new();
    let flush = |lines: &[&str], result: &mut BTreeMap<String, GiteaDiffSection>| {
        if lines.is_empty() {
            return;
        }
        let mut old_path = None;
        let mut new_path = None;
        let mut hunk_start = None;
        let mut binary = false;
        for (index, line) in lines.iter().enumerate() {
            if let Some(rest) = line.strip_prefix("--- ") {
                old_path = gitea_diff_path(rest);
            } else if let Some(rest) = line.strip_prefix("+++ ") {
                new_path = gitea_diff_path(rest);
            } else if line.starts_with("@@") {
                hunk_start = Some(index);
                break;
            } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                binary = true;
            }
        }
        let patch = if binary {
            String::new()
        } else if let Some(start) = hunk_start {
            let mut body = lines[start..].join("\n");
            body.push('\n');
            body
        } else {
            String::new()
        };
        let section = GiteaDiffSection { patch, binary };
        let key = new_path.or_else(|| old_path.clone());
        if let Some(key) = key {
            result.insert(key, section.clone());
        }
        if let Some(old) = old_path {
            result.insert(old, section);
        }
    };
    for line in text.lines() {
        if line.starts_with("diff --git ") {
            flush(&section, &mut result);
            section = vec![line];
        } else {
            section.push(line);
        }
    }
    flush(&section, &mut result);
    result
}

fn parse_gitea_repo(item: &Value, source: &Source) -> Result<RemoteRepository, ProviderError> {
    let context = "Gitea list repositories";
    let path = required_str(item, "full_name", context)?;
    let name = optional_str(item, "name")
        .or_else(|| path.rsplit('/').next().map(str::to_owned))
        .unwrap_or_else(|| path.clone());
    let web_url =
        optional_str(item, "html_url").unwrap_or_else(|| format!("{}/{}", source.base_url.trim_end_matches('/'), path));
    let pull_requests_url = format!("{}/pulls", web_url.trim_end_matches('/'));
    let archived = item
        .get("archived")
        .and_then(Value::as_bool)
        .or_else(|| item.get("is_archived").and_then(Value::as_bool))
        .unwrap_or(false);
    let has_issues = item.get("has_issues").and_then(Value::as_bool);
    let has_pull_requests = item.get("has_pull_requests").and_then(Value::as_bool);
    let has_actions = item.get("has_actions").and_then(Value::as_bool);
    let open_issues = item.get("open_issues_count").and_then(Value::as_u64);
    let open_prs = item.get("open_pr_counter").and_then(Value::as_u64);
    let open_issues_count = match (open_issues, open_prs) {
        (Some(issues), Some(prs)) => Some(issues.saturating_add(prs)),
        _ if has_issues == Some(false) && has_pull_requests == Some(false) => Some(0),
        _ => None,
    };
    Ok(RemoteRepository {
        external_id: id_string(item, context)?,
        path,
        name,
        description: optional_str(item, "description"),
        web_url,
        pull_requests_url,
        default_branch: optional_str(item, "default_branch"),
        archived,
        has_issues,
        has_pull_requests,
        has_actions,
        open_issues_count,
    })
}

impl GiteaProvider {
    fn set_gitea_issue_milestone(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        milestone_id: Option<u64>,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["issues", &number_text])?;
        let payload = serde_json::json!({"milestone": milestone_id.unwrap_or(0)});
        let _ = self
            .http
            .patch_json_accepted(&url, &borrowed, &payload, actor, "Gitea update milestone", &[])?;
        Ok(())
    }
}

fn parse_gitea_action_run(item: &Value) -> super::ActionRun {
    let id = item.get("id").map_or_else(|| "0".to_owned(), ToString::to_string);
    let conclusion = string_field(item, "conclusion").filter(|value| !value.is_empty());
    let status =
        super::normalize_action_status(&string_field(item, "status").unwrap_or_default(), conclusion.as_deref());
    let number = item.get("run_number").and_then(Value::as_u64).unwrap_or(0);
    let workflow_name = string_field(item, "path").unwrap_or_else(|| "Workflow run".to_owned());
    let title = string_field(item, "display_title")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| workflow_name.clone());
    let pull_request_number = item
        .get("pull_requests")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|pr| pr.get("number"))
        .and_then(Value::as_u64);
    super::ActionRun {
        id,
        number,
        title,
        workflow_name,
        status,
        conclusion,
        branch: optional_str(item, "head_branch"),
        commit_sha: optional_str(item, "head_sha"),
        event: optional_str(item, "event"),
        web_url: string_field(item, "html_url").unwrap_or_default(),
        created_at: optional_str(item, "created_at"),
        updated_at: optional_str(item, "updated_at"),
        actor: item.get("actor").and_then(|user| {
            parse_person(
                user,
                &["login", "username"],
                &["name", "full_name", "login", "username"],
            )
        }),
        pull_request_number,
    }
}

fn parse_gitea_action_job(item: &Value) -> super::ActionJob {
    let name = string_field(item, "name").unwrap_or_else(|| "job".to_owned());
    let conclusion = string_field(item, "conclusion").filter(|value| !value.is_empty());
    let status =
        super::normalize_action_status(&string_field(item, "status").unwrap_or_default(), conclusion.as_deref());
    let steps = item
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|step| {
            let conclusion = string_field(step, "conclusion").filter(|value| !value.is_empty());
            super::ActionStep {
                name: string_field(step, "name").unwrap_or_default(),
                status: super::normalize_action_status(
                    &string_field(step, "status").unwrap_or_default(),
                    conclusion.as_deref(),
                ),
                conclusion,
            }
        })
        .collect();
    super::ActionJob {
        id: item.get("id").map_or_else(|| "0".to_owned(), ToString::to_string),
        stage: name.clone(),
        name,
        status,
        web_url: optional_str(item, "html_url"),
        steps,
    }
}
