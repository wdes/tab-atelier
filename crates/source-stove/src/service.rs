// SPDX-License-Identifier: MPL-2.0

//! Domain operations shared by HTTP handlers and the IMAP background worker.

#![allow(clippy::significant_drop_tightening)]

use std::sync::Arc;
use std::time::Duration;

use crate::data::{
    ImapAccountView, ImapFolder, ProjectView, RepoCounts, Repository, RepositoryView, Source, SourceView, UserData,
    WorkflowRun, WorkflowRunStatus, WorkflowTargetResult, WorkflowTargetStatus,
};
use crate::events::{EmailEvent, EventAction};
use crate::imap;
use crate::server::AppState;
use crate::util::now_unix;

/// Build a source view from a user's stored state.
#[must_use]
pub(crate) fn source_view(state: &AppState, user: &UserData, source: &Source) -> SourceView {
    let repository_count = user
        .repositories
        .iter()
        .filter(|repository| repository.source_id == source.id && repository.available && !repository.archived)
        .count();
    SourceView::new(source, state.providers.display_name(&source.provider), repository_count)
}

/// Build a repository view from a user's stored state.
#[must_use]
pub(crate) fn repository_view(state: &AppState, user: &UserData, repository: &Repository) -> RepositoryView {
    let source = user.sources.iter().find(|source| source.id == repository.source_id);
    RepositoryView::new(repository, source, state.providers.display_name(&repository.provider))
}

/// Build a project view, counting only repositories visible on the home page.
#[must_use]
pub(crate) fn project_view(user: &UserData, project: &crate::data::Project) -> ProjectView {
    let repository_count = user
        .repositories
        .iter()
        .filter(|repository| {
            repository.project_id.as_deref() == Some(project.id.as_str())
                && repository.setup
                && !repository.dismissed
                && repository.available
                && !repository.archived
        })
        .count();
    ProjectView::new(project, repository_count)
}

/// Synchronise one source's repositories with its provider.
///
/// New repositories start unset-up and visible in discovery only. Existing
/// repositories keep their setup/dismiss/project/count state, and repositories
/// no longer returned by the provider become unavailable rather than deleted.
///
/// # Errors
///
/// Returns a provider error after recording it on the source. Storage errors
/// are also returned.
pub(crate) fn sync_source(state: &AppState, username: &str, source_id: &str) -> Result<(), String> {
    let source = {
        let data = state.lock_data();
        data.user(username)
            .and_then(|user| user.sources.iter().find(|source| source.id == source_id))
            .cloned()
            .ok_or_else(|| "source not found".to_owned())?
    };
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| format!("unknown provider `{}`", source.provider))?;
    let remote_result = provider.list_repositories(&source);
    let now = now_unix();

    let mut data = state.lock_data();
    let user = data.user_mut(username);
    let result: Result<(), String> = match remote_result {
        Ok(remote_repositories) => {
            for repository in user
                .repositories
                .iter_mut()
                .filter(|repository| repository.source_id == source_id)
            {
                repository.available = false;
            }
            for remote in remote_repositories {
                if let Some(existing) = user.repositories.iter_mut().find(|repository| {
                    repository.source_id == source_id
                        && (repository.external_id == remote.external_id
                            || repository.path.eq_ignore_ascii_case(&remote.path))
                }) {
                    existing.provider.clone_from(&source.provider);
                    existing.external_id = remote.external_id;
                    existing.path = remote.path;
                    existing.name = remote.name;
                    existing.description = remote.description;
                    existing.web_url = remote.web_url;
                    existing.default_branch = remote.default_branch;
                    existing.archived = remote.archived;
                    existing.available = true;
                } else {
                    let id = format!("{source_id}:{}", remote.external_id);
                    user.repositories.push(Repository {
                        id,
                        source_id: source_id.to_owned(),
                        provider: source.provider.clone(),
                        external_id: remote.external_id,
                        path: remote.path,
                        name: remote.name,
                        description: remote.description,
                        web_url: remote.web_url,
                        default_branch: remote.default_branch,
                        archived: remote.archived,
                        available: true,
                        setup: false,
                        dismissed: false,
                        project_id: None,
                        counts: RepoCounts::default(),
                        last_event_at: None,
                    });
                }
            }
            if let Some(stored_source) = user.sources.iter_mut().find(|stored| stored.id == source_id) {
                stored_source.last_sync_at = Some(now);
                stored_source.last_error = None;
            }
            data.save()
        }
        Err(error) => {
            let message = error.to_string();
            if let Some(stored_source) = user.sources.iter_mut().find(|stored| stored.id == source_id) {
                stored_source.last_error = Some(message.clone());
                stored_source.last_sync_at = Some(now);
            }
            data.save()?;
            Err(message)
        }
    };
    result
}

/// Refresh issue/PR counts for one repository. Provider failures are stored on
/// the repository's `counts.error` and still return the updated view.
///
/// # Errors
///
/// Returns an error only when the repository is missing or state cannot be
/// saved.
pub(crate) fn refresh_counts(state: &AppState, username: &str, repository_id: &str) -> Result<RepositoryView, String> {
    let (repository, source) = {
        let data = state.lock_data();
        let user = data.user(username).ok_or_else(|| "user not found".to_owned())?;
        let repository = user
            .repositories
            .iter()
            .find(|repository| repository.id == repository_id)
            .cloned()
            .ok_or_else(|| "repository not found".to_owned())?;
        let source = user
            .sources
            .iter()
            .find(|source| source.id == repository.source_id)
            .cloned()
            .ok_or_else(|| "source not found".to_owned())?;
        (repository, source)
    };
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| format!("unknown provider `{}`", source.provider))?;
    let fetched = provider.fetch_counts(&source, &repository);
    let now = now_unix();
    let mut data = state.lock_data();
    let user = data.user_mut(username);
    let Some(stored_repository) = user.repositories.iter_mut().find(|stored| stored.id == repository_id) else {
        return Err("repository not found".to_owned());
    };
    match fetched {
        Ok(counts) => {
            stored_repository.counts.issues = Some(counts.issues);
            stored_repository.counts.open_prs = Some(counts.open_prs);
            stored_repository.counts.refreshed_at = Some(now);
            stored_repository.counts.error = None;
        }
        Err(error) => {
            stored_repository.counts.refreshed_at = Some(now);
            stored_repository.counts.error = Some(error.to_string());
        }
    }
    data.save()?;
    let user = data.user(username).ok_or_else(|| "user not found".to_owned())?;
    let stored_repository = user
        .repositories
        .iter()
        .find(|repository| repository.id == repository_id)
        .ok_or_else(|| "repository not found".to_owned())?;
    Ok(repository_view(state, user, stored_repository))
}

/// Dispatch one recognised email event through the routing table.
///
/// # Errors
///
/// Returns an error when repository state cannot be saved.
pub(crate) fn apply_event(state: &AppState, username: &str, event: &EmailEvent) -> Result<(), String> {
    let actions = state.events.actions_for(event);
    if actions.is_empty() || !actions.contains(&EventAction::RefreshCounts) {
        return Ok(());
    }
    let refresh_ids = {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        let now = now_unix();
        let mut refresh_ids = Vec::new();
        let mut changed = false;
        for repository in user.repositories.iter_mut().filter(|repository| {
            !repository.archived
                && repository.available
                && repository.provider == event.provider
                && repository.path.eq_ignore_ascii_case(&event.repo_path)
        }) {
            repository.last_event_at = Some(now);
            changed = true;
            if repository.setup && !repository.dismissed {
                refresh_ids.push(repository.id.clone());
            }
        }
        if changed {
            data.save()?;
        }
        refresh_ids
    };
    for repository_id in refresh_ids {
        refresh_counts(state, username, &repository_id)?;
    }
    Ok(())
}

/// Update the stored folder list of one IMAP account from the server.
///
/// # Errors
///
/// Returns an error when listing folders fails; the error is also stored on the
/// account.
pub(crate) fn refresh_imap_folders(
    state: &AppState,
    username: &str,
    account_id: &str,
) -> Result<ImapAccountView, String> {
    let account = {
        let data = state.lock_data();
        data.user(username)
            .and_then(|user| user.imap_accounts.iter().find(|account| account.id == account_id))
            .cloned()
            .ok_or_else(|| "IMAP account not found".to_owned())?
    };
    let listed = imap::list_folders(&account);
    let mut data = state.lock_data();
    let user = data.user_mut(username);
    let Some(stored_account) = user.imap_accounts.iter_mut().find(|stored| stored.id == account_id) else {
        return Err("IMAP account not found".to_owned());
    };
    match listed {
        Ok(folders) => {
            let previous = stored_account.folders.clone();
            stored_account.folders = folders
                .into_iter()
                .map(|folder| {
                    previous
                        .iter()
                        .find(|known| known.path == folder.path)
                        .cloned()
                        .unwrap_or(ImapFolder {
                            path: folder.path,
                            name: folder.name,
                            selected: false,
                            last_uid: 0,
                            uid_validity: None,
                        })
                })
                .collect();
            stored_account.last_error = None;
            let view = ImapAccountView::new(stored_account);
            data.save()?;
            Ok(view)
        }
        Err(error) => {
            stored_account.last_error = Some(error.clone());
            data.save()?;
            Err(error)
        }
    }
}

/// Persist a new selection of IMAP folders, baselining newly selected folders
/// to their current `UIDNEXT - 1` so history is not replayed.
///
/// # Errors
///
/// Returns an error when a folder is unknown, the IMAP baseline request fails,
/// or state cannot be saved.
pub(crate) fn set_imap_folders(
    state: &AppState,
    username: &str,
    account_id: &str,
    selected: &[String],
) -> Result<ImapAccountView, String> {
    let account = {
        let data = state.lock_data();
        data.user(username)
            .and_then(|user| user.imap_accounts.iter().find(|account| account.id == account_id))
            .cloned()
            .ok_or_else(|| "IMAP account not found".to_owned())?
    };
    for path in selected {
        if !account.folders.iter().any(|folder| &folder.path == path) {
            return Err(format!("folder `{path}` is not in this account's folder list"));
        }
    }
    let mut baselines = Vec::new();
    for folder in &account.folders {
        let should_select = selected.iter().any(|path| path == &folder.path);
        if should_select && !folder.selected {
            let (last_uid, uid_validity) = imap::folder_baseline(&account, &folder.path)?;
            baselines.push((folder.path.clone(), last_uid, uid_validity));
        }
    }
    let mut data = state.lock_data();
    let user = data.user_mut(username);
    let stored_account = user
        .imap_accounts
        .iter_mut()
        .find(|stored| stored.id == account_id)
        .ok_or_else(|| "IMAP account not found".to_owned())?;
    for folder in &mut stored_account.folders {
        let should_select = selected.iter().any(|path| path == &folder.path);
        if should_select
            && !folder.selected
            && let Some((_, last_uid, uid_validity)) = baselines.iter().find(|(path, _, _)| path == &folder.path)
        {
            folder.last_uid = *last_uid;
            folder.uid_validity = *uid_validity;
        }
        folder.selected = should_select;
    }
    stored_account.last_error = None;
    let view = ImapAccountView::new(stored_account);
    data.save()?;
    Ok(view)
}

/// Poll every user's selected IMAP folders, dispatch recognised events, and
/// persist UID progress and any polling error.
pub fn poll_all_imap(state: &AppState) {
    let accounts = {
        let data = state.lock_data();
        let mut accounts = Vec::new();
        for username in data.usernames() {
            if let Some(user) = data.user(&username) {
                for account in &user.imap_accounts {
                    if account.folders.iter().any(|folder| folder.selected) {
                        accounts.push((username.clone(), account.clone()));
                    }
                }
            }
        }
        accounts
    };
    for (username, account) in accounts {
        let polled = imap::poll_account(&account);
        match polled {
            Ok(result) => {
                let mut events = Vec::new();
                {
                    let mut data = state.lock_data();
                    let user = data.user_mut(&username);
                    let Some(stored_account) = user.imap_accounts.iter_mut().find(|stored| stored.id == account.id)
                    else {
                        continue;
                    };
                    stored_account.last_polled_at = Some(now_unix());
                    stored_account.last_error = None;
                    for folder_result in &result.folders {
                        let Some(stored_folder) = stored_account
                            .folders
                            .iter_mut()
                            .find(|folder| folder.path == folder_result.path)
                        else {
                            continue;
                        };
                        if folder_result.reset {
                            stored_folder.last_uid = folder_result.highest_uid;
                            stored_folder.uid_validity = folder_result.uid_validity;
                            continue;
                        }
                        stored_folder.last_uid = stored_folder.last_uid.max(folder_result.highest_uid);
                        if folder_result.uid_validity.is_some() {
                            stored_folder.uid_validity = folder_result.uid_validity;
                        }
                        for email in &folder_result.emails {
                            if let Some(signal) = state.providers.match_email(&email.headers) {
                                events.push(EmailEvent::new(
                                    &account.id,
                                    &folder_result.path,
                                    email.uid,
                                    signal,
                                    email.headers.clone(),
                                ));
                            }
                        }
                    }
                    if let Err(error) = data.save() {
                        log::error!("source-stove: save IMAP progress: {error}");
                    }
                }
                for event in &events {
                    if let Err(error) = apply_event(state, &username, event) {
                        log::warn!("source-stove: event {} {}: {error}", event.provider, event.repo_path);
                    }
                }
            }
            Err(error) => {
                let mut data = state.lock_data();
                if let Some(stored_account) = data
                    .user_mut(&username)
                    .imap_accounts
                    .iter_mut()
                    .find(|stored| stored.id == account.id)
                {
                    stored_account.last_polled_at = Some(now_unix());
                    stored_account.last_error = Some(error.clone());
                }
                if let Err(save_error) = data.save() {
                    log::error!("source-stove: save IMAP error: {save_error}");
                }
                log::warn!("source-stove: poll IMAP {}: {error}", account.label);
            }
        }
    }
}

/// Start the background IMAP worker. An interval of zero leaves it disabled.
pub fn spawn_imap_worker(state: Arc<AppState>, interval: Duration) {
    if interval.is_zero() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("source-stove-imap".to_owned())
        .spawn(move || {
            loop {
                poll_all_imap(&state);
                std::thread::sleep(interval);
            }
        });
    if let Err(error) = spawned {
        log::error!("source-stove: could not start IMAP worker: {error}");
    }
}

// ---------------------------------------------------------------------------
// Workflow runs
// ---------------------------------------------------------------------------

fn validate_workflow_inputs(
    descriptor: &crate::workflows::WorkflowDescriptor,
    inputs: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    let mut total = 0_usize;
    for (name, value) in inputs {
        let Some(definition) = descriptor.inputs.iter().find(|input| input.name == name) else {
            return Err(format!("unknown input `{name}` for workflow `{}`", descriptor.id));
        };
        if definition.required && value.trim().is_empty() {
            return Err(format!("input `{}` is required", definition.label));
        }
        if value.len() > 262_144 {
            return Err(format!("input `{}` is too large", definition.label));
        }
        total += value.len();
    }
    if total > 1_048_576 {
        return Err("workflow inputs are too large".to_owned());
    }
    Ok(())
}

/// Create and start a workflow run for one or more repositories.
///
/// # Errors
///
/// Returns an error for an unknown workflow, invalid inputs, an empty
/// selection, an unavailable repository, or when state cannot be saved.
pub fn start_workflow_run(
    state: &Arc<AppState>,
    username: &str,
    workflow_id: &str,
    repository_ids: &[String],
    inputs: &std::collections::BTreeMap<String, String>,
) -> Result<WorkflowRun, String> {
    let workflow = crate::workflows::find(workflow_id).ok_or_else(|| format!("unknown workflow `{workflow_id}`"))?;
    validate_workflow_inputs(&workflow.descriptor, inputs)?;
    if repository_ids.is_empty() {
        return Err("select at least one repository".to_owned());
    }
    let mut selected = Vec::new();
    for id in repository_ids {
        if !selected.contains(id) {
            selected.push(id.clone());
        }
    }
    let now = now_unix();
    let run = {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        for id in &selected {
            let repository = user
                .repositories
                .iter()
                .find(|repository| &repository.id == id)
                .ok_or_else(|| format!("repository `{id}` not found"))?;
            if !repository.available || repository.archived {
                return Err(format!("repository `{}` is not available", repository.path));
            }
            if repository.dismissed {
                return Err(format!(
                    "repository `{}` is dismissed; restore it first",
                    repository.path
                ));
            }
        }
        let run = WorkflowRun {
            id: uuid::Uuid::new_v4().to_string(),
            workflow_id: workflow.descriptor.id.to_owned(),
            workflow_name: workflow.descriptor.name.to_owned(),
            status: WorkflowRunStatus::Running,
            total: selected.len(),
            repository_ids: selected,
            inputs: inputs.clone(),
            created_at: now,
            finished_at: None,
            results: Vec::new(),
        };
        user.workflow_runs.push(run.clone());
        if user.workflow_runs.len() > 50 {
            let excess = user.workflow_runs.len() - 50;
            user.workflow_runs.drain(0..excess);
        }
        data.save()?;
        run
    };
    let thread_state = Arc::clone(state);
    let username_owned = username.to_owned();
    let run_id = run.id.clone();
    let spawned = std::thread::Builder::new()
        .name("source-stove-workflow".to_owned())
        .spawn(move || execute_workflow_run(&thread_state, &username_owned, &run_id));
    if let Err(error) = spawned {
        let mut data = state.lock_data();
        if let Some(stored) = data
            .user_mut(username)
            .workflow_runs
            .iter_mut()
            .find(|stored| stored.id == run.id)
        {
            stored.status = WorkflowRunStatus::Failed;
            stored.finished_at = Some(now_unix());
        }
        let _ = data.save();
        return Err(format!("start workflow worker: {error}"));
    }
    Ok(run)
}

/// Execute a previously created workflow run, updating state after each target.
pub fn execute_workflow_run(state: &AppState, username: &str, run_id: &str) {
    let (workflow_id, repository_ids, inputs) = {
        let data = state.lock_data();
        let Some(run) = data
            .user(username)
            .and_then(|user| user.workflow_runs.iter().find(|run| run.id == run_id))
        else {
            return;
        };
        (run.workflow_id.clone(), run.repository_ids.clone(), run.inputs.clone())
    };
    let Some(workflow) = crate::workflows::find(&workflow_id) else {
        finalize_workflow_run(state, username, run_id);
        return;
    };
    for repository_id in repository_ids {
        let started_at = now_unix();
        let snapshot = {
            let data = state.lock_data();
            data.user(username).and_then(|user| {
                let repository = user
                    .repositories
                    .iter()
                    .find(|repository| repository.id == repository_id)?;
                let source = user.sources.iter().find(|source| source.id == repository.source_id)?;
                Some((repository.clone(), source.clone()))
            })
        };
        let result = match snapshot {
            Some((repository, source)) => {
                execute_workflow_for_repository(state, workflow, run_id, &repository, &source, &inputs, started_at)
            }
            None => WorkflowTargetResult {
                repository_id: repository_id.clone(),
                repository_path: repository_id.clone(),
                provider: String::new(),
                status: WorkflowTargetStatus::Failed,
                summary: "repository or source no longer exists".to_owned(),
                stdout: String::new(),
                stderr: String::new(),
                outputs: crate::workflows::empty_outputs(),
                steps: Vec::new(),
                runtime: None,
                exit_code: None,
                started_at,
                finished_at: now_unix(),
            },
        };
        append_workflow_result(state, username, run_id, result);
    }
    finalize_workflow_run(state, username, run_id);
}

struct DefinitionOutcome {
    status: WorkflowTargetStatus,
    summary: String,
    stdout: String,
    stderr: String,
    outputs: serde_json::Value,
    steps: Vec<crate::data::WorkflowStepResult>,
    runtime: Option<String>,
    exit_code: Option<i32>,
    started_at: u64,
    finished_at: u64,
}

#[allow(clippy::too_many_arguments)]
fn execute_workflow_for_repository(
    state: &AppState,
    workflow: &'static crate::workflows::SystemWorkflow,
    run_id: &str,
    repository: &Repository,
    source: &Source,
    inputs: &std::collections::BTreeMap<String, String>,
    started_at: u64,
) -> WorkflowTargetResult {
    let outcome = execute_definition(state, workflow, run_id, repository, source, inputs, 0, started_at);
    WorkflowTargetResult {
        repository_id: repository.id.clone(),
        repository_path: repository.path.clone(),
        provider: repository.provider.clone(),
        status: outcome.status,
        summary: outcome.summary,
        stdout: outcome.stdout,
        stderr: outcome.stderr,
        outputs: outcome.outputs,
        steps: outcome.steps,
        runtime: outcome.runtime,
        exit_code: outcome.exit_code,
        started_at: outcome.started_at,
        finished_at: outcome.finished_at,
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn execute_definition(
    state: &AppState,
    workflow: &'static crate::workflows::SystemWorkflow,
    run_id: &str,
    repository: &Repository,
    source: &Source,
    inputs: &std::collections::BTreeMap<String, String>,
    depth: usize,
    started_at: u64,
) -> DefinitionOutcome {
    if depth > 8 {
        return DefinitionOutcome {
            status: WorkflowTargetStatus::Failed,
            summary: "workflow call depth exceeded".to_owned(),
            stdout: String::new(),
            stderr: String::new(),
            outputs: crate::workflows::empty_outputs(),
            steps: Vec::new(),
            runtime: None,
            exit_code: None,
            started_at,
            finished_at: now_unix(),
        };
    }
    if !workflow.supports_provider(&repository.provider) {
        return DefinitionOutcome {
            status: WorkflowTargetStatus::Skipped,
            summary: format!(
                "workflow supports {}, not {}",
                workflow.descriptor.providers.join(", "),
                repository.provider
            ),
            stdout: String::new(),
            stderr: String::new(),
            outputs: crate::workflows::empty_outputs(),
            steps: Vec::new(),
            runtime: None,
            exit_code: None,
            started_at,
            finished_at: now_unix(),
        };
    }
    let api_base_url = match state
        .providers
        .get(&source.provider)
        .ok_or_else(|| format!("unknown provider `{}`", source.provider))
        .and_then(|provider| provider.api_base_url(source).map_err(|error| error.to_string()))
    {
        Ok(value) => value,
        Err(error) => {
            return DefinitionOutcome {
                status: WorkflowTargetStatus::Failed,
                summary: error.clone(),
                stdout: String::new(),
                stderr: truncate_text(&error, 32_000),
                outputs: crate::workflows::empty_outputs(),
                steps: Vec::new(),
                runtime: None,
                exit_code: None,
                started_at,
                finished_at: now_unix(),
            };
        }
    };
    match &workflow.kind {
        crate::workflows::WorkflowKind::Script { script, .. } => {
            let context = crate::workflows::WorkflowContext {
                workflow: crate::workflows::WorkflowInfo {
                    id: workflow.descriptor.id,
                    name: workflow.descriptor.name,
                },
                run_id,
                repository: crate::workflows::WorkflowRepository {
                    id: &repository.id,
                    path: &repository.path,
                    name: &repository.name,
                    provider: &repository.provider,
                    external_id: &repository.external_id,
                    default_branch: repository.default_branch.as_deref(),
                    web_url: &repository.web_url,
                    source: crate::workflows::WorkflowSource {
                        id: &source.id,
                        label: &source.label,
                        provider: &source.provider,
                        base_url: &source.base_url,
                        api_base_url: api_base_url.clone(),
                        actions_api_base_url: api_base_url,
                        username: &source.username,
                        token: &source.token,
                    },
                },
                inputs,
            };
            match crate::workflows::run_script_workflow(workflow, script, &context) {
                Ok(process) => {
                    let succeeded = process.success && process.exit_code == Some(0);
                    let summary = summarize_script(&process);
                    DefinitionOutcome {
                        status: if succeeded {
                            WorkflowTargetStatus::Success
                        } else {
                            WorkflowTargetStatus::Failed
                        },
                        summary,
                        stdout: truncate_text(&process.stdout, 32_000),
                        stderr: truncate_text(&process.stderr, 32_000),
                        outputs: process.outputs,
                        steps: Vec::new(),
                        runtime: Some(process.runtime),
                        exit_code: process.exit_code,
                        started_at,
                        finished_at: now_unix(),
                    }
                }
                Err(error) => DefinitionOutcome {
                    status: WorkflowTargetStatus::Failed,
                    summary: error.clone(),
                    stdout: String::new(),
                    stderr: truncate_text(&error, 32_000),
                    outputs: crate::workflows::empty_outputs(),
                    steps: Vec::new(),
                    runtime: None,
                    exit_code: None,
                    started_at,
                    finished_at: now_unix(),
                },
            }
        }
        crate::workflows::WorkflowKind::Composite { steps, outputs } => {
            let mut template_context = serde_json::json!({
                "inputs": inputs,
                "steps": {}
            });
            let mut step_results = Vec::new();
            let mut last_summary = String::new();
            let mut last_stdout = String::new();
            let mut last_stderr = String::new();
            let mut last_runtime = None;
            let mut last_exit = None;
            for step in *steps {
                let step_started = now_unix();
                let Some(child) = crate::workflows::find(step.workflow_id) else {
                    let error = format!("unknown workflow `{}`", step.workflow_id);
                    step_results.push(crate::data::WorkflowStepResult {
                        step_id: step.id.to_owned(),
                        workflow_id: step.workflow_id.to_owned(),
                        status: WorkflowTargetStatus::Failed,
                        summary: error.clone(),
                        stdout: String::new(),
                        stderr: error.clone(),
                        outputs: crate::workflows::empty_outputs(),
                        runtime: None,
                        exit_code: None,
                        started_at: step_started,
                        finished_at: now_unix(),
                        steps: Vec::new(),
                    });
                    return DefinitionOutcome {
                        status: WorkflowTargetStatus::Failed,
                        summary: error,
                        stdout: String::new(),
                        stderr: String::new(),
                        outputs: crate::workflows::empty_outputs(),
                        steps: step_results,
                        runtime: None,
                        exit_code: None,
                        started_at,
                        finished_at: now_unix(),
                    };
                };
                let mut child_inputs = std::collections::BTreeMap::new();
                for binding in step.inputs {
                    child_inputs.insert(
                        binding.name.to_owned(),
                        crate::workflows::render_template(binding.template, &template_context),
                    );
                }
                if let Err(error) = validate_workflow_inputs(&child.descriptor, &child_inputs) {
                    step_results.push(crate::data::WorkflowStepResult {
                        step_id: step.id.to_owned(),
                        workflow_id: step.workflow_id.to_owned(),
                        status: WorkflowTargetStatus::Failed,
                        summary: error.clone(),
                        stdout: String::new(),
                        stderr: error.clone(),
                        outputs: crate::workflows::empty_outputs(),
                        runtime: None,
                        exit_code: None,
                        started_at: step_started,
                        finished_at: now_unix(),
                        steps: Vec::new(),
                    });
                    return DefinitionOutcome {
                        status: WorkflowTargetStatus::Failed,
                        summary: format!("step {}: {error}", step.id),
                        stdout: String::new(),
                        stderr: truncate_text(&error, 32_000),
                        outputs: crate::workflows::empty_outputs(),
                        steps: step_results,
                        runtime: None,
                        exit_code: None,
                        started_at,
                        finished_at: now_unix(),
                    };
                }
                let outcome = execute_definition(
                    state,
                    child,
                    run_id,
                    repository,
                    source,
                    &child_inputs,
                    depth + 1,
                    step_started,
                );
                let step_outputs = outcome.outputs.clone();
                let failed = outcome.status == WorkflowTargetStatus::Failed;
                let summary = outcome.summary.clone();
                let stdout = outcome.stdout.clone();
                let stderr = outcome.stderr.clone();
                let runtime = outcome.runtime.clone();
                let exit_code = outcome.exit_code;
                step_results.push(crate::data::WorkflowStepResult {
                    step_id: step.id.to_owned(),
                    workflow_id: step.workflow_id.to_owned(),
                    status: outcome.status,
                    summary: outcome.summary,
                    stdout: outcome.stdout,
                    stderr: outcome.stderr,
                    outputs: step_outputs.clone(),
                    runtime: outcome.runtime,
                    exit_code: outcome.exit_code,
                    started_at: step_started,
                    finished_at: now_unix(),
                    steps: outcome.steps,
                });
                if let Some(steps_map) = template_context
                    .get_mut("steps")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    steps_map.insert(step.id.to_owned(), serde_json::json!({ "outputs": step_outputs }));
                }
                if failed {
                    return DefinitionOutcome {
                        status: WorkflowTargetStatus::Failed,
                        summary: format!("step {} failed: {summary}", step.id),
                        stdout,
                        stderr,
                        outputs: crate::workflows::empty_outputs(),
                        steps: step_results,
                        runtime,
                        exit_code,
                        started_at,
                        finished_at: now_unix(),
                    };
                }
                last_summary = summary;
                last_stdout = stdout;
                last_stderr = stderr;
                last_runtime = runtime;
                last_exit = exit_code;
            }
            let mut output_map = serde_json::Map::new();
            for binding in *outputs {
                output_map.insert(
                    binding.name.to_owned(),
                    crate::workflows::resolve_template_value(binding.template, &template_context),
                );
            }
            DefinitionOutcome {
                status: WorkflowTargetStatus::Success,
                summary: if last_summary.is_empty() {
                    "workflow completed".to_owned()
                } else {
                    last_summary
                },
                stdout: last_stdout,
                stderr: last_stderr,
                outputs: serde_json::Value::Object(output_map),
                steps: step_results,
                runtime: last_runtime,
                exit_code: last_exit,
                started_at,
                finished_at: now_unix(),
            }
        }
    }
}

fn append_workflow_result(state: &AppState, username: &str, run_id: &str, result: WorkflowTargetResult) {
    let mut data = state.lock_data();
    if let Some(run) = data
        .user_mut(username)
        .workflow_runs
        .iter_mut()
        .find(|run| run.id == run_id)
    {
        run.results.push(result);
        if let Err(error) = data.save() {
            log::error!("source-stove: save workflow result: {error}");
        }
    }
}

fn finalize_workflow_run(state: &AppState, username: &str, run_id: &str) {
    let mut data = state.lock_data();
    if let Some(run) = data
        .user_mut(username)
        .workflow_runs
        .iter_mut()
        .find(|run| run.id == run_id)
    {
        let failed = run
            .results
            .iter()
            .filter(|result| result.status == WorkflowTargetStatus::Failed)
            .count();
        run.status = if run.results.is_empty() || failed == run.results.len() {
            WorkflowRunStatus::Failed
        } else if failed == 0 {
            WorkflowRunStatus::Success
        } else {
            WorkflowRunStatus::Partial
        };
        run.finished_at = Some(now_unix());
        if let Err(error) = data.save() {
            log::error!("source-stove: finalize workflow run: {error}");
        }
    }
}

/// List a user's workflow runs, newest first.
#[must_use]
pub(crate) fn list_workflow_runs(state: &AppState, username: &str) -> Vec<WorkflowRun> {
    let data = state.lock_data();
    let mut runs = data
        .user(username)
        .map_or_else(Vec::new, |user| user.workflow_runs.clone());
    runs.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    runs
}

/// Look up one workflow run belonging to a user.
#[must_use]
pub(crate) fn get_workflow_run(state: &AppState, username: &str, run_id: &str) -> Option<WorkflowRun> {
    state
        .lock_data()
        .user(username)
        .and_then(|user| user.workflow_runs.iter().find(|run| run.id == run_id).cloned())
}

fn summarize_script(process: &crate::workflows::ScriptRunResult) -> String {
    let last_line = |text: &str| {
        text.lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
    };
    if let Some(line) = last_line(&process.stdout) {
        return truncate_text(&line, 240);
    }
    if let Some(line) = last_line(&process.stderr) {
        return truncate_text(&line, 240);
    }
    match process.exit_code {
        Some(0) => "completed".to_owned(),
        Some(code) => format!("script exited with status {code}"),
        None => "script was terminated by a signal".to_owned(),
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated = text.chars().take(max_chars).collect::<String>();
    truncated.push_str("\n[truncated]");
    truncated
}
