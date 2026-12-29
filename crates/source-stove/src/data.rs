// SPDX-License-Identifier: MPL-2.0

//! Persistent per-user source, project, repository and mail state.
//!
//! `users.json` is owned by the CLI; this module owns `data.json`, which is
//! loaded by the server and saved atomically under a lock after each mutation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::providers::{
    IssueItem, LabelItem, MilestoneItem, Person, PullRequestComment, PullRequestItem, PullRequestThread,
};
use crate::review::ReviewFinding;

use crate::util::write_private_atomic;

const fn default_true() -> bool {
    true
}

/// Token scopes/capabilities last fetched from the provider.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct TokenScopeInfo {
    /// Provider-reported token type, such as `classic`, `fine-grained`,
    /// `personal access token` or `access token`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Provider-reported scopes, or probed capability labels for providers
    /// that do not expose fine-grained token permissions.
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub checked_at: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
}

impl TokenScopeInfo {
    /// Whether the fetched scope list contains a scope or probed capability.
    #[must_use]
    pub fn contains(&self, scope: &str) -> bool {
        self.scopes.iter().any(|item| item.eq_ignore_ascii_case(scope))
    }

    /// Whether scopes were fetched successfully and can be used for preflight.
    #[must_use]
    pub const fn is_known(&self) -> bool {
        self.checked_at.is_some() && self.error.is_none()
    }
}

/// Stored credential for one provider host/account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Source {
    pub id: String,
    /// Provider registry slug (`github`, `gitlab`, `gitea`, ...).
    pub provider: String,
    pub label: String,
    pub base_url: String,
    #[serde(default)]
    pub username: String,
    /// Write-only API key. Never exposed through a view.
    pub token: String,
    pub created_at: u64,
    #[serde(default)]
    pub last_sync_at: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub token_scopes: TokenScopeInfo,
    /// Last provider quota remaining observed on a response.
    #[serde(default)]
    pub quota_remaining: Option<u64>,
    /// Unix timestamp when `quota_remaining` was observed.
    #[serde(default)]
    pub quota_remaining_at: Option<u64>,
}

/// Counts shown on an enabled repository card.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct RepoCounts {
    #[serde(default)]
    pub issues: Option<u64>,
    #[serde(default)]
    pub open_prs: Option<u64>,
    #[serde(default)]
    pub refreshed_at: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
}

/// One repository discovered from a source.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Repository {
    pub id: String,
    pub source_id: String,
    pub provider: String,
    pub external_id: String,
    /// Provider-native full path (`org/repo` or GitLab `group/sub/repo`).
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub web_url: String,
    #[serde(default)]
    pub pull_requests_url: String,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub archived: bool,
    /// False when the provider reported the issue tracker disabled.
    #[serde(default)]
    pub has_issues: Option<bool>,
    /// False when the provider reported pull requests disabled.
    #[serde(default)]
    pub has_pull_requests: Option<bool>,
    /// False when the provider reported Actions/workflows disabled.
    #[serde(default)]
    pub has_actions: Option<bool>,
    /// Open issues plus open pull requests reported by the provider.
    #[serde(default)]
    pub open_issues_count: Option<u64>,
    /// False when the latest sync no longer returned this repository.
    #[serde(default = "default_true")]
    pub available: bool,
    /// True when the user has set the repository up in Source Stove.
    #[serde(default)]
    pub setup: bool,
    /// Hidden from the home and discovery lists; restored from the dismissed page.
    #[serde(default)]
    pub dismissed: bool,
    /// Pinned above non-favorites on repository listings.
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub counts: RepoCounts,
    #[serde(default)]
    pub last_event_at: Option<u64>,
}

/// A user-created grouping of repositories.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub created_at: u64,
}

/// One IMAP folder tracked by an account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImapFolder {
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub selected: bool,
    /// Highest UID already processed; only strictly newer messages are new.
    #[serde(default)]
    pub last_uid: u32,
    #[serde(default)]
    pub uid_validity: Option<u32>,
}

/// An IMAP mailbox account watched by the background worker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImapAccount {
    pub id: String,
    pub label: String,
    pub host: String,
    pub port: u16,
    /// `tls`, `starttls` or `plain`.
    #[serde(default = "default_imap_security")]
    pub security: String,
    pub username: String,
    /// Write-only mailbox password. Never exposed through a view.
    pub password: String,
    #[serde(default)]
    pub folders: Vec<ImapFolder>,
    pub created_at: u64,
    #[serde(default)]
    pub last_polled_at: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

fn default_imap_security() -> String {
    "tls".to_owned()
}

/// Built-in tools offered by `catbus-agent`, in the order shown in the UI.
///
/// Keep in sync with `crates/catbus-agent/src/tools/mod.rs` (`builtin_specs`).
pub const CATBUS_TOOLS: &[&str] = &[
    "Read",
    "FileTree",
    "Grep",
    "Plouf",
    "Write",
    "Edit",
    "ListAgents",
    "Delegate",
    "Spawn",
    "Tasks",
    "PHPUnit",
    "Git",
    "SSH",
    "Composer",
    "AskUserQuestion",
    "Bun",
    "Bash",
    "WebsiteHTML",
    "WebsiteScreenshot",
    "WebsiteWireframe",
];

/// Validate and canonicalize selected Catbus tool names.
///
/// # Errors
///
/// Returns an error naming an unknown tool.
pub fn normalize_allowed_tools(tools: &[String]) -> Result<Vec<String>, String> {
    let mut requested = BTreeSet::new();
    for raw in tools {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        if !CATBUS_TOOLS.contains(&name) {
            return Err(format!("unknown Catbus tool `{name}`"));
        }
        requested.insert(name.to_owned());
    }
    Ok(CATBUS_TOOLS
        .iter()
        .filter(|name| requested.contains(**name))
        .map(|name| (*name).to_owned())
        .collect())
}

/// Stored AI connector for workflow AI actions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiConnector {
    pub id: String,
    pub name: String,
    /// Connector implementation; currently only `catbus`.
    pub kind: String,
    /// catbus-agent binary name or absolute path.
    pub binary: String,
    pub relay_url: String,
    /// Write-only relay token. Never exposed through a view.
    pub relay_token: String,
    /// System prompt section written to the Catbus agent identity file.
    #[serde(default)]
    pub system_prompt: String,
    /// Catbus tools the agent may call. Empty means no tools at all.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default = "default_ai_timeout_secs")]
    pub timeout_secs: u64,
    pub updated_at: u64,
}

const fn default_ai_timeout_secs() -> u64 {
    180
}

fn default_timezone() -> String {
    "UTC".to_owned()
}

/// Public AI connector shape; never includes the relay token.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct AiConnectorView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub binary: String,
    pub relay_url: String,
    pub relay_token_set: bool,
    pub system_prompt: String,
    pub allowed_tools: Vec<String>,
    pub timeout_secs: u64,
    pub updated_at: u64,
}

impl AiConnectorView {
    /// Build a redacted AI connector view.
    #[must_use]
    pub fn new(connector: &AiConnector) -> Self {
        Self {
            id: connector.id.clone(),
            name: connector.name.clone(),
            kind: connector.kind.clone(),
            binary: connector.binary.clone(),
            relay_url: connector.relay_url.clone(),
            relay_token_set: !connector.relay_token.is_empty(),
            system_prompt: connector.system_prompt.clone(),
            allowed_tools: connector.allowed_tools.clone(),
            timeout_secs: connector.timeout_secs,
            updated_at: connector.updated_at,
        }
    }
}

/// Per-user interface settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserSettings {
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default)]
    pub ai_connector: Option<AiConnector>,
    /// Selectable prompts for internal AI pull request reviews.
    #[serde(default = "crate::review::default_prompts")]
    pub review_prompts: Vec<ReviewPrompt>,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            timezone: default_timezone(),
            ai_connector: None,
            review_prompts: crate::review::default_prompts(),
        }
    }
}

/// Worker-level settings shared by all users and jobs.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkerSettingsResponse {
    pub clone_root: String,
}

/// Worker read/write access probe result for the configured clone folder.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct CloneRootTestResponse {
    pub ok: bool,
    pub path: String,
    pub worker_id: String,
    pub message: String,
}

/// One saved review prompt offered when requesting an internal PR review.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ReviewPrompt {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub prompt: String,
    /// Maximum spend for this prompt, one entry per currency.
    #[serde(default)]
    pub budgets: Vec<PromptBudget>,
    /// Catbus tools enabled for this prompt. Overrides connector tools.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
}

/// Maximum spend allowed for one review prompt in one currency.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct PromptBudget {
    #[serde(default)]
    pub currency: String,
    /// Maximum amount in millionths of the currency (`1_000_000` = 1.00).
    pub max_micros: u64,
}

/// Response with the user's selectable review prompts.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct ReviewPromptsResponse {
    pub prompts: Vec<ReviewPrompt>,
}

/// Public user settings shape; redacts the AI connector token.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct UserSettingsView {
    pub timezone: String,
    pub ai_connector: Option<AiConnectorView>,
    /// Catbus built-in tools offered as checkboxes in the AI connector form.
    pub ai_tool_options: Vec<String>,
    pub review_prompts: Vec<ReviewPrompt>,
}

impl UserSettingsView {
    /// Build a settings view from stored settings.
    #[must_use]
    pub fn new(settings: &UserSettings) -> Self {
        Self {
            timezone: settings.timezone.clone(),
            ai_connector: settings.ai_connector.as_ref().map(AiConnectorView::new),
            ai_tool_options: CATBUS_TOOLS.iter().map(|name| (*name).to_owned()).collect(),
            review_prompts: settings.review_prompts.clone(),
        }
    }
}

/// Cached repository label definitions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedRepositoryLabels {
    pub fetched_at: u64,
    pub labels: Vec<LabelItem>,
}

/// Cached repository milestone definitions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedRepositoryMilestones {
    pub fetched_at: u64,
    pub milestones: Vec<MilestoneItem>,
}

/// Cached issue listing for one repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedIssues {
    pub fetched_at: u64,
    pub items: Vec<IssueItem>,
    /// Cache format/selection revision. Bump when listing semantics change so
    /// previously persisted entries are fetched again instead of served stale.
    #[serde(default)]
    pub revision: u32,
}

/// Cached pull/merge request listing for one repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedPullRequests {
    pub fetched_at: u64,
    pub items: Vec<PullRequestItem>,
    /// Cache format/selection revision. Bump when listing semantics change so
    /// previously persisted entries are fetched again instead of served stale.
    #[serde(default)]
    pub revision: u32,
}

/// Per-repository issue/PR listing cache entries.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepositoryListingCache {
    #[serde(default)]
    pub issues: Option<CachedIssues>,
    #[serde(default)]
    pub pull_requests: Option<CachedPullRequests>,
}

/// Persisted approval state for one file in one pull request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequestFileReview {
    pub hash: String,
    pub updated_at: u64,
}

/// Last known file set for one pull/merge request, used to determine whether
/// every file has been reviewed without fetching the detail again.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequestReviewSnapshot {
    #[serde(default)]
    pub head_sha: String,
    /// Current file content hashes keyed by path.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

/// One pull request file with its current review state.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestFileView {
    pub path: String,
    pub old_path: Option<String>,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub diff: String,
    pub content_hash: String,
    pub binary: bool,
    pub reviewed: bool,
    pub changed_since_review: bool,
}

/// Full UTF-8 text of one pull request file at a git ref.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PullRequestFileTextResponse {
    pub path: String,
    pub git_ref: String,
    pub content: String,
    pub line_count: u32,
    pub truncated: bool,
}

/// Inclusive 1-based line range in a rendered file.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestFileLineRange {
    pub start: u32,
    pub end: u32,
}

/// Request to render Markdown from a pull request file.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RenderPullRequestFileRequest {
    pub path: String,
    pub git_ref: String,
    /// `context` renders a structural diff between the before and after
    /// versions (when `old_*`/`new_*` are supplied) or the legacy changed line
    /// context; `document` renders the full file.
    pub mode: String,
    #[serde(default)]
    pub context_lines: Option<u32>,
    #[serde(default)]
    pub ranges: Vec<PullRequestFileLineRange>,
    #[serde(default)]
    pub old_path: Option<String>,
    #[serde(default)]
    pub old_git_ref: Option<String>,
    #[serde(default)]
    pub new_path: Option<String>,
    #[serde(default)]
    pub new_git_ref: Option<String>,
}

/// Rendered Markdown for one pull request file view mode.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PullRequestFileRenderResponse {
    pub path: String,
    pub git_ref: String,
    pub mode: String,
    pub html: String,
    pub line_count: u32,
}

/// Pull request detail page payload.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PullRequestDetailView {
    pub repository: RepositoryView,
    pub number: u64,
    pub title: String,
    pub state: String,
    pub draft: bool,
    pub author: Option<Person>,
    pub source_branch: String,
    pub target_branch: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub web_url: String,
    pub base_sha: String,
    pub head_sha: String,
    pub description: String,
    pub description_html: String,
    pub files: Vec<PullRequestFileView>,
    pub comments: Vec<PullRequestComment>,
    pub threads: Vec<PullRequestThread>,
    pub labels: Vec<LabelItem>,
    pub available_labels: Vec<LabelItem>,
    pub milestone: Option<MilestoneItem>,
    pub available_milestones: Vec<MilestoneItem>,
    pub assignees: Vec<Person>,
    pub viewer: Option<Person>,
    pub reviewed_count: usize,
    pub total_count: usize,
}

/// Response returned with repository labels or after replacing labels on an issue or pull request.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct LabelsResponse {
    pub labels: Vec<LabelItem>,
}

/// Response returned with repository milestones for single-select assignment.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct MilestonesResponse {
    pub milestones: Vec<MilestoneItem>,
}

/// Response returned after assigning or clearing a milestone.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct MilestoneResponse {
    pub milestone: Option<MilestoneItem>,
}

/// Response returned after updating an issue or pull request title.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct TitleResponse {
    pub title: String,
}

/// Response returned when lazily resolving one pull request's assignees.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestAssigneesResponse {
    pub assignees: Vec<Person>,
}

/// Response returned when lazily resolving one pull request's approvals.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestApprovalsResponse {
    pub approvals: Vec<Person>,
}

/// Response returned after toggling one pull request file review checkbox.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestReviewResponse {
    pub path: String,
    pub content_hash: String,
    pub reviewed: bool,
    pub changed_since_review: bool,
}

/// Response returned after submitting a pull request review action.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct PullRequestReviewActionResponse {
    pub action: String,
}

/// Public view of one pending approval and its workflow context.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowApprovalView {
    pub approval: WorkflowApproval,
    pub run_id: String,
    pub workflow_id: String,
    pub workflow_name: String,
    pub repository_id: String,
    pub repository_path: String,
    pub provider: String,
    pub run_created_at: u64,
    #[serde(default)]
    pub steps: Vec<WorkflowStepResult>,
    #[serde(default = "default_json_object")]
    pub outputs: Value,
}

/// Everything owned by one user.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserData {
    #[serde(default)]
    pub sources: Vec<Source>,
    #[serde(default)]
    pub repositories: Vec<Repository>,
    #[serde(default)]
    pub projects: Vec<Project>,
    #[serde(default)]
    pub imap_accounts: Vec<ImapAccount>,
    #[serde(default)]
    pub workflow_runs: Vec<WorkflowRun>,
    /// Paused workflow jobs keyed by approval id. Never exposed through the API.
    #[serde(default)]
    pub workflow_resumes: BTreeMap<String, crate::workflows::WorkflowJob>,
    #[serde(default)]
    pub listing_cache: BTreeMap<String, RepositoryListingCache>,
    /// Repository label definitions keyed by repository id.
    #[serde(default)]
    pub repository_labels: BTreeMap<String, CachedRepositoryLabels>,
    /// Repository milestone definitions keyed by repository id.
    #[serde(default)]
    pub repository_milestones: BTreeMap<String, CachedRepositoryMilestones>,
    /// Lazily resolved pull request assignees keyed by `repository_id:number`.
    #[serde(default)]
    pub pull_request_assignees: BTreeMap<String, Vec<Person>>,
    /// Lazily resolved pull request approvers keyed by `repository_id:number`.
    #[serde(default)]
    pub pull_request_approvals: BTreeMap<String, Vec<Person>>,
    /// Reviewed pull request files keyed by `repository_id:number:path`.
    #[serde(default)]
    pub pull_request_reviews: BTreeMap<String, PullRequestFileReview>,
    /// Pull requests viewed at least once, keyed by `repository_id:number`.
    #[serde(default)]
    pub viewed_pull_requests: BTreeSet<String>,
    /// Last known changed-file sets for pull requests that were opened.
    #[serde(default)]
    pub pull_request_review_snapshots: BTreeMap<String, PullRequestReviewSnapshot>,
    #[serde(default)]
    pub settings: UserSettings,
}

/// Lifecycle state of one workflow run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowRunStatus {
    Running,
    Waiting,
    Success,
    Partial,
    Failed,
}

impl WorkflowRunStatus {
    /// Whether the run has finished.
    #[must_use]
    pub const fn is_finished(self) -> bool {
        !matches!(self, Self::Running | Self::Waiting)
    }
}

/// Lifecycle state of one repository target inside a workflow run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowTargetStatus {
    Running,
    Waiting,
    Success,
    Refused,
    Failed,
    Skipped,
}

/// Decision on a pending workflow approval.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowApprovalDecision {
    Approve,
    Refuse,
}

/// One approval pause attached to a waiting workflow target.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowApproval {
    pub id: String,
    pub step_id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub diff: String,
    #[serde(default)]
    pub review: Option<String>,
    #[serde(default)]
    pub verdict: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub decision: Option<WorkflowApprovalDecision>,
    #[serde(default)]
    pub decided_at: Option<u64>,
    #[serde(default)]
    pub decided_by: Option<String>,
}

fn default_json_object() -> Value {
    Value::Object(serde_json::Map::new())
}

/// Result of one child workflow call inside a composite workflow.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowStepResult {
    pub step_id: String,
    pub workflow_id: String,
    pub status: WorkflowTargetStatus,
    pub summary: String,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default = "default_json_object")]
    pub outputs: Value,
    #[serde(default)]
    pub runtime: Option<String>,
    pub exit_code: Option<i32>,
    pub started_at: u64,
    pub finished_at: u64,
    #[serde(default)]
    pub steps: Vec<Self>,
}

/// Result of running a workflow on one repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowTargetResult {
    pub repository_id: String,
    pub repository_path: String,
    pub provider: String,
    pub status: WorkflowTargetStatus,
    pub summary: String,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default = "default_json_object")]
    pub outputs: Value,
    #[serde(default)]
    pub steps: Vec<WorkflowStepResult>,
    #[serde(default)]
    pub runtime: Option<String>,
    pub exit_code: Option<i32>,
    pub started_at: u64,
    pub finished_at: u64,
    #[serde(default)]
    pub approval: Option<WorkflowApproval>,
}

/// One line in the live Catbus/worker activity log for a workflow target.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowLogLine {
    #[serde(default)]
    pub at: u64,
    #[serde(default)]
    pub kind: String,
    pub message: String,
}

/// Latest progress update reported by a workflow worker for one target.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowRunProgress {
    pub message: String,
    #[serde(default)]
    pub step: String,
    #[serde(default)]
    pub percent: u8,
    #[serde(default)]
    pub updated_at: u64,
    /// Chronological activity log lines (capped) for the launcher-style log box.
    #[serde(default)]
    pub lines: Vec<WorkflowLogLine>,
}

/// One execution of a system workflow over one or many repositories.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowRun {
    pub id: String,
    pub workflow_id: String,
    pub workflow_name: String,
    pub status: WorkflowRunStatus,
    pub total: usize,
    #[serde(default)]
    pub repository_ids: Vec<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    pub created_at: u64,
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub results: Vec<WorkflowTargetResult>,
    /// Live progress messages keyed by repository id, cleared when the target completes.
    #[serde(default)]
    pub progress: BTreeMap<String, WorkflowRunProgress>,
}

/// Spent and maximum budget for one currency on an internal review.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct InternalReviewBudgetUsage {
    pub currency: String,
    pub spent_micros: u64,
    pub max_micros: u64,
}

/// Internal AI review result attached to one pull request.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct InternalReviewView {
    pub run_id: String,
    pub prompt_id: String,
    pub prompt_name: String,
    pub status: WorkflowRunStatus,
    pub target_status: Option<WorkflowTargetStatus>,
    pub progress: Option<WorkflowRunProgress>,
    pub summary: String,
    pub review: String,
    pub review_html: String,
    pub verdict: String,
    pub clean: bool,
    pub findings: Vec<ReviewFinding>,
    pub note: String,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub budget_usage: Vec<InternalReviewBudgetUsage>,
    pub created_at: u64,
    pub finished_at: Option<u64>,
}

/// Internal review list for one pull request.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct InternalReviewsResponse {
    pub reviews: Vec<InternalReviewView>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DataFile {
    #[serde(default)]
    users: BTreeMap<String, UserData>,
}

/// The server-side data store. Callers hold the state mutex for mutations and
/// call [`DataStore::save`] before releasing it.
#[derive(Debug, Clone)]
pub struct DataStore {
    path: PathBuf,
    data: DataFile,
}

impl DataStore {
    /// Load the data file, treating a missing file as an empty store.
    ///
    /// # Errors
    ///
    /// Returns an error when the file exists but cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self, String> {
        let data = match fs::read_to_string(path) {
            Ok(contents) => {
                serde_json::from_str(&contents).map_err(|error| format!("parse {}: {error}", path.display()))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => DataFile::default(),
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        Ok(Self {
            path: path.to_path_buf(),
            data,
        })
    }

    /// Persist the data file atomically with owner-only permissions.
    ///
    /// # Errors
    ///
    /// Returns an error when serialization or the atomic write fails.
    pub fn save(&self) -> Result<(), String> {
        let rendered = serde_json::to_string_pretty(&self.data).map_err(|error| format!("serialize data: {error}"))?;
        write_private_atomic(&self.path, rendered.as_bytes())
    }

    /// Read a user's data without creating an entry.
    #[must_use]
    pub fn user(&self, username: &str) -> Option<&UserData> {
        self.data.users.get(username)
    }

    /// Get or create a user's data entry.
    pub fn user_mut(&mut self, username: &str) -> &mut UserData {
        self.data.users.entry(username.to_owned()).or_default()
    }

    /// All usernames with an entry.
    #[must_use]
    pub fn usernames(&self) -> Vec<String> {
        self.data.users.keys().cloned().collect()
    }

    /// Record the last observed provider quota on matching stored sources.
    ///
    /// Returns whether any source changed.
    pub fn record_source_quota(
        &mut self,
        provider: &str,
        host: &str,
        credential_values: &[String],
        remaining: u64,
        observed_at: u64,
    ) -> bool {
        let mut changed = false;
        for user in self.data.users.values_mut() {
            for source in &mut user.sources {
                if source.provider != provider
                    || source.token.is_empty()
                    || !credential_values.iter().any(|value| value.contains(&source.token))
                    || !source_host_matches(source, host)
                {
                    continue;
                }
                if source.quota_remaining != Some(remaining) || source.quota_remaining_at != Some(observed_at) {
                    source.quota_remaining = Some(remaining);
                    source.quota_remaining_at = Some(observed_at);
                    changed = true;
                }
            }
        }
        changed
    }
}

/// Public source shape; never includes the API token.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SourceView {
    pub id: String,
    pub provider: String,
    pub provider_name: String,
    pub label: String,
    pub base_url: String,
    pub username: String,
    pub token_set: bool,
    pub created_at: u64,
    pub last_sync_at: Option<u64>,
    pub last_error: Option<String>,
    pub token_scopes: TokenScopeInfo,
    pub quota_remaining: Option<u64>,
    pub quota_remaining_at: Option<u64>,
    pub repository_count: usize,
}

impl SourceView {
    /// Build a source view from stored data.
    #[must_use]
    pub fn new(source: &Source, provider_name: String, repository_count: usize) -> Self {
        Self {
            id: source.id.clone(),
            provider: source.provider.clone(),
            provider_name,
            label: source.label.clone(),
            base_url: source.base_url.clone(),
            username: source.username.clone(),
            token_set: !source.token.is_empty(),
            created_at: source.created_at,
            last_sync_at: source.last_sync_at,
            last_error: source.last_error.clone(),
            token_scopes: source.token_scopes.clone(),
            quota_remaining: source.quota_remaining,
            quota_remaining_at: source.quota_remaining_at,
            repository_count,
        }
    }
}

/// Public repository shape for cards and discovery rows.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RepositoryView {
    pub id: String,
    pub source_id: String,
    pub provider: String,
    pub provider_name: String,
    pub source_label: String,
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
    pub setup: bool,
    pub dismissed: bool,
    pub favorite: bool,
    pub project_id: Option<String>,
    pub counts: RepoCounts,
    pub last_event_at: Option<u64>,
}

fn source_host_matches(source: &Source, host: &str) -> bool {
    let Ok(url) = url::Url::parse(&source.base_url) else {
        return false;
    };
    if url.host_str() == Some(host) {
        return true;
    }
    source.provider == "github"
        && host == "api.github.com"
        && matches!(url.host_str(), Some("github.com" | "www.github.com" | "api.github.com"))
}

fn default_pull_requests_url(provider: &str, web_url: &str) -> String {
    let base = web_url.trim_end_matches('/');
    match provider {
        "gitlab" => format!("{base}/-/merge_requests"),
        "github" | "gitea" => format!("{base}/pulls"),
        _ => base.to_owned(),
    }
}

impl RepositoryView {
    /// Build a repository view, looking up the connected source for labels.
    #[must_use]
    pub fn new(repository: &Repository, source: Option<&Source>, provider_name: String) -> Self {
        Self {
            id: repository.id.clone(),
            source_id: repository.source_id.clone(),
            provider: repository.provider.clone(),
            provider_name,
            source_label: source.map_or_else(String::new, |value| value.label.clone()),
            path: repository.path.clone(),
            name: repository.name.clone(),
            description: repository.description.clone(),
            web_url: repository.web_url.clone(),
            pull_requests_url: if repository.pull_requests_url.is_empty() {
                default_pull_requests_url(&repository.provider, &repository.web_url)
            } else {
                repository.pull_requests_url.clone()
            },
            default_branch: repository.default_branch.clone(),
            archived: repository.archived,
            has_issues: repository.has_issues,
            has_pull_requests: repository.has_pull_requests,
            has_actions: repository.has_actions,
            setup: repository.setup,
            dismissed: repository.dismissed,
            favorite: repository.favorite,
            project_id: repository.project_id.clone(),
            counts: repository.counts.clone(),
            last_event_at: repository.last_event_at,
        }
    }
}

/// Public project shape.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProjectView {
    pub id: String,
    pub name: String,
    pub created_at: u64,
    pub repository_count: usize,
}

impl ProjectView {
    /// Build a project view with the number of assigned repositories.
    #[must_use]
    pub fn new(project: &Project, repository_count: usize) -> Self {
        Self {
            id: project.id.clone(),
            name: project.name.clone(),
            created_at: project.created_at,
            repository_count,
        }
    }
}

/// Public IMAP account shape; never includes the mailbox password.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ImapAccountView {
    pub id: String,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub security: String,
    pub username: String,
    pub created_at: u64,
    pub last_polled_at: Option<u64>,
    pub last_error: Option<String>,
    pub folders: Vec<FolderView>,
}

impl ImapAccountView {
    /// Build an IMAP account view.
    #[must_use]
    pub fn new(account: &ImapAccount) -> Self {
        Self {
            id: account.id.clone(),
            label: account.label.clone(),
            host: account.host.clone(),
            port: account.port,
            security: account.security.clone(),
            username: account.username.clone(),
            created_at: account.created_at,
            last_polled_at: account.last_polled_at,
            last_error: account.last_error.clone(),
            folders: account.folders.iter().map(FolderView::new).collect(),
        }
    }
}

/// Public folder shape shown as a checkbox in the UI.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FolderView {
    pub path: String,
    pub name: String,
    pub selected: bool,
    pub last_uid: u32,
    pub uid_validity: Option<u32>,
}

impl FolderView {
    /// Build a folder view.
    #[must_use]
    pub fn new(folder: &ImapFolder) -> Self {
        Self {
            path: folder.path.clone(),
            name: folder.name.clone(),
            selected: folder.selected,
            last_uid: folder.last_uid,
            uid_validity: folder.uid_validity,
        }
    }
}
