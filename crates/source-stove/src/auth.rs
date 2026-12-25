// SPDX-License-Identifier: MPL-2.0

//! Stateless signed session cookies.
//!
//! A cookie carries the username, the account's session version and an expiry,
//! authenticated with HMAC-SHA256. Changing a password rotates the session
//! version, which invalidates every cookie issued before the change without
//! needing a server-side session table.

use std::fs;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::util::{now_unix, random_bytes, write_private_atomic};

type HmacSha256 = Hmac<Sha256>;

/// Name of the session cookie.
pub const COOKIE_NAME: &str = "source_stove_session";

/// How long a login cookie stays valid (30 days).
pub const SESSION_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;

/// The claims carried inside a verified session cookie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionClaims {
    pub username: String,
    pub session_version: String,
    pub expires_at: u64,
}

/// HMAC key for session cookies, persisted in the state directory.
#[derive(Clone)]
pub struct SessionKey {
    key: [u8; 32],
}

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionKey(<redacted>)")
    }
}

impl SessionKey {
    /// Load the key from `path`, creating it with owner-only permissions on
    /// first use.
    ///
    /// # Errors
    ///
    /// Returns an error when the key file is unreadable, malformed, or cannot
    /// be created.
    pub fn load_or_create(path: &Path) -> Result<Self, String> {
        match fs::read(path) {
            Ok(bytes) => {
                let key: [u8; 32] = bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| format!("{} must contain exactly 32 bytes", path.display()))?;
                Ok(Self { key })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let bytes = random_bytes(32)?;
                write_private_atomic(path, &bytes)?;
                let key: [u8; 32] = bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| "generated session key has the wrong length".to_owned())?;
                Ok(Self { key })
            }
            Err(error) => Err(format!("read {}: {error}", path.display())),
        }
    }

    /// Issue a signed session token for one account.
    ///
    /// # Errors
    ///
    /// Returns an error when the signing key is rejected by HMAC.
    pub fn issue(&self, username: &str, session_version: &str) -> Result<String, String> {
        let expires_at = now_unix().saturating_add(SESSION_TTL_SECONDS);
        self.issue_at(username, session_version, expires_at)
    }

    /// Issue a token with an explicit expiry, used by expiry tests.
    ///
    /// # Errors
    ///
    /// Returns an error when the signing key is rejected by HMAC.
    pub(crate) fn issue_at(&self, username: &str, session_version: &str, expires_at: u64) -> Result<String, String> {
        let payload = format!("{username}|{session_version}|{expires_at}");
        let signature = self.sign(payload.as_bytes())?;
        Ok(format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(payload.as_bytes()),
            URL_SAFE_NO_PAD.encode(signature)
        ))
    }

    /// Verify a cookie token and return its claims. Expired, tampered or
    /// malformed tokens are rejected.
    #[must_use]
    pub fn verify(&self, token: &str) -> Option<SessionClaims> {
        self.verify_at(token, now_unix())
    }

    fn verify_at(&self, token: &str, now: u64) -> Option<SessionClaims> {
        let (payload_part, signature_part) = token.split_once('.')?;
        let payload = URL_SAFE_NO_PAD.decode(payload_part).ok()?;
        let signature = URL_SAFE_NO_PAD.decode(signature_part).ok()?;
        let mut mac = HmacSha256::new_from_slice(&self.key).ok()?;
        mac.update(&payload);
        mac.verify_slice(&signature).ok()?;
        let payload = String::from_utf8(payload).ok()?;
        let mut parts = payload.split('|');
        let username = parts.next()?.to_owned();
        let session_version = parts.next()?.to_owned();
        let expires_at = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() || expires_at <= now {
            return None;
        }
        Some(SessionClaims {
            username,
            session_version,
            expires_at,
        })
    }

    fn sign(&self, payload: &[u8]) -> Result<Vec<u8>, String> {
        let mut mac = HmacSha256::new_from_slice(&self.key).map_err(|_| "invalid HMAC key length".to_owned())?;
        mac.update(payload);
        Ok(mac.finalize().into_bytes().to_vec())
    }
}

/// Build the `Set-Cookie` value that stores a session token.
#[must_use]
pub fn session_cookie(token: &str) -> String {
    format!("{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECONDS}")
}

/// Build the `Set-Cookie` value that removes the session cookie.
#[must_use]
pub fn clear_session_cookie() -> String {
    format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}
