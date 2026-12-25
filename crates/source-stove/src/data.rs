// SPDX-License-Identifier: MPL-2.0

//! Persistent per-user source, project, repository and mail state.
//!
//! `users.json` is owned by the CLI; this module owns `data.json`, which is
//! loaded by the server and saved atomically under a lock after each mutation.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::providers::{IssueItem, PullRequestItem};

use crate::util::write_private_atomic;

const fn default_true() -> bool {
    true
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
}

/// Counts shown on an enabled repository card.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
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
    pub default_branch: Option<String>,
    #[serde(default)]
    pub archived: bool,
    /// False when the latest sync no longer returned this repository.
    #[serde(default = "default_true")]
    pub available: bool,
    /// True when the user has set the repository up in Source Stove.
    #[serde(default)]
    pub setup: bool,
    /// Hidden from the home and discovery lists; restored from the dismissed page.
    #[serde(default)]
    pub dismissed: bool,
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

/// Per-user interface settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserSettings {
    #[serde(default = "default_timezone")]
    pub timezone: String,
}

fn default_timezone() -> String {
    "UTC".to_owned()
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            timezone: default_timezone(),
        }
    }
}

/// Cached issue listing for one repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedIssues {
    pub fetched_at: u64,
    pub items: Vec<IssueItem>,
}

/// Cached pull/merge request listing for one repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedPullRequests {
    pub fetched_at: u64,
    pub items: Vec<PullRequestItem>,
}

/// Per-repository issue/PR listing cache entries.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepositoryListingCache {
    #[serde(default)]
    pub issues: Option<CachedIssues>,
    #[serde(default)]
    pub pull_requests: Option<CachedPullRequests>,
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
    #[serde(default)]
    pub listing_cache: BTreeMap<String, RepositoryListingCache>,
    #[serde(default)]
    pub settings: UserSettings,
}

/// Lifecycle state of one workflow run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowRunStatus {
    Running,
    Success,
    Partial,
    Failed,
}

impl WorkflowRunStatus {
    /// Whether the run has finished.
    #[must_use]
    pub const fn is_finished(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// Lifecycle state of one repository target inside a workflow run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowTargetStatus {
    Success,
    Failed,
    Skipped,
}

fn default_json_object() -> Value {
    Value::Object(serde_json::Map::new())
}

/// Result of one child workflow call inside a composite workflow.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
}

/// One execution of a system workflow over one or many repositories.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
}

/// Public source shape; never includes the API token.
#[derive(Debug, Clone, Serialize)]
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
            repository_count,
        }
    }
}

/// Public repository shape for cards and discovery rows.
#[derive(Debug, Clone, Serialize)]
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
    pub default_branch: Option<String>,
    pub archived: bool,
    pub setup: bool,
    pub dismissed: bool,
    pub project_id: Option<String>,
    pub counts: RepoCounts,
    pub last_event_at: Option<u64>,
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
            default_branch: repository.default_branch.clone(),
            archived: repository.archived,
            setup: repository.setup,
            dismissed: repository.dismissed,
            project_id: repository.project_id.clone(),
            counts: repository.counts.clone(),
            last_event_at: repository.last_event_at,
        }
    }
}

/// Public project shape.
#[derive(Debug, Clone, Serialize)]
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
#[derive(Debug, Clone, Serialize)]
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
#[derive(Debug, Clone, Serialize)]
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
