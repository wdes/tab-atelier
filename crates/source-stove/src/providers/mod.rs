// SPDX-License-Identifier: MPL-2.0

//! Pluggable source-provider abstraction.
//!
//! Every provider implements [`Provider`] and is registered in
//! [`ProviderRegistry`]. Sources store a provider slug rather than an enum, so
//! adding a provider means adding one module and one registration line - no
//! route, data-model or UI change.

mod gitea;
mod github;
mod gitlab;
mod http;

use std::collections::BTreeMap;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::audit::{AuditActor, AuditLog};
use crate::data::{Repository, Source, TokenScopeInfo};

use self::gitea::GiteaProvider;
use self::github::GitHubProvider;
use self::gitlab::GitLabProvider;
pub use self::http::{QuotaSink, QuotaUpdate};

/// A provider error suitable for storing on a source or returning to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError(pub String);

impl std::fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ProviderError {}

/// A user shown as an avatar bubble (assignee or approver).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct Person {
    pub name: String,
    pub username: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// One repository label rendered as a Bootstrap badge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct LabelItem {
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// One repository milestone; `id` is the provider value used when assigning.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct MilestoneItem {
    pub id: u64,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub due_on: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
}

/// One open issue with labels and assignees.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct IssueItem {
    pub number: u64,
    pub title: String,
    pub web_url: String,
    #[serde(default)]
    pub labels: Vec<LabelItem>,
    #[serde(default)]
    pub milestone: Option<MilestoneItem>,
    #[serde(default)]
    pub assignees: Vec<Person>,
    #[serde(default)]
    pub created_at: Option<String>,
}

/// One open pull/merge request with labels, assignees, approvals and draft info.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestItem {
    pub number: u64,
    pub title: String,
    pub web_url: String,
    #[serde(default)]
    pub author: Option<Person>,
    #[serde(default)]
    pub labels: Vec<LabelItem>,
    #[serde(default)]
    pub milestone: Option<MilestoneItem>,
    #[serde(default)]
    pub assignees: Vec<Person>,
    #[serde(default)]
    pub assignees_known: bool,
    #[serde(default)]
    pub approvals: Vec<Person>,
    #[serde(default)]
    pub approvals_known: bool,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub target_branch: String,
    #[serde(default)]
    pub created_at: String,
    /// Head commit SHA reported by the listing endpoint, used to detect a new
    /// PR revision without refetching file details.
    #[serde(default)]
    pub head_sha: String,
    /// Whether the user has opened this pull request at least once.
    #[serde(default)]
    pub viewed: bool,
    /// Whether every file in the PR is currently approved for the user.
    #[serde(default)]
    pub all_files_reviewed: bool,
}

/// One changed file inside a pull/merge request with a reviewable unified diff.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestFile {
    pub path: String,
    #[serde(default)]
    pub old_path: Option<String>,
    pub status: String,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    pub diff: String,
    pub content_hash: String,
    #[serde(default)]
    pub binary: bool,
}

/// One conversation comment or review summary on a pull/merge request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestComment {
    pub id: String,
    #[serde(default)]
    pub author: Option<Person>,
    pub body: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub web_url: Option<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub reply_to_id: Option<String>,
    #[serde(default)]
    pub body_html: String,
}

/// One inline review thread on a pull/merge request file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestThread {
    pub id: String,
    #[serde(default)]
    pub resolved: bool,
    #[serde(default)]
    pub outdated: bool,
    pub path: String,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default)]
    pub diff_hunk: Option<String>,
    #[serde(default)]
    pub diff_hunk_html: String,
    #[serde(default)]
    pub comments: Vec<PullRequestComment>,
}

/// Pull/merge request metadata and changed files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestDetail {
    pub number: u64,
    pub title: String,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub author: Option<Person>,
    #[serde(default)]
    pub source_branch: String,
    #[serde(default)]
    pub target_branch: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    pub web_url: String,
    #[serde(default)]
    pub base_sha: String,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub description_html: String,
    #[serde(default)]
    pub files: Vec<PullRequestFile>,
    #[serde(default)]
    pub comments: Vec<PullRequestComment>,
    #[serde(default)]
    pub threads: Vec<PullRequestThread>,
    #[serde(default)]
    pub labels: Vec<LabelItem>,
    #[serde(default)]
    pub available_labels: Vec<LabelItem>,
    #[serde(default)]
    pub milestone: Option<MilestoneItem>,
    #[serde(default)]
    pub available_milestones: Vec<MilestoneItem>,
    #[serde(default)]
    pub assignees: Vec<Person>,
    #[serde(default)]
    pub viewer: Option<Person>,
}

/// A repository as reported by a provider's API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRepository {
    pub external_id: String,
    pub path: String,
    pub name: String,
    pub description: Option<String>,
    pub web_url: String,
    pub pull_requests_url: String,
    pub default_branch: Option<String>,
    pub archived: bool,
    pub has_issues: Option<bool>,
    pub has_pull_requests: Option<bool>,
    pub has_actions: Option<bool>,
    pub open_issues_count: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ActionStep {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ActionJob {
    pub id: String,
    pub name: String,
    pub stage: String,
    pub status: String,
    pub web_url: Option<String>,
    pub steps: Vec<ActionStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ActionRun {
    pub id: String,
    pub number: u64,
    pub title: String,
    pub workflow_name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub event: Option<String>,
    pub web_url: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub actor: Option<Person>,
    pub pull_request_number: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ActionRunsPage {
    pub runs: Vec<ActionRun>,
    pub total: Option<u64>,
    pub has_more: bool,
}

/// Issue and open pull/merge request totals for one repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCounts {
    pub issues: u64,
    pub open_prs: u64,
}

/// Human-readable provider metadata for the UI's "add source" form.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct ProviderDescriptor {
    pub id: String,
    pub name: String,
    pub default_base_url: String,
    pub token_label: String,
    pub supports_email: bool,
}

/// Lower-cased email headers with folded lines unfolded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailHeaders {
    values: BTreeMap<String, String>,
}

impl EmailHeaders {
    /// Parse a raw header block. Header names are lower-cased and folded
    /// continuation lines are joined with a single space.
    #[must_use]
    pub fn parse(raw: &[u8]) -> Self {
        let text = String::from_utf8_lossy(raw).replace("\r\n", "\n").replace('\r', "\n");
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        let mut current: Option<String> = None;
        for line in text.lines() {
            if line.starts_with(' ') || line.starts_with('\t') {
                if let Some(name) = &current
                    && let Some(value) = values.get_mut(name)
                {
                    let continuation = line.trim();
                    if !value.is_empty() && !continuation.is_empty() {
                        value.push(' ');
                    }
                    value.push_str(continuation);
                }
                continue;
            }
            if line.trim().is_empty() {
                current = None;
                continue;
            }
            if let Some((name, value)) = line.split_once(':') {
                let key = name.trim().to_ascii_lowercase();
                values.entry(key.clone()).or_insert_with(|| value.trim().to_owned());
                current = Some(key);
            } else {
                current = None;
            }
        }
        Self { values }
    }

    /// Build headers from already-separated pairs. Intended for tests and
    /// synthetic events.
    #[must_use]
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let values = pairs
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), (*value).to_owned()))
            .collect();
        Self { values }
    }

    /// Case-insensitive header lookup.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    /// Iterate over the parsed headers.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

/// What kind of repository item an email notification refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmailEventKind {
    Issue,
    PullRequest,
}

impl EmailEventKind {
    /// Stable lowercase label used in events and the frontend.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::PullRequest => "pull_request",
        }
    }
}

/// A repository event recognised in an email by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmailSignal {
    pub provider: String,
    pub repo_path: String,
    pub instance: String,
    pub event_type: Option<String>,
    pub kind: Option<EmailEventKind>,
    pub number: Option<u64>,
}

fn format_host_port(host: String, port: Option<u16>) -> String {
    match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

fn host_port_from_url(url: &Url) -> Option<String> {
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(format_host_port(host, url.port()))
}

/// Lower-cased host (with non-default port when present) from an absolute URL.
#[must_use]
pub(crate) fn host_from_url(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_matches(['<', '>']);
    let url = Url::parse(trimmed).ok()?;
    host_port_from_url(&url)
}

/// Lower-cased host from a header that may contain an angle-bracketed URL.
#[must_use]
pub(crate) fn host_from_url_header(value: &str) -> Option<String> {
    for token in value
        .split(|character: char| character.is_whitespace() || character == ',' || character == '<' || character == '>')
    {
        let token = token.trim();
        if (token.starts_with("http://") || token.starts_with("https://"))
            && let Some(host) = host_from_url(token)
        {
            return Some(host);
        }
    }
    None
}

fn host_port_from_token(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_matches(['<', '>', ',', ';']).trim_end_matches('.');
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return None;
    }
    let url = Url::parse(&format!("https://{trimmed}")).ok()?;
    host_port_from_url(&url)
}

/// Lower-cased host from an email Message-Id domain.
#[must_use]
pub(crate) fn host_from_message_id(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let inner = trimmed
        .split_once('<')
        .map_or(trimmed, |(_, rest)| {
            rest.split_once('>').map_or(rest, |(inside, _)| inside)
        })
        .trim();
    let (_, domain) = inner.rsplit_once('@')?;
    host_port_from_token(domain)
}

/// Lower-cased host suffix from a List-Id bracket domain.
#[must_use]
pub(crate) fn host_from_list_id(value: &str) -> Option<String> {
    let (_, rest) = value.split_once('<')?;
    let inside = rest.split_once('>').map_or(rest, |(inside, _)| inside).trim();
    let token = inside.split_whitespace().next()?;
    host_port_from_token(token)
}

/// Lower-cased host from a value that may be a URL, header list, or bare host.
#[must_use]
pub(crate) fn host_from_value(value: &str) -> Option<String> {
    host_from_url_header(value)
        .or_else(|| host_from_url(value))
        .or_else(|| host_port_from_token(value))
}

/// Extract the trailing numeric path segment from a provider link.
#[must_use]
pub(crate) fn trailing_path_number(value: &str) -> Option<u64> {
    let trimmed = value.trim().trim_matches(['<', '>']);
    let url = Url::parse(trimmed).ok()?;
    let segment = url.path_segments()?.rfind(|part| !part.is_empty())?;
    segment.parse::<u64>().ok()
}

/// Match an event's provider instance host against a source's base URL host.
#[must_use]
pub(crate) fn instance_matches_source(instance: &str, source_base_url: &str) -> bool {
    let Some((source_host, source_port)) = Url::parse(source_base_url.trim()).ok().as_ref().and_then(|url| {
        let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        Some((host, url.port().map(|port| port.to_string())))
    }) else {
        return false;
    };
    let Some(event_instance) = host_port_from_token(instance) else {
        return false;
    };
    let (event_host, event_port) = match event_instance.rsplit_once(':') {
        Some((host, port)) => (host.to_owned(), Some(port.to_owned())),
        None => (event_instance, None),
    };
    let host_matches = event_host == source_host || event_host.ends_with(&format!(".{source_host}"));
    if !host_matches {
        return false;
    }
    event_port
        .as_deref()
        .is_none_or(|event_port| source_port.as_deref() == Some(event_port))
}

/// One source provider layer.
pub trait Provider: Send + Sync {
    /// The stable slug stored in `Source.provider`.
    fn descriptor(&self) -> ProviderDescriptor;

    /// Validate provider-specific source settings.
    ///
    /// # Errors
    ///
    /// Returns a readable validation error.
    fn validate_source(&self, source: &Source) -> Result<(), String> {
        validate_base_url(&source.base_url)?;
        if source.token.trim().is_empty() {
            return Err("an API key is required".to_owned());
        }
        Ok(())
    }

    /// List every repository visible to the source's credential.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    fn list_repositories(&self, source: &Source, actor: &AuditActor) -> Result<Vec<RemoteRepository>, ProviderError>;

    /// Fetch current open issue and open PR/MR counts for one repository.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    fn fetch_counts(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<ProviderCounts, ProviderError>;

    /// Base URL of the provider's REST API for this source.
    ///
    /// # Errors
    ///
    /// Returns an error when the source's base URL is invalid.
    fn api_base_url(&self, source: &Source) -> Result<String, ProviderError>;

    /// Fetch the token's scopes or probed capability labels from the provider.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error when scopes cannot be fetched.
    fn fetch_token_scopes(&self, source: &Source, actor: &AuditActor) -> Result<TokenScopeInfo, ProviderError>;

    /// Refuse a repository-writing workflow when the saved token scopes are
    /// missing or insufficient. Implementations never make network requests.
    ///
    /// # Errors
    ///
    /// Returns an actionable refusal message for the user.
    fn validate_write_scopes(&self, source: &Source, needs_workflow_write: bool) -> Result<(), String>;

    /// List open issues, labels, assignees and creation dates.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    fn list_issues(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<IssueItem>, ProviderError>;

    /// List open pull/merge requests with labels, assignees, approvals, draft
    /// state, target branch and creation date.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    fn list_pull_requests(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<PullRequestItem>, ProviderError>;

    /// Fetch the approvers of one pull/merge request on demand.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn fetch_pull_request_approvals(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<Vec<Person>, ProviderError> {
        Err(ProviderError(
            "this provider does not support pull request approvals".to_owned(),
        ))
    }

    /// Fetch assignees for one pull/merge request on demand.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn fetch_pull_request_assignees(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<Vec<Person>, ProviderError> {
        Err(ProviderError(
            "this provider does not support pull request assignees".to_owned(),
        ))
    }

    /// Fetch recent CI workflow runs/pipelines for a repository.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn fetch_action_runs(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
        offset: usize,
        limit: usize,
    ) -> Result<ActionRunsPage, ProviderError> {
        Err(ProviderError("this provider does not support Actions".to_owned()))
    }

    /// Fetch jobs/steps for one workflow run/pipeline.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn fetch_action_jobs(
        &self,
        source: &Source,
        repository: &Repository,
        run_id: &str,
        actor: &AuditActor,
    ) -> Result<Vec<ActionJob>, ProviderError> {
        Err(ProviderError("this provider does not support Actions".to_owned()))
    }

    /// Re-run all failed jobs of one workflow run/pipeline.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn retry_action_run(
        &self,
        source: &Source,
        repository: &Repository,
        run_id: &str,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        Err(ProviderError("this provider does not support Actions".to_owned()))
    }

    /// Re-run one failed job of a workflow run/pipeline.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn retry_action_job(
        &self,
        source: &Source,
        repository: &Repository,
        run_id: &str,
        job_id: &str,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        Err(ProviderError("this provider does not support Actions".to_owned()))
    }

    /// Fetch one pull/merge request and its changed files as unified diffs.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn fetch_pull_request_detail(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<PullRequestDetail, ProviderError> {
        Err(ProviderError(
            "this provider does not support pull request diffs".to_owned(),
        ))
    }

    /// List every milestone defined on a repository.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn fetch_repository_milestones(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<MilestoneItem>, ProviderError> {
        Err(ProviderError("this provider does not support milestones".to_owned()))
    }

    /// Assign or clear the milestone of one pull/merge request.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn update_pull_request_milestone(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        milestone_id: Option<u64>,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        Err(ProviderError(
            "this provider does not support pull request milestones".to_owned(),
        ))
    }

    /// Assign or clear the milestone of one issue.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn update_issue_milestone(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        milestone_id: Option<u64>,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        Err(ProviderError(
            "this provider does not support issue milestones".to_owned(),
        ))
    }

    /// List every label defined on a repository.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn fetch_repository_labels(
        &self,
        source: &Source,
        repository: &Repository,
        actor: &AuditActor,
    ) -> Result<Vec<LabelItem>, ProviderError> {
        Err(ProviderError(
            "this provider does not support repository labels".to_owned(),
        ))
    }

    /// Replace the labels attached to a pull/merge request.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn update_pull_request_labels(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        labels: &[String],
        actor: &AuditActor,
    ) -> Result<Vec<LabelItem>, ProviderError> {
        Err(ProviderError(
            "this provider does not support updating pull request labels".to_owned(),
        ))
    }

    /// Replace the labels attached to an issue.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn update_issue_labels(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        labels: &[String],
        actor: &AuditActor,
    ) -> Result<Vec<LabelItem>, ProviderError> {
        Err(ProviderError(
            "this provider does not support updating issue labels".to_owned(),
        ))
    }

    /// Replace the title of an issue.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn update_issue_title(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        title: &str,
        actor: &AuditActor,
    ) -> Result<String, ProviderError> {
        Err(ProviderError(
            "this provider does not support updating issue titles".to_owned(),
        ))
    }

    /// Replace the title of a pull/merge request.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn update_pull_request_title(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        title: &str,
        actor: &AuditActor,
    ) -> Result<String, ProviderError> {
        Err(ProviderError(
            "this provider does not support updating pull request titles".to_owned(),
        ))
    }

    /// Fetch one repository file's raw bytes at a commit or ref.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn fetch_file_bytes(
        &self,
        source: &Source,
        repository: &Repository,
        path: &str,
        git_ref: &str,
        actor: &AuditActor,
    ) -> Result<Vec<u8>, ProviderError> {
        Err(ProviderError(
            "this provider does not support reading repository files".to_owned(),
        ))
    }

    /// Assign the authenticated provider account to a pull/merge request.
    ///
    /// # Errors
    ///
    /// Returns a provider/API error.
    #[allow(unused_variables)]
    fn assign_pull_request_to_self(
        &self,
        source: &Source,
        repository: &Repository,
        number: u64,
        actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        Err(ProviderError(
            "this provider does not support assigning pull requests".to_owned(),
        ))
    }

    /// Submit an approve/comment/reject review for a pull/merge request.
    ///
    /// `action` is one of `approve`, `comment` or `reject`.
    ///
    /// # Errors
    ///
    /// Returns a provider error when the review cannot be submitted.
    fn submit_pull_request_review(
        &self,
        _source: &Source,
        _repository: &Repository,
        _number: u64,
        _action: &str,
        _body: &str,
        _actor: &AuditActor,
    ) -> Result<(), ProviderError> {
        Err(ProviderError(
            "this provider does not support submitting pull request reviews".to_owned(),
        ))
    }

    /// Match repository activity headers for this provider.
    fn match_email(&self, _headers: &EmailHeaders) -> Option<EmailSignal> {
        None
    }
}

/// Registry of all available provider layers.
pub struct ProviderRegistry {
    providers: Vec<Box<dyn Provider>>,
    descriptors: BTreeMap<String, ProviderDescriptor>,
}

impl ProviderRegistry {
    /// Build the registry with the built-in providers.
    #[must_use]
    pub fn builtin(audit: Arc<AuditLog>) -> Self {
        Self::builtin_with_quota(audit, None)
    }

    /// Build the registry with a shared quota-observation callback.
    #[must_use]
    pub fn builtin_with_quota(audit: Arc<AuditLog>, quota_sink: Option<QuotaSink>) -> Self {
        let mut registry = Self {
            providers: Vec::new(),
            descriptors: BTreeMap::new(),
        };
        registry.register(Box::new(GiteaProvider::new(Arc::clone(&audit), quota_sink.clone())));
        registry.register(Box::new(GitLabProvider::new(Arc::clone(&audit), quota_sink.clone())));
        registry.register(Box::new(GitHubProvider::new(audit, quota_sink)));
        registry
    }

    /// Add one provider layer. Registering the same slug twice replaces the
    /// old descriptor but keeps lookup deterministic.
    pub fn register(&mut self, provider: Box<dyn Provider>) {
        let descriptor = provider.descriptor();
        self.descriptors.insert(descriptor.id.clone(), descriptor);
        self.providers.push(provider);
    }

    /// Look up a provider by slug.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&dyn Provider> {
        self.providers
            .iter()
            .find(|provider| provider.descriptor().id == id)
            .map(Box::as_ref)
    }

    /// Display metadata for every registered provider, sorted by name.
    #[must_use]
    pub fn descriptors(&self) -> Vec<ProviderDescriptor> {
        let mut descriptors = self.descriptors.values().cloned().collect::<Vec<_>>();
        descriptors.sort_by(|left, right| left.name.cmp(&right.name));
        descriptors
    }

    /// Provider display name, falling back to the slug for removed providers.
    #[must_use]
    pub fn display_name(&self, id: &str) -> String {
        self.descriptors
            .get(id)
            .map_or_else(|| id.to_owned(), |descriptor| descriptor.name.clone())
    }

    /// Find the first provider that recognises an email's headers.
    #[must_use]
    pub fn match_email(&self, headers: &EmailHeaders) -> Option<EmailSignal> {
        self.providers.iter().find_map(|provider| provider.match_email(headers))
    }
}

impl std::fmt::Debug for ProviderRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderRegistry")
            .field("providers", &self.descriptors.keys().collect::<Vec<_>>())
            .finish()
    }
}

pub(crate) fn normalize_label_color(raw: &str) -> Option<String> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(format!("#{hex}"))
    } else {
        None
    }
}

pub(crate) fn parse_milestone(value: Option<&Value>) -> Option<MilestoneItem> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let id = value
        .get("number")
        .and_then(Value::as_u64)
        .or_else(|| value.get("id").and_then(Value::as_u64))?;
    let title = value.get("title").and_then(Value::as_str)?.trim();
    if title.is_empty() {
        return None;
    }
    Some(MilestoneItem {
        id,
        title: title.to_owned(),
        description: value
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        due_on: value
            .get("due_on")
            .or_else(|| value.get("due_date"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|text| !text.is_empty()),
        state: value
            .get("state")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|text| !text.is_empty()),
    })
}

pub(crate) fn parse_milestones(value: Option<&Value>) -> Vec<MilestoneItem> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items.iter().filter_map(|item| parse_milestone(Some(item))).collect()
}

pub(crate) fn parse_labels(value: Option<&Value>) -> Vec<LabelItem> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::String(name) if !name.is_empty() => Some(LabelItem {
                name: name.clone(),
                color: None,
                description: None,
            }),
            Value::Object(_) => {
                let name = item.get("name").and_then(Value::as_str)?;
                if name.is_empty() {
                    return None;
                }
                Some(LabelItem {
                    name: name.to_owned(),
                    color: item
                        .get("color")
                        .and_then(Value::as_str)
                        .and_then(normalize_label_color),
                    description: item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|description| !description.is_empty())
                        .map(str::to_owned),
                })
            }
            _ => None,
        })
        .collect()
}

pub(crate) fn parse_person(value: &Value, username_keys: &[&str], name_keys: &[&str]) -> Option<Person> {
    let username = username_keys
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .unwrap_or_default();
    let name = name_keys
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .unwrap_or(username);
    if username.is_empty() && name.is_empty() {
        return None;
    }
    let username = if username.is_empty() {
        name.to_owned()
    } else {
        username.to_owned()
    };
    let avatar_url = value
        .get("avatar_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    Some(Person {
        name: name.to_owned(),
        username,
        avatar_url,
    })
}

pub(crate) fn parse_people(value: Option<&Value>, username_keys: &[&str], name_keys: &[&str]) -> Vec<Person> {
    let items = match value {
        Some(Value::Array(items)) => items.clone(),
        Some(single @ Value::Object(_)) => vec![single.clone()],
        _ => Vec::new(),
    };
    let mut people: Vec<Person> = Vec::new();
    for item in &items {
        if let Some(person) = parse_person(item, username_keys, name_keys)
            && !people.iter().any(|known| known.username == person.username)
        {
            people.push(person);
        }
    }
    people
}

pub(crate) fn parse_u64_field(value: &Value, field: &str) -> Option<u64> {
    match value.get(field) {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.parse::<u64>().ok(),
        _ => None,
    }
}

pub(crate) fn string_field(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(Value::as_str).map(str::to_owned)
}

/// Sort and deduplicate a provider scope list while preserving scope spelling.
pub(crate) fn normalize_scopes(scopes: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut normalized = scopes
        .into_iter()
        .map(|scope| scope.trim().to_owned())
        .filter(|scope| !scope.is_empty())
        .collect::<Vec<_>>();
    normalized.sort();
    normalized.dedup();
    normalized
}

/// Parse a provider response's `scopes` string array.
pub(crate) fn parse_scopes_field(value: &Value, context: &str) -> Result<Vec<String>, ProviderError> {
    let items = value
        .get("scopes")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError(format!("{context}: response is missing scopes array")))?;
    Ok(normalize_scopes(
        items.iter().filter_map(Value::as_str).map(str::to_owned),
    ))
}

/// Render scopes for user-facing refusal messages.
pub(crate) fn format_scopes(scopes: &[String]) -> String {
    if scopes.is_empty() {
        "none".to_owned()
    } else {
        scopes.join(", ")
    }
}

pub(crate) fn require_known_scopes(provider: &str, source: &Source) -> Result<(), String> {
    let info = &source.token_scopes;
    if !info.is_known() {
        return info.error.as_deref().map_or_else(
            || {
                Err(format!(
                    "{provider} token scopes for source {:?} have not been checked; refresh token scopes first.",
                    source.label
                ))
            },
            |error| {
                Err(format!(
                    "{provider} token scopes for source {:?} are unavailable: {error}. Fix the token and refresh token scopes.",
                    source.label
                ))
            },
        );
    }
    Ok(())
}

pub(crate) fn sort_issues(issues: &mut [IssueItem]) {
    issues.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.number.cmp(&left.number))
    });
}

/// Group/sort pull requests: by target branch, non-draft before draft, then
/// newest creation date first.
pub(crate) fn sort_pull_requests(pull_requests: &mut [PullRequestItem]) {
    pull_requests.sort_by(|left, right| {
        left.target_branch
            .cmp(&right.target_branch)
            .then_with(|| left.is_draft.cmp(&right.is_draft))
            .then_with(|| right.created_at.cmp(&left.created_at))
            .then_with(|| right.number.cmp(&left.number))
    });
}

pub(crate) fn validate_base_url(base_url: &str) -> Result<Url, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("base URL is required".to_owned());
    }
    let url = Url::parse(trimmed).map_err(|error| format!("invalid base URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("base URL must use http or https".to_owned());
    }
    if url.host_str().is_none() {
        return Err("base URL must include a host".to_owned());
    }
    Ok(url)
}

pub(crate) fn required_str(value: &Value, field: &str, context: &str) -> Result<String, ProviderError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ProviderError(format!("{context}: response is missing string field `{field}`")))
}

pub(crate) fn optional_str(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub(crate) fn id_string(value: &Value, context: &str) -> Result<String, ProviderError> {
    match value.get("id") {
        Some(Value::Number(number)) => Ok(number.to_string()),
        Some(Value::String(text)) => Ok(text.clone()),
        _ => Err(ProviderError(format!("{context}: response is missing identifier"))),
    }
}

pub(crate) fn optional_id_string(value: &Value) -> Option<String> {
    match value.get("id") {
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

pub(crate) fn sort_pull_request_comments(comments: &mut [PullRequestComment]) {
    comments.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
}

pub(crate) fn sort_pull_request_threads(threads: &mut [PullRequestThread]) {
    threads.sort_by(|left, right| {
        left.path
            .to_ascii_lowercase()
            .cmp(&right.path.to_ascii_lowercase())
            .then_with(|| left.line.cmp(&right.line))
            .then_with(|| left.id.cmp(&right.id))
    });
}

pub(crate) fn json_array(body: &str, context: &str) -> Result<Vec<Value>, ProviderError> {
    let parsed: Value =
        serde_json::from_str(body).map_err(|error| ProviderError(format!("{context}: invalid JSON: {error}")))?;
    parsed
        .as_array()
        .cloned()
        .ok_or_else(|| ProviderError(format!("{context}: expected a JSON array")))
}

/// Content type for a repository file whose extension is a previewable image.
#[must_use]
pub(crate) fn image_content_type_for_path(path: &str) -> Option<&'static str> {
    let (_, extension) = path.rsplit_once('.')?;
    let extension = extension.to_ascii_lowercase();
    match extension.as_str() {
        "svg" => Some("image/svg+xml"),
        "png" | "apng" => Some("image/png"),
        "jpg" | "jpeg" | "jpe" | "jfif" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" | "cur" => Some("image/x-icon"),
        "avif" => Some("image/avif"),
        "jxl" | "jpxl" => Some("image/jxl"),
        "jpx" => Some("image/jpx"),
        "jp2" | "j2k" | "j2c" => Some("image/jp2"),
        "tif" | "tiff" => Some("image/tiff"),
        "heic" => Some("image/heic"),
        "heif" => Some("image/heif"),
        "psd" => Some("image/vnd.adobe.photoshop"),
        "xbm" => Some("image/x-xbitmap"),
        "pbm" => Some("image/x-portable-bitmap"),
        "pgm" => Some("image/x-portable-graymap"),
        "ppm" => Some("image/x-portable-pixmap"),
        "xpm" => Some("image/x-xpixmap"),
        "qoi" => Some("image/qoi"),
        "exr" => Some("image/x-exr"),
        "tga" => Some("image/x-tga"),
        _ => None,
    }
}

/// Render a comment body to sanitized HTML.
#[must_use]
pub(crate) fn render_comment_html(body: &str, path_hint: Option<&str>) -> String {
    tab_atelier_render::markdown_to_sanitized_html_with_path(body, path_hint)
}

pub(crate) fn render_diff_hunk_html(hunk: &str, path_hint: Option<&str>) -> String {
    tab_atelier_render::diff_hunk_to_sanitized_html(hunk, path_hint)
}

/// Build a unified file diff and its review state hash from provider fields.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn build_pull_request_file(
    path: &str,
    old_path: Option<&str>,
    status: &str,
    additions: u64,
    deletions: u64,
    file_patch: Option<&str>,
    state_token: Option<&str>,
) -> PullRequestFile {
    let old = old_path.filter(|value| !value.is_empty()).unwrap_or(path);
    let mut diff = format!("diff --git a/{old} b/{path}\n");
    match status {
        "added" => {
            diff.push_str("--- /dev/null\n+++ b/");
            diff.push_str(path);
            diff.push('\n');
        }
        "deleted" => {
            diff.push_str("--- a/");
            diff.push_str(old);
            diff.push_str("\n+++ /dev/null\n");
        }
        "renamed" => {
            if old != path {
                diff.push_str("rename from ");
                diff.push_str(old);
                diff.push_str("\nrename to ");
                diff.push_str(path);
                diff.push('\n');
            }
            diff.push_str("--- a/");
            diff.push_str(old);
            diff.push_str("\n+++ b/");
            diff.push_str(path);
            diff.push('\n');
        }
        _ => {
            diff.push_str("--- a/");
            diff.push_str(old);
            diff.push_str("\n+++ b/");
            diff.push_str(path);
            diff.push('\n');
        }
    }
    let binary = file_patch.is_none();
    if let Some(file_patch) = file_patch.filter(|value| !value.is_empty()) {
        diff.push_str(file_patch);
        if !diff.ends_with('\n') {
            diff.push('\n');
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(status.as_bytes());
    hasher.update(b"\n");
    hasher.update(diff.as_bytes());
    if binary && let Some(token) = state_token {
        hasher.update(b"\n");
        hasher.update(token.as_bytes());
    }
    let mut content_hash = String::with_capacity(64);
    for byte in hasher.finalize() {
        content_hash.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        content_hash.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    PullRequestFile {
        path: path.to_owned(),
        old_path: (old != path).then(|| old.to_owned()),
        status: status.to_owned(),
        additions,
        deletions,
        diff,
        content_hash,
        binary,
    }
}

pub(crate) fn count_patch_lines(patch: &str) -> (u64, u64) {
    let mut additions = 0_u64;
    let mut deletions = 0_u64;
    for line in patch.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }
    (additions, deletions)
}

/// Normalize provider-specific run/job statuses into one UI vocabulary.
#[must_use]
pub fn normalize_action_status(status: &str, conclusion: Option<&str>) -> String {
    let raw = status.trim().to_ascii_lowercase();
    let conclusion = conclusion.map(|value| value.trim().to_ascii_lowercase());
    let value = if matches!(raw.as_str(), "completed" | "finished" | "complete") {
        conclusion
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "completed".to_owned())
    } else if let Some(conclusion) = conclusion.as_deref()
        && matches!(conclusion, "failure" | "failed" | "timed_out")
    {
        conclusion.to_owned()
    } else {
        raw
    };
    match value.as_str() {
        "success" | "passed" => "success".to_owned(),
        "failure" | "failed" | "error" | "timed_out" | "action_required" => "failure".to_owned(),
        "cancelled" | "canceled" | "stale" | "stopped" => "cancelled".to_owned(),
        "skipped" | "neutral" => "skipped".to_owned(),
        "in_progress" | "running" | "preparing" => "running".to_owned(),
        "queued"
        | "pending"
        | "requested"
        | "waiting"
        | "waiting_for_resource"
        | "created"
        | "scheduled"
        | "manual" => "queued".to_owned(),
        _ => value,
    }
}
