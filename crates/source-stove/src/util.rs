// SPDX-License-Identifier: MPL-2.0

//! Small filesystem and randomness helpers shared by the CLI and server.

use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch, or zero when the clock is before it.
#[must_use]
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

/// Read `count` bytes from the operating system's random source.
///
/// # Errors
///
/// Returns an error when `/dev/urandom` cannot be opened or read.
pub fn random_bytes(count: usize) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0_u8; count];
    let mut file = fs::File::open("/dev/urandom").map_err(|error| format!("open /dev/urandom: {error}"))?;
    file.read_exact(&mut bytes)
        .map_err(|error| format!("read /dev/urandom: {error}"))?;
    Ok(bytes)
}

/// Random bytes rendered as lowercase hexadecimal.
///
/// # Errors
///
/// Returns an error when the system random source cannot be read.
pub fn random_hex(byte_count: usize) -> Result<String, String> {
    let bytes = random_bytes(byte_count)?;
    let mut rendered = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(rendered, "{byte:02x}");
    }
    Ok(rendered)
}

/// Create the state directory if needed and restrict it to its owner.
///
/// # Errors
///
/// Returns an error when the directory cannot be created or its permissions
/// cannot be tightened.
pub fn ensure_state_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|error| format!("create state directory {}: {error}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("restrict state directory {}: {error}", path.display()))
}

/// Write a file atomically with owner-only permissions.
///
/// The temporary file lives next to the destination so the final rename stays
/// on one filesystem.
///
/// # Errors
///
/// Returns an error when the parent directory, temporary file or rename fails.
pub fn write_private_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    fs::create_dir_all(parent).map_err(|error| format!("create directory {}: {error}", parent.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("{} has no file name", path.display()))?
        .to_string_lossy();
    let temporary = parent.join(format!(".{file_name}.tmp"));
    fs::write(&temporary, contents).map_err(|error| format!("write {}: {error}", temporary.display()))?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("chmod {}: {error}", temporary.display()))?;
    fs::rename(&temporary, path).map_err(|error| format!("replace {}: {error}", path.display()))
}

/// Effective Unix UID of the current process, read from `/proc/self/status`.
///
/// # Errors
///
/// Returns an error when `/proc/self/status` cannot be read or parsed.
pub fn current_euid() -> Result<u32, String> {
    let status = fs::read_to_string("/proc/self/status").map_err(|error| format!("read /proc/self/status: {error}"))?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let effective = rest
                .split_whitespace()
                .nth(1)
                .ok_or_else(|| "malformed /proc/self/status Uid line".to_owned())?;
            return effective
                .parse::<u32>()
                .map_err(|error| format!("parse effective UID: {error}"));
        }
    }
    Err("no Uid line in /proc/self/status".to_owned())
}

/// Ensure the state directory exists and is owned by `euid`, refusing
/// directories owned by another user.
///
/// # Errors
///
/// Returns an error when the path exists with another owner, is not a
/// directory, or cannot be created/checked.
pub fn ensure_owned_state_dir_as(path: &Path, euid: u32) -> Result<(), String> {
    if path.exists() {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("inspect state directory {}: {error}", path.display()))?;
        if !metadata.is_dir() {
            return Err(format!("state path {} is not a directory", path.display()));
        }
        let owner = metadata.uid();
        if owner != euid {
            return Err(format!(
                "state directory {} is owned by uid {owner}, but the current user is uid {euid}; refusing to use it. Run the CLI as the owning user.",
                path.display()
            ));
        }
        let users = path.join("users.json");
        if users.exists() {
            let user_meta =
                fs::symlink_metadata(&users).map_err(|error| format!("inspect {}: {error}", users.display()))?;
            if user_meta.uid() != euid {
                return Err(format!(
                    "{} is owned by uid {}, not uid {euid}; refusing to modify it",
                    users.display(),
                    user_meta.uid()
                ));
            }
        }
    } else {
        ensure_state_dir(path)?;
    }
    Ok(())
}

/// Ensure the state directory exists and belongs to the current effective UID.
///
/// # Errors
///
/// Returns an error when the directory is owned by another user or cannot be
/// accessed.
pub fn ensure_owned_state_dir(path: &Path) -> Result<(), String> {
    ensure_owned_state_dir_as(path, current_euid()?)
}
