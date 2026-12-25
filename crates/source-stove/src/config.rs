// SPDX-License-Identifier: MPL-2.0

//! State directory and HTTP listener defaults.

use std::path::PathBuf;
use std::time::Duration;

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

/// Resolve the workflow worker Unix socket path.
#[must_use]
pub fn resolve_worker_socket(state_dir: &std::path::Path) -> PathBuf {
    if let Some(path) = std::env::var_os("SOURCE_STOVE_WORKER_SOCKET") {
        return PathBuf::from(path);
    }
    state_dir.join("workflow-worker.sock")
}
