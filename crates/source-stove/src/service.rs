// SPDX-License-Identifier: MPL-2.0

//! Domain operations shared by HTTP handlers and the IMAP background worker.

#![allow(clippy::significant_drop_tightening)]

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use crate::audit::{AuditActor, AuditEntry};
use crate::config::RepositoryRefreshConfig;
use crate::data::{
    AiConnector, CachedIssues, CachedPullRequests, CachedRepositoryLabels, CachedRepositoryMilestones,
    CloneRootTestResponse, ImapAccount, ImapAccountView, ImapFolder, InternalReviewBudgetUsage, InternalReviewView,
    LabelsResponse, MilestoneResponse, MilestonesResponse, ProjectView, PullRequestApprovalsResponse,
    PullRequestAssigneesResponse, PullRequestDetailView, PullRequestFileLineRange, PullRequestFileRenderResponse,
    PullRequestFileReview, PullRequestFileTextResponse, PullRequestFileView, PullRequestReviewActionResponse,
    PullRequestReviewResponse, PullRequestReviewSnapshot, RenderPullRequestFileRequest, RepoCounts, Repository,
    RepositoryView, ReviewPrompt, Source, SourceView, TitleResponse, TokenScopeInfo, UserData, UserSettings,
    UserSettingsView, WorkerSettingsResponse, WorkflowApproval, WorkflowApprovalDecision, WorkflowApprovalView,
    WorkflowRun, WorkflowRunProgress, WorkflowRunStatus, WorkflowTargetResult, WorkflowTargetStatus,
};
use crate::events::{EmailEvent, EventAction};
use crate::imap;
use crate::providers::{
    IssueItem, LabelItem, MilestoneItem, Person, Provider, PullRequestItem, image_content_type_for_path,
    instance_matches_source, render_comment_html, render_diff_hunk_html, sort_issues, sort_pull_requests,
};
use crate::realtime::RealtimeMessage;
use crate::server::AppState;
use crate::util::now_unix;

const LISTING_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const LISTING_LIMIT: usize = 50;
const ISSUE_LISTING_REVISION: u32 = 1;
const PULL_REQUEST_LISTING_REVISION: u32 = 4;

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

/// Build a project view, counting every assigned repository whether or not it
/// has been initialized.
#[must_use]
pub(crate) fn project_view(user: &UserData, project: &crate::data::Project) -> ProjectView {
    let repository_count = user
        .repositories
        .iter()
        .filter(|repository| {
            repository.project_id.as_deref() == Some(project.id.as_str())
                && !repository.dismissed
                && repository.available
                && !repository.archived
        })
        .count();
    ProjectView::new(project, repository_count)
}

/// Fetch and persist token scopes for one source without syncing repositories.
fn refresh_source_scopes_inner(
    state: &AppState,
    username: &str,
    source_id: &str,
    actor: &AuditActor,
) -> Result<(), String> {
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
    let fetched = provider.fetch_token_scopes(&source, actor);
    let now = now_unix();
    let mut data = state.lock_data();
    let user = data.user_mut(username);
    let stored_source = user
        .sources
        .iter_mut()
        .find(|stored| stored.id == source_id)
        .ok_or_else(|| "source not found".to_owned())?;
    let error = match fetched {
        Ok(mut info) => {
            info.checked_at = Some(now);
            info.error = None;
            stored_source.token_scopes = info;
            None
        }
        Err(error) => {
            let message = error.to_string();
            stored_source.token_scopes = TokenScopeInfo {
                checked_at: Some(now),
                error: Some(message.clone()),
                ..TokenScopeInfo::default()
            };
            Some(message)
        }
    };
    data.save()?;
    if let Some(message) = error {
        return Err(message);
    }
    Ok(())
}

/// Refresh token scopes and then synchronise one source's repositories.
///
/// This is the shared post-save path for source creation, token replacement,
/// source updates, and manual sync. A scope refresh failure is recorded on the
/// source but does not prevent repository sync from being attempted.
///
/// # Errors
///
/// Returns a repository-sync error after recording it on the source. Storage
/// errors are also returned.
pub(crate) fn sync_source(state: &AppState, username: &str, source_id: &str, actor: &AuditActor) -> Result<(), String> {
    let _ = refresh_source_scopes_inner(state, username, source_id, actor);
    sync_source_repositories(state, username, source_id, actor)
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
#[allow(clippy::too_many_lines)]
fn sync_source_repositories(
    state: &AppState,
    username: &str,
    source_id: &str,
    actor: &AuditActor,
) -> Result<(), String> {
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
                    existing.pull_requests_url = remote.pull_requests_url;
                    existing.default_branch = remote.default_branch;
                    existing.archived = remote.archived;
                    existing.has_issues = remote.has_issues;
                    existing.has_pull_requests = remote.has_pull_requests;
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
                        pull_requests_url: remote.pull_requests_url,
                        default_branch: remote.default_branch,
                        archived: remote.archived,
                        has_issues: remote.has_issues,
                        has_pull_requests: remote.has_pull_requests,
                        has_actions: remote.has_actions,
                        open_issues_count: remote.open_issues_count,
                        available: true,
                        setup: false,
                        dismissed: false,
                        favorite: false,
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

/// Fetch and persist token scopes for one source without syncing repositories.
///
/// # Errors
///
/// Returns `source not found`, a provider error, or a storage error.
pub(crate) fn refresh_source_scopes(
    state: &AppState,
    username: &str,
    source_id: &str,
    actor: &AuditActor,
) -> Result<SourceView, String> {
    refresh_source_scopes_inner(state, username, source_id, actor)?;
    let data = state.lock_data();
    let user = data.user(username).ok_or_else(|| "user not found".to_owned())?;
    let stored_source = user
        .sources
        .iter()
        .find(|source| source.id == source_id)
        .ok_or_else(|| "source not found".to_owned())?;
    Ok(source_view(state, user, stored_source))
}

/// Replace the token stored on a source and clear stale scope metadata.
///
/// # Errors
///
/// Returns validation, missing-source, or storage errors.
pub(crate) fn replace_source_token(
    state: &AppState,
    username: &str,
    source_id: &str,
    token: &str,
) -> Result<(), String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("token is required".to_owned());
    }
    let mut data = state.lock_data();
    let user = data.user_mut(username);
    let Some(source) = user.sources.iter_mut().find(|source| source.id == source_id) else {
        return Err("source not found".to_owned());
    };
    let provider_slug = source.provider.clone();
    let provider = state
        .providers
        .get(&provider_slug)
        .ok_or_else(|| format!("unknown provider `{provider_slug}`"))?;
    let previous = source.token.clone();
    token.clone_into(&mut source.token);
    if let Err(error) = provider.validate_source(source) {
        source.token = previous;
        return Err(error);
    }
    source.token_scopes = TokenScopeInfo::default();
    source.last_error = None;
    data.save()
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
    // Burst every cached listing for this repository alongside the counts refresh.
    user.listing_cache.remove(repository_id);
    data.save()?;
    let user = data.user(username).ok_or_else(|| "user not found".to_owned())?;
    let stored_repository = user
        .repositories
        .iter()
        .find(|repository| repository.id == repository_id)
        .ok_or_else(|| "repository not found".to_owned())?;
    Ok(repository_view(state, user, stored_repository))
}

/// Target selected for one background repository refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepositoryRefreshTarget {
    pub username: String,
    pub repository_id: String,
}

const fn repository_needs_background_refresh(repository: &Repository) -> bool {
    repository.setup && !repository.dismissed && repository.available && !repository.archived
}

fn repository_refresh_due(repository: &Repository, now: u64, interval_secs: u64) -> bool {
    repository
        .counts
        .refreshed_at
        .is_none_or(|refreshed_at| now.saturating_sub(refreshed_at) >= interval_secs)
}

/// Pick the next repository to refresh in the background.
///
/// Hot repositories are those with the most recent stored events inside the
/// hot window; among due hot repositories the most recent event wins. When no
/// hot repository is due, cold repositories are round-robined by their oldest
/// refresh timestamp.
#[must_use]
pub(crate) fn next_repository_refresh(
    candidates: &[(String, Vec<Repository>)],
    now: u64,
    config: &RepositoryRefreshConfig,
) -> Option<RepositoryRefreshTarget> {
    let mut hot: Option<(Reverse<u64>, u64, &str, &str, &Repository)> = None;
    let mut cold: Option<(u64, &str, &str, &Repository)> = None;
    for (username, repositories) in candidates {
        for repository in repositories {
            if !repository_needs_background_refresh(repository) {
                continue;
            }
            let refreshed_at = repository.counts.refreshed_at.unwrap_or(0);
            let hot_event = repository
                .last_event_at
                .filter(|event_at| now.saturating_sub(*event_at) <= config.hot_window_secs);
            if let Some(event_at) = hot_event {
                if repository_refresh_due(repository, now, config.hot_interval_secs) {
                    let key = (
                        Reverse(event_at),
                        refreshed_at,
                        username.as_str(),
                        repository.id.as_str(),
                    );
                    if hot
                        .as_ref()
                        .is_none_or(|(current_event, current_refreshed, current_user, current_id, _)| {
                            key < (*current_event, *current_refreshed, *current_user, *current_id)
                        })
                    {
                        hot = Some((Reverse(event_at), refreshed_at, username, &repository.id, repository));
                    }
                }
            } else if repository_refresh_due(repository, now, config.cold_interval_secs) {
                let key = (refreshed_at, username.as_str(), repository.id.as_str());
                if cold
                    .as_ref()
                    .is_none_or(|(current_refreshed, current_user, current_id, _)| {
                        key < (*current_refreshed, *current_user, *current_id)
                    })
                {
                    cold = Some((refreshed_at, username, &repository.id, repository));
                }
            }
        }
    }
    hot.map(|(_, _, username, _, repository)| RepositoryRefreshTarget {
        username: username.to_owned(),
        repository_id: repository.id.clone(),
    })
    .or_else(|| {
        cold.map(|(_, username, _, repository)| RepositoryRefreshTarget {
            username: username.to_owned(),
            repository_id: repository.id.clone(),
        })
    })
}

fn refresh_next_repository_background(state: &AppState, config: &RepositoryRefreshConfig) {
    let candidates = {
        let data = state.lock_data();
        data.usernames()
            .into_iter()
            .filter_map(|username| {
                let user = data.user(&username)?;
                Some((username, user.repositories.clone()))
            })
            .collect::<Vec<_>>()
    };
    let Some(target) = next_repository_refresh(&candidates, now_unix(), config) else {
        return;
    };
    let actor = AuditActor::automation();
    if let Err(error) = refresh_counts(state, &target.username, &target.repository_id, &actor) {
        log::error!(
            "source-stove: background refresh failed for {}: {error}",
            target.repository_id
        );
    }
}

/// Start the low-priority repository refresh worker.
pub fn spawn_repository_refresh_worker(state: Arc<AppState>, config: RepositoryRefreshConfig) {
    if config.interval.is_zero() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("source-stove-repo-refresh".to_owned())
        .spawn(move || {
            loop {
                refresh_next_repository_background(&state, &config);
                std::thread::sleep(config.interval);
            }
        });
    if let Err(error) = spawned {
        log::error!("source-stove: could not start repository refresh worker: {error}");
    }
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
    let (refresh_ids, notifications, event_at) = {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        let now = now_unix();
        let source_instances = user
            .sources
            .iter()
            .map(|source| (source.id.clone(), source.base_url.clone()))
            .collect::<Vec<_>>();
        let mut refresh_ids = Vec::new();
        let mut matched_ids = Vec::new();
        let mut notifications = Vec::new();
        let mut changed = false;
        for repository in &mut user.repositories {
            if repository.archived
                || !repository.available
                || repository.provider != event.provider
                || !repository.path.eq_ignore_ascii_case(&event.repo_path)
            {
                continue;
            }
            let Some((_, source_base_url)) = source_instances
                .iter()
                .find(|(source_id, _)| source_id == &repository.source_id)
            else {
                continue;
            };
            if !instance_matches_source(&event.instance, source_base_url) {
                continue;
            }
            repository.last_event_at = Some(now);
            matched_ids.push(repository.id.clone());
            notifications.push((repository.id.clone(), repository.path.clone(), repository.name.clone()));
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
        (refresh_ids, notifications, now)
    };
    let event_id = uuid::Uuid::new_v4().to_string();
    let event_kind = event.kind_label().to_owned();
    for (repository_id, repository_path, repository_name) in notifications {
        state.realtime.publish(
            username,
            &RealtimeMessage::EmailEvent {
                id: event_id.clone(),
                at: event_at,
                repository_id,
                repository_path,
                repository_name,
                provider: event.provider.clone(),
                instance: event.instance.clone(),
                event_kind: event_kind.clone(),
                number: event.number,
                event_type: event.event_type.clone(),
            },
        );
    }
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
            .filter(|cache| {
                cache.revision == ISSUE_LISTING_REVISION
                    && now.saturating_sub(cache.fetched_at) < LISTING_CACHE_TTL_SECS
            })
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
            revision: ISSUE_LISTING_REVISION,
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
fn pull_request_key(repository_id: &str, number: u64) -> String {
    format!("{repository_id}:{number}")
}

fn apply_cached_assignees(user: &UserData, repository_id: &str, items: &mut [PullRequestItem]) {
    for item in items {
        if item.assignees_known {
            continue;
        }
        if let Some(cached) = user
            .pull_request_assignees
            .get(&pull_request_key(repository_id, item.number))
        {
            item.assignees.clone_from(cached);
            item.assignees_known = true;
        }
    }
}

fn apply_cached_approvals(user: &UserData, repository_id: &str, items: &mut [PullRequestItem]) {
    for item in items {
        if item.approvals_known {
            continue;
        }
        if let Some(cached) = user
            .pull_request_approvals
            .get(&pull_request_key(repository_id, item.number))
        {
            item.approvals.clone_from(cached);
            item.approvals_known = true;
        }
    }
}

fn apply_user_pull_request_state(user: &UserData, repository_id: &str, items: &mut [PullRequestItem]) {
    apply_cached_assignees(user, repository_id, items);
    apply_cached_approvals(user, repository_id, items);
    for item in items {
        let key = pull_request_key(repository_id, item.number);
        item.viewed = user.viewed_pull_requests.contains(&key);
        item.all_files_reviewed = user.pull_request_review_snapshots.get(&key).is_some_and(|snapshot| {
            !snapshot.files.is_empty()
                && (snapshot.head_sha.is_empty() || item.head_sha.is_empty() || snapshot.head_sha == item.head_sha)
                && snapshot.files.iter().all(|(path, hash)| {
                    user.pull_request_reviews
                        .get(&pull_request_review_key(repository_id, item.number, path))
                        .is_some_and(|review| review.hash == *hash)
                })
        });
    }
}

fn cache_assignees_in_user(user: &mut UserData, repository_id: &str, number: u64, assignees: &[Person]) -> bool {
    let key = pull_request_key(repository_id, number);
    let stored_same = user.pull_request_assignees.get(&key).map(Vec::as_slice) == Some(assignees);
    if !stored_same {
        user.pull_request_assignees.insert(key, assignees.to_vec());
    }
    let listing_changed = user
        .listing_cache
        .get_mut(repository_id)
        .and_then(|cache| cache.pull_requests.as_mut())
        .and_then(|listing| listing.items.iter_mut().find(|item| item.number == number))
        .is_some_and(|item| {
            if item.assignees_known && item.assignees == assignees {
                false
            } else {
                item.assignees = assignees.to_vec();
                item.assignees_known = true;
                true
            }
        });
    !stored_same || listing_changed
}

fn cache_approvals_in_user(user: &mut UserData, repository_id: &str, number: u64, approvals: &[Person]) -> bool {
    let key = pull_request_key(repository_id, number);
    let stored_same = user.pull_request_approvals.get(&key).map(Vec::as_slice) == Some(approvals);
    if !stored_same {
        user.pull_request_approvals.insert(key, approvals.to_vec());
    }
    let listing_changed = user
        .listing_cache
        .get_mut(repository_id)
        .and_then(|cache| cache.pull_requests.as_mut())
        .and_then(|listing| listing.items.iter_mut().find(|item| item.number == number))
        .is_some_and(|item| {
            if item.approvals_known && item.approvals == approvals {
                false
            } else {
                item.approvals = approvals.to_vec();
                item.approvals_known = true;
                true
            }
        });
    !stored_same || listing_changed
}

/// List cached/open pull requests for one repository.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories, providers or storage.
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
    if let Some(mut cached) = {
        let data = state.lock_data();
        data.user(username)
            .and_then(|user| user.listing_cache.get(repository_id))
            .and_then(|cache| cache.pull_requests.as_ref())
            .filter(|cache| {
                cache.revision == PULL_REQUEST_LISTING_REVISION
                    && now.saturating_sub(cache.fetched_at) < LISTING_CACHE_TTL_SECS
            })
            .map(|cache| cache.items.clone())
    } {
        let data = state.lock_data();
        if let Some(user) = data.user(username) {
            apply_user_pull_request_state(user, repository_id, &mut cached);
        }
        return Ok((view, cached));
    }
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let mut pull_requests = provider
        .list_pull_requests(&source, &repository, actor)
        .map_err(|error| (502, error.to_string()))?;
    limit_pull_requests(&mut pull_requests);
    {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        apply_user_pull_request_state(user, repository_id, &mut pull_requests);
        for item in &pull_requests {
            if item.assignees_known {
                user.pull_request_assignees
                    .insert(pull_request_key(repository_id, item.number), item.assignees.clone());
            }
            if item.approvals_known {
                user.pull_request_approvals
                    .insert(pull_request_key(repository_id, item.number), item.approvals.clone());
            }
        }
        user.listing_cache
            .entry(repository_id.to_owned())
            .or_default()
            .pull_requests = Some(CachedPullRequests {
            fetched_at: now,
            items: pull_requests.clone(),
            revision: PULL_REQUEST_LISTING_REVISION,
        });
        data.save().map_err(|error| (500, error))?;
    }
    Ok((view, pull_requests))
}

fn pull_request_review_key(repository_id: &str, number: u64, path: &str) -> String {
    format!("{repository_id}:{number}:{path}")
}

/// Keep the newest pull requests across all target branches before grouping
/// them for display. Truncating after branch grouping would drop whole
/// branches whose names sort last (for example `master` after `QA_*`).
pub(crate) fn limit_pull_requests(pull_requests: &mut Vec<PullRequestItem>) {
    pull_requests.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.number.cmp(&left.number))
    });
    pull_requests.truncate(LISTING_LIMIT);
    sort_pull_requests(pull_requests);
}

/// Fetch one pull request with changed files and the user's persisted per-file
/// review state.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories or provider failures.
fn cached_repository_labels(state: &AppState, username: &str, repository_id: &str) -> Option<Vec<LabelItem>> {
    let data = state.lock_data();
    data.user(username)
        .and_then(|user| user.repository_labels.get(repository_id))
        .map(|cache| cache.labels.clone())
}

#[allow(clippy::too_many_arguments)]
fn refresh_repository_labels(
    state: &AppState,
    username: &str,
    repository_id: &str,
    provider: &dyn Provider,
    source: &Source,
    repository: &Repository,
    actor: &AuditActor,
) -> Result<Vec<LabelItem>, (u16, String)> {
    let labels = provider
        .fetch_repository_labels(source, repository, actor)
        .map_err(|error| (502, error.to_string()))?;
    {
        let mut data = state.lock_data();
        data.user_mut(username).repository_labels.insert(
            repository_id.to_owned(),
            CachedRepositoryLabels {
                fetched_at: now_unix(),
                labels: labels.clone(),
            },
        );
        if let Err(error) = data.save() {
            log::warn!("source-stove: failed to persist repository labels cache: {error}");
        }
    }
    Ok(labels)
}

#[allow(clippy::too_many_arguments)]
fn ensure_repository_labels(
    state: &AppState,
    username: &str,
    repository_id: &str,
    provider: &dyn Provider,
    source: &Source,
    repository: &Repository,
    pull_request_labels: &[LabelItem],
    actor: &AuditActor,
) -> Vec<LabelItem> {
    let cached = cached_repository_labels(state, username, repository_id);
    let needs_refresh = cached.as_ref().is_none_or(|labels| {
        pull_request_labels
            .iter()
            .any(|label| !labels.iter().any(|cached_label| cached_label.name == label.name))
    });
    let base = if needs_refresh {
        match refresh_repository_labels(state, username, repository_id, provider, source, repository, actor) {
            Ok(labels) => labels,
            Err((_, message)) => {
                log::warn!("source-stove: repository labels refresh failed: {message}");
                cached.unwrap_or_default()
            }
        }
    } else {
        cached.unwrap_or_default()
    };
    let mut available = base;
    for label in pull_request_labels {
        if !available.iter().any(|option| option.name == label.name) {
            available.push(label.clone());
        }
    }
    available
}

fn cached_repository_milestones(state: &AppState, username: &str, repository_id: &str) -> Option<Vec<MilestoneItem>> {
    let data = state.lock_data();
    data.user(username)
        .and_then(|user| user.repository_milestones.get(repository_id))
        .map(|cache| cache.milestones.clone())
}

#[allow(clippy::too_many_arguments)]
fn refresh_repository_milestones(
    state: &AppState,
    username: &str,
    repository_id: &str,
    provider: &dyn Provider,
    source: &Source,
    repository: &Repository,
    actor: &AuditActor,
) -> Result<Vec<MilestoneItem>, (u16, String)> {
    let milestones = provider
        .fetch_repository_milestones(source, repository, actor)
        .map_err(|error| (502, error.to_string()))?;
    {
        let mut data = state.lock_data();
        data.user_mut(username).repository_milestones.insert(
            repository_id.to_owned(),
            CachedRepositoryMilestones {
                fetched_at: now_unix(),
                milestones: milestones.clone(),
            },
        );
        if let Err(error) = data.save() {
            log::warn!("source-stove: failed to persist repository milestones cache: {error}");
        }
    }
    Ok(milestones)
}

#[allow(clippy::too_many_arguments)]
fn ensure_repository_milestones(
    state: &AppState,
    username: &str,
    repository_id: &str,
    provider: &dyn Provider,
    source: &Source,
    repository: &Repository,
    current_milestone: Option<&MilestoneItem>,
    actor: &AuditActor,
) -> Vec<MilestoneItem> {
    let cached = cached_repository_milestones(state, username, repository_id);
    let needs_refresh = cached.as_ref().is_none_or(|milestones| {
        current_milestone.is_some_and(|milestone| {
            !milestones
                .iter()
                .any(|cached_milestone| cached_milestone.id == milestone.id)
        })
    });
    let mut refreshed = false;
    let base = if needs_refresh {
        match refresh_repository_milestones(state, username, repository_id, provider, source, repository, actor) {
            Ok(milestones) => {
                refreshed = true;
                milestones
            }
            Err((_, message)) => {
                log::warn!("source-stove: repository milestones refresh failed: {message}");
                cached.unwrap_or_default()
            }
        }
    } else {
        cached.unwrap_or_default()
    };
    let mut available = base;
    let appended_current = if let Some(milestone) = current_milestone
        && !available.iter().any(|option| option.id == milestone.id)
    {
        available.push(milestone.clone());
        true
    } else {
        false
    };
    if refreshed && appended_current {
        let mut data = state.lock_data();
        if let Some(cache) = data.user_mut(username).repository_milestones.get_mut(repository_id) {
            cache.milestones.clone_from(&available);
            if let Err(error) = data.save() {
                log::warn!("source-stove: failed to persist merged milestone cache: {error}");
            }
        }
    }
    available
}

/// Fetch one pull/merge request with files, comments, threads and labels.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories, providers or storage.
#[allow(clippy::too_many_lines)]
pub(crate) fn get_pull_request_detail(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    actor: &AuditActor,
) -> Result<PullRequestDetailView, (u16, String)> {
    if number == 0 {
        return Err((400, "pull request number must be positive".to_owned()));
    }
    let (repository, source, repository_view) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let mut detail = provider
        .fetch_pull_request_detail(&source, &repository, number, actor)
        .map_err(|error| (502, error.to_string()))?;
    for comment in &mut detail.comments {
        comment.body_html = render_comment_html(&comment.body, None);
    }
    for thread in &mut detail.threads {
        if let Some(hunk) = thread.diff_hunk.as_deref() {
            thread.diff_hunk_html = render_diff_hunk_html(hunk, Some(&thread.path));
        }
        for comment in &mut thread.comments {
            comment.body_html = render_comment_html(&comment.body, Some(&thread.path));
        }
    }
    let description = detail.description.trim().to_owned();
    detail.description_html = if description.is_empty() {
        String::new()
    } else {
        render_comment_html(&description, None)
    };
    let available_labels = ensure_repository_labels(
        state,
        username,
        repository_id,
        provider,
        &source,
        &repository,
        &detail.labels,
        actor,
    );
    let available_milestones = ensure_repository_milestones(
        state,
        username,
        repository_id,
        provider,
        &source,
        &repository,
        detail.milestone.as_ref(),
        actor,
    );
    let detail_assignees = detail.assignees.clone();
    let snapshot = PullRequestReviewSnapshot {
        head_sha: detail.head_sha.clone(),
        files: detail
            .files
            .iter()
            .map(|file| (file.path.clone(), file.content_hash.clone()))
            .collect(),
    };
    let review_key = pull_request_key(repository_id, number);
    let mut data = state.lock_data();
    let cache_changed;
    let mut files = Vec::with_capacity(detail.files.len());
    let mut reviewed_count = 0_usize;
    {
        let user = data.user_mut(username);
        let mut changed = cache_assignees_in_user(user, repository_id, number, &detail_assignees);
        let viewed_changed = user.viewed_pull_requests.insert(review_key.clone());
        let snapshot_changed = user.pull_request_review_snapshots.get(&review_key) != Some(&snapshot);
        if snapshot_changed {
            user.pull_request_review_snapshots.insert(review_key, snapshot);
        }
        changed |= viewed_changed || snapshot_changed;
        cache_changed = changed;
        for file in detail.files {
            let stored = user
                .pull_request_reviews
                .get(&pull_request_review_key(repository_id, number, &file.path));
            let changed_since_review = stored.is_some_and(|review| review.hash != file.content_hash);
            let reviewed = stored.is_some_and(|review| review.hash == file.content_hash);
            if reviewed {
                reviewed_count += 1;
            }
            files.push(PullRequestFileView {
                path: file.path,
                old_path: file.old_path,
                status: file.status,
                additions: file.additions,
                deletions: file.deletions,
                diff: file.diff,
                content_hash: file.content_hash,
                binary: file.binary,
                reviewed,
                changed_since_review,
            });
        }
    }
    if cache_changed {
        data.save().map_err(|error| (500, error))?;
    }
    let total_count = files.len();
    Ok(PullRequestDetailView {
        repository: repository_view,
        number,
        title: detail.title,
        description: detail.description,
        description_html: detail.description_html,
        state: detail.state,
        draft: detail.draft,
        author: detail.author,
        source_branch: detail.source_branch,
        target_branch: detail.target_branch,
        created_at: detail.created_at,
        updated_at: detail.updated_at,
        web_url: detail.web_url,
        base_sha: detail.base_sha,
        head_sha: detail.head_sha,
        files,
        comments: detail.comments,
        threads: detail.threads,
        labels: detail.labels,
        available_labels,
        milestone: detail.milestone,
        available_milestones,
        assignees: detail_assignees,
        viewer: detail.viewer,
        reviewed_count,
        total_count,
    })
}

/// Resolve and cache assignees for one pull/merge request on demand.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories or provider failures.
pub(crate) fn fetch_pull_request_assignees(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    actor: &AuditActor,
) -> Result<PullRequestAssigneesResponse, (u16, String)> {
    if number == 0 {
        return Err((400, "pull request number must be positive".to_owned()));
    }
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let assignees = provider
        .fetch_pull_request_assignees(&source, &repository, number, actor)
        .map_err(|error| (502, error.to_string()))?;
    {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        if cache_assignees_in_user(user, repository_id, number, &assignees) {
            data.save().map_err(|error| (500, error))?;
        }
    }
    Ok(PullRequestAssigneesResponse { assignees })
}

/// Resolve and cache approvers for one pull/merge request on demand.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories or provider failures.
pub(crate) fn fetch_pull_request_approvals(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    actor: &AuditActor,
) -> Result<PullRequestApprovalsResponse, (u16, String)> {
    if number == 0 {
        return Err((400, "pull request number must be positive".to_owned()));
    }
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let approvals = provider
        .fetch_pull_request_approvals(&source, &repository, number, actor)
        .map_err(|error| (502, error.to_string()))?;
    {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        if cache_approvals_in_user(user, repository_id, number, &approvals) {
            data.save().map_err(|error| (500, error))?;
        }
    }
    Ok(PullRequestApprovalsResponse { approvals })
}

#[derive(Clone, Copy)]
enum LabelTarget {
    PullRequest,
    Issue,
}

impl LabelTarget {
    const fn noun(self) -> &'static str {
        match self {
            Self::PullRequest => "pull request",
            Self::Issue => "issue",
        }
    }
}

fn normalize_label_request(requested: &[String]) -> Result<Vec<String>, (u16, String)> {
    let mut labels = Vec::new();
    for raw in requested {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        if name.chars().count() > 200 {
            return Err((400, "label name is too long".to_owned()));
        }
        if !labels.iter().any(|existing: &String| existing == name) {
            labels.push(name.to_owned());
        }
    }
    if labels.len() > 100 {
        return Err((400, "too many labels".to_owned()));
    }
    Ok(labels)
}

#[allow(clippy::too_many_arguments)]
fn resolve_updated_labels(
    state: &AppState,
    username: &str,
    repository_id: &str,
    provider: &dyn Provider,
    source: &Source,
    repository: &Repository,
    labels: &[String],
    cached: Option<&[LabelItem]>,
    updated: Vec<LabelItem>,
    actor: &AuditActor,
) -> Vec<LabelItem> {
    let mut resolved = if updated.is_empty() {
        labels
            .iter()
            .map(|name| {
                cached
                    .and_then(|labels| labels.iter().find(|label| label.name == *name))
                    .cloned()
                    .unwrap_or_else(|| LabelItem {
                        name: name.clone(),
                        color: None,
                        description: None,
                    })
            })
            .collect::<Vec<_>>()
    } else {
        updated
            .into_iter()
            .map(|label| {
                cached
                    .and_then(|labels| labels.iter().find(|cached_label| cached_label.name == label.name))
                    .cloned()
                    .unwrap_or(label)
            })
            .collect::<Vec<_>>()
    };
    let cache_missing = cached.is_none_or(|cached_labels| {
        resolved
            .iter()
            .any(|label| !cached_labels.iter().any(|cached_label| cached_label.name == label.name))
    });
    if cache_missing {
        match refresh_repository_labels(state, username, repository_id, provider, source, repository, actor) {
            Ok(fresh) => {
                resolved = resolved
                    .into_iter()
                    .map(|label| {
                        fresh
                            .iter()
                            .find(|fresh_label| fresh_label.name == label.name)
                            .cloned()
                            .unwrap_or(label)
                    })
                    .collect();
            }
            Err((_, message)) => {
                log::warn!("source-stove: repository labels refresh after update failed: {message}");
            }
        }
    }
    resolved
}

fn update_cached_listing_labels(
    state: &AppState,
    username: &str,
    repository_id: &str,
    target: LabelTarget,
    number: u64,
    labels: &[LabelItem],
) -> Result<(), (u16, String)> {
    let mut data = state.lock_data();
    let changed = {
        let user = data.user_mut(username);
        let Some(cache) = user.listing_cache.get_mut(repository_id) else {
            return Ok(());
        };
        match target {
            LabelTarget::PullRequest => {
                if let Some(item) = cache
                    .pull_requests
                    .as_mut()
                    .and_then(|listing| listing.items.iter_mut().find(|item| item.number == number))
                {
                    if item.labels == labels {
                        false
                    } else {
                        item.labels = labels.to_vec();
                        true
                    }
                } else {
                    false
                }
            }
            LabelTarget::Issue => {
                if let Some(item) = cache
                    .issues
                    .as_mut()
                    .and_then(|listing| listing.items.iter_mut().find(|item| item.number == number))
                {
                    if item.labels == labels {
                        false
                    } else {
                        item.labels = labels.to_vec();
                        true
                    }
                } else {
                    false
                }
            }
        }
    };
    if changed {
        data.save().map_err(|error| (500, error))?;
    }
    Ok(())
}

fn update_cached_listing_milestone(
    state: &AppState,
    username: &str,
    repository_id: &str,
    target: LabelTarget,
    number: u64,
    milestone: Option<&MilestoneItem>,
) -> Result<(), (u16, String)> {
    let mut data = state.lock_data();
    let changed = {
        let user = data.user_mut(username);
        let Some(cache) = user.listing_cache.get_mut(repository_id) else {
            return Ok(());
        };
        match target {
            LabelTarget::PullRequest => {
                if let Some(item) = cache
                    .pull_requests
                    .as_mut()
                    .and_then(|listing| listing.items.iter_mut().find(|item| item.number == number))
                {
                    if item.milestone.as_ref() == milestone {
                        false
                    } else {
                        item.milestone = milestone.cloned();
                        true
                    }
                } else {
                    false
                }
            }
            LabelTarget::Issue => {
                if let Some(item) = cache
                    .issues
                    .as_mut()
                    .and_then(|listing| listing.items.iter_mut().find(|item| item.number == number))
                {
                    if item.milestone.as_ref() == milestone {
                        false
                    } else {
                        item.milestone = milestone.cloned();
                        true
                    }
                } else {
                    false
                }
            }
        }
    };
    if changed {
        data.save().map_err(|error| (500, error))?;
    }
    Ok(())
}

/// Return repository milestone definitions, using the persisted cache when present.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories or provider failures.
pub(crate) fn get_repository_milestones(
    state: &AppState,
    username: &str,
    repository_id: &str,
    actor: &AuditActor,
) -> Result<MilestonesResponse, (u16, String)> {
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let milestones = match cached_repository_milestones(state, username, repository_id) {
        Some(milestones) => milestones,
        None => refresh_repository_milestones(state, username, repository_id, provider, &source, &repository, actor)?,
    };
    Ok(MilestonesResponse { milestones })
}

#[allow(clippy::too_many_arguments)]
fn replace_milestone(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    requested: Option<u64>,
    actor: &AuditActor,
    target: LabelTarget,
) -> Result<MilestoneResponse, (u16, String)> {
    if number == 0 {
        return Err((400, format!("{} number must be positive", target.noun())));
    }
    if requested == Some(0) {
        return Err((400, "milestone id must be positive".to_owned()));
    }
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let resolved = if let Some(milestone_id) = requested {
        let mut options = cached_repository_milestones(state, username, repository_id).unwrap_or_default();
        if !options.iter().any(|milestone| milestone.id == milestone_id) {
            options =
                refresh_repository_milestones(state, username, repository_id, provider, &source, &repository, actor)?;
        }
        Some(
            options
                .into_iter()
                .find(|milestone| milestone.id == milestone_id)
                .ok_or_else(|| (400, "milestone not found in repository".to_owned()))?,
        )
    } else {
        None
    };
    match target {
        LabelTarget::PullRequest => {
            provider.update_pull_request_milestone(&source, &repository, number, requested, actor)
        }
        LabelTarget::Issue => provider.update_issue_milestone(&source, &repository, number, requested, actor),
    }
    .map_err(|error| (502, error.to_string()))?;
    update_cached_listing_milestone(state, username, repository_id, target, number, resolved.as_ref())?;
    Ok(MilestoneResponse { milestone: resolved })
}

/// Assign or clear the milestone of one pull/merge request.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing repositories or
/// provider failures.
pub(crate) fn set_pull_request_milestone(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    milestone_id: Option<u64>,
    actor: &AuditActor,
) -> Result<MilestoneResponse, (u16, String)> {
    replace_milestone(
        state,
        username,
        repository_id,
        number,
        milestone_id,
        actor,
        LabelTarget::PullRequest,
    )
}

/// Assign or clear the milestone of one issue.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing repositories or
/// provider failures.
pub(crate) fn set_issue_milestone(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    milestone_id: Option<u64>,
    actor: &AuditActor,
) -> Result<MilestoneResponse, (u16, String)> {
    replace_milestone(
        state,
        username,
        repository_id,
        number,
        milestone_id,
        actor,
        LabelTarget::Issue,
    )
}

/// List recent CI workflow runs/pipelines for one repository.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input or provider failures.
pub(crate) fn list_action_runs(
    state: &AppState,
    username: &str,
    repository_id: &str,
    offset: usize,
    limit: usize,
    actor: &AuditActor,
) -> Result<crate::providers::ActionRunsPage, (u16, String)> {
    let limit = limit.clamp(1, 100);
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    provider
        .fetch_action_runs(&source, &repository, actor, offset, limit)
        .map_err(|error| (502, error.to_string()))
}

fn action_status_is_unfinished(status: &str) -> bool {
    !matches!(status, "success" | "failure" | "cancelled" | "skipped")
}

/// Start a background watcher for unfinished workflow runs on one repository.
pub(crate) fn ensure_action_watcher(state: &Arc<AppState>, username: &str, repository_id: &str) {
    let key = format!("{username}\0{repository_id}");
    {
        let mut watchers = state
            .action_watchers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !watchers.insert(key.clone()) {
            return;
        }
    }
    let state_for_thread = Arc::clone(state);
    let key_for_thread = key.clone();
    let username_for_thread = username.to_owned();
    let repository_for_thread = repository_id.to_owned();
    if let Err(error) = std::thread::Builder::new()
        .name("source-stove-actions-watch".to_owned())
        .spawn(move || {
            watch_action_runs(&state_for_thread, &username_for_thread, &repository_for_thread);
            let mut watchers = state_for_thread
                .action_watchers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            watchers.remove(&key_for_thread);
        })
    {
        log::error!("source-stove: could not start action watcher: {error}");
        let mut watchers = state
            .action_watchers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        watchers.remove(&key);
    }
}

fn watch_action_runs(state: &AppState, username: &str, repository_id: &str) {
    let actor = AuditActor::user(username);
    let mut watched: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut failures = 0_u32;
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let Ok((repository, source, _)) = repository_listing_context(state, username, repository_id) else {
            break;
        };
        let Some(provider) = state.providers.get(&source.provider) else {
            break;
        };
        let page = match provider.fetch_action_runs(&source, &repository, &actor, 0, 100) {
            Ok(page) => {
                failures = 0;
                page
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                log::warn!("source-stove: action watcher fetch failed: {error}");
                if failures >= 5 {
                    break;
                }
                continue;
            }
        };
        let unfinished: std::collections::BTreeSet<String> = page
            .runs
            .iter()
            .filter(|run| action_status_is_unfinished(&run.status))
            .map(|run| run.id.clone())
            .collect();
        if watched.is_empty() {
            watched.clone_from(&unfinished);
        } else {
            watched.retain(|id| page.runs.iter().any(|run| &run.id == id));
        }
        if watched.is_empty() {
            break;
        }
        let mut runs = Vec::new();
        let mut jobs = std::collections::BTreeMap::new();
        for run in page.runs.iter().filter(|run| watched.contains(&run.id)) {
            runs.push(run.clone());
            if let Ok(run_jobs) = provider.fetch_action_jobs(&source, &repository, &run.id, &actor) {
                jobs.insert(run.id.clone(), run_jobs);
            }
        }
        state.realtime.publish(
            username,
            &RealtimeMessage::ActionsUpdate {
                at: now_unix(),
                repository_id: repository_id.to_owned(),
                runs: runs.clone(),
                jobs,
            },
        );
        watched = runs
            .iter()
            .filter(|run| action_status_is_unfinished(&run.status))
            .map(|run| run.id.clone())
            .collect();
        if watched.is_empty() {
            break;
        }
    }
}

fn valid_action_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

/// Re-run failed jobs of one CI workflow run/pipeline.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input or provider failures.
pub(crate) fn retry_action_run(
    state: &AppState,
    username: &str,
    repository_id: &str,
    run_id: &str,
    actor: &AuditActor,
) -> Result<(), (u16, String)> {
    if !valid_action_id(run_id) {
        return Err((400, "invalid action run id".to_owned()));
    }
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    provider
        .retry_action_run(&source, &repository, run_id, actor)
        .map_err(|error| (502, error.to_string()))
}

/// Re-run one failed job of a CI workflow run/pipeline.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input or provider failures.
pub(crate) fn retry_action_job(
    state: &AppState,
    username: &str,
    repository_id: &str,
    run_id: &str,
    job_id: &str,
    actor: &AuditActor,
) -> Result<(), (u16, String)> {
    if !valid_action_id(run_id) || !valid_action_id(job_id) {
        return Err((400, "invalid action run or job id".to_owned()));
    }
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    provider
        .retry_action_job(&source, &repository, run_id, job_id, actor)
        .map_err(|error| (502, error.to_string()))
}

/// List jobs/steps of one CI workflow run/pipeline.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input or provider failures.
pub(crate) fn list_action_jobs(
    state: &AppState,
    username: &str,
    repository_id: &str,
    run_id: &str,
    actor: &AuditActor,
) -> Result<Vec<crate::providers::ActionJob>, (u16, String)> {
    if run_id.is_empty()
        || run_id.len() > 80
        || !run_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err((400, "invalid action run id".to_owned()));
    }
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    provider
        .fetch_action_jobs(&source, &repository, run_id, actor)
        .map_err(|error| (502, error.to_string()))
}

/// Return repository label definitions, using the persisted cache when present.
///
/// # Errors
///
/// Returns `(status, message)` for missing repositories or provider failures.
pub(crate) fn get_repository_labels(
    state: &AppState,
    username: &str,
    repository_id: &str,
    actor: &AuditActor,
) -> Result<LabelsResponse, (u16, String)> {
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let labels = match cached_repository_labels(state, username, repository_id) {
        Some(labels) => labels,
        None => refresh_repository_labels(state, username, repository_id, provider, &source, &repository, actor)?,
    };
    Ok(LabelsResponse { labels })
}

#[allow(clippy::too_many_arguments)]
fn replace_labels(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    requested: &[String],
    actor: &AuditActor,
    target: LabelTarget,
) -> Result<LabelsResponse, (u16, String)> {
    if number == 0 {
        return Err((400, format!("{} number must be positive", target.noun())));
    }
    let labels = normalize_label_request(requested)?;
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let cached = cached_repository_labels(state, username, repository_id);
    let updated = match target {
        LabelTarget::PullRequest => provider.update_pull_request_labels(&source, &repository, number, &labels, actor),
        LabelTarget::Issue => provider.update_issue_labels(&source, &repository, number, &labels, actor),
    }
    .map_err(|error| (502, error.to_string()))?;
    let resolved = resolve_updated_labels(
        state,
        username,
        repository_id,
        provider,
        &source,
        &repository,
        &labels,
        cached.as_deref(),
        updated,
        actor,
    );
    update_cached_listing_labels(state, username, repository_id, target, number, &resolved)?;
    Ok(LabelsResponse { labels: resolved })
}

/// Replace the labels attached to one pull/merge request.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing repositories or
/// provider failures.
pub(crate) fn set_pull_request_labels(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    requested: &[String],
    actor: &AuditActor,
) -> Result<LabelsResponse, (u16, String)> {
    replace_labels(
        state,
        username,
        repository_id,
        number,
        requested,
        actor,
        LabelTarget::PullRequest,
    )
}

/// Replace the labels attached to one issue.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing repositories or
/// provider failures.
pub(crate) fn set_issue_labels(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    requested: &[String],
    actor: &AuditActor,
) -> Result<LabelsResponse, (u16, String)> {
    replace_labels(
        state,
        username,
        repository_id,
        number,
        requested,
        actor,
        LabelTarget::Issue,
    )
}

fn normalize_title_request(requested: &str) -> Result<String, (u16, String)> {
    let title = requested.trim();
    if title.is_empty() {
        return Err((400, "title cannot be empty".to_owned()));
    }
    if title.chars().count() > 500 {
        return Err((400, "title is too long".to_owned()));
    }
    Ok(title.to_owned())
}

fn update_cached_listing_title(
    state: &AppState,
    username: &str,
    repository_id: &str,
    target: LabelTarget,
    number: u64,
    title: &str,
) -> Result<(), (u16, String)> {
    let mut data = state.lock_data();
    let changed = {
        let user = data.user_mut(username);
        let Some(cache) = user.listing_cache.get_mut(repository_id) else {
            return Ok(());
        };
        match target {
            LabelTarget::PullRequest => {
                if let Some(item) = cache
                    .pull_requests
                    .as_mut()
                    .and_then(|listing| listing.items.iter_mut().find(|item| item.number == number))
                {
                    if item.title == title {
                        false
                    } else {
                        title.clone_into(&mut item.title);
                        true
                    }
                } else {
                    false
                }
            }
            LabelTarget::Issue => {
                if let Some(item) = cache
                    .issues
                    .as_mut()
                    .and_then(|listing| listing.items.iter_mut().find(|item| item.number == number))
                {
                    if item.title == title {
                        false
                    } else {
                        title.clone_into(&mut item.title);
                        true
                    }
                } else {
                    false
                }
            }
        }
    };
    if changed {
        data.save().map_err(|error| (500, error))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn replace_title(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    requested: &str,
    actor: &AuditActor,
    target: LabelTarget,
) -> Result<TitleResponse, (u16, String)> {
    if number == 0 {
        return Err((400, format!("{} number must be positive", target.noun())));
    }
    let title = normalize_title_request(requested)?;
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    let updated = match target {
        LabelTarget::PullRequest => provider.update_pull_request_title(&source, &repository, number, &title, actor),
        LabelTarget::Issue => provider.update_issue_title(&source, &repository, number, &title, actor),
    }
    .map_err(|error| (502, error.to_string()))?;
    let title = if updated.trim().is_empty() {
        title
    } else {
        updated.trim().to_owned()
    };
    update_cached_listing_title(state, username, repository_id, target, number, &title)?;
    Ok(TitleResponse { title })
}

/// Replace the title of one pull/merge request.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing repositories or
/// provider failures.
pub(crate) fn set_pull_request_title(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    requested: &str,
    actor: &AuditActor,
) -> Result<TitleResponse, (u16, String)> {
    replace_title(
        state,
        username,
        repository_id,
        number,
        requested,
        actor,
        LabelTarget::PullRequest,
    )
}

/// Replace the title of one issue.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing repositories or
/// provider failures.
pub(crate) fn set_issue_title(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    requested: &str,
    actor: &AuditActor,
) -> Result<TitleResponse, (u16, String)> {
    replace_title(
        state,
        username,
        repository_id,
        number,
        requested,
        actor,
        LabelTarget::Issue,
    )
}

/// Fetch raw bytes for one image file at a commit or ref in a repository.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing repositories or
/// provider failures.
pub(crate) fn get_pull_request_image(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    path: &str,
    git_ref: &str,
    actor: &AuditActor,
) -> Result<(String, Vec<u8>), (u16, String)> {
    let content_type =
        image_content_type_for_path(path).ok_or_else(|| (400, "only image files can be previewed".to_owned()))?;
    let bytes = fetch_pull_request_file_bytes(state, username, repository_id, number, path, git_ref, actor)?;
    Ok((content_type.to_owned(), bytes))
}

fn fetch_pull_request_file_bytes(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    path: &str,
    git_ref: &str,
    actor: &AuditActor,
) -> Result<Vec<u8>, (u16, String)> {
    if number == 0 {
        return Err((400, "pull request number must be positive".to_owned()));
    }
    if !valid_repository_file_path(path) {
        return Err((400, "invalid repository file path".to_owned()));
    }
    if !valid_git_ref(git_ref) {
        return Err((400, "invalid git ref".to_owned()));
    }
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    provider
        .fetch_file_bytes(&source, &repository, path, git_ref, actor)
        .map_err(|error| (502, error.to_string()))
}

fn decode_text_file(bytes: &[u8]) -> Result<String, (u16, String)> {
    if bytes.contains(&0) {
        return Err((415, "file is not UTF-8 text".to_owned()));
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| (415, "file is not UTF-8 text".to_owned()))
}

fn count_lines(content: &str) -> u32 {
    u32::try_from(content.lines().count()).map_or(u32::MAX, |count| count)
}

fn truncate_chars_to(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_owned(), false);
    }
    (text.chars().take(max_chars).collect(), true)
}

fn is_markdown_path(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
    })
}

const MAX_FILE_TEXT_CHARS: usize = 500_000;
const DEFAULT_CONTEXT_LINES: u32 = 50;
const MAX_CONTEXT_LINES: u32 = 500;
const MAX_RENDER_RANGES: usize = 120;

/// Return the full UTF-8 text of one pull request file at a git ref.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, provider failures, or non-text files.
pub(crate) fn get_pull_request_file_text(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    path: &str,
    git_ref: &str,
    actor: &AuditActor,
) -> Result<PullRequestFileTextResponse, (u16, String)> {
    let bytes = fetch_pull_request_file_bytes(state, username, repository_id, number, path, git_ref, actor)?;
    let content = decode_text_file(&bytes)?;
    let line_count = count_lines(&content);
    let (content, truncated) = truncate_chars_to(&content, MAX_FILE_TEXT_CHARS);
    Ok(PullRequestFileTextResponse {
        path: path.to_owned(),
        git_ref: git_ref.to_owned(),
        content,
        line_count,
        truncated,
    })
}

/// Render Markdown for one pull request file view mode.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, provider failures, non-text files, or a
/// non-Markdown path.
pub(crate) fn render_pull_request_file(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    request: &RenderPullRequestFileRequest,
    actor: &AuditActor,
) -> Result<PullRequestFileRenderResponse, (u16, String)> {
    if !is_markdown_path(&request.path) {
        return Err((400, "rendered view is only available for Markdown files".to_owned()));
    }
    if request.mode != "context" && request.mode != "document" {
        return Err((400, "mode must be `context` or `document`".to_owned()));
    }
    let context_lines = request.context_lines.unwrap_or(DEFAULT_CONTEXT_LINES);
    if context_lines > MAX_CONTEXT_LINES {
        return Err((400, format!("context_lines must be at most {MAX_CONTEXT_LINES}")));
    }
    if request.ranges.len() > MAX_RENDER_RANGES {
        return Err((400, format!("at most {MAX_RENDER_RANGES} line ranges can be rendered")));
    }
    let has_rich_sides = request.old_path.is_some()
        || request.old_git_ref.is_some()
        || request.new_path.is_some()
        || request.new_git_ref.is_some();
    if request.mode == "context" && has_rich_sides {
        return render_pull_request_file_diff(state, username, repository_id, number, request, actor);
    }
    let bytes = fetch_pull_request_file_bytes(
        state,
        username,
        repository_id,
        number,
        &request.path,
        &request.git_ref,
        actor,
    )?;
    let content = decode_text_file(&bytes)?;
    let lines: Vec<&str> = content.lines().collect();
    let line_count = u32::try_from(lines.len()).map_or(u32::MAX, |count| count);
    if request.mode == "document" || request.ranges.is_empty() {
        let html = render_comment_html(&content, Some(&request.path));
        return Ok(PullRequestFileRenderResponse {
            path: request.path.clone(),
            git_ref: request.git_ref.clone(),
            mode: request.mode.clone(),
            html,
            line_count,
        });
    }
    let html = render_markdown_context(&lines, &request.path, &request.ranges, context_lines)?;
    Ok(PullRequestFileRenderResponse {
        path: request.path.clone(),
        git_ref: request.git_ref.clone(),
        mode: request.mode.clone(),
        html,
        line_count,
    })
}

fn render_pull_request_file_diff(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    request: &RenderPullRequestFileRequest,
    actor: &AuditActor,
) -> Result<PullRequestFileRenderResponse, (u16, String)> {
    let old_path = request.old_path.as_deref();
    let new_path = request.new_path.as_deref();
    for path in [old_path, new_path].into_iter().flatten() {
        if !is_markdown_path(path) {
            return Err((400, "rendered diff is only available for Markdown files".to_owned()));
        }
    }
    let old_content = match old_path {
        Some(path) => {
            let git_ref = request
                .old_git_ref
                .as_deref()
                .ok_or_else(|| (400, "old_git_ref is required when old_path is set".to_owned()))?;
            let bytes = fetch_pull_request_file_bytes(state, username, repository_id, number, path, git_ref, actor)?;
            decode_text_file(&bytes)?
        }
        None => String::new(),
    };
    let new_content = match new_path {
        Some(path) => {
            let git_ref = request
                .new_git_ref
                .as_deref()
                .ok_or_else(|| (400, "new_git_ref is required when new_path is set".to_owned()))?;
            let bytes = fetch_pull_request_file_bytes(state, username, repository_id, number, path, git_ref, actor)?;
            decode_text_file(&bytes)?
        }
        None => String::new(),
    };
    let path_hint = new_path.or(old_path).unwrap_or(&request.path);
    let html = tab_atelier_render::markdown_diff_to_html(&old_content, &new_content, Some(path_hint))
        .map_err(|error| (422, error.to_string()))?;
    let line_count = if new_path.is_some() {
        count_lines(&new_content)
    } else {
        count_lines(&old_content)
    };
    Ok(PullRequestFileRenderResponse {
        path: request.path.clone(),
        git_ref: request.git_ref.clone(),
        mode: request.mode.clone(),
        html,
        line_count,
    })
}

fn render_markdown_context(
    lines: &[&str],
    path: &str,
    ranges: &[PullRequestFileLineRange],
    context_lines: u32,
) -> Result<String, (u16, String)> {
    let line_count = lines.len();
    if line_count == 0 {
        return Ok("<p class=\"text-muted\">Empty document.</p>".to_owned());
    }
    let max_line = u32::try_from(line_count).map_or(u32::MAX, |count| count);
    let mut intervals: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if range.start == 0 || range.end < range.start {
            return Err((400, "line ranges must be positive and ordered".to_owned()));
        }
        if range.start > max_line {
            continue;
        }
        let start = range.start.saturating_sub(context_lines).max(1);
        let end = range.end.saturating_add(context_lines).min(max_line);
        let start = usize::try_from(start).map_or(0, |value| value.saturating_sub(1));
        let end = usize::try_from(end).map_or(line_count, |value| value.min(line_count));
        if start < end {
            intervals.push((start, end));
        }
    }
    if intervals.is_empty() {
        return Ok("<p class=\"text-muted\">No changed lines were available to render.</p>".to_owned());
    }
    intervals.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in intervals {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    let mut html = String::new();
    for (start, end) in merged {
        let snippet = lines[start..end].join("\n");
        let rendered = render_comment_html(&snippet, Some(path));
        let first_line = start + 1;
        let _ = write!(
            html,
            "<section class=\"pr-file-context-section\" data-line-start=\"{first_line}\" data-line-end=\"{end}\"><div class=\"pr-file-context-label\">Lines {first_line}-{end}</div>{rendered}</section>"
        );
    }
    Ok(html)
}

fn valid_repository_file_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn valid_git_ref(git_ref: &str) -> bool {
    !git_ref.is_empty()
        && git_ref.len() <= 256
        && !git_ref
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

/// Persist or clear the reviewed flag for one pull request file.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing repositories or
/// storage failures.
pub(crate) fn set_pull_request_file_review(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    path: &str,
    hash: &str,
    reviewed: bool,
) -> Result<PullRequestReviewResponse, (u16, String)> {
    if number == 0 {
        return Err((400, "pull request number must be positive".to_owned()));
    }
    if path.is_empty() || path.len() > 4096 || path.chars().any(char::is_control) {
        return Err((400, "invalid pull request file path".to_owned()));
    }
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err((400, "invalid file content hash".to_owned()));
    }
    let mut data = state.lock_data();
    let user = data.user_mut(username);
    if !user
        .repositories
        .iter()
        .any(|repository| repository.id == repository_id)
    {
        return Err((404, "repository not found".to_owned()));
    }
    let key = pull_request_review_key(repository_id, number, path);
    if reviewed {
        user.pull_request_reviews.insert(
            key,
            PullRequestFileReview {
                hash: hash.to_owned(),
                updated_at: now_unix(),
            },
        );
    } else {
        user.pull_request_reviews.remove(&key);
    }
    data.save().map_err(|error| (500, error))?;
    Ok(PullRequestReviewResponse {
        path: path.to_owned(),
        content_hash: hash.to_owned(),
        reviewed,
        changed_since_review: false,
    })
}

/// Submit an approve/comment/reject review action to the provider.
///
/// # Errors
///
/// Returns `(status, message)` for validation, missing repositories or provider failures.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_pull_request_review(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
    action: &str,
    body: &str,
    assign_self: bool,
    actor: &AuditActor,
) -> Result<PullRequestReviewActionResponse, (u16, String)> {
    if number == 0 {
        return Err((400, "pull request number must be positive".to_owned()));
    }
    let action = action.trim().to_ascii_lowercase();
    if !matches!(action.as_str(), "approve" | "comment" | "reject") {
        return Err((400, "review action must be approve, comment or reject".to_owned()));
    }
    let body = body.trim();
    if body.chars().count() > 16_384 {
        return Err((400, "review comment is too long".to_owned()));
    }
    if action != "approve" && body.is_empty() {
        return Err((400, "a comment is required for comment and reject actions".to_owned()));
    }
    let (repository, source, _) = repository_listing_context(state, username, repository_id)?;
    let provider = state
        .providers
        .get(&source.provider)
        .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
    provider
        .submit_pull_request_review(&source, &repository, number, &action, body, actor)
        .map_err(|error| (502, error.to_string()))?;
    if assign_self {
        provider
            .assign_pull_request_to_self(&source, &repository, number, actor)
            .map_err(|error| (502, error.to_string()))?;
    }
    Ok(PullRequestReviewActionResponse { action })
}

/// Read a user's interface settings.
#[must_use]
pub(crate) fn user_settings(state: &AppState, username: &str) -> UserSettingsView {
    state.lock_data().user(username).map_or_else(
        || UserSettingsView::new(&UserSettings::default()),
        |user| UserSettingsView::new(&user.settings),
    )
}

/// Validate and persist a user's timezone setting.
///
/// # Errors
///
/// Returns an error for an unknown timezone or when state cannot be saved.
pub(crate) fn update_user_settings(
    state: &AppState,
    username: &str,
    timezone: &str,
) -> Result<UserSettingsView, String> {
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
    Ok(data.user(username).map_or_else(
        || UserSettingsView::new(&UserSettings::default()),
        |user| UserSettingsView::new(&user.settings),
    ))
}

/// Read the clone folder persisted by a worker process.
///
/// # Errors
///
/// Returns a message when no worker is available to answer.
pub(crate) fn get_clone_root(state: &AppState) -> Result<WorkerSettingsResponse, String> {
    state
        .workers
        .get_clone_root()
        .map(|clone_root| WorkerSettingsResponse { clone_root })
}

/// Send the clone folder to a worker process to validate and persist.
///
/// # Errors
///
/// Returns a message when no worker answers or rejects the path.
pub(crate) fn set_clone_root(state: &AppState, path: &str) -> Result<WorkerSettingsResponse, String> {
    state
        .workers
        .set_clone_root(path)
        .map(|clone_root| WorkerSettingsResponse { clone_root })
}

/// Probe read/write access to the worker clone folder from an actual worker process.
#[must_use]
pub(crate) fn test_clone_root(state: &AppState, requested: &str) -> CloneRootTestResponse {
    let requested = requested.trim();
    let path = if requested.is_empty() {
        match state.workers.get_clone_root() {
            Ok(clone_root) => clone_root,
            Err(error) => {
                return CloneRootTestResponse {
                    ok: false,
                    path: String::new(),
                    worker_id: String::new(),
                    message: error,
                };
            }
        }
    } else {
        requested.to_owned()
    };
    let systemd_hint = format!(
        " For a custom path, create it and give it to source-stove, then run \
         `sudo systemctl edit source-stove-worker` and add to the systemd override \
         (/etc/systemd/system/source-stove-worker.service.d/override.conf): \
         [Service] BindPaths={path} ReadWritePaths={path}. \
         Then run `sudo systemctl daemon-reload` and `sudo systemctl restart source-stove-worker`."
    );
    match state.workers.probe_path(&path) {
        Ok(probe) => CloneRootTestResponse {
            ok: probe.ok,
            path: probe.path,
            worker_id: probe.worker_id,
            message: if probe.ok {
                probe.message
            } else {
                format!("{}{systemd_hint}", probe.message)
            },
        },
        Err(error) => CloneRootTestResponse {
            ok: false,
            path,
            worker_id: String::new(),
            message: format!("{error}.{systemd_hint}"),
        },
    }
}

/// Validated AI connector form input.
pub(crate) struct AiConnectorInput {
    pub name: String,
    pub kind: String,
    pub binary: String,
    pub relay_url: String,
    pub relay_token: String,
    pub system_prompt: String,
    pub allowed_tools: Vec<String>,
    pub timeout_secs: Option<u64>,
}

/// Validate and persist the user's AI connector.
///
/// # Errors
///
/// Returns an error for invalid connector fields or when state cannot be saved.
#[allow(clippy::too_many_lines)]
pub(crate) fn save_ai_connector(
    state: &AppState,
    username: &str,
    input: &AiConnectorInput,
) -> Result<UserSettingsView, String> {
    let name = if input.name.trim().is_empty() {
        "Catbus".to_owned()
    } else {
        input.name.trim().to_owned()
    };
    if name.chars().count() > 80 {
        return Err("AI connector name is too long".to_owned());
    }
    let kind = input.kind.trim();
    if kind != "catbus" {
        return Err("only the catbus AI connector kind is supported".to_owned());
    }
    let binary = input.binary.trim();
    if binary.is_empty() {
        return Err("catbus-agent binary is required".to_owned());
    }
    if binary.len() > 512 || binary.chars().any(char::is_control) {
        return Err("catbus-agent binary is invalid".to_owned());
    }
    let relay_url = input.relay_url.trim();
    if relay_url.is_empty() {
        return Err("relay URL is required".to_owned());
    }
    if relay_url.len() > 2048 {
        return Err("relay URL is too long".to_owned());
    }
    let parsed_url = url::Url::parse(relay_url).map_err(|_error| "relay URL is invalid".to_owned())?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err("relay URL must start with http:// or https://".to_owned());
    }
    if !parsed_url.username().is_empty() || parsed_url.password().is_some() {
        return Err("relay URL must not contain credentials".to_owned());
    }
    let system_prompt = input.system_prompt.trim().to_owned();
    if system_prompt.chars().count() > 16_384 {
        return Err("system prompt is too long".to_owned());
    }
    let allowed_tools = crate::data::normalize_allowed_tools(&input.allowed_tools)?;
    let timeout_secs = input.timeout_secs.unwrap_or(180);
    if !(10..=600).contains(&timeout_secs) {
        return Err("timeout must be between 10 and 600 seconds".to_owned());
    }
    let mut data = state.lock_data();
    let settings = &mut data.user_mut(username).settings;
    let existing = settings.ai_connector.as_ref();
    let connector_id = existing.map_or_else(|| uuid::Uuid::new_v4().to_string(), |connector| connector.id.clone());
    let existing_token = existing
        .map(|connector| connector.relay_token.clone())
        .filter(|token| !token.is_empty());
    let relay_token = if input.relay_token.trim().is_empty() {
        existing_token.ok_or_else(|| "relay token is required".to_owned())?
    } else {
        input.relay_token.trim().to_owned()
    };
    if relay_token.len() > 8192 || relay_token.chars().any(char::is_control) {
        return Err("relay token is invalid".to_owned());
    }
    settings.ai_connector = Some(AiConnector {
        id: connector_id,
        name,
        kind: "catbus".to_owned(),
        binary: binary.to_owned(),
        relay_url: relay_url.to_owned(),
        relay_token,
        system_prompt,
        allowed_tools,
        timeout_secs,
        updated_at: now_unix(),
    });
    let view = UserSettingsView::new(settings);
    data.save()?;
    Ok(view)
}

/// Remove the user's AI connector.
///
/// # Errors
///
/// Returns an error when state cannot be saved.
pub(crate) fn delete_ai_connector(state: &AppState, username: &str) -> Result<UserSettingsView, String> {
    let mut data = state.lock_data();
    let settings = &mut data.user_mut(username).settings;
    settings.ai_connector = None;
    let view = UserSettingsView::new(settings);
    data.save()?;
    Ok(view)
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
        let max_single = if descriptor.id == "internal-pr-review" && name == "diff" {
            2_000_000
        } else {
            262_144
        };
        if value.len() > max_single {
            return Err(format!("input `{}` is too large", definition.label));
        }
        total += value.len();
    }
    let max_total = if descriptor.id == "internal-pr-review" {
        4_000_000
    } else {
        1_048_576
    };
    if total > max_total {
        return Err("workflow inputs are too large".to_owned());
    }
    Ok(())
}

fn needs_workflow_file_scope(workflow_id: &str, inputs: &std::collections::BTreeMap<String, String>) -> bool {
    workflow_id == "update-gh-actions-pr"
        || (workflow_id == "open-pr"
            && inputs
                .get("diff")
                .is_some_and(|diff| diff.contains(".github/workflows/")))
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
        let ai_connector = user.settings.ai_connector.clone();
        let needs_workflow_files = needs_workflow_file_scope(workflow.descriptor.id, inputs);
        let mut checked_sources = std::collections::BTreeSet::new();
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
            if workflow.descriptor.writes_repository && checked_sources.insert(source.id.clone()) {
                let provider = state
                    .providers
                    .get(&source.provider)
                    .ok_or_else(|| format!("unknown provider `{}`", source.provider))?;
                provider.validate_write_scopes(source, needs_workflow_files)?;
            }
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
                ai_connector: ai_connector.clone(),
                worker_clone_root: String::new(),
                resume: None,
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
            progress: BTreeMap::new(),
        };
        user.workflow_runs.push(run.clone());
        if user.workflow_runs.len() > 50 {
            let excess = user.workflow_runs.len() - 50;
            user.workflow_runs.drain(0..excess);
        }
        let live_runs: std::collections::BTreeSet<String> =
            user.workflow_runs.iter().map(|run| run.id.clone()).collect();
        user.workflow_resumes.retain(|_, job| live_runs.contains(&job.run_id));
        data.save()?;
        (run, jobs)
    };
    for job in jobs {
        state.workers.submit(job);
    }
    Ok(run)
}

fn recompute_workflow_run(run: &mut WorkflowRun, now: u64) {
    if run.results.len() < run.total {
        run.status = WorkflowRunStatus::Running;
        run.finished_at = None;
        return;
    }
    if run
        .results
        .iter()
        .any(|result| result.status == WorkflowTargetStatus::Running)
    {
        run.status = WorkflowRunStatus::Running;
        run.finished_at = None;
        return;
    }
    if run
        .results
        .iter()
        .any(|result| result.status == WorkflowTargetStatus::Waiting)
    {
        run.status = WorkflowRunStatus::Waiting;
        run.finished_at = None;
        return;
    }
    let failed = run
        .results
        .iter()
        .filter(|result| {
            matches!(
                result.status,
                WorkflowTargetStatus::Failed | WorkflowTargetStatus::Refused
            )
        })
        .count();
    run.status = if run.results.is_empty() || failed == run.results.len() {
        WorkflowRunStatus::Failed
    } else if failed == 0 {
        WorkflowRunStatus::Success
    } else {
        WorkflowRunStatus::Partial
    };
    run.finished_at = Some(now);
}

/// Mark workflow runs that were in flight when the service stopped as failed.
///
/// Worker assignments live in memory, so a server restart drops queued and
/// running jobs. Leaving those runs `running` would strand their UI progress.
pub(crate) fn recover_interrupted_workflow_runs(state: &AppState) {
    let now = now_unix();
    let mut data = state.lock_data();
    let usernames = data.usernames();
    let mut changed = false;
    for username in usernames {
        let user = data.user_mut(&username);
        let repositories = user
            .repositories
            .iter()
            .map(|repository| {
                (
                    repository.id.clone(),
                    (repository.path.clone(), repository.provider.clone()),
                )
            })
            .collect::<BTreeMap<_, _>>();
        for run in &mut user.workflow_runs {
            if run.status != WorkflowRunStatus::Running {
                continue;
            }
            let message = "Interrupted by Source Stove restart; request the review again.";
            for repository_id in &run.repository_ids {
                if let Some(result) = run
                    .results
                    .iter_mut()
                    .find(|result| result.repository_id == *repository_id)
                {
                    if !matches!(
                        result.status,
                        WorkflowTargetStatus::Success
                            | WorkflowTargetStatus::Failed
                            | WorkflowTargetStatus::Refused
                            | WorkflowTargetStatus::Skipped
                    ) {
                        result.status = WorkflowTargetStatus::Failed;
                        message.clone_into(&mut result.summary);
                        result.finished_at = now;
                        result.outputs = serde_json::json!({});
                    }
                } else {
                    let (path, provider) = repositories.get(repository_id).cloned().unwrap_or_default();
                    run.results.push(WorkflowTargetResult {
                        repository_id: repository_id.clone(),
                        repository_path: path,
                        provider,
                        status: WorkflowTargetStatus::Failed,
                        summary: message.to_owned(),
                        stdout: String::new(),
                        stderr: String::new(),
                        outputs: serde_json::json!({}),
                        steps: Vec::new(),
                        runtime: None,
                        exit_code: None,
                        started_at: run.created_at,
                        finished_at: now,
                        approval: None,
                    });
                }
                let progress = run.progress.entry(repository_id.clone()).or_default();
                progress.percent = 100;
                "error".clone_into(&mut progress.step);
                progress.updated_at = now;
                message.clone_into(&mut progress.message);
                progress.lines.push(crate::data::WorkflowLogLine {
                    at: now,
                    kind: "error".to_owned(),
                    message: message.to_owned(),
                });
            }
            recompute_workflow_run(run, now);
            if !run.status.is_finished() {
                run.status = WorkflowRunStatus::Failed;
                run.finished_at = Some(now);
            }
            changed = true;
        }
    }
    if changed && let Err(error) = data.save() {
        log::warn!("source-stove: save recovered workflow runs: {error}");
    }
}

/// Apply a completed worker job to its workflow run and audit log.
#[allow(clippy::too_many_lines)]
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
    let now = now_unix();
    let mut data = state.lock_data();
    let user = data.user_mut(&job.username);
    let Some(run_index) = user.workflow_runs.iter().position(|run| run.id == job.run_id) else {
        return;
    };
    let mut paused = None;
    let mut remove_resume = None;
    {
        let run = &mut user.workflow_runs[run_index];
        if let Some(progress) = run.progress.get_mut(&job.repository.id) {
            progress.percent = 100;
            "finished".clone_into(&mut progress.step);
            progress.updated_at = now;
        } else {
            run.progress.insert(
                job.repository.id.clone(),
                WorkflowRunProgress {
                    message: result.summary.clone(),
                    step: "finished".to_owned(),
                    percent: 100,
                    updated_at: now,
                    lines: Vec::new(),
                },
            );
        }
        if result.status == WorkflowTargetStatus::Waiting {
            let (Some(pending), Some(resume)) = (result.approval.clone(), result.resume.clone()) else {
                log::error!("source-stove: waiting workflow result missing approval state");
                return;
            };
            let approval_id = uuid::Uuid::new_v4().to_string();
            let approval = WorkflowApproval {
                id: approval_id.clone(),
                step_id: pending.step_id,
                title: pending.title,
                description: pending.description,
                diff: pending.diff,
                review: pending.review,
                verdict: pending.verdict,
                note: pending.note,
                created_at: now,
                decision: None,
                decided_at: None,
                decided_by: None,
            };
            let target = WorkflowTargetResult {
                repository_id: job.repository.id.clone(),
                repository_path: job.repository.path.clone(),
                provider: job.repository.provider.clone(),
                status: WorkflowTargetStatus::Waiting,
                summary: result.summary,
                stdout: result.stdout,
                stderr: result.stderr,
                outputs: result.outputs,
                steps: result.steps,
                runtime: result.runtime,
                exit_code: result.exit_code,
                started_at: result.started_at,
                finished_at: result.finished_at,
                approval: Some(approval),
            };
            if let Some(index) = run
                .results
                .iter()
                .position(|existing| existing.repository_id == job.repository.id)
            {
                if let Some(old_approval) = run.results[index].approval.as_ref()
                    && old_approval.decision.is_none()
                {
                    remove_resume = Some(old_approval.id.clone());
                }
                run.results[index] = target;
            } else {
                run.results.push(target);
            }
            let mut paused_job = job.clone();
            paused_job.job_id = uuid::Uuid::new_v4().to_string();
            paused_job.attempt = 0;
            paused_job.resume = Some(resume);
            paused = Some((approval_id, paused_job));
        } else {
            let existing_approval = run
                .results
                .iter()
                .find(|existing| existing.repository_id == job.repository.id)
                .and_then(|existing| existing.approval.clone());
            if let Some(approval) = existing_approval.as_ref()
                && approval.decision.is_none()
            {
                remove_resume = Some(approval.id.clone());
            }
            let target = WorkflowTargetResult {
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
                approval: existing_approval,
            };
            if let Some(index) = run
                .results
                .iter()
                .position(|existing| existing.repository_id == job.repository.id)
            {
                run.results[index] = target;
            } else {
                run.results.push(target);
            }
        }
        recompute_workflow_run(run, now);
        if run.workflow_id == "internal-pr-review" {
            run.inputs.remove("diff");
            run.inputs.remove("description");
            run.inputs.remove("review_prompt");
        }
    }
    if let Some(id) = remove_resume {
        user.workflow_resumes.remove(&id);
    }
    if let Some((id, paused_job)) = paused {
        user.workflow_resumes.insert(id, paused_job);
    }
    if let Err(error) = data.save() {
        log::error!("source-stove: save workflow completion: {error}");
    }
}

/// Persist a live workflow progress update for its owning run.
pub(crate) fn handle_job_progress(state: &AppState, update: crate::workers::JobProgressUpdate) {
    let mut data = state.lock_data();
    let user = data.user_mut(&update.job.username);
    let Some(run) = user.workflow_runs.iter_mut().find(|run| run.id == update.job.run_id) else {
        return;
    };
    let at = now_unix();
    let entry = run.progress.entry(update.job.repository.id).or_default();
    if !update.progress.message.trim().is_empty() {
        entry.lines.push(crate::data::WorkflowLogLine {
            at,
            kind: update.progress.step.clone(),
            message: update.progress.message.clone(),
        });
        entry.message = update.progress.message;
    }
    entry.step = update.progress.step;
    entry.percent = update.progress.percent.min(100);
    entry.updated_at = at;
    if let Err(error) = data.save() {
        log::warn!("source-stove: save workflow progress: {error}");
    }
}

/// List all pending workflow approvals for a user, newest first.
#[must_use]
pub(crate) fn list_workflow_approvals(state: &AppState, username: &str) -> Vec<WorkflowApprovalView> {
    let data = state.lock_data();
    let Some(user) = data.user(username) else {
        return Vec::new();
    };
    let mut views = Vec::new();
    for run in &user.workflow_runs {
        for target in &run.results {
            if target.status != WorkflowTargetStatus::Waiting {
                continue;
            }
            let Some(approval) = target.approval.as_ref() else {
                continue;
            };
            if approval.decision.is_some() {
                continue;
            }
            views.push(WorkflowApprovalView {
                approval: approval.clone(),
                run_id: run.id.clone(),
                workflow_id: run.workflow_id.clone(),
                workflow_name: run.workflow_name.clone(),
                repository_id: target.repository_id.clone(),
                repository_path: target.repository_path.clone(),
                provider: target.provider.clone(),
                run_created_at: run.created_at,
                steps: target.steps.clone(),
                outputs: target.outputs.clone(),
            });
        }
    }
    views.sort_by(|left, right| {
        right
            .approval
            .created_at
            .cmp(&left.approval.created_at)
            .then_with(|| left.approval.id.cmp(&right.approval.id))
    });
    views
}

/// Approve or refuse a waiting workflow target.
///
/// # Errors
///
/// Returns an HTTP-style status and message for missing, already-decided or
/// unresumable approvals and state save failures.
pub(crate) fn decide_workflow_approval(
    state: &Arc<AppState>,
    username: &str,
    approval_id: &str,
    decision: WorkflowApprovalDecision,
) -> Result<WorkflowApproval, (u16, String)> {
    let mut job_to_submit = None;
    let updated_approval;
    {
        let mut data = state.lock_data();
        let user = data.user_mut(username);
        let mut located = None;
        for (run_index, run) in user.workflow_runs.iter().enumerate() {
            for (target_index, target) in run.results.iter().enumerate() {
                if target
                    .approval
                    .as_ref()
                    .is_some_and(|approval| approval.id == approval_id)
                {
                    located = Some((run_index, target_index));
                    break;
                }
            }
            if located.is_some() {
                break;
            }
        }
        let Some((run_index, target_index)) = located else {
            return Err((404, "approval not found".to_owned()));
        };
        if decision == WorkflowApprovalDecision::Approve && !user.workflow_resumes.contains_key(approval_id) {
            return Err((500, "paused workflow job is missing".to_owned()));
        }
        if decision == WorkflowApprovalDecision::Approve
            && let Some(job) = user.workflow_resumes.get(approval_id)
            && crate::workflows::find(&job.workflow_id).is_some_and(|workflow| workflow.descriptor.writes_repository)
        {
            let Some(source) = user.sources.iter().find(|source| source.id == job.repository.source.id) else {
                return Err((409, "repository source not found".to_owned()));
            };
            let provider = state
                .providers
                .get(&source.provider)
                .ok_or_else(|| (500, format!("unknown provider `{}`", source.provider)))?;
            let needs_workflow_files = needs_workflow_file_scope(&job.workflow_id, &job.inputs);
            provider
                .validate_write_scopes(source, needs_workflow_files)
                .map_err(|message| (409, message))?;
        }
        let now = now_unix();
        {
            let target = &mut user.workflow_runs[run_index].results[target_index];
            if target.status != WorkflowTargetStatus::Waiting {
                return Err((409, "workflow target is not waiting for approval".to_owned()));
            }
            let Some(approval) = target.approval.as_mut() else {
                return Err((404, "approval not found".to_owned()));
            };
            if approval.decision.is_some() {
                return Err((409, "approval was already decided".to_owned()));
            }
            approval.decision = Some(decision);
            approval.decided_at = Some(now);
            approval.decided_by = Some(username.to_owned());
            updated_approval = approval.clone();
            if decision == WorkflowApprovalDecision::Approve {
                target.status = WorkflowTargetStatus::Running;
                "approved; resuming workflow".clone_into(&mut target.summary);
            } else {
                target.status = WorkflowTargetStatus::Refused;
                "refused by user".clone_into(&mut target.summary);
            }
            target.finished_at = now;
        }
        if decision == WorkflowApprovalDecision::Approve {
            if let Some(mut job) = user.workflow_resumes.remove(approval_id) {
                job.job_id = uuid::Uuid::new_v4().to_string();
                job.attempt = 0;
                job.ai_connector.clone_from(&user.settings.ai_connector);
                job_to_submit = Some(job);
            }
        } else {
            user.workflow_resumes.remove(approval_id);
        }
        recompute_workflow_run(&mut user.workflow_runs[run_index], now);
        data.save()
            .map_err(|error| (500, format!("save approval decision: {error}")))?;
    }
    if let Some(job) = job_to_submit {
        state.workers.submit(job);
    }
    Ok(updated_approval)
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

/// Return the user's selectable internal review prompts.
#[must_use]
pub(crate) fn get_review_prompts(state: &AppState, username: &str) -> Vec<ReviewPrompt> {
    state
        .lock_data()
        .user(username)
        .map_or_else(crate::review::default_prompts, |user| {
            user.settings.review_prompts.clone()
        })
}

/// Validate and replace the user's selectable internal review prompts.
///
/// # Errors
///
/// Returns a message when prompt fields are invalid or state cannot be saved.
pub(crate) fn save_review_prompts(
    state: &AppState,
    username: &str,
    inputs: &[ReviewPrompt],
) -> Result<Vec<ReviewPrompt>, String> {
    if inputs.len() > 20 {
        return Err("at most 20 review prompts can be stored".to_owned());
    }
    let mut cleaned = Vec::with_capacity(inputs.len());
    let mut seen_ids = std::collections::BTreeSet::new();
    for input in inputs {
        let name = input.name.trim();
        if name.is_empty() {
            return Err("review prompt name is required".to_owned());
        }
        if name.chars().count() > 120 {
            return Err("review prompt name is too long".to_owned());
        }
        let description = input.description.trim();
        if description.chars().count() > 500 {
            return Err("review prompt description is too long".to_owned());
        }
        let prompt = input.prompt.trim();
        if prompt.is_empty() {
            return Err(format!("prompt `{name}` has no review instructions"));
        }
        if prompt.chars().count() > 32_000 {
            return Err(format!("prompt `{name}` is too long"));
        }
        if input.budgets.is_empty() {
            return Err(format!("prompt `{name}` needs at least one maximum budget"));
        }
        let mut budgets = Vec::with_capacity(input.budgets.len());
        let mut currencies = std::collections::BTreeSet::new();
        for budget in &input.budgets {
            let currency = budget.currency.trim().to_ascii_uppercase();
            if currency.len() != 3 || !currency.chars().all(|ch| ch.is_ascii_alphabetic()) {
                return Err(format!("prompt `{name}` has an invalid currency code"));
            }
            if !currencies.insert(currency.clone()) {
                return Err(format!("prompt `{name}` has more than one {currency} budget"));
            }
            if budget.max_micros == 0 {
                return Err(format!("prompt `{name}` needs a positive {currency} budget"));
            }
            budgets.push(crate::data::PromptBudget {
                currency,
                max_micros: budget.max_micros,
            });
        }
        let allowed_tools = crate::data::normalize_allowed_tools(&input.allowed_tools)
            .map_err(|error| format!("prompt `{name}`: {error}"))?;
        budgets.sort_by(|left, right| left.currency.cmp(&right.currency));
        let mut id = input.id.trim().to_owned();
        if id.is_empty() || seen_ids.contains(&id) {
            id = uuid::Uuid::new_v4().to_string();
        }
        seen_ids.insert(id.clone());
        cleaned.push(ReviewPrompt {
            id,
            name: name.to_owned(),
            description: description.to_owned(),
            prompt: prompt.to_owned(),
            budgets,
            allowed_tools,
        });
    }
    let mut data = state.lock_data();
    data.user_mut(username).settings.review_prompts.clone_from(&cleaned);
    data.save()?;
    Ok(cleaned)
}

#[allow(clippy::cast_precision_loss)]
fn micros_to_amount(micros: u64) -> f64 {
    micros as f64 / 1_000_000.0
}

/// Start an internal Catbus review workflow for one pull request.
///
/// # Errors
///
/// Returns `(status, message)` for invalid input, missing prompts or provider
/// failures while collecting the PR details.
pub(crate) fn start_pull_request_internal_review(
    state: &Arc<AppState>,
    username: &str,
    repository_id: &str,
    number: u64,
    prompt_id: &str,
    actor: &AuditActor,
) -> Result<WorkflowRun, (u16, String)> {
    if number == 0 {
        return Err((400, "pull request number must be positive".to_owned()));
    }
    let prompt = {
        let data = state.lock_data();
        let user = data.user(username).ok_or_else(|| (404, "user not found".to_owned()))?;
        let prompts = &user.settings.review_prompts;
        let selected = if prompt_id.trim().is_empty() {
            prompts.first()
        } else {
            prompts.iter().find(|prompt| prompt.id == prompt_id.trim())
        };
        selected
            .cloned()
            .ok_or_else(|| (400, "selected review prompt was not found".to_owned()))?
    };
    let detail = get_pull_request_detail(state, username, repository_id, number, actor)?;
    let mut diff = String::new();
    for file in &detail.files {
        if file.diff.trim().is_empty() {
            continue;
        }
        if !diff.is_empty() && !diff.ends_with('\n') {
            diff.push('\n');
        }
        diff.push_str(&file.diff);
        if !diff.ends_with('\n') {
            diff.push('\n');
        }
    }
    if diff.trim().is_empty() {
        return Err((400, "this pull request has no text diff to review".to_owned()));
    }
    let mut budgets = BTreeMap::new();
    for budget in &prompt.budgets {
        budgets.insert(budget.currency.clone(), micros_to_amount(budget.max_micros));
    }
    if budgets.is_empty() {
        return Err((
            400,
            "selected review prompt has no maximum budget; add one in Settings".to_owned(),
        ));
    }
    let budget_json = serde_json::to_string(&budgets).map_err(|error| (500, error.to_string()))?;
    let tools_json = serde_json::to_string(&prompt.allowed_tools).map_err(|error| (500, error.to_string()))?;
    let mut inputs = BTreeMap::new();
    inputs.insert("review_prompt".to_owned(), prompt.prompt);
    inputs.insert("prompt_id".to_owned(), prompt.id);
    inputs.insert("prompt_name".to_owned(), prompt.name);
    inputs.insert("pull_request_number".to_owned(), number.to_string());
    inputs.insert("title".to_owned(), detail.title);
    inputs.insert("description".to_owned(), detail.description);
    inputs.insert("head_sha".to_owned(), detail.head_sha);
    inputs.insert("diff".to_owned(), diff);
    inputs.insert("max_budgets".to_owned(), budget_json);
    inputs.insert("allowed_tools".to_owned(), tools_json);
    let mut run = start_workflow_run(
        state,
        username,
        "internal-pr-review",
        &[repository_id.to_owned()],
        &inputs,
    )
    .map_err(|error| (400, error))?;
    // The worker already received the full job payload. Keep only small
    // identifying fields on the persisted run so live progress saves stay light.
    run.inputs.remove("diff");
    run.inputs.remove("description");
    run.inputs.remove("review_prompt");
    run.inputs.remove("max_budgets");
    run.inputs.remove("allowed_tools");
    {
        let mut data = state.lock_data();
        if let Some(stored) = data
            .user_mut(username)
            .workflow_runs
            .iter_mut()
            .find(|stored| stored.id == run.id)
        {
            stored.inputs.clone_from(&run.inputs);
        }
        let _ = data.save();
    }
    Ok(run)
}

/// List internal reviews for one pull request, newest first.
#[must_use]
pub(crate) fn list_pull_request_internal_reviews(
    state: &AppState,
    username: &str,
    repository_id: &str,
    number: u64,
) -> Vec<InternalReviewView> {
    let number_text = number.to_string();
    let data = state.lock_data();
    let Some(user) = data.user(username) else {
        return Vec::new();
    };
    let mut reviews = user
        .workflow_runs
        .iter()
        .filter(|run| {
            run.workflow_id == "internal-pr-review"
                && run.repository_ids.iter().any(|id| id == repository_id)
                && run.inputs.get("pull_request_number").map(String::as_str) == Some(number_text.as_str())
        })
        .map(|run| {
            let target = run.results.iter().find(|result| result.repository_id == repository_id);
            let outputs = target.map(|result| &result.outputs);
            let output_text = |key: &str| {
                outputs
                    .and_then(|value| value.get(key))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let review = output_text("review");
            let mut verdict = output_text("verdict");
            if verdict.is_empty() {
                "unknown".clone_into(&mut verdict);
            }
            let findings = outputs
                .and_then(|value| value.get("findings"))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default();
            InternalReviewView {
                run_id: run.id.clone(),
                prompt_id: run.inputs.get("prompt_id").cloned().unwrap_or_default(),
                prompt_name: run
                    .inputs
                    .get("prompt_name")
                    .cloned()
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "Internal review".to_owned()),
                status: run.status,
                target_status: target.map(|result| result.status),
                progress: run.progress.get(repository_id).cloned(),
                summary: target.map_or_else(|| "Waiting for worker".to_owned(), |result| result.summary.clone()),
                review_html: if review.trim().is_empty() {
                    String::new()
                } else {
                    render_comment_html(&review, None)
                },
                review,
                verdict,
                clean: outputs
                    .and_then(|value| value.get("clean"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                findings,
                note: output_text("note"),
                input_tokens: outputs
                    .and_then(|value| value.get("input_tokens"))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                output_tokens: outputs
                    .and_then(|value| value.get("output_tokens"))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                cache_read_tokens: outputs
                    .and_then(|value| value.get("cache_read_tokens"))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                cache_write_tokens: outputs
                    .and_then(|value| value.get("cache_write_tokens"))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                budget_usage: outputs
                    .and_then(|value| value.get("budget_usage"))
                    .cloned()
                    .and_then(|value| serde_json::from_value::<Vec<InternalReviewBudgetUsage>>(value).ok())
                    .unwrap_or_default(),
                created_at: run.created_at,
                finished_at: run.finished_at,
            }
        })
        .collect::<Vec<_>>();
    reviews.sort_by_key(|review| std::cmp::Reverse(review.created_at));
    reviews.truncate(20);
    reviews
}

#[cfg(test)]
mod file_view_tests {
    use super::{PullRequestFileLineRange, is_markdown_path, render_markdown_context, truncate_chars_to};

    #[test]
    fn markdown_paths_are_case_insensitive() {
        assert!(is_markdown_path("README.md"));
        assert!(is_markdown_path("docs/guide.MARKDOWN"));
        assert!(!is_markdown_path("docs/guide.rst"));
        assert!(!is_markdown_path("src/main.rs"));
    }

    #[test]
    fn context_render_expands_and_merges_ranges() {
        let lines: Vec<&str> = vec!["line"; 220];
        let html = render_markdown_context(
            &lines,
            "docs/guide.md",
            &[PullRequestFileLineRange { start: 100, end: 100 }],
            50,
        )
        .unwrap();
        assert!(html.contains("data-line-start=\"50\""));
        assert!(html.contains("data-line-end=\"150\""));
        assert_eq!(html.matches("pr-file-context-section").count(), 1);
        let merged = render_markdown_context(
            &lines,
            "docs/guide.md",
            &[
                PullRequestFileLineRange { start: 100, end: 100 },
                PullRequestFileLineRange { start: 130, end: 130 },
            ],
            50,
        )
        .unwrap();
        assert!(merged.contains("data-line-start=\"50\""));
        assert!(merged.contains("data-line-end=\"180\""));
        assert_eq!(merged.matches("pr-file-context-section").count(), 1);
    }

    #[test]
    fn context_render_rejects_invalid_ranges() {
        let lines = vec!["line"];
        assert!(
            render_markdown_context(
                &lines,
                "docs/guide.md",
                &[PullRequestFileLineRange { start: 0, end: 1 }],
                50,
            )
            .is_err()
        );
        assert!(
            render_markdown_context(
                &lines,
                "docs/guide.md",
                &[PullRequestFileLineRange { start: 2, end: 1 }],
                50,
            )
            .is_err()
        );
    }

    #[test]
    fn truncation_is_character_safe() {
        let (text, truncated) = truncate_chars_to("a\u{e9}bc", 2);
        assert_eq!(text, "a\u{e9}");
        assert!(truncated);
    }
}
