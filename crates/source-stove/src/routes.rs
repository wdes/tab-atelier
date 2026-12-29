// SPDX-License-Identifier: MPL-2.0

//! HTTP API and single-page-app asset routes.

#![allow(clippy::needless_pass_by_value, clippy::significant_drop_tightening)]

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rocket::futures::{SinkExt, StreamExt};
use rocket::serde::Deserialize;
use rocket::serde::json::Json;
use rocket::{State, delete, get, options, patch, post, put};
use schemars::JsonSchema;
use serde::Serialize;
use tab_atelier_api::{Reply, json_of};

use crate::audit::AuditActor;
use crate::auth::{clear_session_cookie, session_cookie};
use crate::data::{
    ImapAccount, ImapAccountView, Project, ProjectView, RenderPullRequestFileRequest, RepositoryView, Source,
    WorkflowApprovalDecision,
};

use crate::imap::validate_security;
use crate::providers::ProviderDescriptor;
use crate::providers::{IssueItem, PullRequestItem};
use crate::realtime::RealtimeMessage;
use crate::server::{AppState, AuthUser, api_error};
use crate::service;
use crate::util::now_unix;

type Held<'r> = &'r State<Arc<AppState>>;

fn state_of(state: Held<'_>) -> Arc<AppState> {
    Arc::clone(state.inner())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateSource {
    provider: String,
    label: String,
    base_url: String,
    #[serde(default)]
    username: String,
    token: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateSource {
    provider: Option<String>,
    label: Option<String>,
    base_url: Option<String>,
    username: Option<String>,
    token: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReplaceSourceToken {
    token: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProjectName {
    name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateImap {
    label: String,
    host: String,
    port: u16,
    #[serde(default = "default_imap_security")]
    security: String,
    username: String,
    password: String,
}

fn default_imap_security() -> String {
    "tls".to_owned()
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FolderSelection {
    #[serde(default)]
    selected: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunWorkflowRequest {
    workflow_id: String,
    #[serde(default)]
    repository_ids: Vec<String>,
    #[serde(default)]
    inputs: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Overview {
    projects: Vec<ProjectView>,
    repositories: Vec<RepositoryView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MeResponse {
    username: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateSettingsRequest {
    timezone: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SaveAiConnectorRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    binary: String,
    #[serde(default)]
    relay_url: String,
    #[serde(default)]
    relay_token: String,
    #[serde(default)]
    system_prompt: String,
    #[serde(default)]
    allowed_tools: Vec<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ApprovalDecisionRequest {
    decision: WorkflowApprovalDecision,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetPullRequestReviewRequest {
    path: String,
    hash: String,
    reviewed: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PullRequestReviewActionRequest {
    action: String,
    body: String,
    #[serde(default)]
    assign_self: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetLabelsRequest {
    labels: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetMilestoneRequest {
    #[serde(default)]
    milestone_id: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetTitleRequest {
    title: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetReviewPromptsRequest {
    prompts: Vec<crate::data::ReviewPrompt>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StartInternalReviewRequest {
    #[serde(default)]
    prompt_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CloneRootRequest {
    #[serde(default)]
    path: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RepositoryIssuesResponse {
    repository: RepositoryView,
    issues: Vec<IssueItem>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RepositoryPullRequestsResponse {
    repository: RepositoryView,
    pull_requests: Vec<PullRequestItem>,
}

async fn blocking<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("background task failed: {error}"))
}

fn validate_project_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 120 {
        return Err("project name must be between 1 and 120 characters".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn reply<T: Serialize>(status: u16, value: &T) -> Reply {
    json_of(status, value)
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

#[post("/api/auth/login", data = "<body>")]
pub fn login(body: Json<LoginRequest>, state: Held<'_>) -> Reply {
    let request = body.into_inner();
    let state = state_of(state);
    let store = match state.accounts() {
        Ok(store) => store,
        Err(error) => {
            log::error!("source-stove: load accounts: {error}");
            return api_error(500, "the server could not read its accounts");
        }
    };
    let Some(user) = store.verify(&request.username, &request.password) else {
        return api_error(401, "invalid username or password");
    };
    match state.sessions.issue(&user.username, &user.session_version) {
        Ok(token) => reply(
            200,
            &MeResponse {
                username: user.username.clone(),
            },
        )
        .with_header("set-cookie", session_cookie(&token)),
        Err(error) => {
            log::error!("source-stove: issue session: {error}");
            api_error(500, "could not create a session")
        }
    }
}

#[post("/api/auth/logout")]
pub fn logout() -> Reply {
    Reply::empty(204).with_header("set-cookie", clear_session_cookie())
}

#[get("/api/auth/me")]
pub fn me(user: AuthUser) -> Reply {
    reply(
        200,
        &MeResponse {
            username: user.username,
        },
    )
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

#[get("/api/providers")]
pub fn providers(_user: AuthUser, state: Held<'_>) -> Reply {
    let descriptors: Vec<ProviderDescriptor> = state_of(state).providers.descriptors();
    reply(200, &descriptors)
}

// ---------------------------------------------------------------------------
// Home / repositories
// ---------------------------------------------------------------------------

#[get("/api/overview")]
pub fn overview(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let data = state.lock_data();
    let overview = data.user(&user.username).map_or_else(
        || Overview {
            projects: Vec::new(),
            repositories: Vec::new(),
        },
        |user_data| {
            let mut repositories = user_data
                .repositories
                .iter()
                .filter(|repository| {
                    repository.setup && !repository.dismissed && repository.available && !repository.archived
                })
                .map(|repository| service::repository_view(&state, user_data, repository))
                .collect::<Vec<_>>();
            repositories.sort_by_key(|view| (!view.favorite, view.path.to_lowercase()));
            Overview {
                projects: user_data
                    .projects
                    .iter()
                    .map(|project| service::project_view(user_data, project))
                    .collect(),
                repositories,
            }
        },
    );
    reply(200, &overview)
}

#[get("/api/repositories")]
pub fn repositories(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let data = state.lock_data();
    let mut views = data.user(&user.username).map_or_else(Vec::new, |user_data| {
        user_data
            .repositories
            .iter()
            .filter(|repository| repository.available && !repository.archived && !repository.dismissed)
            .map(|repository| service::repository_view(&state, user_data, repository))
            .collect::<Vec<_>>()
    });
    views.sort_by_key(|view| (!view.favorite, view.path.to_lowercase()));
    reply(200, &views)
}

#[get("/api/repositories/dismissed")]
pub fn dismissed_repositories(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let data = state.lock_data();
    let mut views = data.user(&user.username).map_or_else(Vec::new, |user_data| {
        user_data
            .repositories
            .iter()
            .filter(|repository| repository.dismissed && repository.available && !repository.archived)
            .map(|repository| service::repository_view(&state, user_data, repository))
            .collect::<Vec<_>>()
    });
    views.sort_by_key(|view| view.path.to_lowercase());
    reply(200, &views)
}

#[post("/api/repositories/<id>/setup")]
pub async fn setup_repository(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    {
        let mut data = state.lock_data();
        let user_data = data.user_mut(&user.username);
        let Some(repository) = user_data.repositories.iter_mut().find(|repository| repository.id == id) else {
            return api_error(404, "repository not found");
        };
        if !repository.available || repository.archived {
            return api_error(400, "this repository is not available");
        }
        repository.setup = true;
        if let Err(error) = data.save() {
            return api_error(500, &error);
        }
    }
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::refresh_counts(&task_state, &username, &repository_id, &AuditActor::user(&username))
    })
    .await
    {
        Ok(Ok(view)) => reply(200, &view),
        Ok(Err(error)) | Err(error) => api_error(500, &error),
    }
}

#[post("/api/repositories/<id>/favorite")]
pub fn toggle_favorite_repository(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    let Some(repository) = user_data.repositories.iter_mut().find(|repository| repository.id == id) else {
        return api_error(404, "repository not found");
    };
    if !repository.available || repository.archived {
        return api_error(400, "this repository is not available");
    }
    repository.favorite = !repository.favorite;
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    let Some(user_data) = data.user(&user.username) else {
        return api_error(404, "repository not found");
    };
    let Some(repository) = user_data.repositories.iter().find(|repository| repository.id == id) else {
        return api_error(404, "repository not found");
    };
    reply(200, &service::repository_view(&state, user_data, repository))
}

#[post("/api/repositories/<id>/dismiss")]
pub fn dismiss_repository(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    set_dismissed(id, &user, state, true)
}

#[post("/api/repositories/<id>/restore")]
pub fn restore_repository(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    set_dismissed(id, &user, state, false)
}

fn set_dismissed(id: &str, user: &AuthUser, state: Held<'_>, dismissed: bool) -> Reply {
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    let Some(repository) = user_data.repositories.iter_mut().find(|repository| repository.id == id) else {
        return api_error(404, "repository not found");
    };
    repository.dismissed = dismissed;
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    let Some(user_data) = data.user(&user.username) else {
        return api_error(404, "repository not found");
    };
    let Some(repository) = user_data.repositories.iter().find(|repository| repository.id == id) else {
        return api_error(404, "repository not found");
    };
    reply(200, &service::repository_view(&state, user_data, repository))
}

#[post("/api/repositories/<id>/refresh")]
pub async fn refresh_repository(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::refresh_counts(&task_state, &username, &repository_id, &AuditActor::user(&username))
    })
    .await
    {
        Ok(Ok(view)) => reply(200, &view),
        Ok(Err(error)) => api_error(404, &error),
        Err(error) => api_error(500, &error),
    }
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

#[get("/api/projects")]
pub fn list_projects(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let data = state.lock_data();
    let views = data.user(&user.username).map_or_else(Vec::new, |user_data| {
        user_data
            .projects
            .iter()
            .map(|project| service::project_view(user_data, project))
            .collect::<Vec<_>>()
    });
    reply(200, &views)
}

#[post("/api/projects", data = "<body>")]
pub fn create_project(body: Json<ProjectName>, user: AuthUser, state: Held<'_>) -> Reply {
    let name = match validate_project_name(&body.name) {
        Ok(name) => name,
        Err(error) => return api_error(400, &error),
    };
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    if user_data
        .projects
        .iter()
        .any(|project| project.name.eq_ignore_ascii_case(&name))
    {
        return api_error(409, "a project with that name already exists");
    }
    let project = Project {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        created_at: now_unix(),
    };
    user_data.projects.push(project.clone());
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    let Some(user_data) = data.user(&user.username) else {
        return api_error(500, "user data disappeared");
    };
    reply(201, &service::project_view(user_data, &project))
}

#[patch("/api/projects/<id>", data = "<body>")]
pub fn rename_project(id: &str, body: Json<ProjectName>, user: AuthUser, state: Held<'_>) -> Reply {
    let name = match validate_project_name(&body.name) {
        Ok(name) => name,
        Err(error) => return api_error(400, &error),
    };
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    if user_data
        .projects
        .iter()
        .any(|project| project.id != id && project.name.eq_ignore_ascii_case(&name))
    {
        return api_error(409, "a project with that name already exists");
    }
    let Some(project) = user_data.projects.iter_mut().find(|project| project.id == id) else {
        return api_error(404, "project not found");
    };
    project.name = name;
    let updated = project.clone();
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    let Some(user_data) = data.user(&user.username) else {
        return api_error(500, "user data disappeared");
    };
    reply(200, &service::project_view(user_data, &updated))
}

#[delete("/api/projects/<id>")]
pub fn delete_project(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    let before = user_data.projects.len();
    user_data.projects.retain(|project| project.id != id);
    if user_data.projects.len() == before {
        return api_error(404, "project not found");
    }
    for repository in &mut user_data.repositories {
        if repository.project_id.as_deref() == Some(id) {
            repository.project_id = None;
        }
    }
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    Reply::empty(204)
}

#[post("/api/projects/<project_id>/repositories/<repository_id>")]
pub fn assign_repository(project_id: &str, repository_id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    if !user_data.projects.iter().any(|project| project.id == project_id) {
        return api_error(404, "project not found");
    }
    let Some(repository) = user_data
        .repositories
        .iter_mut()
        .find(|repository| repository.id == repository_id)
    else {
        return api_error(404, "repository not found");
    };
    if !repository.available || repository.archived || repository.dismissed {
        return api_error(400, "this repository cannot be assigned");
    }
    repository.project_id = Some(project_id.to_owned());
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    let Some(user_data) = data.user(&user.username) else {
        return api_error(500, "user data disappeared");
    };
    let Some(repository) = user_data
        .repositories
        .iter()
        .find(|repository| repository.id == repository_id)
    else {
        return api_error(404, "repository not found");
    };
    reply(200, &service::repository_view(&state, user_data, repository))
}

#[delete("/api/projects/<project_id>/repositories/<repository_id>")]
pub fn unassign_repository(project_id: &str, repository_id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    let Some(repository) = user_data
        .repositories
        .iter_mut()
        .find(|repository| repository.id == repository_id)
    else {
        return api_error(404, "repository not found");
    };
    if repository.project_id.as_deref() == Some(project_id) {
        repository.project_id = None;
    }
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    let Some(user_data) = data.user(&user.username) else {
        return api_error(500, "user data disappeared");
    };
    let Some(repository) = user_data
        .repositories
        .iter()
        .find(|repository| repository.id == repository_id)
    else {
        return api_error(404, "repository not found");
    };
    reply(200, &service::repository_view(&state, user_data, repository))
}

// ---------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------

#[get("/api/sources")]
pub fn list_sources(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let data = state.lock_data();
    let mut views = data.user(&user.username).map_or_else(Vec::new, |user_data| {
        user_data
            .sources
            .iter()
            .map(|source| service::source_view(&state, user_data, source))
            .collect::<Vec<_>>()
    });
    views.sort_by_key(|view| view.label.to_lowercase());
    reply(200, &views)
}

#[post("/api/sources", data = "<body>")]
pub async fn create_source(body: Json<CreateSource>, user: AuthUser, state: Held<'_>) -> Reply {
    let request = body.into_inner();
    let state = state_of(state);
    let Some(provider) = state.providers.get(&request.provider) else {
        return api_error(400, "unknown provider");
    };
    let source = Source {
        id: uuid::Uuid::new_v4().to_string(),
        provider: request.provider,
        label: request.label.trim().to_owned(),
        base_url: request.base_url.trim().trim_end_matches('/').to_owned(),
        username: request.username.trim().to_owned(),
        token: request.token.trim().to_owned(),
        created_at: now_unix(),
        last_sync_at: None,
        last_error: None,
        token_scopes: crate::data::TokenScopeInfo::default(),
        quota_remaining: None,
        quota_remaining_at: None,
    };
    if source.label.is_empty() {
        return api_error(400, "source label is required");
    }
    if let Err(error) = provider.validate_source(&source) {
        return api_error(400, &error);
    }
    {
        let mut data = state.lock_data();
        data.user_mut(&user.username).sources.push(source.clone());
        if let Err(error) = data.save() {
            return api_error(500, &error);
        }
    }
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let source_id = source.id.clone();
    if let Err(error) =
        blocking(move || service::sync_source(&task_state, &username, &source_id, &AuditActor::user(&username))).await
    {
        log::warn!("source-stove: initial source sync failed: {error}");
    }
    let data = state.lock_data();
    let Some(user_data) = data.user(&user.username) else {
        return api_error(500, "user data disappeared");
    };
    let Some(stored) = user_data.sources.iter().find(|stored| stored.id == source.id) else {
        return api_error(500, "source disappeared");
    };
    reply(201, &service::source_view(&state, user_data, stored))
}

#[patch("/api/sources/<id>", data = "<body>")]
pub async fn update_source(id: &str, body: Json<UpdateSource>, user: AuthUser, state: Held<'_>) -> Reply {
    let request = body.into_inner();
    let state = state_of(state);
    let needs_sync = {
        let mut data = state.lock_data();
        let user_data = data.user_mut(&user.username);
        let Some(index) = user_data.sources.iter().position(|source| source.id == id) else {
            return api_error(404, "source not found");
        };
        let mut updated = user_data.sources[index].clone();
        let previous_provider = updated.provider.clone();
        let previous_base = updated.base_url.clone();
        let previous_token = updated.token.clone();
        if let Some(provider) = request.provider {
            updated.provider = provider;
        }
        if let Some(label) = request.label {
            let label = label.trim().to_owned();
            if label.is_empty() {
                return api_error(400, "source label is required");
            }
            updated.label = label;
        }
        if let Some(base_url) = request.base_url {
            base_url.trim().trim_end_matches('/').clone_into(&mut updated.base_url);
        }
        if let Some(username) = request.username {
            username.trim().clone_into(&mut updated.username);
        }
        if let Some(token) = request.token
            && !token.trim().is_empty()
        {
            token.trim().clone_into(&mut updated.token);
        }
        let Some(provider) = state.providers.get(&updated.provider) else {
            return api_error(400, "unknown provider");
        };
        if let Err(error) = provider.validate_source(&updated) {
            return api_error(400, &error);
        }
        let needs_sync = updated.provider != previous_provider
            || updated.base_url != previous_base
            || updated.token != previous_token;
        if needs_sync {
            updated.token_scopes = crate::data::TokenScopeInfo::default();
        }
        user_data.sources[index] = updated;
        if let Err(error) = data.save() {
            return api_error(500, &error);
        }
        needs_sync
    };
    if needs_sync {
        let task_state = Arc::clone(&state);
        let username = user.username.clone();
        let source_id = id.to_owned();
        if let Err(error) =
            blocking(move || service::sync_source(&task_state, &username, &source_id, &AuditActor::user(&username)))
                .await
        {
            log::warn!("source-stove: source sync failed: {error}");
        }
    }
    let data = state.lock_data();
    let Some(user_data) = data.user(&user.username) else {
        return api_error(404, "source not found");
    };
    let Some(stored) = user_data.sources.iter().find(|source| source.id == id) else {
        return api_error(404, "source not found");
    };
    reply(200, &service::source_view(&state, user_data, stored))
}

#[put("/api/sources/<id>/token", data = "<body>")]
pub async fn replace_source_token(id: &str, body: Json<ReplaceSourceToken>, user: AuthUser, state: Held<'_>) -> Reply {
    let request = body.into_inner();
    let state = state_of(state);
    if let Err(error) = service::replace_source_token(&state, &user.username, id, &request.token) {
        if error == "source not found" {
            return api_error(404, &error);
        }
        if error == "token is required" || error.starts_with("unknown provider") {
            return api_error(400, &error);
        }
        return api_error(500, &error);
    }
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let source_id = id.to_owned();
    if let Err(error) =
        blocking(move || service::sync_source(&task_state, &username, &source_id, &AuditActor::user(&username))).await
    {
        log::warn!("source-stove: token refresh/sync failed: {error}");
    }
    let data = state.lock_data();
    let Some(user_data) = data.user(&user.username) else {
        return api_error(404, "source not found");
    };
    let Some(stored) = user_data.sources.iter().find(|source| source.id == id) else {
        return api_error(404, "source not found");
    };
    reply(200, &service::source_view(&state, user_data, stored))
}

#[delete("/api/sources/<id>")]
pub fn delete_source(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    let before = user_data.sources.len();
    user_data.sources.retain(|source| source.id != id);
    if user_data.sources.len() == before {
        return api_error(404, "source not found");
    }
    user_data.repositories.retain(|repository| repository.source_id != id);
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    Reply::empty(204)
}

#[post("/api/sources/<id>/sync")]
pub async fn sync_source(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let source_id = id.to_owned();
    match blocking(move || service::sync_source(&task_state, &username, &source_id, &AuditActor::user(&username))).await
    {
        Ok(Ok(())) => {
            let data = state.lock_data();
            let Some(user_data) = data.user(&user.username) else {
                return api_error(404, "source not found");
            };
            let Some(stored) = user_data.sources.iter().find(|source| source.id == id) else {
                return api_error(404, "source not found");
            };
            reply(200, &service::source_view(&state, user_data, stored))
        }
        Ok(Err(error)) => api_error(502, &error),
        Err(error) => api_error(500, &error),
    }
}

#[post("/api/sources/<id>/token-scopes/refresh")]
pub async fn refresh_source_scopes(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let source_id = id.to_owned();
    match blocking(move || {
        service::refresh_source_scopes(&task_state, &username, &source_id, &AuditActor::user(&username))
    })
    .await
    {
        Ok(Ok(view)) => reply(200, &view),
        Ok(Err(error)) => api_error(502, &error),
        Err(error) => api_error(500, &error),
    }
}

// ---------------------------------------------------------------------------
// IMAP accounts and folders
// ---------------------------------------------------------------------------

#[get("/api/imap")]
pub fn list_imap(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let data = state.lock_data();
    let views = data.user(&user.username).map_or_else(Vec::new, |user_data| {
        user_data
            .imap_accounts
            .iter()
            .map(ImapAccountView::new)
            .collect::<Vec<_>>()
    });
    reply(200, &views)
}

#[post("/api/imap", data = "<body>")]
pub async fn create_imap(body: Json<CreateImap>, user: AuthUser, state: Held<'_>) -> Reply {
    let request = body.into_inner();
    if request.label.trim().is_empty() {
        return api_error(400, "account label is required");
    }
    if request.host.trim().is_empty() {
        return api_error(400, "IMAP host is required");
    }
    if request.port == 0 {
        return api_error(400, "IMAP port must be between 1 and 65535");
    }
    if request.username.trim().is_empty() || request.password.is_empty() {
        return api_error(400, "IMAP username and password are required");
    }
    if let Err(error) = validate_security(&request.security) {
        return api_error(400, &error);
    }
    let account = ImapAccount {
        id: uuid::Uuid::new_v4().to_string(),
        label: request.label.trim().to_owned(),
        host: request.host.trim().to_owned(),
        port: request.port,
        security: request.security,
        username: request.username.trim().to_owned(),
        password: request.password,
        folders: Vec::new(),
        created_at: now_unix(),
        last_polled_at: None,
        last_error: None,
    };
    let state = state_of(state);
    {
        let mut data = state.lock_data();
        data.user_mut(&user.username).imap_accounts.push(account.clone());
        if let Err(error) = data.save() {
            return api_error(500, &error);
        }
    }
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let account_id = account.id.clone();
    if let Err(error) = blocking(move || service::refresh_imap_folders(&task_state, &username, &account_id)).await {
        log::warn!("source-stove: initial IMAP folder listing: {error}");
    }
    let data = state.lock_data();
    let Some(user_data) = data.user(&user.username) else {
        return api_error(500, "user data disappeared");
    };
    let Some(stored) = user_data.imap_accounts.iter().find(|stored| stored.id == account.id) else {
        return api_error(500, "IMAP account disappeared");
    };
    reply(201, &ImapAccountView::new(stored))
}

#[post("/api/imap/<id>/poll")]
pub async fn poll_imap(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let account_id = id.to_owned();
    let actor = AuditActor::user(&username);
    match blocking(move || service::poll_imap_account(&task_state, &username, &account_id, &actor)).await {
        Ok(Ok(view)) => reply(200, &view),
        Ok(Err(error)) if error == "IMAP account not found" => api_error(404, &error),
        Ok(Err(error)) | Err(error) => api_error(500, &error),
    }
}

#[get("/api/imap/<id>/folders")]
pub async fn refresh_imap_folders(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let account_id = id.to_owned();
    match blocking(move || service::refresh_imap_folders(&task_state, &username, &account_id)).await {
        Ok(Ok(view)) => reply(200, &view),
        Ok(Err(error)) => api_error(502, &error),
        Err(error) => api_error(500, &error),
    }
}

#[put("/api/imap/<id>/folders", data = "<body>")]
pub async fn save_imap_folders(id: &str, body: Json<FolderSelection>, user: AuthUser, state: Held<'_>) -> Reply {
    let request = body.into_inner();
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let account_id = id.to_owned();
    let selected = request.selected;
    match blocking(move || service::set_imap_folders(&task_state, &username, &account_id, &selected)).await {
        Ok(Ok(view)) => reply(200, &view),
        Ok(Err(error)) => api_error(400, &error),
        Err(error) => api_error(500, &error),
    }
}

#[delete("/api/imap/<id>")]
pub fn delete_imap(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let mut data = state.lock_data();
    let user_data = data.user_mut(&user.username);
    let before = user_data.imap_accounts.len();
    user_data.imap_accounts.retain(|account| account.id != id);
    if user_data.imap_accounts.len() == before {
        return api_error(404, "IMAP account not found");
    }
    if let Err(error) = data.save() {
        return api_error(500, &error);
    }
    Reply::empty(204)
}

#[get("/api/workers")]
pub fn list_workers(_user: AuthUser, state: Held<'_>) -> Reply {
    reply(200, &state_of(state).workers.snapshot())
}

// ---------------------------------------------------------------------------
// Audit log
// ---------------------------------------------------------------------------

#[get("/api/audit")]
pub fn audit_log(_user: AuthUser, state: Held<'_>) -> Reply {
    reply(200, &state_of(state).audit.recent(100))
}

// ---------------------------------------------------------------------------
// User settings
// ---------------------------------------------------------------------------

#[get("/api/settings")]
pub fn get_settings(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    reply(200, &service::user_settings(&state, &user.username))
}

#[put("/api/settings", data = "<body>")]
pub fn update_settings(body: Json<UpdateSettingsRequest>, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    match service::update_user_settings(&state, &user.username, &body.timezone) {
        Ok(settings) => reply(200, &settings),
        Err(error) => api_error(400, &error),
    }
}

#[put("/api/settings/ai-connector", data = "<body>")]
pub fn save_ai_connector(body: Json<SaveAiConnectorRequest>, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let request = body.into_inner();
    match service::save_ai_connector(
        &state,
        &user.username,
        &service::AiConnectorInput {
            name: request.name,
            kind: request.kind,
            binary: request.binary,
            relay_url: request.relay_url,
            relay_token: request.relay_token,
            system_prompt: request.system_prompt,
            allowed_tools: request.allowed_tools,
            timeout_secs: request.timeout_secs,
        },
    ) {
        Ok(settings) => reply(200, &settings),
        Err(error) => api_error(400, &error),
    }
}

#[delete("/api/settings/ai-connector")]
pub fn delete_ai_connector(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    match service::delete_ai_connector(&state, &user.username) {
        Ok(settings) => reply(200, &settings),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/settings/clone-root")]
pub fn clone_root(state: Held<'_>) -> Reply {
    let state = state_of(state);
    match service::get_clone_root(&state) {
        Ok(settings) => reply(200, &settings),
        Err(error) => api_error(503, &error),
    }
}

#[put("/api/settings/clone-root", data = "<body>")]
pub fn set_clone_root(body: Json<CloneRootRequest>, state: Held<'_>) -> Reply {
    let state = state_of(state);
    match service::set_clone_root(&state, &body.path) {
        Ok(settings) => reply(200, &settings),
        Err(error) => api_error(400, &error),
    }
}

#[post("/api/settings/clone-root/test", data = "<body>")]
pub async fn test_clone_root(body: Json<CloneRootRequest>, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let path = body.path.clone();
    match blocking(move || service::test_clone_root(&state, &path)).await {
        Ok(response) => reply(200, &response),
        Err(error) => api_error(500, &error),
    }
}

// ---------------------------------------------------------------------------
// Internal review prompts and pull request reviews
// ---------------------------------------------------------------------------

#[get("/api/review-prompts")]
pub fn review_prompts(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    reply(
        200,
        &crate::data::ReviewPromptsResponse {
            prompts: service::get_review_prompts(&state, &user.username),
        },
    )
}

#[put("/api/review-prompts", data = "<body>")]
pub fn save_review_prompts(body: Json<SetReviewPromptsRequest>, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    match service::save_review_prompts(&state, &user.username, &body.prompts) {
        Ok(prompts) => reply(200, &crate::data::ReviewPromptsResponse { prompts }),
        Err(error) => api_error(400, &error),
    }
}

#[get("/api/repositories/<id>/pull-requests/<number>/internal-reviews")]
pub fn pull_request_internal_reviews(id: &str, number: u64, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    reply(
        200,
        &crate::data::InternalReviewsResponse {
            reviews: service::list_pull_request_internal_reviews(&state, &user.username, id, number),
        },
    )
}

#[post("/api/repositories/<id>/pull-requests/<number>/internal-reviews", data = "<body>")]
pub async fn start_pull_request_internal_review(
    id: &str,
    number: u64,
    body: Json<StartInternalReviewRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let prompt_id = body.prompt_id.clone();
    match blocking(move || {
        service::start_pull_request_internal_review(
            &task_state,
            &username,
            &repository_id,
            number,
            &prompt_id,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(run)) => reply(202, &run),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

// ---------------------------------------------------------------------------
// Repository issues / pull requests
// ---------------------------------------------------------------------------

#[get("/api/repositories/<id>/issues")]
pub async fn repository_issues(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::list_repository_issues(&task_state, &username, &repository_id, &AuditActor::user(&username))
    })
    .await
    {
        Ok(Ok((repository, issues))) => reply(200, &RepositoryIssuesResponse { repository, issues }),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/pull-requests")]
pub async fn repository_pull_requests(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::list_repository_pull_requests(&task_state, &username, &repository_id, &AuditActor::user(&username))
    })
    .await
    {
        Ok(Ok((repository, pull_requests))) => reply(
            200,
            &RepositoryPullRequestsResponse {
                repository,
                pull_requests,
            },
        ),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/pull-requests/<number>")]
pub async fn repository_pull_request_detail(id: &str, number: u64, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::get_pull_request_detail(
            &task_state,
            &username,
            &repository_id,
            number,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(detail)) => reply(200, &detail),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[put("/api/repositories/<id>/pull-requests/<number>/review", data = "<body>")]
pub fn pull_request_file_review(
    id: &str,
    number: u64,
    body: Json<SetPullRequestReviewRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    match service::set_pull_request_file_review(
        &state,
        &user.username,
        id,
        number,
        &body.path,
        &body.hash,
        body.reviewed,
    ) {
        Ok(response) => reply(200, &response),
        Err((status, message)) => api_error(status, &message),
    }
}

#[post("/api/repositories/<id>/pull-requests/<number>/review-action", data = "<body>")]
pub async fn pull_request_review_action(
    id: &str,
    number: u64,
    body: Json<PullRequestReviewActionRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let action = body.action.clone();
    let comment = body.body.clone();
    let assign_self = body.assign_self;
    match blocking(move || {
        service::submit_pull_request_review(
            &task_state,
            &username,
            &repository_id,
            number,
            &action,
            &comment,
            assign_self,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/pull-requests/<number>/assignees")]
pub async fn pull_request_assignees(id: &str, number: u64, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::fetch_pull_request_assignees(
            &task_state,
            &username,
            &repository_id,
            number,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/pull-requests/<number>/approvals")]
pub async fn pull_request_approvals(id: &str, number: u64, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::fetch_pull_request_approvals(
            &task_state,
            &username,
            &repository_id,
            number,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/labels")]
pub async fn repository_labels(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::get_repository_labels(&task_state, &username, &repository_id, &AuditActor::user(&username))
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/actions?<offset>&<limit>")]
pub async fn repository_action_runs(
    id: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let offset = offset.unwrap_or(0);
    let limit = limit.unwrap_or(10);
    let watcher_state = Arc::clone(&task_state);
    let watcher_user = username.clone();
    let watcher_repository = repository_id.clone();
    match blocking(move || {
        service::list_action_runs(
            &task_state,
            &username,
            &repository_id,
            offset,
            limit,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => {
            if response
                .runs
                .iter()
                .any(|run| !matches!(run.status.as_str(), "success" | "failure" | "cancelled" | "skipped"))
            {
                service::ensure_action_watcher(&watcher_state, &watcher_user, &watcher_repository);
            }
            reply(200, &response)
        }
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[post("/api/repositories/<id>/actions/<run_id>/retry")]
pub async fn repository_action_retry(id: &str, run_id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let run_id = run_id.to_owned();
    match blocking(move || {
        service::retry_action_run(
            &task_state,
            &username,
            &repository_id,
            &run_id,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(())) => reply(200, &serde_json::json!({ "ok": true })),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[post("/api/repositories/<id>/actions/<run_id>/jobs/<job_id>/retry")]
pub async fn repository_action_job_retry(
    id: &str,
    run_id: &str,
    job_id: &str,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let run_id = run_id.to_owned();
    let job_id = job_id.to_owned();
    match blocking(move || {
        service::retry_action_job(
            &task_state,
            &username,
            &repository_id,
            &run_id,
            &job_id,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(())) => reply(200, &serde_json::json!({ "ok": true })),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/actions/<run_id>/jobs")]
pub async fn repository_action_jobs(id: &str, run_id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let run_id = run_id.to_owned();
    match blocking(move || {
        service::list_action_jobs(
            &task_state,
            &username,
            &repository_id,
            &run_id,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/milestones")]
pub async fn repository_milestones(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    match blocking(move || {
        service::get_repository_milestones(&task_state, &username, &repository_id, &AuditActor::user(&username))
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[put("/api/repositories/<id>/pull-requests/<number>/milestone", data = "<body>")]
pub async fn pull_request_milestone(
    id: &str,
    number: u64,
    body: Json<SetMilestoneRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let milestone_id = body.milestone_id;
    match blocking(move || {
        service::set_pull_request_milestone(
            &task_state,
            &username,
            &repository_id,
            number,
            milestone_id,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[put("/api/repositories/<id>/issues/<number>/milestone", data = "<body>")]
pub async fn issue_milestone(
    id: &str,
    number: u64,
    body: Json<SetMilestoneRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let milestone_id = body.milestone_id;
    match blocking(move || {
        service::set_issue_milestone(
            &task_state,
            &username,
            &repository_id,
            number,
            milestone_id,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[put("/api/repositories/<id>/pull-requests/<number>/labels", data = "<body>")]
pub async fn pull_request_labels(
    id: &str,
    number: u64,
    body: Json<SetLabelsRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let labels = body.labels.clone();
    match blocking(move || {
        service::set_pull_request_labels(
            &task_state,
            &username,
            &repository_id,
            number,
            &labels,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[put("/api/repositories/<id>/issues/<number>/labels", data = "<body>")]
pub async fn issue_labels(
    id: &str,
    number: u64,
    body: Json<SetLabelsRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let labels = body.labels.clone();
    match blocking(move || {
        service::set_issue_labels(
            &task_state,
            &username,
            &repository_id,
            number,
            &labels,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[put("/api/repositories/<id>/pull-requests/<number>/title", data = "<body>")]
pub async fn pull_request_title(
    id: &str,
    number: u64,
    body: Json<SetTitleRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let title = body.title.clone();
    match blocking(move || {
        service::set_pull_request_title(
            &task_state,
            &username,
            &repository_id,
            number,
            &title,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[put("/api/repositories/<id>/issues/<number>/title", data = "<body>")]
pub async fn issue_title(id: &str, number: u64, body: Json<SetTitleRequest>, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let title = body.title.clone();
    match blocking(move || {
        service::set_issue_title(
            &task_state,
            &username,
            &repository_id,
            number,
            &title,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/pull-requests/<number>/image?<path>&<git_ref>")]
pub async fn pull_request_image(
    id: &str,
    number: u64,
    path: &str,
    git_ref: &str,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let path = path.to_owned();
    let git_ref = git_ref.to_owned();
    match blocking(move || {
        service::get_pull_request_image(
            &task_state,
            &username,
            &repository_id,
            number,
            &path,
            &git_ref,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok((content_type, bytes))) => Reply::bytes(200, bytes.into())
            .with_header("content-type", content_type)
            .with_header("cache-control", "private, no-store".to_owned())
            .with_header(
                "content-security-policy",
                "default-src 'none'; style-src 'unsafe-inline'".to_owned(),
            ),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/repositories/<id>/pull-requests/<number>/file-text?<path>&<git_ref>")]
pub async fn pull_request_file_text(
    id: &str,
    number: u64,
    path: &str,
    git_ref: &str,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let path = path.to_owned();
    let git_ref = git_ref.to_owned();
    match blocking(move || {
        service::get_pull_request_file_text(
            &task_state,
            &username,
            &repository_id,
            number,
            &path,
            &git_ref,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[post("/api/repositories/<id>/pull-requests/<number>/file-render", data = "<body>")]
pub async fn render_pull_request_file(
    id: &str,
    number: u64,
    body: Json<RenderPullRequestFileRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    let task_state = Arc::clone(&state);
    let username = user.username.clone();
    let repository_id = id.to_owned();
    let request = body.into_inner();
    match blocking(move || {
        service::render_pull_request_file(
            &task_state,
            &username,
            &repository_id,
            number,
            &request,
            &AuditActor::user(&username),
        )
    })
    .await
    {
        Ok(Ok(response)) => reply(200, &response),
        Ok(Err((status, message))) => api_error(status, &message),
        Err(error) => api_error(500, &error),
    }
}

#[get("/api/ws")]
pub fn realtime_socket(user: AuthUser, ws: ws::WebSocket, state: Held<'_>) -> ws::Channel<'static> {
    let state = state_of(state);
    let username = user.username;
    ws.channel(move |mut stream| {
        Box::pin(async move {
            let (subscriber_id, mut receiver) = state.realtime.subscribe(&username);
            let hello = RealtimeMessage::Connected { at: now_unix() };
            if stream.send(ws::Message::Text(hello.json_text())).await.is_err() {
                state.realtime.unsubscribe(&username, subscriber_id);
                return Ok(());
            }
            let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
            heartbeat.tick().await;
            loop {
                tokio::select! {
                    incoming = stream.next() => {
                        match incoming {
                            Some(Ok(ws::Message::Close(_)) | Err(_)) | None => break,
                            Some(Ok(ws::Message::Ping(payload))) => {
                                if stream.send(ws::Message::Pong(payload)).await.is_err() {
                                    break;
                                }
                            }
                            Some(Ok(_)) => {}
                        }
                    }
                    outgoing = receiver.recv() => {
                        match outgoing {
                            Some(text) => {
                                if stream.send(ws::Message::Text(text)).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    _ = heartbeat.tick() => {
                        let ping = RealtimeMessage::Ping { at: now_unix() };
                        if stream.send(ws::Message::Text(ping.json_text())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            state.realtime.unsubscribe(&username, subscriber_id);
            Ok(())
        })
    })
}

#[get("/openapi.json")]
pub fn openapi_document() -> (rocket::http::ContentType, String) {
    (rocket::http::ContentType::JSON, crate::openapi::json_document())
}

#[get("/api/icons")]
pub fn icons() -> Reply {
    reply(200, &crate::icons::icon_map())
}

// ---------------------------------------------------------------------------
// Workflow actions and runs
// ---------------------------------------------------------------------------

#[get("/api/workflows")]
pub fn list_workflows(_user: AuthUser) -> Reply {
    reply(200, &crate::workflows::descriptors())
}

#[get("/api/workflows/runs")]
pub fn list_workflow_runs(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    reply(200, &service::list_workflow_runs(&state, &user.username))
}

#[post("/api/workflows/runs", data = "<body>")]
pub fn start_workflow_run(body: Json<RunWorkflowRequest>, user: AuthUser, state: Held<'_>) -> Reply {
    let request = body.into_inner();
    let state = state_of(state);
    match service::start_workflow_run(
        &state,
        &user.username,
        &request.workflow_id,
        &request.repository_ids,
        &request.inputs,
    ) {
        Ok(run) => reply(202, &run),
        Err(error) => api_error(400, &error),
    }
}

#[get("/api/workflows/runs/<id>")]
pub fn get_workflow_run(id: &str, user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    service::get_workflow_run(&state, &user.username, id)
        .map_or_else(|| api_error(404, "workflow run not found"), |run| reply(200, &run))
}

#[get("/api/workflow-approvals")]
pub fn list_workflow_approvals(user: AuthUser, state: Held<'_>) -> Reply {
    let state = state_of(state);
    reply(200, &service::list_workflow_approvals(&state, &user.username))
}

#[post("/api/workflow-approvals/<id>/decision", data = "<body>")]
pub fn decide_workflow_approval(
    id: &str,
    body: Json<ApprovalDecisionRequest>,
    user: AuthUser,
    state: Held<'_>,
) -> Reply {
    let state = state_of(state);
    match service::decide_workflow_approval(&state, &user.username, id, body.decision) {
        Ok(approval) => reply(200, &approval),
        Err((status, message)) => api_error(status, &message),
    }
}

// ---------------------------------------------------------------------------
// Static UI and SPA fallback
// ---------------------------------------------------------------------------

fn serve_index(state: &AppState) -> Reply {
    let Some((content_type, bytes)) = tab_atelier_web::assets::read(&state.web_root, "index.html") else {
        return api_error(
            404,
            "web UI not installed; build the Vite front end into assets/index.html",
        );
    };
    Reply::bytes(200, bytes)
        .with_header("content-type", content_type.to_owned())
        .with_header("cache-control", "no-cache".to_owned())
        .with_header("x-content-type-options", "nosniff".to_owned())
        .with_header("x-frame-options", "DENY".to_owned())
        .with_header("referrer-policy", "no-referrer".to_owned())
}

#[get("/")]
pub fn index(state: Held<'_>) -> Reply {
    serve_index(&state_of(state))
}

#[get("/<path..>")]
pub fn assets(path: PathBuf, state: Held<'_>) -> Reply {
    let state = state_of(state);
    let rel = path.to_string_lossy();
    if rel == "api" || rel.starts_with("api/") {
        return api_error(404, "no route matches this path");
    }
    if let Some((content_type, bytes)) = tab_atelier_web::assets::read(&state.web_root, &rel) {
        let cache = if FsPath::new(&*rel)
            .extension()
            .is_some_and(|extension| extension == "html")
        {
            "no-cache"
        } else if rel.starts_with("vite/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        return Reply::bytes(200, bytes)
            .with_header("content-type", content_type.to_owned())
            .with_header("cache-control", cache.to_owned())
            .with_header("x-content-type-options", "nosniff".to_owned())
            .with_header("x-frame-options", "DENY".to_owned())
            .with_header("referrer-policy", "no-referrer".to_owned());
    }
    if FsPath::new(&*rel).extension().is_some() {
        return api_error(404, "asset not found");
    }
    serve_index(&state)
}

#[options("/<_path..>")]
pub fn preflight(_path: PathBuf) -> Reply {
    let mut reply = Reply::empty(204);
    for (name, value) in [
        ("access-control-allow-origin", "*".to_owned()),
        (
            "access-control-allow-methods",
            "GET,POST,PUT,PATCH,DELETE,OPTIONS".to_owned(),
        ),
        ("access-control-allow-headers", "content-type,authorization".to_owned()),
        ("access-control-max-age", "600".to_owned()),
    ] {
        reply = reply.with_header(name, value);
    }
    reply
}

/// Every route mounted by the server.
#[must_use]
pub fn all() -> Vec<rocket::Route> {
    rocket::routes![
        login,
        logout,
        me,
        providers,
        overview,
        repositories,
        dismissed_repositories,
        setup_repository,
        toggle_favorite_repository,
        dismiss_repository,
        restore_repository,
        refresh_repository,
        list_projects,
        create_project,
        rename_project,
        delete_project,
        assign_repository,
        unassign_repository,
        list_sources,
        create_source,
        update_source,
        replace_source_token,
        delete_source,
        sync_source,
        refresh_source_scopes,
        list_imap,
        create_imap,
        poll_imap,
        refresh_imap_folders,
        save_imap_folders,
        delete_imap,
        get_settings,
        update_settings,
        save_ai_connector,
        delete_ai_connector,
        clone_root,
        set_clone_root,
        test_clone_root,
        audit_log,
        list_workers,
        repository_issues,
        repository_pull_requests,
        repository_labels,
        repository_milestones,
        repository_action_runs,
        repository_action_jobs,
        repository_action_retry,
        repository_action_job_retry,
        repository_pull_request_detail,
        pull_request_file_review,
        pull_request_review_action,
        pull_request_assignees,
        pull_request_approvals,
        pull_request_labels,
        issue_labels,
        pull_request_milestone,
        issue_milestone,
        pull_request_title,
        issue_title,
        review_prompts,
        save_review_prompts,
        pull_request_internal_reviews,
        start_pull_request_internal_review,
        pull_request_image,
        pull_request_file_text,
        render_pull_request_file,
        realtime_socket,
        openapi_document,
        icons,
        list_workflows,
        list_workflow_runs,
        start_workflow_run,
        get_workflow_run,
        list_workflow_approvals,
        decide_workflow_approval,
        index,
        assets,
        preflight,
    ]
}
