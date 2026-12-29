// SPDX-License-Identifier: MPL-2.0

//! GitHub provider layer, including GitHub Enterprise hosts.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use url::Url;

use super::http::{self, OutboundHttp, parse_base, with_segments};
use super::{
    EmailEventKind, EmailHeaders, EmailSignal, IssueItem, LabelItem, MilestoneItem, Person, Provider, ProviderCounts,
    ProviderDescriptor, ProviderError, PullRequestComment, PullRequestDetail, PullRequestItem, PullRequestThread,
    RemoteRepository, build_pull_request_file, format_scopes, host_from_list_id, host_from_message_id, id_string,
    json_array, normalize_scopes, optional_id_string, optional_str, parse_labels, parse_milestone, parse_milestones,
    parse_people, parse_person, parse_u64_field, render_comment_html, require_known_scopes, required_str,
    sort_pull_request_comments, sort_pull_request_threads, string_field,
};
use crate::audit::{AuditActor, AuditLog};
use crate::data::{Repository, Source, TokenScopeInfo};

pub struct GitHubProvider {
    http: OutboundHttp,
    actor_names: Arc<Mutex<HashMap<String, Option<String>>>>,
}

impl GitHubProvider {
    pub fn new(audit: Arc<AuditLog>, quota_sink: Option<http::QuotaSink>) -> Self {
        Self {
            http: OutboundHttp::new("github", audit, quota_sink),
            actor_names: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn fetch_actor_name(
        &self,
        api: &Url,
        headers: &[(&str, &str)],
        login: &str,
        actor: &AuditActor,
    ) -> Result<Option<String>, ()> {
        let url = with_segments(api, &["users", login]).map_err(|_| ())?;
        let response = self
            .http
            .get_optional(&url, headers, actor, "GitHub user profile", &[403, 404])
            .map_err(|_| ())?;
        let Some(response) = response else {
            return Ok(None);
        };
        let value = response.json::<Value>("GitHub user profile").map_err(|_| ())?;
        Ok(value
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned))
    }

    fn enrich_action_actors(
        &self,
        api: &Url,
        headers: &[(&str, &str)],
        runs: &mut [super::ActionRun],
        actor: &AuditActor,
    ) {
        let mut logins = Vec::new();
        for run in runs.iter() {
            if let Some(person) = &run.actor
                && person.name == person.username
                && !person.username.is_empty()
                && !logins.contains(&person.username)
            {
                logins.push(person.username.clone());
            }
        }
        let mut resolved: HashMap<String, Option<String>> = HashMap::new();
        for login in logins {
            let cached = self
                .actor_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&login)
                .cloned();
            let value = if let Some(value) = cached {
                value
            } else {
                let Ok(value) = self.fetch_actor_name(api, headers, &login, actor) else {
                    continue;
                };
                self.actor_names
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(login.clone(), value.clone());
                value
            };
            resolved.insert(login, value);
        }
        for run in runs.iter_mut() {
            if let Some(person) = &mut run.actor
                && let Some(Some(name)) = resolved.get(&person.username)
            {
                person.name.clone_from(name);
            }
        }
    }

    fn headers(source: &Source) -> [(&'static str, String); 4] {
        [
            ("Authorization", format!("Bearer {}", source.token.trim())),
            ("Accept", "application/vnd.github+json".to_owned()),
            ("X-GitHub-Api-Version", "2022-11-28".to_owned()),
            ("User-Agent", crate::providers::http::USER_AGENT.to_owned()),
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

    fn paged_open_count(
        &self,
        source: &Source,
        repository: &Repository,
        kind: &str,
        context: &str,
        actor: &AuditActor,
    ) -> Result<u64, ProviderError> {
        let api = Self::api_base(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut url = Self::repo_api_url(&api, repository, &[kind])?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("per_page", "1");
        let Some(response) = self.http.get_optional(&url, &borrowed, actor, context, &[410])? else {
            return Ok(0);
        };
        if let Some(page) = response
            .header("link")
            .map(link_header)
            .and_then(|header| header.last_page)
        {
            return Ok(page);
        }
        let items = json_array(&response.body, context)?;
        Ok(u64::try_from(items.len()).map_or(u64::MAX, |len| len))
    }
}

impl GitHubProvider {
    fn token_kind(token: &str) -> &'static str {
        let token = token.trim();
        if token.starts_with("github_pat_") {
            "fine-grained"
        } else if token.starts_with("ghs_") {
            "installation"
        } else if token.starts_with("gho_") {
            "oauth"
        } else if token.starts_with("ghu_") {
            "user-to-server"
        } else {
            "github token"
        }
    }

    /// Probe Contents: write for tokens that do not expose OAuth scopes.
    ///
    /// Creating an existing branch ref is a no-op and returns 422 with write
    /// permission or 403 without it, so the check cannot mutate the repository.
    fn probe_contents_write(
        &self,
        api: &Url,
        headers: &[(&str, &str)],
        actor: &AuditActor,
    ) -> Result<Vec<String>, ProviderError> {
        let mut list_url = with_segments(api, &["user", "repos"])?;
        list_url
            .query_pairs_mut()
            .append_pair("affiliation", "owner,collaborator,organization_member")
            .append_pair("per_page", "1")
            .append_pair("sort", "updated");
        let Some(list) = self.http.get_optional(
            &list_url,
            headers,
            actor,
            "GitHub token scope probe repositories",
            &[403, 404],
        )?
        else {
            return Ok(Vec::new());
        };
        let items = json_array(&list.body, "GitHub token scope probe repositories")?;
        let Some(repository) = items.first() else {
            return Ok(Vec::new());
        };
        let Some(full_name) = string_field(repository, "full_name") else {
            return Ok(Vec::new());
        };
        let Some((owner, name)) = full_name.split_once('/') else {
            return Ok(Vec::new());
        };
        let branch = string_field(repository, "default_branch").unwrap_or_else(|| "main".to_owned());
        let mut segments = vec!["repos", owner, name, "git", "ref", "heads"];
        segments.extend(branch.split('/'));
        let ref_url = with_segments(api, &segments)?;
        let Some(reference) = self.http.get_optional(
            &ref_url,
            headers,
            actor,
            "GitHub token scope probe reference",
            &[403, 404, 409],
        )?
        else {
            return Ok(Vec::new());
        };
        let value: Value = reference.json("GitHub token scope probe reference")?;
        let Some(sha) = value.pointer("/object/sha").and_then(Value::as_str) else {
            return Ok(Vec::new());
        };
        let create_url = with_segments(api, &["repos", owner, name, "git", "refs"])?;
        let payload = serde_json::json!({
            "ref": format!("refs/heads/{branch}"),
            "sha": sha,
        });
        let result = self.http.post_json_accepted(
            &create_url,
            headers,
            &payload,
            actor,
            "GitHub token scope probe branch write",
            &[403, 409, 422],
        )?;
        if result.status == 403 {
            Ok(vec!["contents:read".to_owned()])
        } else {
            Ok(vec!["contents:write".to_owned()])
        }
    }
}

impl GitHubProvider {
    fn fetch_github_pages(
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
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let Some(response) = self.http.get_optional(&url, headers, actor, context, &[403, 404])? else {
                break;
            };
            let page_items = json_array(&response.body, context)?;
            let count = page_items.len();
            let has_next = response
                .header("link")
                .map_or(count == 100, |link| link_header(link).has_next);
            items.extend(page_items);
            if !has_next || count == 0 || page >= 30 {
                break;
            }
            page += 1;
        }
        Ok(items)
    }

    fn fetch_pull_request_comments(
        &self,
        api: &Url,
        headers: &[(&str, &str)],
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<Vec<PullRequestComment>, ProviderError> {
        let number_text = number.to_string();
        let mut comments = Vec::new();
        for item in self.fetch_github_pages(
            api,
            repository,
            &["issues", &number_text, "comments"],
            "GitHub pull request comments",
            headers,
            actor,
        )? {
            if let Some(comment) = parse_github_comment(&item, "comment", None) {
                comments.push(comment);
            }
        }
        for item in self.fetch_github_pages(
            api,
            repository,
            &["pulls", &number_text, "reviews"],
            "GitHub pull request reviews",
            headers,
            actor,
        )? {
            let state = string_field(&item, "state").unwrap_or_default();
            if state.eq_ignore_ascii_case("PENDING") {
                continue;
            }
            if string_field(&item, "body").is_none_or(|body| body.trim().is_empty()) {
                continue;
            }
            if let Some(comment) = parse_github_comment(&item, "review", Some(state.to_ascii_lowercase())) {
                comments.push(comment);
            }
        }
        sort_pull_request_comments(&mut comments);
        Ok(comments)
    }

    fn fetch_pull_request_threads(
        &self,
        source: &Source,
        api: &Url,
        headers: &[(&str, &str)],
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<Vec<PullRequestThread>, ProviderError> {
        let number_text = number.to_string();
        let items = self.fetch_github_pages(
            api,
            repository,
            &["pulls", &number_text, "comments"],
            "GitHub pull request review comments",
            headers,
            actor,
        )?;
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut parsed = Vec::new();
        for item in &items {
            let Some(id) = optional_id_string(item) else {
                continue;
            };
            let Some(path) = string_field(item, "path").filter(|path| !path.is_empty()) else {
                continue;
            };
            let Some(comment) = parse_github_comment(item, "review_comment", None) else {
                continue;
            };
            let line = parse_u64_field(item, "line").or_else(|| parse_u64_field(item, "original_line"));
            let side = string_field(item, "side").map(|value| {
                if value.eq_ignore_ascii_case("LEFT") {
                    "old".to_owned()
                } else {
                    "new".to_owned()
                }
            });
            let outdated = parse_u64_field(item, "line").is_none()
                && parse_u64_field(item, "original_line").is_some_and(|line| line > 0);
            let in_reply_to = parse_u64_field(item, "in_reply_to_id").map(|value| value.to_string());
            parsed.push(ParsedGitHubReviewComment {
                id,
                in_reply_to,
                path,
                line,
                side,
                diff_hunk: string_field(item, "diff_hunk"),
                outdated,
                comment,
            });
        }
        let parents = parsed
            .iter()
            .map(|item| (item.id.clone(), item.in_reply_to.clone()))
            .collect::<HashMap<_, _>>();
        let mut groups = BTreeMap::<String, Vec<ParsedGitHubReviewComment>>::new();
        for item in parsed {
            let root_id = root_comment_id(&item.id, &parents);
            groups.entry(root_id).or_default().push(item);
        }
        let resolutions = self.fetch_thread_resolutions(source, repository, number, actor);
        let mut threads = Vec::new();
        for (root_id, mut group) in groups {
            group.sort_by(|left, right| {
                left.comment
                    .created_at
                    .cmp(&right.comment.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            });
            if let Some(index) = group.iter().position(|item| item.id == root_id)
                && index > 0
            {
                let root = group.remove(index);
                group.insert(0, root);
            }
            let Some(root) = group.first() else {
                continue;
            };
            let (resolved, outdated) = resolutions.get(&root_id).copied().unwrap_or((false, false));
            let comments = group.iter().map(|item| item.comment.clone()).collect::<Vec<_>>();
            threads.push(PullRequestThread {
                id: root_id,
                resolved,
                outdated: outdated || group.iter().any(|item| item.outdated),
                path: root.path.clone(),
                line: root.line,
                side: root.side.clone(),
                diff_hunk: root.diff_hunk.clone(),
                diff_hunk_html: String::new(),
                comments,
            });
        }
        sort_pull_request_threads(&mut threads);
        Ok(threads)
    }

    fn fetch_current_user(&self, api: &Url, headers: &[(&str, &str)], actor: &AuditActor) -> Option<Person> {
        let url = with_segments(api, &["user"]).ok()?;
        let response = self
            .http
            .get_optional(&url, headers, actor, "GitHub current user", &[403, 404])
            .ok()
            .flatten()?;
        let value = response.json::<Value>("GitHub current user").ok()?;
        parse_person(&value, &["login"], &["name", "login"])
    }

    fn fetch_thread_resolutions(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> BTreeMap<String, (bool, bool)> {
        let Some((owner, name)) = repository.path.split_once('/') else {
            return BTreeMap::new();
        };
        let Ok(url) = Self::graphql_url(source) else {
            return BTreeMap::new();
        };
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(header, value)| (*header, value.as_str()))
            .collect::<Vec<_>>();
        let payload = serde_json::json!({
            "query": "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { reviewThreads(first: 100) { nodes { isResolved isOutdated comments(first: 100) { nodes { databaseId } } } } } } }",
            "variables": {"owner": owner, "name": name, "number": number},
        });
        let response =
            match self
                .http
                .post_json_accepted(&url, &borrowed, &payload, actor, "GitHub review thread resolution", &[])
            {
                Ok(response) => response,
                Err(error) => {
                    log::warn!("source-stove: GitHub review thread resolution unavailable: {error}");
                    return BTreeMap::new();
                }
            };
        let Ok(value) = response.json::<Value>("GitHub review thread resolution") else {
            return BTreeMap::new();
        };
        let mut resolutions = BTreeMap::new();
        let Some(nodes) = value
            .pointer("/data/repository/pullRequest/reviewThreads/nodes")
            .and_then(Value::as_array)
        else {
            return resolutions;
        };
        for node in nodes {
            let resolved = node.get("isResolved").and_then(Value::as_bool).unwrap_or(false);
            let outdated = node.get("isOutdated").and_then(Value::as_bool).unwrap_or(false);
            let Some(comments) = node.pointer("/comments/nodes").and_then(Value::as_array) else {
                continue;
            };
            for comment in comments {
                if let Some(id) = comment.get("databaseId").and_then(Value::as_u64) {
                    resolutions.insert(id.to_string(), (resolved, outdated));
                }
            }
        }
        resolutions
    }
}

struct ParsedGitHubReviewComment {
    id: String,
    in_reply_to: Option<String>,
    path: String,
    line: Option<u64>,
    side: Option<String>,
    diff_hunk: Option<String>,
    outdated: bool,
    comment: PullRequestComment,
}

fn root_comment_id(id: &str, parents: &HashMap<String, Option<String>>) -> String {
    let mut current = id.to_owned();
    for _ in 0..20 {
        let Some(Some(parent)) = parents.get(&current) else {
            break;
        };
        if parent == &current || !parents.contains_key(parent) {
            break;
        }
        parent.clone_into(&mut current);
    }
    current
}

fn parse_github_comment(item: &Value, kind: &str, state: Option<String>) -> Option<PullRequestComment> {
    let id = optional_id_string(item)?;
    let body = string_field(item, "body").unwrap_or_default();
    if body.trim().is_empty() {
        return None;
    }
    Some(PullRequestComment {
        id,
        author: item
            .get("user")
            .and_then(|user| parse_person(user, &["login"], &["name", "login"])),
        body_html: render_comment_html(&body, None),
        body,
        created_at: string_field(item, "created_at").or_else(|| string_field(item, "submitted_at")),
        updated_at: string_field(item, "updated_at"),
        web_url: string_field(item, "html_url"),
        kind: kind.to_owned(),
        state,
        reply_to_id: None,
    })
}

impl GitHubProvider {
    fn graphql_url(source: &Source) -> Result<Url, ProviderError> {
        let base = parse_base(&source.base_url, "GitHub")?;
        if matches!(
            base.host_str(),
            Some("api.github.com" | "github.com" | "www.github.com")
        ) {
            Url::parse("https://api.github.com/graphql")
                .map_err(|error| ProviderError(format!("invalid GitHub GraphQL URL: {error}")))
        } else {
            Ok(http::api_base(&base, "/api/graphql"))
        }
    }

    fn fetch_graphql_counts(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Option<ProviderCounts>, ProviderError> {
        let Some((owner, name)) = repository.path.split_once('/') else {
            return Ok(None);
        };
        let url = Self::graphql_url(source)?;
        let headers = Self::headers(source);
        let borrowed = headers
            .iter()
            .map(|(header, value)| (*header, value.as_str()))
            .collect::<Vec<_>>();
        let payload = serde_json::json!({
            "query": "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { issues(states: OPEN) { totalCount } pullRequests(states: OPEN) { totalCount } } }",
            "variables": {"owner": owner, "name": name},
        });
        let response = self.http.post_json_accepted(
            &url,
            &borrowed,
            &payload,
            actor,
            "GitHub repository counts",
            &[404, 410, 422],
        )?;
        if matches!(response.status, 404 | 410 | 422) {
            return Ok(None);
        }
        let value: Value = response.json("GitHub repository counts")?;
        let issues = value
            .pointer("/data/repository/issues/totalCount")
            .and_then(Value::as_u64);
        let open_prs = value
            .pointer("/data/repository/pullRequests/totalCount")
            .and_then(Value::as_u64);
        if let (Some(issues), Some(open_prs)) = (issues, open_prs) {
            return Ok(Some(ProviderCounts { issues, open_prs }));
        }
        if let Some(message) = value.pointer("/errors/0/message").and_then(Value::as_str)
            && message.to_ascii_lowercase().contains("rate limit")
        {
            return Err(ProviderError(self.http.rate_limit_error(
                &url,
                &borrowed,
                "GitHub repository counts",
                message,
            )));
        }
        Ok(None)
    }

    fn fetch_counts_rest(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<ProviderCounts, ProviderError> {
        let open_prs = self.paged_open_count(source, repository, "pulls", "GitHub open pull requests", actor)?;
        let issues = if repository.has_issues == Some(false) {
            0
        } else {
            let open_items = self.paged_open_count(source, repository, "issues", "GitHub open issues", actor)?;
            open_items.saturating_sub(open_prs)
        };
        Ok(ProviderCounts { issues, open_prs })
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

    #[allow(clippy::too_many_lines)]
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
            let has_next = response
                .header("link")
                .map_or(count == 100, |link| link_header(link).has_next);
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
            let has_next = response
                .header("link")
                .map_or(count == 100, |link| link_header(link).has_next);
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
                let has_next = response
                    .header("link")
                    .map_or(count == 100, |link| link_header(link).has_next);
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
        if repository.open_issues_count == Some(0) {
            return Ok(ProviderCounts { issues: 0, open_prs: 0 });
        }
        if let Some(counts) = self.fetch_graphql_counts(source, repository, actor)? {
            return Ok(counts);
        }
        self.fetch_counts_rest(source, repository, actor)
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
        let url = with_segments(&api, &["user"])?;
        let response = self.http.get(&url, &borrowed, actor, "GitHub token scopes")?;
        if let Some(raw_scopes) = response.header("x-oauth-scopes") {
            let scopes = normalize_scopes(raw_scopes.split(',').map(str::to_owned));
            if !scopes.is_empty() {
                return Ok(TokenScopeInfo {
                    kind: Some("classic".to_owned()),
                    scopes,
                    ..TokenScopeInfo::default()
                });
            }
        }
        let scopes = self.probe_contents_write(&api, &borrowed, actor)?;
        Ok(TokenScopeInfo {
            kind: Some(Self::token_kind(&source.token).to_owned()),
            scopes,
            ..TokenScopeInfo::default()
        })
    }

    fn validate_write_scopes(&self, source: &Source, needs_workflow_write: bool) -> Result<(), String> {
        require_known_scopes("GitHub", source)?;
        let info = &source.token_scopes;
        if info.kind.as_deref() == Some("classic") {
            let has_repo = info.contains("repo") || info.contains("public_repo");
            let mut missing = Vec::new();
            if !has_repo {
                missing.push("repo (or public_repo)");
            }
            if needs_workflow_write && !info.contains("workflow") {
                missing.push("workflow");
            }
            if !missing.is_empty() {
                return Err(format!(
                    "GitHub token for source {:?} is missing scope(s): {}. Current scopes: {}. Update the token and refresh token scopes.",
                    source.label,
                    missing.join(", "),
                    format_scopes(&info.scopes)
                ));
            }
            return Ok(());
        }
        if !info.contains("contents:write") {
            return Err(format!(
                "GitHub token for source {:?} lacks Contents: write permission (current: {}). Update the token permissions and refresh token scopes.",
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
                    milestone: parse_milestone(item.get("milestone")),
                    assignees: parse_people(item.get("assignees"), &["login"], &["name", "login"]),
                    created_at: string_field(item, "created_at"),
                });
            }
            let has_next = response
                .header("link")
                .map_or(count == 100, |link| link_header(link).has_next);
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
                let assignees_known = item.get("assignees").is_some();
                let assignees = parse_people(item.get("assignees"), &["login"], &["name", "login"]);
                pull_requests.push(PullRequestItem {
                    number,
                    title: string_field(item, "title").unwrap_or_default(),
                    web_url: string_field(item, "html_url").unwrap_or_default(),
                    author: item
                        .get("user")
                        .and_then(|user| parse_person(user, &["login"], &["name", "login"])),
                    labels: parse_labels(item.get("labels")),
                    milestone: parse_milestone(item.get("milestone")),
                    assignees,
                    assignees_known,
                    approvals: Vec::new(),
                    approvals_known: false,
                    is_draft: item.get("draft").and_then(Value::as_bool).unwrap_or(false),
                    target_branch: item
                        .get("base")
                        .and_then(|base| base.get("ref"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    created_at: string_field(item, "created_at").unwrap_or_default(),
                    head_sha: item
                        .get("head")
                        .and_then(|head| string_field(head, "sha"))
                        .unwrap_or_default(),
                    viewed: false,
                    all_files_reviewed: false,
                });
            }
            let has_next = response
                .header("link")
                .map_or(count == 100, |link| link_header(link).has_next);
            if !has_next || count == 0 || page >= 100 {
                break;
            }
            page += 1;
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
        let url = Self::repo_api_url(&api, repository, &["pulls", &number_text])?;
        let response = self.http.get(&url, &borrowed, actor, "GitHub pull request assignees")?;
        let value: Value = response.json("GitHub pull request assignees")?;
        Ok(parse_people(value.get("assignees"), &["login"], &["name", "login"]))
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
            let has_next = response
                .header("link")
                .map_or(count == 100, |link| link_header(link).has_next);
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
        let comments = self.fetch_pull_request_comments(&api, &borrowed, repository, number, actor)?;
        let threads = self.fetch_pull_request_threads(source, &api, &borrowed, repository, number, actor)?;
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
            assignees: parse_people(meta.get("assignees"), &["login"], &["name", "login"]),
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
        let items = self.fetch_github_pages(
            &api,
            repository,
            &["milestones"],
            "GitHub repository milestones",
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
        self.set_github_issue_milestone(source, repository, number, milestone_id, actor)
    }

    fn update_issue_milestone(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        milestone_id: Option<u64>,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        self.set_github_issue_milestone(source, repository, number, milestone_id, actor)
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
            .append_pair("per_page", &want.to_string())
            .append_pair("page", "1");
        let Some(response) = self
            .http
            .get_optional(&url, &borrowed, actor, "GitHub workflow runs", &[403, 404])?
        else {
            return Ok(super::ActionRunsPage {
                runs: Vec::new(),
                total: Some(0),
                has_more: false,
            });
        };
        let value: Value = response.json("GitHub workflow runs")?;
        let total = value.get("total_count").and_then(Value::as_u64);
        let all = value
            .get("workflow_runs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(parse_github_action_run)
            .collect::<Vec<_>>();
        let start = offset.min(all.len());
        let end = offset.saturating_add(limit).min(all.len());
        let mut runs = all[start..end].to_vec();
        self.enrich_action_actors(&api, &borrowed, &mut runs, actor);
        let has_more = total.map_or(all.len() > end, |total| total > end as u64);
        Ok(super::ActionRunsPage { runs, total, has_more })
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
        url.query_pairs_mut().append_pair("per_page", "100");
        let Some(response) = self
            .http
            .get_optional(&url, &borrowed, actor, "GitHub workflow jobs", &[403, 404])?
        else {
            return Ok(Vec::new());
        };
        let value: Value = response.json("GitHub workflow jobs")?;
        Ok(value
            .get("jobs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(parse_github_action_job)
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
            &serde_json::json!({"enable_debug_logging": false}),
            actor,
            "GitHub rerun failed workflow jobs",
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
        let url = Self::repo_api_url(&api, repository, &["actions", "jobs", job_id, "rerun"])?;
        self.http.post_json_accepted(
            &url,
            &borrowed,
            &serde_json::json!({}),
            actor,
            "GitHub rerun workflow job",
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
        let items = self.fetch_github_pages(
            &api,
            repository,
            &["labels"],
            "GitHub repository labels",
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
            "GitHub update pull request labels",
            &[],
        )?;
        let value: Value = response.json("GitHub update pull request labels")?;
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
                .put_json_accepted(&url, &borrowed, &payload, actor, "GitHub update issue labels", &[])?;
        let value: Value = response.json("GitHub update issue labels")?;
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
        let response = self.http.patch_json_accepted(
            &url,
            &borrowed,
            &payload,
            actor,
            "GitHub update pull request title",
            &[],
        )?;
        let value: Value = response.json("GitHub update pull request title")?;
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
                .patch_json_accepted(&url, &borrowed, &payload, actor, "GitHub update issue title", &[])?;
        let value: Value = response.json("GitHub update issue title")?;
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
        headers[1] = ("Accept", "application/vnd.github.raw+json".to_owned());
        let borrowed = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let mut segments = vec!["repos"];
        segments.extend(repository.path.split('/'));
        segments.push("contents");
        segments.extend(path.split('/'));
        let mut url = with_segments(&api, &segments)?;
        url.query_pairs_mut().append_pair("ref", git_ref);
        self.http.get_bytes(&url, &borrowed, actor, "GitHub repository file")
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
            .ok_or_else(|| ProviderError("GitHub current user: unavailable".to_owned()))?;
        if viewer.username.is_empty() {
            return Err(ProviderError("GitHub current user: missing login".to_owned()));
        }
        let number_text = number.to_string();
        let url = Self::repo_api_url(&api, repository, &["issues", &number_text, "assignees"])?;
        let payload = serde_json::json!({"assignees": [viewer.username]});
        self.http
            .post_json_accepted(&url, &borrowed, &payload, actor, "GitHub assign pull request", &[])?;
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
            "approve" => "APPROVE",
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
            "GitHub submit pull request review",
            &[],
        );
        if let Err(error) = result {
            let message = error.to_string();
            if message.contains("Can not approve your own pull request")
                || message.contains("Can not request changes on your own pull request")
            {
                return Err(ProviderError(
                    "GitHub does not allow approving or requesting changes on your own pull request".to_owned(),
                ));
            }
            return Err(error);
        }
        Ok(())
    }

    fn match_email(&self, headers: &EmailHeaders) -> Option<EmailSignal> {
        if headers
            .iter()
            .any(|(name, _)| name.starts_with("x-gitea-") || name.starts_with("x-gitlab-"))
        {
            return None;
        }
        let has_github_header = headers.iter().any(|(name, _)| name.starts_with("x-github-"));
        let message_id = headers.get("message-id");
        let message_parts = message_id.and_then(parse_github_message_id);
        let has_github_message = message_parts.as_ref().is_some_and(|parts| parts.kind.is_some());
        let has_github_list = headers
            .get("list-id")
            .and_then(host_from_list_id)
            .is_some_and(|host| host == "github.com" || host.ends_with(".github.com"));
        if !has_github_header && !has_github_message && !has_github_list {
            return None;
        }
        let message_repo = message_parts
            .as_ref()
            .filter(|parts| parts.kind.is_some())
            .map(|parts| parts.repo_path.clone());
        let repo_path = message_repo.or_else(|| headers.get("list-id").and_then(parse_github_list_id))?;
        let event_header = headers.get("x-github-event").map(str::to_owned);
        let kind = message_parts.as_ref().and_then(|parts| parts.kind).or_else(|| {
            let label = event_header.as_deref()?.to_ascii_lowercase();
            if label.contains("pull_request") {
                Some(EmailEventKind::PullRequest)
            } else if label.contains("issue") {
                Some(EmailEventKind::Issue)
            } else {
                None
            }
        });
        let number = message_parts.and_then(|parts| parts.number);
        let instance = message_id
            .and_then(host_from_message_id)
            .or_else(|| headers.get("list-id").and_then(host_from_list_id))
            .unwrap_or_default();
        let event_type = event_header.or_else(|| kind.map(|kind| kind.as_str().to_owned()));
        Some(EmailSignal {
            provider: "github".to_owned(),
            repo_path,
            instance,
            event_type,
            kind,
            number,
        })
    }
}

struct GitHubMessageParts {
    repo_path: String,
    kind: Option<EmailEventKind>,
    number: Option<u64>,
}

fn parse_github_message_id(value: &str) -> Option<GitHubMessageParts> {
    let trimmed = value.trim();
    let inner = trimmed
        .split_once('<')
        .map_or(trimmed, |(_, rest)| {
            rest.split_once('>').map_or(rest, |(inside, _)| inside)
        })
        .trim();
    let local = inner.split_once('@').map_or(inner, |(local, _)| local).trim();
    let segments = local
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.len() < 2 {
        return None;
    }
    let repo_path = format!("{}/{}", segments[0], segments[1]);
    let mut kind = None;
    let mut number = None;
    for index in 2..segments.len() {
        let token = segments[index].to_ascii_lowercase();
        if token == "pull" {
            kind = Some(EmailEventKind::PullRequest);
            number = segments.get(index + 1).and_then(|value| value.parse::<u64>().ok());
            break;
        }
        if token == "issues" || token == "issue" {
            kind = Some(EmailEventKind::Issue);
            number = segments.get(index + 1).and_then(|value| value.parse::<u64>().ok());
            break;
        }
    }
    Some(GitHubMessageParts {
        repo_path,
        kind,
        number,
    })
}

fn parse_github_repo(item: &Value, source: &Source) -> Result<RemoteRepository, ProviderError> {
    let context = "GitHub list repositories";
    let path = required_str(item, "full_name", context)?;
    let name = optional_str(item, "name")
        .or_else(|| path.rsplit('/').next().map(str::to_owned))
        .unwrap_or_else(|| path.clone());
    let web_url =
        optional_str(item, "html_url").unwrap_or_else(|| format!("{}/{}", source.base_url.trim_end_matches('/'), path));
    let pull_requests_url = format!("{}/pulls", web_url.trim_end_matches('/'));
    Ok(RemoteRepository {
        external_id: id_string(item, context)?,
        path,
        name,
        description: optional_str(item, "description"),
        web_url,
        pull_requests_url,
        default_branch: optional_str(item, "default_branch"),
        archived: item.get("archived").and_then(Value::as_bool).unwrap_or(false),
        has_issues: item.get("has_issues").and_then(Value::as_bool),
        has_pull_requests: None,
        has_actions: None,
        open_issues_count: item.get("open_issues_count").and_then(Value::as_u64),
    })
}

#[derive(Default)]
struct LinkHeader {
    has_next: bool,
    last_page: Option<u64>,
}

fn link_header(link: &str) -> LinkHeader {
    let mut header = LinkHeader::default();
    for part in link.split(',') {
        let mut segments = part.split(';');
        let Some(target) = segments.next() else {
            continue;
        };
        let target = target.trim().trim_start_matches('<').trim_end_matches('>');
        let relationships = segments
            .filter_map(|segment| segment.trim().strip_prefix("rel="))
            .map(|value| value.trim_matches('"'));
        for relationship in relationships {
            for rel in relationship.split_whitespace() {
                if rel == "next" {
                    header.has_next = true;
                } else if rel == "last" {
                    header.last_page = Url::parse(target).ok().and_then(|url| {
                        url.query_pairs()
                            .find_map(|(key, value)| (key == "page").then(|| value.parse::<u64>().ok()).flatten())
                    });
                }
            }
        }
    }
    header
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

impl GitHubProvider {
    fn set_github_issue_milestone(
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
        let payload = serde_json::json!({"milestone": milestone_id});
        let _ = self
            .http
            .patch_json_accepted(&url, &borrowed, &payload, actor, "GitHub update milestone", &[])?;
        Ok(())
    }
}

fn parse_github_action_run(item: &Value) -> super::ActionRun {
    let id = item.get("id").map_or_else(|| "0".to_owned(), ToString::to_string);
    let status_raw = string_field(item, "status").unwrap_or_default();
    let conclusion = string_field(item, "conclusion").filter(|value| !value.is_empty());
    let status = super::normalize_action_status(&status_raw, conclusion.as_deref());
    let number = item.get("run_number").and_then(Value::as_u64).unwrap_or(0);
    let name = string_field(item, "name").unwrap_or_else(|| "Workflow run".to_owned());
    let title = string_field(item, "display_title")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| name.clone());
    let pull_request_number = item
        .get("pull_requests")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|pr| pr.get("number"))
        .and_then(Value::as_u64)
        .or_else(|| {
            item.get("pull_requests")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(|pr| pr.get("number"))
                .and_then(Value::as_str)
                .and_then(|value| value.parse().ok())
        });
    super::ActionRun {
        id,
        number,
        title,
        workflow_name: name,
        status,
        conclusion,
        branch: optional_str(item, "head_branch"),
        commit_sha: optional_str(item, "head_sha"),
        event: optional_str(item, "event"),
        web_url: string_field(item, "html_url").unwrap_or_default(),
        created_at: optional_str(item, "created_at"),
        updated_at: optional_str(item, "updated_at"),
        actor: item
            .get("actor")
            .and_then(|user| parse_person(user, &["login"], &["name", "login"])),
        pull_request_number,
    }
}

fn parse_github_action_job(item: &Value) -> super::ActionJob {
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
