// SPDX-License-Identifier: MPL-2.0

//! State directory and HTTP listener defaults.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Default listener when `--listen` is not given.
pub const DEFAULT_BIND: &str = "127.0.0.1:8090";

/// Default IMAP polling interval in seconds.
pub const DEFAULT_IMAP_POLL_SECS: u64 = 30;

/// Resolve the state directory from an explicit flag, environment variable or
/// the user's XDG state directory.
#[must_use]
pub fn resolve_state_dir(explicit: Option<&PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path.clone();
    }
    if let Some(path) = std::env::var_os("SOURCE_STOVE_STATE") {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(path).join("source-stove");
    }
    if let Some(path) = std::env::var_os("HOME") {
        return PathBuf::from(path).join(".local").join("state").join("source-stove");
    }
    PathBuf::from(".source-stove")
}

/// Resolve the front-end directory from an explicit flag, environment variable
/// or the usual install/source locations.
#[must_use]
pub fn resolve_web_root(explicit: Option<&PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path.clone();
    }
    if let Some(path) = std::env::var_os("SOURCE_STOVE_WEB_ROOT") {
        return PathBuf::from(path);
    }
    let packaged = PathBuf::from("/usr/share/source-stove/web");
    if packaged.join("index.html").is_file() {
        return packaged;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets")
}

/// IMAP polling interval from `SOURCE_STOVE_IMAP_POLL_SECS`, defaulting to 30s.
/// A value of zero disables the background worker (useful in tests).
#[must_use]
pub fn imap_poll_interval() -> Duration {
    let seconds = std::env::var("SOURCE_STOVE_IMAP_POLL_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_IMAP_POLL_SECS);
    Duration::from_secs(seconds)
}

/// Default background repository refresh tick interval in seconds.
pub const DEFAULT_REPO_REFRESH_SECS: u64 = 60;
/// Default window during which a repository with recent events counts as hot.
pub const DEFAULT_REPO_HOT_WINDOW_SECS: u64 = 24 * 60 * 60;
/// Default minimum interval between background refreshes of a hot repository.
pub const DEFAULT_REPO_HOT_INTERVAL_SECS: u64 = 5 * 60;
/// Default minimum interval between background refreshes of a cold repository.
pub const DEFAULT_REPO_COLD_INTERVAL_SECS: u64 = 30 * 60;

/// Background repository refresh cadence and hot/cold priority windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepositoryRefreshConfig {
    pub interval: Duration,
    pub hot_window_secs: u64,
    pub hot_interval_secs: u64,
    pub cold_interval_secs: u64,
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
}

/// Repository refresh worker configuration from `SOURCE_STOVE_REPO_*` env vars.
#[must_use]
pub fn repository_refresh_config() -> RepositoryRefreshConfig {
    RepositoryRefreshConfig {
        interval: Duration::from_secs(env_u64("SOURCE_STOVE_REPO_REFRESH_SECS", DEFAULT_REPO_REFRESH_SECS)),
        hot_window_secs: env_u64("SOURCE_STOVE_REPO_HOT_WINDOW_SECS", DEFAULT_REPO_HOT_WINDOW_SECS),
        hot_interval_secs: env_u64("SOURCE_STOVE_REPO_HOT_INTERVAL_SECS", DEFAULT_REPO_HOT_INTERVAL_SECS),
        cold_interval_secs: env_u64("SOURCE_STOVE_REPO_COLD_INTERVAL_SECS", DEFAULT_REPO_COLD_INTERVAL_SECS),
    }
}

/// Worker-host settings persisted outside per-user data.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkerSettingsFile {
    /// Folder where workers keep local repository clones. Empty falls back to
    /// `<state_dir>/repositories`.
    #[serde(default)]
    pub clone_root: String,
}

/// Resolve the worker settings file path for a state directory.
#[must_use]
pub fn worker_settings_path(state_dir: &Path) -> PathBuf {
    state_dir.join("worker.json")
}

/// Resolve the clone folder configured for workers.
#[must_use]
pub fn load_worker_clone_root(state_dir: &Path) -> String {
    let configured = fs::read_to_string(worker_settings_path(state_dir))
        .ok()
        .and_then(|raw| serde_json::from_str::<WorkerSettingsFile>(&raw).ok())
        .map(|settings| settings.clone_root.trim().to_owned())
        .unwrap_or_default();
    if configured.is_empty() {
        state_dir.join("repositories").to_string_lossy().into_owned()
    } else {
        configured
    }
}

/// Persist the worker clone folder setting.
///
/// # Errors
///
/// Returns an error when the worker settings file cannot be written.
pub fn save_worker_clone_root(state_dir: &Path, clone_root: &str) -> Result<String, String> {
    let settings = WorkerSettingsFile {
        clone_root: clone_root.trim().to_owned(),
    };
    let encoded = serde_json::to_string_pretty(&settings).map_err(|error| error.to_string())?;
    fs::write(worker_settings_path(state_dir), encoded).map_err(|error| error.to_string())?;
    Ok(load_worker_clone_root(state_dir))
}

/// Resolve the workflow worker Unix socket path.
#[must_use]
pub fn resolve_worker_socket(state_dir: &std::path::Path) -> PathBuf {
    if let Some(path) = std::env::var_os("SOURCE_STOVE_WORKER_SOCKET") {
        return PathBuf::from(path);
    }
    state_dir.join("workflow-worker.sock")
}
