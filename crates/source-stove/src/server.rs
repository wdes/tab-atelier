// SPDX-License-Identifier: MPL-2.0

//! Rocket application state, authentication guard, wire-up and background
//! worker startup.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, MutexGuard};

use rocket::Request;
use rocket::http::Status;
use rocket::request::{FromRequest, Outcome};
use tab_atelier_api::refusal::{Refusal, remember};

use crate::audit::AuditLog;
use crate::auth::{COOKIE_NAME, SessionKey};
use crate::config;
use crate::data::DataStore;
use crate::events::EventRouter;
use crate::providers::ProviderRegistry;
use crate::realtime::RealtimeHub;
use crate::users::UserStore;
use crate::util::ensure_owned_state_dir;
use crate::workers::{
    JobCompletion, JobProgressUpdate, WorkerPool, bind_worker_socket, default_worker_id, run_worker_client_loop,
    spawn_scheduler, spawn_worker_server,
};

/// Shared state mounted in Rocket and handed to the IMAP worker.
pub struct AppState {
    pub state_dir: PathBuf,
    pub users_path: PathBuf,
    pub data: Arc<Mutex<DataStore>>,
    pub sessions: SessionKey,
    pub providers: Arc<ProviderRegistry>,
    pub events: Arc<EventRouter>,
    pub audit: Arc<AuditLog>,
    pub realtime: RealtimeHub,
    pub action_watchers: std::sync::Mutex<std::collections::HashSet<String>>,
    pub workers: Arc<WorkerPool>,
    pub workflow_completion_rx: Mutex<Option<Receiver<JobCompletion>>>,
    pub workflow_progress_rx: Mutex<Option<Receiver<JobProgressUpdate>>>,
    pub worker_socket: PathBuf,
    pub web_root: PathBuf,
}

impl AppState {
    /// Open or create the state directory, load persistent data and the
    /// session-signing key, and build the provider/event registries.
    ///
    /// # Errors
    ///
    /// Returns an error when the state directory, data file or session key
    /// cannot be initialized.
    pub fn new(state_dir: PathBuf, web_root: PathBuf) -> Result<Self, String> {
        ensure_owned_state_dir(&state_dir)?;
        let users_path = state_dir.join("users.json");
        let data_path = state_dir.join("data.json");
        let session_key_path = state_dir.join("session.key");
        let data = Arc::new(Mutex::new(DataStore::load(&data_path)?));
        let sessions = SessionKey::load_or_create(&session_key_path)?;
        let audit = Arc::new(AuditLog::load(&state_dir.join("audit.json"))?);
        let worker_socket = config::resolve_worker_socket(&state_dir);
        let (workers, workflow_completion_rx, workflow_progress_rx) = WorkerPool::new_with_progress();
        let quota_data = Arc::clone(&data);
        let quota_sink: crate::providers::QuotaSink = Arc::new(move |update| {
            let mut data = quota_data.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if data.record_source_quota(
                update.provider,
                &update.host,
                &update.credential_values,
                update.remaining,
                update.observed_at,
            ) && let Err(error) = data.save()
            {
                log::warn!("source-stove: could not save source quota: {error}");
            }
        });
        Ok(Self {
            state_dir,
            users_path,
            data,
            sessions,
            providers: Arc::new(ProviderRegistry::builtin_with_quota(
                Arc::clone(&audit),
                Some(quota_sink),
            )),
            events: Arc::new(EventRouter::default_routes()),
            audit,
            realtime: RealtimeHub::default(),
            action_watchers: std::sync::Mutex::new(std::collections::HashSet::new()),
            workers,
            workflow_completion_rx: Mutex::new(Some(workflow_completion_rx)),
            workflow_progress_rx: Mutex::new(Some(workflow_progress_rx)),
            worker_socket,
            web_root,
        })
    }

    /// Lock the persistent data store. A poisoned mutex is recovered so one
    /// panicking request does not brick the server.
    pub fn lock_data(&self) -> MutexGuard<'_, DataStore> {
        self.data.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Load the account store from disk so accounts created by the CLI are
    /// visible without restarting the server.
    ///
    /// # Errors
    ///
    /// Returns an error when `users.json` is unreadable or malformed.
    pub fn accounts(&self) -> Result<UserStore, String> {
        UserStore::load(&self.users_path)
    }
}

/// The signed-in account behind an API request.
#[derive(Debug, Clone)]
pub struct AuthUser {
    pub username: String,
}

fn refuse(req: &Request<'_>, status: Status, message: &str) -> Outcome<AuthUser, Refusal> {
    let refusal = Refusal::new(status, message);
    remember(req, &refusal);
    Outcome::Error((status, refusal))
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for AuthUser {
    type Error = Refusal;

    async fn from_request(req: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let Some(state) = req.rocket().state::<Arc<AppState>>() else {
            return refuse(
                req,
                Status::InternalServerError,
                "the server could not read its own state",
            );
        };
        let Some(cookie) = req.cookies().get(COOKIE_NAME) else {
            return refuse(req, Status::Unauthorized, "sign in to continue");
        };
        let Some(claims) = state.sessions.verify(cookie.value()) else {
            return refuse(
                req,
                Status::Unauthorized,
                "the session is invalid or has expired; sign in again",
            );
        };
        let store = match state.accounts() {
            Ok(store) => store,
            Err(error) => {
                log::error!("source-stove: load accounts: {error}");
                return refuse(
                    req,
                    Status::InternalServerError,
                    "the server could not read its accounts",
                );
            }
        };
        let Some(user) = store.get(&claims.username) else {
            return refuse(
                req,
                Status::Unauthorized,
                "this account no longer exists; sign in again",
            );
        };
        if user.disabled || user.session_version != claims.session_version {
            return refuse(
                req,
                Status::Unauthorized,
                "this session is no longer valid; sign in again",
            );
        }
        Outcome::Success(Self {
            username: user.username.clone(),
        })
    }
}

/// JSON error in the repository's standard `{"error": "..."}` shape.
#[must_use]
pub(crate) fn api_error(status: u16, message: &str) -> tab_atelier_api::Reply {
    tab_atelier_api::json_of(status, &serde_json::json!({ "error": message }))
}

/// Build the Rocket instance, mounting API routes, the SPA and shared catchers.
#[must_use]
pub fn build_rocket(state: Arc<AppState>, bind: SocketAddr) -> rocket::Rocket<rocket::Build> {
    let figment = rocket::Config::figment()
        .merge(("address", bind.ip().to_string()))
        .merge(("port", bind.port()))
        .merge(("limits.json", 2 * 1024 * 1024))
        .merge(("log_level", "normal"));
    rocket::custom(figment)
        .manage(state)
        .mount("/", crate::routes::all())
        .register("/", tab_atelier_api::catchers())
}

/// Start the worker pool transport, completion handler, scheduler and (unless
/// disabled by `SOURCE_STOVE_EMBEDDED_WORKER=0`) one embedded host worker.
///
/// # Errors
///
/// Returns an error when the worker socket cannot be bound or runtime threads
/// cannot be started.
pub fn start_workflow_runtime(state: &Arc<AppState>) -> Result<(), String> {
    crate::service::recover_interrupted_workflow_runs(state);
    let receiver = state
        .workflow_completion_rx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .ok_or_else(|| "workflow runtime already started".to_owned())?;
    let result_state = Arc::clone(state);
    std::thread::Builder::new()
        .name("source-stove-workflow-results".to_owned())
        .spawn(move || {
            while let Ok(completion) = receiver.recv() {
                crate::service::handle_job_completion(&result_state, completion);
            }
        })
        .map_err(|error| format!("start workflow result handler: {error}"))?;
    let progress_receiver = state
        .workflow_progress_rx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .ok_or_else(|| "workflow runtime already started".to_owned())?;
    let progress_state = Arc::clone(state);
    std::thread::Builder::new()
        .name("source-stove-workflow-progress".to_owned())
        .spawn(move || {
            while let Ok(update) = progress_receiver.recv() {
                crate::service::handle_job_progress(&progress_state, update);
            }
        })
        .map_err(|error| format!("start workflow progress handler: {error}"))?;
    spawn_scheduler(Arc::clone(&state.workers));
    let listener = bind_worker_socket(&state.worker_socket)?;
    spawn_worker_server(Arc::clone(&state.workers), listener);
    let embedded = std::env::var("SOURCE_STOVE_EMBEDDED_WORKER")
        .map_or(true, |value| !matches!(value.as_str(), "0" | "false" | "no"));
    if embedded {
        let socket = state.worker_socket.clone();
        let worker_id = default_worker_id()?;
        std::thread::Builder::new()
            .name("source-stove-embedded-worker".to_owned())
            .spawn(move || run_worker_client_loop(&socket, &worker_id, "embedded"))
            .map_err(|error| format!("start embedded workflow worker: {error}"))?;
    }
    Ok(())
}

/// Serve until the process ends, also running the background IMAP worker.
///
/// # Errors
///
/// Returns an error when Rocket stops with an error.
pub async fn serve(state: Arc<AppState>, bind: SocketAddr) -> Result<(), String> {
    start_workflow_runtime(&state)?;
    crate::service::spawn_imap_worker(Arc::clone(&state), config::imap_poll_interval());
    crate::service::spawn_repository_refresh_worker(Arc::clone(&state), config::repository_refresh_config());
    build_rocket(state, bind)
        .launch()
        .await
        .map(|_ignited| ())
        .map_err(|error| format!("server stopped: {error}"))
}
