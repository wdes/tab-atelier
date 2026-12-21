// SPDX-License-Identifier: MPL-2.0

//! Token administration: rotate every tab's link secret, and hot-swap the
//! master API token. Master token only.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use tab_atelier_api::schemars;
use tab_atelier_api::schemars::JsonSchema;
use tab_atelier_api::{Doc, Failure, Request};

use super::{TabSnapshot, generate_token, parse_tab_key, resolve_tab_idx, write_private_file};

/// Signed share/outbox viewer paths for a tab (HMAC tags, never tokens).
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ShareLink {
    /// Read-write viewer path.
    rw_path: String,
    /// Read-only viewer path.
    ro_path: String,
}

/// How many tabs had tokens revoked.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Revoked {
    revoked: usize,
}

/// The new master token, returned once so `tab-atelier token` can re-read it.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct NewMaster {
    token: String,
}

/// `POST /tabs/by-id/{id}/share` — return a tab's RW share token, minting one
/// if it has none.
///
/// The share token is the credential a share link carries: it authorises the
/// viewer and the input path for **one** tab, it is rotatable with
/// `POST /tabs/rotate-tokens`, and it is not the master token. Minting it here
/// lets a caller that is not the GUI — the Kiosk, say — build a terminal link
/// without ever handling the master token. Master token only: a share token
/// must not be able to mint another.
pub(super) fn mint_share(request: &Request<'_>, state: &Arc<Mutex<TabSnapshot>>) -> Result<Doc<ShareLink>, Failure> {
    let Some((key, is_uuid)) = parse_tab_key(request.path, "/share") else {
        return Err(Failure::problem(400, "bad tab path"));
    };
    let state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(idx) = resolve_tab_idx(&state, key, is_uuid) else {
        return Err(Failure::problem(404, "tab not found"));
    };
    let t = &state.tabs[idx];
    let id = &*t.id;
    let rw_path = format!("/tabs/by-id/{id}/view?sig={}", t.link_sig_rw);
    let ro_path = format!("/tabs/by-id/{id}/view?ro=1&sig={}", t.link_sig_ro);
    drop(state);
    Ok(Doc::ok(ShareLink { rw_path, ro_path }))
}

pub(super) fn rotate(state: &Arc<Mutex<TabSnapshot>>) -> Doc<Revoked> {
    // Revoke every tab's HMAC links by replacing its per-tab secret so all
    // outstanding share/outbox links 401. New secrets are queued for the owner
    // loop (which updates the runtime Tab + persists); the snapshot is updated
    // immediately. Master token only.
    let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut revoked = 0usize;
    let mut rotated: Vec<(String, String)> = Vec::new();
    for t in &mut state.tabs {
        let secret = crate::mint_link_secret();
        let id = t.id.to_string();
        t.link_sig_rw = crate::tab_link_sig(&secret, &id, "rw").into();
        t.link_sig_ro = crate::tab_link_sig(&secret, &id, "ro").into();
        rotated.push((id, secret));
        revoked += 1;
    }
    state.pending_token_rotations.extend(rotated);
    state.invalidate_tabs();
    drop(state);
    Doc::ok(Revoked { revoked })
}

pub(super) fn reset_master(state: &Arc<Mutex<TabSnapshot>>) -> Result<Doc<NewMaster>, Failure> {
    // Hot-swap the master API token: generate a fresh one, persist
    // it to api.token (so `tab-atelier token` and saved configs
    // re-read it), and publish it onto the snapshot the auth gate
    // validates against. Every link / client carrying the OLD
    // master token 401s on its next request. Master token only
    // (this path isn't in the share-token allowlist).
    let new = generate_token();
    let dir = crate::platform::state_base_dir().join(crate::APP_DIR);
    let _ = std::fs::create_dir_all(&dir);
    write_private_file(&dir.join("api.token"), new.as_bytes())
        .map_err(|e| Failure::problem(500, format!("could not persist token: {e}")))?;
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .master_token
        .clone_from(&new);
    Ok(Doc::ok(NewMaster { token: new }))
}
