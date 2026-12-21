// SPDX-License-Identifier: MPL-2.0

//! Path-bound HMAC signatures for kiosk browser links.
//!
//! A kiosk link carries `?sig=…` so an `<a href>` (which cannot set an
//! `Authorization` header) can authorize a GET without ever carrying the kiosk
//! token. The signature covers the method and the full path + query (minus the
//! `sig` parameter itself), so a signature minted for one document cannot be
//! replayed against another route, another document or another remote tab.

use hmac::{Hmac, Mac};
use sha2::Sha256;

/// Hex HMAC-SHA256 of `method` + `target` under the kiosk link secret.
///
/// Empty when no secret is configured: an unconfigured kiosk signs nothing and
/// [`crate::auth::KioskDocAuth`] refuses every `sig`.
#[must_use]
pub fn kiosk_link_sig(secret: &str, method: &str, target: &str) -> String {
    if secret.is_empty() {
        return String::new();
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(b"kiosk-link:v2:");
    mac.update(method.as_bytes());
    mac.update(b":");
    mac.update(target.as_bytes());
    let bytes = mac.finalize().into_bytes();
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut acc, byte| {
            use std::fmt::Write as _;
            let _ = write!(acc, "{byte:02x}");
            acc
        })
}

/// The request target a signature is computed over: the path plus the query
/// with every `sig` parameter removed (order and encoding preserved).
#[must_use]
pub fn unsigned_target(path: &str, query: Option<&str>) -> String {
    let Some(query) = query.filter(|query| !query.is_empty()) else {
        return path.to_owned();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && *pair != "sig" && !pair.starts_with("sig="))
        .collect();
    if kept.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", kept.join("&"))
    }
}

/// `target` with its path-bound `sig` query parameter appended.
///
/// `target` is the path plus any query the caller already built (without
/// `sig`). The result is exactly what the guard re-derives on arrival.
#[must_use]
pub fn signed_kiosk_url(secret: &str, method: &str, target: &str) -> String {
    let sig = kiosk_link_sig(secret, method, target);
    if sig.is_empty() {
        return target.to_owned();
    }
    let separator = if target.contains('?') { '&' } else { '?' };
    format!("{target}{separator}sig={sig}")
}
