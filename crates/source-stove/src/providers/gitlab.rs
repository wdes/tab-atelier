// SPDX-License-Identifier: MPL-2.0

//! GitLab provider layer, including self-managed GitLab hosts.

use std::sync::Arc;

use serde_json::Value;
use url::Url;

use super::http::{self, OutboundHttp, parse_base, with_segments};
use super::{
    EmailEventKind, EmailHeaders, EmailSignal, IssueItem, LabelItem, MilestoneItem, Person, Provider, ProviderCounts,
    ProviderDescriptor, ProviderError, PullRequestComment, PullRequestDetail, PullRequestItem, PullRequestThread,
    RemoteRepository, build_pull_request_file, count_patch_lines, format_scopes, host_from_list_id,
    host_from_message_id, host_from_value, id_string, json_array, optional_id_string, optional_str, parse_labels,
    parse_milestone, parse_milestones, parse_people, parse_person, parse_scopes_field, parse_u64_field,
    render_comment_html, require_known_scopes, required_str, sort_pull_request_comments, sort_pull_request_threads,
    string_field,
};
use crate::audit::{AuditActor, AuditLog};
use crate::data::{Repository, Source, TokenScopeInfo};

pub struct GitLabProvider {
    http: OutboundHttp,
}

impl GitLabProvider {
    pub fn new(audit: Arc<AuditLog>, quota_sink: Option<http::QuotaSink>) -> Self {
        Self {
            http: OutboundHttp::new("gitlab", audit, quota_sink),
        }
    }

    fn headers(source: &Source) -> [(&'static str, String); 2] {
        [
            ("PRIVATE-TOKEN", source.token.trim().to_owned()),
            ("Accept", "application/json".to_owned()),
        ]
    }

    fn project_api_url(api: &Url, repository: &Repository, tail: &[&str]) -> Result<Url, ProviderError> {
        let mut segments = vec!["projects", repository.external_id.as_str()];
        segments.extend_from_slice(tail);
        with_segments(api, &segments)
    }

    fn fetch_approvals(
        &self,
        api: &Url,
        headers: &[(&str, &str)],
        repository: &Repository,
        iid: u64,
        actor: &AuditActor,
    ) -> Result<Vec<super::Person>, ProviderError> {
        let iid_text = iid.to_string();
        let url = Self::project_api_url(api, repository, &["merge_requests", &iid_text, "approvals"])?;
        let Some(response) =
            self.http
                .get_optional(&url, headers, actor, "GitLab merge request approvals", &[403, 404])?
        else {
            return Ok(Vec::new());
        };
        let value: Value = response.json("GitLab merge request approvals")?;
        let Some(entries) = value.get("approved_by").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        let mut people = Vec::new();
        for entry in entries {
            let user = entry.get("user").unwrap_or(entry);
            if let Some(person) = parse_person(user, &["username"], &["name", "username"])
                && !people
                    .iter()
                    .any(|known: &super::Person| known.username == person.username)
            {
                people.push(person);
            }
        }
        Ok(people)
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
        actor: &AuditActor,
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
        let response = self.http.get(&url, &borrowed, actor, context)?;
        response
            .header("x-total")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .ok_or_else(|| ProviderError(format!("{context}: missing X-Total header")))
    }
}

impl GitLabProvider {
    fn fetch_current_user(&self, api: &Url, headers: &[(&str, &str)], actor: &AuditActor) -> Option<Person> {
        let url = with_segments(api, &["user"]).ok()?;
        let response = self
            .http
            .get_optional(&url, headers, actor, "GitLab current user", &[403, 404])
            .ok()
            .flatten()?;
        let value = response.json::<Value>("GitLab current user").ok()?;
        parse_person(&value, &["username"], &["name", "username"])
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn fetch_gitlab_discussions(
        &self,
        api: &Url,
        headers: &[(&str, &str)],
        repository: &Repository,
        number: u64,
        mr_web_url: &str,
        actor: &AuditActor,
    ) -> Result<(Vec<PullRequestComment>, Vec<PullRequestThread>), ProviderError> {
        let number_text = number.to_string();
        let mut comments = Vec::new();
        let mut threads = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::project_api_url(api, repository, &["merge_requests", &number_text, "discussions"])?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let Some(response) =
                self.http
                    .get_optional(&url, headers, actor, "GitLab merge request discussions", &[403, 404])?
            else {
                break;
            };
            let discussions = json_array(&response.body, "GitLab merge request discussions")?;
            let count = discussions.len();
            for (index, discussion) in discussions.iter().enumerate() {
                let discussion_id =
                    string_field(discussion, "id").unwrap_or_else(|| format!("gitlab-discussion-{page}-{index}"));
                let notes = discussion
                    .get("notes")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                let active_notes = notes
                    .iter()
                    .filter(|note| {
                        !note.get("system").and_then(Value::as_bool).unwrap_or(false)
                            && string_field(note, "body").is_some_and(|body| !body.trim().is_empty())
                    })
                    .collect::<Vec<_>>();
                if active_notes.is_empty() {
                    continue;
                }
                let is_thread = active_notes
                    .iter()
                    .any(|note| note.get("position").is_some_and(Value::is_object));
                if !is_thread {
                    let root_id = active_notes.first().and_then(|note| optional_id_string(note));
                    for (note_index, note) in active_notes.iter().enumerate() {
                        if let Some(mut comment) = parse_gitlab_note(note, "comment", None, mr_web_url) {
                            if note_index > 0 {
                                comment.reply_to_id.clone_from(&root_id);
                            }
                            comments.push(comment);
                        }
                    }
                    continue;
                }
                let mut thread_comments = Vec::new();
                let mut path = String::new();
                let mut line = None;
                let mut side = None;
                for note in &active_notes {
                    if let Some(comment) = parse_gitlab_note(note, "review_comment", None, mr_web_url) {
                        thread_comments.push(comment);
                    }
                    if let Some(position) = note.get("position").filter(|value| value.is_object()) {
                        if path.is_empty() {
                            path = string_field(position, "new_path")
                                .or_else(|| string_field(position, "old_path"))
                                .unwrap_or_default();
                        }
                        let new_line = parse_u64_field(position, "new_line").filter(|value| *value > 0);
                        let old_line = parse_u64_field(position, "old_line").filter(|value| *value > 0);
                        if line.is_none() {
                            line = new_line.or(old_line);
                        }
                        if side.is_none() {
                            side = if new_line.is_some() {
                                Some("new".to_owned())
                            } else if old_line.is_some() {
                                Some("old".to_owned())
                            } else {
                                None
                            };
                        }
                    }
                }
                if thread_comments.is_empty() {
                    continue;
                }
                let resolvable = active_notes
                    .iter()
                    .filter(|note| note.get("resolvable").and_then(Value::as_bool) == Some(true))
                    .collect::<Vec<_>>();
                let resolved = !resolvable.is_empty()
                    && resolvable
                        .iter()
                        .all(|note| note.get("resolved").and_then(Value::as_bool).unwrap_or(false));
                sort_pull_request_comments(&mut thread_comments);
                threads.push(PullRequestThread {
                    id: discussion_id,
                    resolved,
                    outdated: false,
                    path: if path.is_empty() { "(file)".to_owned() } else { path },
                    line,
                    side,
                    diff_hunk: None,
                    diff_hunk_html: String::new(),
                    comments: thread_comments,
                });
            }
            if count < 100 || page >= 30 {
                break;
            }
            page += 1;
        }
        sort_pull_request_comments(&mut comments);
        sort_pull_request_threads(&mut threads);
        Ok((comments, threads))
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

    fn list_repositories(&self, source: &Source, actor: &AuditActor) -> Result<Vec<RemoteRepository>, ProviderError> {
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
            let response = self.http.get(&url, &borrowed, actor, "GitLab list projects")?;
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

    fn fetch_counts(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<ProviderCounts, ProviderError> {
        let issues = self.count_from_header(source, repository, "issues", "GitLab issue count", actor)?;
        let open_prs = self.count_from_header(
            source,
            repository,
            "merge_requests",
            "GitLab merge request count",
            actor,
        )?;
        Ok(ProviderCounts { issues, open_prs })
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
        let self_url = with_segments(&api, &["personal_access_tokens", "self"])?;
        if let Some(response) =
            self.http
                .get_optional(&self_url, &borrowed, actor, "GitLab token scopes", &[403, 404])?
        {
            let value: Value = response.json("GitLab token scopes")?;
            return Ok(TokenScopeInfo {
                kind: Some("personal access token".to_owned()),
                scopes: parse_scopes_field(&value, "GitLab token scopes")?,
                ..TokenScopeInfo::default()
            });
        }
        let info_url = with_segments(&api, &["oauth", "token", "info"])?;
        let Some(response) =
            self.http
                .get_optional(&info_url, &borrowed, actor, "GitLab OAuth token scopes", &[403, 404])?
        else {
            return Err(ProviderError(
                "GitLab token scope endpoints returned 403/404; the host may be too old or the token type is unsupported"
                    .to_owned(),
            ));
        };
        let value: Value = response.json("GitLab OAuth token scopes")?;
        Ok(TokenScopeInfo {
            kind: Some("oauth".to_owned()),
            scopes: parse_scopes_field(&value, "GitLab OAuth token scopes")?,
            ..TokenScopeInfo::default()
        })
    }

    fn validate_write_scopes(&self, source: &Source, _needs_workflow_write: bool) -> Result<(), String> {
        require_known_scopes("GitLab", source)?;
        let info = &source.token_scopes;
        if !info.contains("api") {
            return Err(format!(
                "GitLab token for source {:?} is missing the `api` scope. Current scopes: {}. Update the token and refresh token scopes.",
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
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut issues = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::project_api_url(&api, repository, &["issues"])?;
            url.query_pairs_mut()
                .append_pair("state", "opened")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let response = self.http.get(&url, &borrowed, actor, "GitLab list issues")?;
            let items = json_array(&response.body, "GitLab list issues")?;
            let count = items.len();
            for item in &items {
                let Some(number) = parse_u64_field(item, "iid").or_else(|| parse_u64_field(item, "number")) else {
                    continue;
                };
                let mut assignees = parse_people(item.get("assignees"), &["username"], &["name", "username"]);
                if assignees.is_empty() {
                    assignees = parse_people(item.get("assignee"), &["username"], &["name", "username"]);
                }
                issues.push(IssueItem {
                    number,
                    title: string_field(item, "title").unwrap_or_default(),
                    web_url: string_field(item, "web_url").unwrap_or_default(),
                    labels: parse_labels(item.get("labels")),
                    milestone: parse_milestone(item.get("milestone")),
                    assignees,
                    created_at: string_field(item, "created_at"),
                });
            }
            let next = response
                .header("x-next-page")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|value| *value <= 100);
            let Some(next_page) = next.or_else(|| (count == 100 && page < 100).then_some(page + 1)) else {
                break;
            };
            page = next_page;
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
            let mut url = Self::project_api_url(&api, repository, &["merge_requests"])?;
            url.query_pairs_mut()
                .append_pair("state", "opened")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let response = self.http.get(&url, &borrowed, actor, "GitLab list merge requests")?;
            let items = json_array(&response.body, "GitLab list merge requests")?;
            let count = items.len();
            for item in &items {
                let Some(number) = parse_u64_field(item, "iid").or_else(|| parse_u64_field(item, "number")) else {
                    continue;
                };
                let assignees_known = item.get("assignees").is_some() || item.get("assignee").is_some();
                let mut assignees = parse_people(item.get("assignees"), &["username"], &["name", "username"]);
                if assignees.is_empty() {
                    assignees = parse_people(item.get("assignee"), &["username"], &["name", "username"]);
                }
                let is_draft = item
                    .get("draft")
                    .and_then(Value::as_bool)
                    .or_else(|| item.get("work_in_progress").and_then(Value::as_bool))
                    .unwrap_or(false);
                pull_requests.push(PullRequestItem {
                    number,
                    title: string_field(item, "title").unwrap_or_default(),
                    web_url: string_field(item, "web_url").unwrap_or_default(),
                    author: item
                        .get("author")
                        .and_then(|author| parse_person(author, &["username"], &["name", "username"])),
                    labels: parse_labels(item.get("labels")),
                    milestone: parse_milestone(item.get("milestone")),
                    assignees,
                    assignees_known,
                    approvals: Vec::new(),
                    approvals_known: false,
                    is_draft,
                    target_branch: string_field(item, "target_branch").unwrap_or_default(),
                    created_at: string_field(item, "created_at").unwrap_or_default(),
                    head_sha: item
                        .get("diff_refs")
                        .and_then(|diff_refs| string_field(diff_refs, "head_sha"))
                        .or_else(|| string_field(item, "sha"))
                        .unwrap_or_default(),
                    viewed: false,
                    all_files_reviewed: false,
                });
            }
            let next = response
                .header("x-next-page")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|value| *value <= 100);
            let Some(next_page) = next.or_else(|| (count == 100 && page < 100).then_some(page + 1)) else {
                break;
            };
            page = next_page;
        }
        Ok(pull_requests)
    }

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
        let url = Self::project_api_url(&api, repository, &["merge_requests", &number_text])?;
        let response = self
            .http
            .get(&url, &borrowed, actor, "GitLab merge request assignees")?;
        let value: Value = response.json("GitLab merge request assignees")?;
        let mut assignees = parse_people(value.get("assignees"), &["username"], &["name", "username"]);
        if assignees.is_empty() {
            assignees = parse_people(value.get("assignee"), &["username"], &["name", "username"]);
        }
        Ok(assignees)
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
        let detail_url = Self::project_api_url(&api, repository, &["merge_requests", &number_text])?;
        let response = self
            .http
            .get(&detail_url, &borrowed, actor, "GitLab merge request details")?;
        let meta: Value = response.json("GitLab merge request details")?;
        let state_token = meta
            .get("diff_refs")
            .and_then(|diff_refs| string_field(diff_refs, "head_sha"))
            .or_else(|| string_field(&meta, "sha"));
        let mut files = Vec::new();
        let mut page = 1_u32;
        let mut used_changes = false;
        loop {
            let mut url = Self::project_api_url(&api, repository, &["merge_requests", &number_text, "diffs"])?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let Some(response) =
                self.http
                    .get_optional(&url, &borrowed, actor, "GitLab merge request diffs", &[404])?
            else {
                used_changes = true;
                break;
            };
            let items = json_array(&response.body, "GitLab merge request diffs")?;
            let count = items.len();
            append_gitlab_files(&items, &mut files, state_token.as_deref());
            if count < 100 || page >= 50 {
                break;
            }
            page += 1;
        }
        if used_changes || (files.is_empty() && page > 1) {
            let changes_url = Self::project_api_url(&api, repository, &["merge_requests", &number_text, "changes"])?;
            let response = self
                .http
                .get(&changes_url, &borrowed, actor, "GitLab merge request changes")?;
            let value: Value = response.json("GitLab merge request changes")?;
            if let Some(items) = value.get("changes").and_then(Value::as_array) {
                append_gitlab_files(items, &mut files, state_token.as_deref());
            }
        }
        let state = match string_field(&meta, "state").as_deref() {
            Some("opened") | None => "open".to_owned(),
            Some(other) => other.to_owned(),
        };
        let draft = meta.get("draft").and_then(Value::as_bool).unwrap_or(false)
            || meta.get("work_in_progress").and_then(Value::as_bool).unwrap_or(false);
        let base_sha = meta
            .get("diff_refs")
            .and_then(|diff_refs| string_field(diff_refs, "base_sha"))
            .unwrap_or_default();
        let head_sha = meta
            .get("diff_refs")
            .and_then(|diff_refs| string_field(diff_refs, "head_sha"))
            .or_else(|| string_field(&meta, "sha"))
            .unwrap_or_default();
        let web_url = string_field(&meta, "web_url").unwrap_or_default();
        let (comments, threads) =
            self.fetch_gitlab_discussions(&api, &borrowed, repository, number, &web_url, actor)?;
        let viewer = self.fetch_current_user(&api, &borrowed, actor);
        Ok(PullRequestDetail {
            number,
            title: string_field(&meta, "title").unwrap_or_default(),
            description: string_field(&meta, "description").unwrap_or_default(),
            description_html: String::new(),
            state,
            draft,
            author: meta
                .get("author")
                .and_then(|author| parse_person(author, &["username"], &["name", "username"])),
            source_branch: string_field(&meta, "source_branch").unwrap_or_default(),
            target_branch: string_field(&meta, "target_branch").unwrap_or_default(),
            created_at: string_field(&meta, "created_at"),
            updated_at: string_field(&meta, "updated_at"),
            web_url,
            base_sha,
            head_sha,
            files,
            comments,
            threads,
            labels: parse_labels(meta.get("labels")),
            available_labels: Vec::new(),
            milestone: parse_milestone(meta.get("milestone")),
            available_milestones: Vec::new(),
            assignees: parse_people(meta.get("assignees"), &["username"], &["name", "username"]),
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
        let mut items = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::project_api_url(&api, repository, &["milestones"])?;
            url.query_pairs_mut()
                .append_pair("state", "all")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let Some(response) =
                self.http
                    .get_optional(&url, &borrowed, actor, "GitLab repository milestones", &[403, 404])?
            else {
                break;
            };
            let page_items = json_array(&response.body, "GitLab repository milestones")?;
            let count = page_items.len();
            items.extend(page_items);
            if count < 100 || page >= 30 {
                break;
            }
            page += 1;
        }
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
        self.set_gitlab_milestone(source, repository, "merge_requests", number, milestone_id, actor)
    }

    fn update_issue_milestone(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        milestone_id: Option<u64>,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        self.set_gitlab_milestone(source, repository, "issues", number, milestone_id, actor)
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
        let mut url = Self::project_api_url(&api, repository, &["pipelines"])?;
        url.query_pairs_mut()
            .append_pair("per_page", &want.to_string())
            .append_pair("page", "1");
        let Some(response) = self
            .http
            .get_optional(&url, &borrowed, actor, "GitLab pipelines", &[403, 404])?
        else {
            return Ok(super::ActionRunsPage {
                runs: Vec::new(),
                total: Some(0),
                has_more: false,
            });
        };
        let items = json_array(&response.body, "GitLab pipelines")?;
        let all = items.iter().filter_map(parse_gitlab_action_run).collect::<Vec<_>>();
        let start = offset.min(all.len());
        let end = offset.saturating_add(limit).min(all.len());
        let has_more = all.len() > end || (all.len() >= want && end == want);
        Ok(super::ActionRunsPage {
            runs: all[start..end].to_vec(),
            total: None,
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
        let mut url = Self::project_api_url(&api, repository, &["pipelines", run_id, "jobs"])?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let Some(response) = self
            .http
            .get_optional(&url, &borrowed, actor, "GitLab pipeline jobs", &[403, 404])?
        else {
            return Ok(Vec::new());
        };
        let items = json_array(&response.body, "GitLab pipeline jobs")?;
        Ok(items.iter().filter_map(parse_gitlab_action_job).collect())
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
        let url = Self::project_api_url(&api, repository, &["pipelines", run_id, "retry"])?;
        self.http.post_json_accepted(
            &url,
            &borrowed,
            &serde_json::json!({}),
            actor,
            "GitLab retry failed pipeline jobs",
            &[],
        )?;
        Ok(())
    }

    fn retry_action_job(
        &self,
        source: &Source,
        repository: &Repository,
        _run_id: &str,
        job_id: &str,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let url = Self::project_api_url(&api, repository, &["jobs", job_id, "retry"])?;
        self.http.post_json_accepted(
            &url,
            &borrowed,
            &serde_json::json!({}),
            actor,
            "GitLab retry pipeline job",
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
        let mut items = Vec::new();
        let mut page = 1_u32;
        loop {
            let mut url = Self::project_api_url(&api, repository, &["labels"])?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let Some(response) =
                self.http
                    .get_optional(&url, &borrowed, actor, "GitLab repository labels", &[403, 404])?
            else {
                break;
            };
            let page_items = json_array(&response.body, "GitLab repository labels")?;
            let count = page_items.len();
            items.extend(page_items);
            if count < 100 || page >= 30 {
                break;
            }
            page += 1;
        }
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
        let url = Self::project_api_url(&api, repository, &["merge_requests", &number_text])?;
        let payload = serde_json::json!({"labels": labels.join(",")});
        let response = self.http.put_json_accepted(
            &url,
            &borrowed,
            &payload,
            actor,
            "GitLab update merge request labels",
            &[],
        )?;
        let value: Value = response.json("GitLab update merge request labels")?;
        Ok(parse_labels(value.get("labels")))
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
        let url = Self::project_api_url(&api, repository, &["issues", &number_text])?;
        let payload = serde_json::json!({"labels": labels.join(",")});
        let response =
            self.http
                .put_json_accepted(&url, &borrowed, &payload, actor, "GitLab update issue labels", &[])?;
        let value: Value = response.json("GitLab update issue labels")?;
        Ok(parse_labels(value.get("labels")))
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
        let url = Self::project_api_url(&api, repository, &["merge_requests", &number_text])?;
        let payload = serde_json::json!({"title": title});
        let response = self.http.put_json_accepted(
            &url,
            &borrowed,
            &payload,
            actor,
            "GitLab update merge request title",
            &[],
        )?;
        let value: Value = response.json("GitLab update merge request title")?;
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
        let url = Self::project_api_url(&api, repository, &["issues", &number_text])?;
        let payload = serde_json::json!({"title": title});
        let response =
            self.http
                .put_json_accepted(&url, &borrowed, &payload, actor, "GitLab update issue title", &[])?;
        let value: Value = response.json("GitLab update issue title")?;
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
        let mut url = Self::project_api_url(&api, repository, &["repository", "files", path, "raw"])?;
        url.query_pairs_mut().append_pair("ref", git_ref);
        self.http.get_bytes(&url, &borrowed, actor, "GitLab repository file")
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
        let user_url = with_segments(&api, &["user"])?;
        let user_response = self.http.get(&user_url, &borrowed, actor, "GitLab current user")?;
        let user: Value = user_response.json("GitLab current user")?;
        let viewer_id = user
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| ProviderError("GitLab current user: missing id".to_owned()))?;
        let number_text = number.to_string();
        let mr_url = Self::project_api_url(&api, repository, &["merge_requests", &number_text])?;
        let mr_response = self
            .http
            .get(&mr_url, &borrowed, actor, "GitLab merge request assignees")?;
        let mr: Value = mr_response.json("GitLab merge request assignees")?;
        let mut assignee_ids = mr
            .get("assignees")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |assignees| {
                assignees
                    .iter()
                    .filter_map(|assignee| assignee.get("id").and_then(Value::as_u64))
                    .collect()
            });
        if !assignee_ids.contains(&viewer_id) {
            assignee_ids.push(viewer_id);
        }
        let payload = serde_json::json!({"assignee_ids": assignee_ids});
        self.http
            .put_json_accepted(&mr_url, &borrowed, &payload, actor, "GitLab assign merge request", &[])?;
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
        match action {
            "approve" => {
                let url = Self::project_api_url(&api, repository, &["merge_requests", &number_text, "approve"])?;
                self.http.post_json_accepted(
                    &url,
                    &borrowed,
                    &serde_json::json!({}),
                    actor,
                    "GitLab approve merge request",
                    &[],
                )?;
            }
            "comment" => {}
            "reject" => {
                return Err(ProviderError(
                    "GitLab merge requests do not support a reject review through the REST API".to_owned(),
                ));
            }
            _ => return Err(ProviderError(format!("invalid review action `{action}`"))),
        }
        if action == "comment" || !body.is_empty() {
            let url = Self::project_api_url(&api, repository, &["merge_requests", &number_text, "notes"])?;
            let payload = serde_json::json!({ "body": body });
            self.http.post_json_accepted(
                &url,
                &borrowed,
                &payload,
                actor,
                "GitLab merge request review comment",
                &[],
            )?;
        }
        Ok(())
    }

    fn match_email(&self, headers: &EmailHeaders) -> Option<EmailSignal> {
        let repo_path = headers
            .get("x-gitlab-project-path")
            .map(str::trim)
            .filter(|value| !value.is_empty())?
            .to_owned();
        let (kind, number) = gitlab_event_kind_and_number(headers);
        let instance = [
            "x-gitlab-instance",
            "list-unsubscribe",
            "x-gitlab-project-url",
            "x-origin-message-id",
        ]
        .iter()
        .find_map(|name| {
            let value = headers.get(name)?;
            if *name == "x-origin-message-id" {
                host_from_message_id(value)
            } else {
                host_from_value(value)
            }
        })
        .or_else(|| headers.get("list-id").and_then(host_from_list_id))
        .unwrap_or_default();
        let event_type = headers
            .get("x-gitlab-event")
            .map(str::to_owned)
            .or_else(|| kind.map(|kind| kind.as_str().to_owned()));
        Some(EmailSignal {
            provider: "gitlab".to_owned(),
            repo_path,
            instance,
            event_type,
            kind,
            number,
        })
    }
}

fn parse_gitlab_note(note: &Value, kind: &str, state: Option<String>, mr_web_url: &str) -> Option<PullRequestComment> {
    let id = optional_id_string(note)?;
    let body = string_field(note, "body").unwrap_or_default();
    if body.trim().is_empty() {
        return None;
    }
    let web_url = string_field(note, "web_url").or_else(|| {
        if mr_web_url.is_empty() {
            None
        } else {
            Some(format!("{mr_web_url}#note_{id}"))
        }
    });
    Some(PullRequestComment {
        id,
        author: note
            .get("author")
            .and_then(|author| parse_person(author, &["username"], &["name", "username"])),
        body_html: render_comment_html(&body, None),
        body,
        created_at: string_field(note, "created_at"),
        updated_at: string_field(note, "updated_at"),
        web_url,
        kind: kind.to_owned(),
        state,
        reply_to_id: None,
    })
}

fn gitlab_header<'a>(headers: &'a EmailHeaders, names: &[&str]) -> Option<&'a str> {
    names.iter().find_map(|name| headers.get(name))
}

fn gitlab_event_kind_and_number(headers: &EmailHeaders) -> (Option<EmailEventKind>, Option<u64>) {
    let mr_local = gitlab_header(headers, &["x-gitlab-mergerequest-iid", "x-gitlab-merge-request-iid"]);
    let mr_global = gitlab_header(headers, &["x-gitlab-mergerequest-id", "x-gitlab-merge-request-id"]);
    let issue_local = gitlab_header(headers, &["x-gitlab-issue-iid"]);
    let issue_global = gitlab_header(headers, &["x-gitlab-issue-id"]);
    if mr_local.is_some() || mr_global.is_some() {
        (
            Some(EmailEventKind::PullRequest),
            mr_local.and_then(|value| value.trim().parse::<u64>().ok()),
        )
    } else if issue_local.is_some() || issue_global.is_some() {
        (
            Some(EmailEventKind::Issue),
            issue_local.and_then(|value| value.trim().parse::<u64>().ok()),
        )
    } else {
        (None, None)
    }
}

fn append_gitlab_files(items: &[Value], files: &mut Vec<super::PullRequestFile>, state_token: Option<&str>) {
    for item in items {
        let Some(path) = string_field(item, "new_path").or_else(|| string_field(item, "old_path")) else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let old_path = string_field(item, "old_path").filter(|old| old != &path);
        let status = if item.get("new_file").and_then(Value::as_bool).unwrap_or(false) {
            "added"
        } else if item.get("deleted_file").and_then(Value::as_bool).unwrap_or(false) {
            "deleted"
        } else if item.get("renamed_file").and_then(Value::as_bool).unwrap_or(false) {
            "renamed"
        } else {
            "modified"
        };
        let hunk_text = string_field(item, "diff");
        let (additions, deletions) = hunk_text.as_deref().map_or((0, 0), count_patch_lines);
        files.push(build_pull_request_file(
            &path,
            old_path.as_deref(),
            status,
            additions,
            deletions,
            hunk_text.as_deref(),
            state_token,
        ));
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
    let pull_requests_url = item
        .get("_links")
        .and_then(|links| optional_str(links, "merge_requests"))
        .unwrap_or_else(|| format!("{}/-/merge_requests", web_url.trim_end_matches('/')));
    Ok(RemoteRepository {
        external_id: id_string(item, context)?,
        path,
        name,
        description: optional_str(item, "description"),
        web_url,
        pull_requests_url,
        default_branch: optional_str(item, "default_branch"),
        archived: item.get("archived").and_then(Value::as_bool).unwrap_or(false),
        has_issues: None,
        has_pull_requests: None,
        has_actions: item.get("jobs_enabled").and_then(Value::as_bool).or_else(|| {
            item.get("builds_access_level")
                .and_then(Value::as_str)
                .map(|value| value != "disabled")
        }),
        open_issues_count: None,
    })
}

impl GitLabProvider {
    fn set_gitlab_milestone(
        &self,
        source: &Source,
        repository: &Repository,
        resource: &str,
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
        let url = Self::project_api_url(&api, repository, &[resource, &number_text])?;
        let payload = serde_json::json!({"milestone_id": milestone_id.unwrap_or(0)});
        let _ = self
            .http
            .put_json_accepted(&url, &borrowed, &payload, actor, "GitLab update milestone", &[])?;
        Ok(())
    }
}

fn parse_gitlab_action_run(item: &Value) -> Option<super::ActionRun> {
    let id = item.get("id").map(ToString::to_string)?;
    let number = item.get("iid").and_then(Value::as_u64).unwrap_or(0);
    let ref_name = optional_str(item, "ref");
    let title = string_field(item, "name")
        .filter(|value| !value.trim().is_empty())
        .or_else(|| string_field(item, "title"))
        .unwrap_or_else(|| ref_name.clone().unwrap_or_else(|| format!("Pipeline #{number}")));
    let pull_request_number = ref_name.as_deref().and_then(|value| {
        value
            .strip_prefix("refs/merge-requests/")
            .and_then(|rest| rest.split('/').next())
            .and_then(|value| value.parse().ok())
    });
    Some(super::ActionRun {
        id,
        number,
        title,
        workflow_name: "Pipeline".to_owned(),
        status: super::normalize_action_status(&string_field(item, "status").unwrap_or_default(), None),
        conclusion: None,
        branch: ref_name,
        commit_sha: optional_str(item, "sha"),
        event: optional_str(item, "source"),
        web_url: string_field(item, "web_url").unwrap_or_default(),
        created_at: optional_str(item, "created_at"),
        updated_at: optional_str(item, "updated_at"),
        actor: item
            .get("user")
            .and_then(|user| parse_person(user, &["username", "login"], &["name", "username", "login"])),
        pull_request_number,
    })
}

fn parse_gitlab_action_job(item: &Value) -> Option<super::ActionJob> {
    let name = string_field(item, "name").unwrap_or_else(|| "job".to_owned());
    let stage = string_field(item, "stage").unwrap_or_else(|| name.clone());
    Some(super::ActionJob {
        id: item.get("id").map(ToString::to_string)?,
        name,
        stage,
        status: super::normalize_action_status(&string_field(item, "status").unwrap_or_default(), None),
        web_url: optional_str(item, "web_url"),
        steps: Vec::new(),
    })
}
