// SPDX-License-Identifier: MPL-2.0

//! Starting the proxy service.
//!
//! There is no command line: the proxy runs as a Debian service, its state lives
//! in the service's directories, and everything an operator configures (accounts,
//! keys, providers) is done from the web interface.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tab_atelier_proxy::users::Store;
use tab_atelier_proxy::{admin_token, config_dir, server, state_dir, web_root};

/// Where the service listens when nothing overrides it.
///
/// Loopback only: this carries user keys, so it expects a TLS terminator in
/// front rather than facing the network itself.
pub const LISTEN: &str = "127.0.0.1:7900";

fn migrate_secret(name: &str) -> Result<std::path::PathBuf, String> {
    let dir = config_dir()?;
    let path = dir.join(name);
    let legacy = state_dir().map(|d| d.join(name)).ok().filter(|p| p.exists());
    if let (false, Some(legacy)) = (path.exists(), legacy) {
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        if std::fs::rename(&legacy, &path).is_ok() {
            log::info!("moved {name} to {} (secrets belong under config)", path.display());
        }
    }
    Ok(path)
}

pub fn store() -> Result<Store, String> {
    // Two possible homes for the file that decides access is exactly the
    // ambiguity worth spending a rename to kill.
    let path = migrate_secret("users.json")?;
    Store::load(path).map_err(|e| e.to_string())
}

/// The admin token, after moving it out of the old location if it is there.
pub fn admin_token_migrated() -> Result<String, String> {
    migrate_secret("admin.token")?;
    admin_token(&config_dir()?)
}

/// Start the proxy and serve until Ctrl-C.
///
/// # Errors
/// The listen address is unusable, the state directories cannot be read, or
/// the runtime fails to start.
pub fn serve(listen: &str) -> Result<(), String> {
    let addr: SocketAddr = listen
        .parse()
        .map_err(|e| format!("bad listen address {listen}: {e}"))?;
    let state_path = state_dir()?;
    let token = admin_token_migrated()?;
    let store = store()?;

    // First run leaves an editable providers.json rather than a mystery.
    let config_path = config_dir()?;
    let providers_path = config_path.join("providers.json");
    let registry = tab_atelier_proxy::provider::Registry::load(&providers_path);
    if !providers_path.exists() {
        let _ = registry.save(&providers_path);
        log::info!("wrote {} — add providers from the web UI", providers_path.display());
    }
    let replacements_path = config_path.join("replacements.json");
    let replacements = tab_atelier_proxy::redact::Replacements::load(&replacements_path)
        .map_err(|e| format!("{}: {e}", replacements_path.display()))?;
    if !replacements.is_empty() {
        log::info!(
            "loaded {} text replacement rule(s) from {}",
            replacements.entries().len(),
            replacements_path.display()
        );
    }
    // Say where the token was read from: "admin token required" with no idea
    // which file the server is actually using is a miserable thing to debug.
    log::info!("admin token: {}", config_dir()?.join("admin.token").display());
    log::info!(
        "routing across {} provider(s): {:?}",
        registry.providers.len(),
        registry.summary()
    );

    let root = web_root();
    if root.is_none() {
        log::warn!("no web UI found — providers and accounts can only be configured through it");
    }
    let state = Arc::new(server::State {
        store: Mutex::new(store),
        usage: Mutex::new(tab_atelier_proxy::usage::Store::load(state_path.join("usage"))),
        sched: Mutex::new(tab_atelier_proxy::qos::Sched::new()),
        inspect: Mutex::new(tab_atelier_proxy::inspect::Store::load(&state_path)),
        wake: tokio::sync::Notify::new(),
        registry: Mutex::new(registry),
        registry_path: providers_path,
        provider_backoff: Mutex::new(std::collections::BTreeMap::new()),
        replacements: std::sync::RwLock::new(Arc::new(replacements)),
        replacements_path,
        admin_token: token,
        web_root: root,
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    rt.block_on(async {
        tokio::select! {
            r = server::serve(addr, state) => r,
            _ = tokio::signal::ctrl_c() => {
                log::info!("shutting down");
                Ok(())
            }
        }
    })
}
