// SPDX-License-Identifier: MPL-2.0

//! Domain operations shared by HTTP handlers and the IMAP background worker.

#![allow(clippy::significant_drop_tightening)]

use std::sync::Arc;
use std::time::Duration;

use crate::audit::{AuditActor, AuditEntry};
use crate::data::{
    CachedIssues, CachedPullRequests, ImapAccount, ImapAccountView, ImapFolder, ProjectView, RepoCounts, Repository,
    RepositoryView, Source, SourceView, UserData, UserSettings, WorkflowRun, WorkflowRunStatus, WorkflowTargetResult,
    WorkflowTargetStatus,
};
use crate::events::{EmailEvent, EventAction};
use crate::imap;
use crate::providers::{IssueItem, PullRequestItem, sort_issues, sort_pull_requests};
use crate::server::AppState;
use crate::util::now_unix;

const LISTING_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const LISTING_LIMIT: usize = 50;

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
pub(crate) fn sync_source(state: &AppState, username: &str, source_id: &str, actor: &AuditActor) -> Result<(), String> {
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
    let remote_result = provider.list_repositories(&source, actor);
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
pub(crate) fn refresh_counts(
    state: &AppState,
    username: &str,
    repository_id: &str,
    actor: &AuditActor,
) -> Result<RepositoryView, String> {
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
    let fetched = provider.fetch_counts(&source, &repository, actor);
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
pub(crate) fn apply_event(
    state: &AppState,
    username: &str,
    event: &EmailEvent,
    actor: &AuditActor,
) -> Result<(), String> {
    let actions = state.events.actions_for(event);
    if actions.is_empty() || !actions.contains(&EventAction::RefreshCounts) {
        return Ok(());
    }
    let refresh_ids = {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        let now = now_unix();
        let mut refresh_ids = Vec::new();
        let mut matched_ids = Vec::new();
        let mut changed = false;
        for repository in user.repositories.iter_mut().filter(|repository| {
            !repository.archived
                && repository.available
                && repository.provider == event.provider
                && repository.path.eq_ignore_ascii_case(&event.repo_path)
        }) {
            repository.last_event_at = Some(now);
            matched_ids.push(repository.id.clone());
            changed = true;
            if repository.setup && !repository.dismissed {
                refresh_ids.push(repository.id.clone());
            }
        }
        for repository_id in &matched_ids {
            if let Some(cache) = user.listing_cache.get_mut(repository_id)
                && (cache.issues.is_some() || cache.pull_requests.is_some())
            {
                cache.issues = None;
                cache.pull_requests = None;
                changed = true;
            }
        }
        if changed {
            data.save()?;
        }
        refresh_ids
    };
    for repository_id in refresh_ids {
        refresh_counts(state, username, &repository_id, actor)?;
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

/// Poll one IMAP account once and persist its progress or error.
///
/// # Errors
///
/// Returns an error only when the account disappeared or state could not be
/// saved; IMAP failures are stored in the account's `last_error`.
fn poll_imap_account_once(
    state: &AppState,
    username: &str,
    account: &ImapAccount,
    actor: &AuditActor,
) -> Result<(), String> {
    match imap::poll_account(account) {
        Ok(result) => {
            let mut events = Vec::new();
            {
                let mut data = state.lock_data();
                let user = data.user_mut(username);
                let Some(stored_account) = user.imap_accounts.iter_mut().find(|stored| stored.id == account.id) else {
                    return Ok(());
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
                data.save().map_err(|error| format!("save IMAP progress: {error}"))?;
            }
            for event in &events {
                if let Err(error) = apply_event(state, username, event, actor) {
                    log::warn!("source-stove: event {} {}: {error}", event.provider, event.repo_path);
                }
            }
            Ok(())
        }
        Err(error) => {
            {
                let mut data = state.lock_data();
                if let Some(stored_account) = data
                    .user_mut(username)
                    .imap_accounts
                    .iter_mut()
                    .find(|stored| stored.id == account.id)
                {
                    stored_account.last_polled_at = Some(now_unix());
                    stored_account.last_error = Some(error.clone());
                }
                data.save()
                    .map_err(|save_error| format!("save IMAP error: {save_error}"))?;
            }
            log::warn!("source-stove: poll IMAP {}: {error}", account.label);
            Ok(())
        }
    }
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
        let actor = AuditActor::automation();
        if let Err(error) = poll_imap_account_once(state, &username, &account, &actor) {
            log::error!("source-stove: {error}");
        }
    }
}

/// Poll one account immediately for a user and return the refreshed account.
///
/// # Errors
///
/// Returns an error when the account is unknown or state cannot be saved.
pub(crate) fn poll_imap_account(
    state: &AppState,
    username: &str,
    account_id: &str,
    actor: &AuditActor,
) -> Result<ImapAccountView, String> {
    let account = {
        let data = state.lock_data();
        data.user(username)
            .and_then(|user| user.imap_accounts.iter().find(|account| account.id == account_id))
            .cloned()
            .ok_or_else(|| "IMAP account not found".to_owned())?
    };
    poll_imap_account_once(state, username, &account, actor)?;
    let data = state.lock_data();
    let stored = data
        .user(username)
        .and_then(|user| user.imap_accounts.iter().find(|account| account.id == account_id))
        .ok_or_else(|| "IMAP account not found".to_owned())?;
    Ok(ImapAccountView::new(stored))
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
// Repository issue / pull request listings
// ---------------------------------------------------------------------------

fn repository_listing_context(
    state: &AppState,
    username: &str,
    repository_id: &str,
) -> Result<(Repository, Source, RepositoryView), (u16, String)> {
    let data = state.lock_data();
    let Some(user) = data.user(username) else {
        return Err((404, "user not found".to_owned()));
    };
    let Some(repository) = user
        .repositories
        .iter()
        .find(|repository| repository.id == repository_id)
        .cloned()
    else {
        return Err((404, "repository not found".to_owned()));
    };
    let Some(source) = user
        .sources
        .iter()
        .find(|source| source.id == repository.source_id)
        .cloned()
    else {
        return Err((502, "repository source not found".to_owned()));
    };
    let view = repository_view(state, user, &repository);
    Ok((repository, source, view))
}

/// List open issues for one repository, newest first, capped to 50 items and
/// cached for 24h unless a new repository email invalidates the cache.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories or provider failures.
pub(crate) fn list_repository_issues(
    state: &AppState,
    username: &str,
    repository_id: &str,
    actor: &AuditActor,
) -> Result<(RepositoryView, Vec<IssueItem>), (u16, String)> {
    let (repository, source, view) = repository_listing_context(state, username, repository_id)?;
    if repository.counts.issues == Some(0) {
        return Ok((view, Vec::new()));
    }
    let now = now_unix();
    if let Some(cached) = {
        let data = state.lock_data();
        data.user(username)
            .and_then(|user| user.listing_cache.get(repository_id))
            .and_then(|cache| cache.issues.as_ref())
            .filter(|cache| now.saturating_sub(cache.fetched_at) < LISTING_CACHE_TTL_SECS)
            .map(|cache| cache.items.clone())
    } {
        return Ok((view, cached));
    }
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let mut issues = provider
        .list_issues(&source, &repository, actor)
        .map_err(|error| (502, error.to_string()))?;
    sort_issues(&mut issues);
    issues.truncate(LISTING_LIMIT);
    {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        user.listing_cache.entry(repository_id.to_owned()).or_default().issues = Some(CachedIssues {
            fetched_at: now,
            items: issues.clone(),
        });
        data.save().map_err(|error| (500, error))?;
    }
    Ok((view, issues))
}

/// List open pull/merge requests with providers' grouping/sort order, capped
/// to 50 items and cached for 24h unless a new repository email invalidates it.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories or provider failures.
pub(crate) fn list_repository_pull_requests(
    state: &AppState,
    username: &str,
    repository_id: &str,
    actor: &AuditActor,
) -> Result<(RepositoryView, Vec<PullRequestItem>), (u16, String)> {
    let (repository, source, view) = repository_listing_context(state, username, repository_id)?;
    if repository.counts.open_prs == Some(0) {
        return Ok((view, Vec::new()));
    }
    let now = now_unix();
    if let Some(cached) = {
        let data = state.lock_data();
        data.user(username)
            .and_then(|user| user.listing_cache.get(repository_id))
            .and_then(|cache| cache.pull_requests.as_ref())
            .filter(|cache| now.saturating_sub(cache.fetched_at) < LISTING_CACHE_TTL_SECS)
            .map(|cache| cache.items.clone())
    } {
        return Ok((view, cached));
    }
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let mut pull_requests = provider
        .list_pull_requests(&source, &repository, actor)
        .map_err(|error| (502, error.to_string()))?;
    sort_pull_requests(&mut pull_requests);
    pull_requests.truncate(LISTING_LIMIT);
    {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        user.listing_cache
            .entry(repository_id.to_owned())
            .or_default()
            .pull_requests = Some(CachedPullRequests {
            fetched_at: now,
            items: pull_requests.clone(),
        });
        data.save().map_err(|error| (500, error))?;
    }
    Ok((view, pull_requests))
}

/// Read a user's interface settings.
#[must_use]
pub(crate) fn user_settings(state: &AppState, username: &str) -> UserSettings {
    state
        .lock_data()
        .user(username)
        .map_or_else(UserSettings::default, |user| user.settings.clone())
}

/// Validate and persist a user's timezone setting.
///
/// # Errors
///
/// Returns an error for an unknown timezone or when state cannot be saved.
pub(crate) fn update_user_settings(state: &AppState, username: &str, timezone: &str) -> Result<UserSettings, String> {
    let trimmed = timezone.trim();
    if trimmed.is_empty() {
        return Err("timezone is required".to_owned());
    }
    let parsed: chrono_tz::Tz = trimmed
        .parse()
        .map_err(|_error| format!("unknown timezone `{trimmed}`"))?;
    let canonical = parsed.name().to_owned();
    let mut data = state.lock_data();
    data.user_mut(username).settings.timezone.clone_from(&canonical);
    data.save()?;
    Ok(UserSettings { timezone: canonical })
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
#[allow(clippy::too_many_lines)]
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
    let run_id = uuid::Uuid::new_v4().to_string();
    let (run, jobs) = {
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
        let mut jobs = Vec::new();
        for id in &selected {
            let repository = user
                .repositories
                .iter()
                .find(|repository| &repository.id == id)
                .ok_or_else(|| format!("repository `{id}` not found"))?;
            let source = user
                .sources
                .iter()
                .find(|source| source.id == repository.source_id)
                .ok_or_else(|| "repository source not found".to_owned())?;
            let api_base_url = state
                .providers
                .get(&source.provider)
                .and_then(|provider| provider.api_base_url(source).ok())
                .unwrap_or_default();
            jobs.push(crate::workflows::WorkflowJob {
                job_id: uuid::Uuid::new_v4().to_string(),
                run_id: run_id.clone(),
                username: username.to_owned(),
                workflow_id: workflow.descriptor.id.to_owned(),
                repository: crate::workflows::WorkflowJobRepository {
                    id: repository.id.clone(),
                    path: repository.path.clone(),
                    name: repository.name.clone(),
                    provider: repository.provider.clone(),
                    external_id: repository.external_id.clone(),
                    default_branch: repository.default_branch.clone(),
                    web_url: repository.web_url.clone(),
                    source: crate::workflows::WorkflowJobSource {
                        id: source.id.clone(),
                        label: source.label.clone(),
                        provider: source.provider.clone(),
                        base_url: source.base_url.clone(),
                        api_base_url: api_base_url.clone(),
                        actions_api_base_url: api_base_url,
                        username: source.username.clone(),
                        token: source.token.clone(),
                    },
                },
                inputs: inputs.clone(),
                attempt: 0,
            });
        }
        let run = WorkflowRun {
            id: run_id,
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
        (run, jobs)
    };
    for job in jobs {
        state.workers.submit(job);
    }
    Ok(run)
}

/// Apply a completed worker job to its workflow run and audit log.
pub(crate) fn handle_job_completion(state: &AppState, completion: crate::workers::JobCompletion) {
    let crate::workers::JobCompletion { job, result, .. } = completion;
    let actor = AuditActor::user(&job.username);
    for call in &result.outbound {
        let outcome = if call.outcome.is_empty() {
            "error".to_owned()
        } else {
            call.outcome.clone()
        };
        state.audit.record(AuditEntry {
            id: uuid::Uuid::new_v4().to_string(),
            provider: if call.provider.is_empty() {
                job.repository.provider.clone()
            } else {
                call.provider.clone()
            },
            route: if call.route.is_empty() {
                call.method.clone()
            } else {
                call.route.clone()
            },
            actor: actor.clone(),
            status: call.status,
            outcome,
            error: call.error.clone(),
            last_action_at: now_unix(),
        });
    }
    let mut data = state.lock_data();
    let user = data.user_mut(&job.username);
    let Some(run) = user.workflow_runs.iter_mut().find(|run| run.id == job.run_id) else {
        return;
    };
    if run
        .results
        .iter()
        .any(|result| result.repository_id == job.repository.id)
    {
        return;
    }
    run.results.push(WorkflowTargetResult {
        repository_id: job.repository.id.clone(),
        repository_path: job.repository.path.clone(),
        provider: job.repository.provider.clone(),
        status: result.status,
        summary: result.summary,
        stdout: result.stdout,
        stderr: result.stderr,
        outputs: result.outputs,
        steps: result.steps,
        runtime: result.runtime,
        exit_code: result.exit_code,
        started_at: result.started_at,
        finished_at: result.finished_at,
    });
    if run.results.len() >= run.total {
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
    }
    if let Err(error) = data.save() {
        log::error!("source-stove: save workflow completion: {error}");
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
