// SPDX-License-Identifier: MPL-2.0

//! Password-backed user accounts managed by the CLI.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher as _, PasswordVerifier, SaltString};
use serde::{Deserialize, Serialize};

use crate::util::{now_unix, random_bytes, random_hex, write_private_atomic};

/// A user account. The password is only ever stored as an Argon2 hash.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct User {
    pub username: String,
    pub password_hash: String,
    /// Changes whenever the password changes, invalidating old session cookies.
    pub session_version: String,
    pub disabled: bool,
    pub created_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct UsersFile {
    #[serde(default)]
    users: Vec<User>,
}

/// The on-disk account store. The server reads it for authentication while the
/// CLI writes it, so it is loaded from disk on demand.
#[derive(Debug, Clone)]
pub struct UserStore {
    path: PathBuf,
    users: BTreeMap<String, User>,
}

impl UserStore {
    /// Load accounts from `path`, treating a missing file as an empty store.
    ///
    /// # Errors
    ///
    /// Returns an error when the file exists but cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self, String> {
        let users = match fs::read_to_string(path) {
            Ok(contents) => {
                let parsed: UsersFile =
                    serde_json::from_str(&contents).map_err(|error| format!("parse {}: {error}", path.display()))?;
                parsed
                    .users
                    .into_iter()
                    .map(|user| (user.username.clone(), user))
                    .collect()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        Ok(Self {
            path: path.to_path_buf(),
            users,
        })
    }

    /// Persist the accounts atomically with owner-only permissions.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be serialized or written.
    pub fn save(&self) -> Result<(), String> {
        let users = self.users.values().cloned().collect::<Vec<_>>();
        let rendered =
            serde_json::to_string_pretty(&UsersFile { users }).map_err(|error| format!("serialize users: {error}"))?;
        write_private_atomic(&self.path, rendered.as_bytes())
    }

    /// Return all accounts sorted by username.
    #[must_use]
    pub fn list(&self) -> Vec<User> {
        self.users.values().cloned().collect()
    }

    /// Look up a single account.
    #[must_use]
    pub fn get(&self, username: &str) -> Option<&User> {
        self.users.get(username)
    }

    /// Whether an account exists.
    #[must_use]
    pub fn contains(&self, username: &str) -> bool {
        self.users.contains_key(username)
    }

    /// Create an account with a freshly hashed password.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid/duplicate username or hashing failure.
    pub fn add(&mut self, username: &str, password: &str) -> Result<(), String> {
        validate_username(username)?;
        validate_password(password)?;
        if self.users.contains_key(username) {
            return Err(format!("user {username} already exists"));
        }
        let password_hash = hash_password(password)?;
        let session_version = random_hex(16)?;
        self.users.insert(
            username.to_owned(),
            User {
                username: username.to_owned(),
                password_hash,
                session_version,
                disabled: false,
                created_at: now_unix(),
            },
        );
        Ok(())
    }

    /// Replace an account's password and advance its session version.
    ///
    /// # Errors
    ///
    /// Returns an error when the user is missing or hashing fails.
    pub fn set_password(&mut self, username: &str, password: &str) -> Result<(), String> {
        validate_password(password)?;
        let password_hash = hash_password(password)?;
        let session_version = random_hex(16)?;
        let user = self
            .users
            .get_mut(username)
            .ok_or_else(|| format!("user {username} does not exist"))?;
        user.password_hash = password_hash;
        user.session_version = session_version;
        Ok(())
    }

    /// Mark an account as enabled or disabled.
    ///
    /// # Errors
    ///
    /// Returns an error when the user does not exist.
    pub fn set_disabled(&mut self, username: &str, disabled: bool) -> Result<(), String> {
        let user = self
            .users
            .get_mut(username)
            .ok_or_else(|| format!("user {username} does not exist"))?;
        user.disabled = disabled;
        Ok(())
    }

    /// Remove an account.
    ///
    /// # Errors
    ///
    /// Returns an error when the user does not exist.
    pub fn remove(&mut self, username: &str) -> Result<(), String> {
        self.users
            .remove(username)
            .map(|_| ())
            .ok_or_else(|| format!("user {username} does not exist"))
    }

    /// Verify a username/password pair. Disabled accounts never authenticate.
    #[must_use]
    pub fn verify(&self, username: &str, password: &str) -> Option<&User> {
        let user = self.users.get(username)?;
        if user.disabled || !verify_password(password, &user.password_hash) {
            return None;
        }
        Some(user)
    }
}

/// Validate a username used in URLs, cookies and data keys.
///
/// # Errors
///
/// Returns an error when the name is empty, too long or contains characters
/// outside `[A-Za-z0-9._-]`.
pub fn validate_username(username: &str) -> Result<(), String> {
    if username.is_empty() || username.len() > 64 {
        return Err("username must be between 1 and 64 characters".to_owned());
    }
    if !username
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err("username may only contain ASCII letters, digits, '.', '_' and '-'".to_owned());
    }
    Ok(())
}

fn validate_password(password: &str) -> Result<(), String> {
    if password.len() < 8 {
        return Err("password must contain at least 8 characters".to_owned());
    }
    if password.len() > 1024 {
        return Err("password is too long".to_owned());
    }
    Ok(())
}

fn hash_password(password: &str) -> Result<String, String> {
    let salt_bytes = random_bytes(16)?;
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|error| format!("encode password salt: {error}"))?;
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| format!("hash password: {error}"))
}

fn verify_password(password: &str, encoded_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(encoded_hash) else {
        return false;
    };
    Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok()
}
