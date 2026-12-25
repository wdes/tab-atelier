// SPDX-License-Identifier: MPL-2.0

//! Rocket application state, authentication guard, wire-up and background
//! worker startup.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use rocket::Request;
use rocket::http::Status;
use rocket::request::{FromRequest, Outcome};
use tab_atelier_api::refusal::{Refusal, remember};

use crate::auth::{COOKIE_NAME, SessionKey};
use crate::config;
use crate::data::DataStore;
use crate::events::EventRouter;
use crate::providers::ProviderRegistry;
use crate::users::UserStore;
use crate::util::ensure_state_dir;

/// Shared state mounted in Rocket and handed to the IMAP worker.
pub struct AppState {
    pub state_dir: PathBuf,
    pub users_path: PathBuf,
    pub data: Mutex<DataStore>,
    pub sessions: SessionKey,
    pub providers: Arc<ProviderRegistry>,
    pub events: Arc<EventRouter>,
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
        ensure_state_dir(&state_dir)?;
        let users_path = state_dir.join("users.json");
        let data_path = state_dir.join("data.json");
        let session_key_path = state_dir.join("session.key");
        let data = DataStore::load(&data_path)?;
        let sessions = SessionKey::load_or_create(&session_key_path)?;
        Ok(Self {
            state_dir,
            users_path,
            data: Mutex::new(data),
            sessions,
            providers: Arc::new(ProviderRegistry::builtin()),
            events: Arc::new(EventRouter::default_routes()),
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
        .merge(("limits.json", tab_atelier_api::MAX_BODY_BYTES))
        .merge(("log_level", "normal"));
    rocket::custom(figment)
        .manage(state)
        .mount("/", crate::routes::all())
        .register("/", tab_atelier_api::catchers())
}

/// Serve until the process ends, also running the background IMAP worker.
///
/// # Errors
///
/// Returns an error when Rocket stops with an error.
pub async fn serve(state: Arc<AppState>, bind: SocketAddr) -> Result<(), String> {
    crate::service::spawn_imap_worker(Arc::clone(&state), config::imap_poll_interval());
    build_rocket(state, bind)
        .launch()
        .await
        .map(|_ignited| ())
        .map_err(|error| format!("server stopped: {error}"))
}
