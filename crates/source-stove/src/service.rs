// SPDX-License-Identifier: MPL-2.0

//! Domain operations shared by HTTP handlers and the IMAP background worker.

#![allow(clippy::significant_drop_tightening)]

use std::sync::Arc;
use std::time::Duration;

use crate::data::{
    ImapAccountView, ImapFolder, ProjectView, RepoCounts, Repository, RepositoryView, Source, SourceView, UserData,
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
