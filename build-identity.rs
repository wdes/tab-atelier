// SPDX-License-Identifier: MPL-2.0

// The build identity every binary in this workspace reports.
//
// Included by each crate's `build.rs` rather than copied into it, because what
// counts as "this build" has to be one answer: two binaries compiled from the
// same commit must not disagree about which commit that was, and the only thing
// the string is for is telling whether two builds are the same. A second copy of
// this logic is a second chance to drift.
//
// Written as `//` comments rather than `//!` because `include!` splices this in
// below the includer's own documentation, where an inner doc comment is not
// allowed.
//
// Identity is picked in this order:
//   1. `git rev-parse --short=12 HEAD` — 12-char hex, e.g. `07c49210abcd`
//   2. UNIX timestamp at compile time, formatted as `t<secs>`,
//      e.g. `t1717590000`. Used when no `.git/` is present (source
//      tarball builds).
//   3. The literal `"unknown"`, only if even `SystemTime::now()` fails
//      (genuinely bizarre clock state).
//
// The timestamp fallback rather than a constant string is deliberate: a tarball
// user who unpacks a new release sees fresh mtimes, so cargo re-runs the build
// script and the identity changes. A constant would report `unknown` for every
// tarball build, and anything comparing two builds would stop seeing upgrades.

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// The identity string for this build, as described at the top of the file.
fn build_identity() -> String {
    // 12 hex characters is enough entropy to disambiguate any two builds in this
    // repository's lifetime and short enough to read at a glance in logs.
    Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            // The `t` prefix distinguishes a timestamp from a git hash at a
            // glance, so logs are never ambiguous about which they are reading.
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| format!("t{}", d.as_secs()))
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// Date of this build in UTC, `YYYY-MM-DD` (honouring `SOURCE_DATE_EPOCH`).
fn build_date() -> String {
    let secs = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs()))
        .unwrap_or(0);
    // Civil-from-days (Howard Hinnant's algorithm): no dependency needed in a
    // build script for one date.
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Emit the identity to cargo, and watch the file that changes when HEAD moves.
///
/// `git_head_log` is the path to `.git/logs/HEAD` **relative to the package that
/// includes this file**, which is why it is a parameter rather than a constant: a
/// crate is not always at the repository root, and cargo resolves the path
/// against the package root. A wrong path is silent — cargo ignores one that does
/// not exist — so the hash would freeze at whatever the first build saw, which is
/// the one failure this directive exists to prevent.
fn emit_build_hash(git_head_log: &str) {
    println!("cargo:rustc-env=BUILD_HASH={}", build_identity());
    // Re-run when HEAD moves: a commit on the current branch, or a checkout to
    // another one. `.git/logs/HEAD` is the cheapest watcher that catches both —
    // every commit and every branch switch appends a line — where watching
    // `.git/HEAD` alone would miss ordinary commits, because that file just holds
    // `ref: refs/heads/main` and does not change.
    //
    // Harmless on the no-git path: the file does not exist, so it never fires and
    // the identity stays pinned to the unpack time, which is what a tarball wants.
    println!("cargo:rerun-if-changed={git_head_log}");
    println!("cargo:rerun-if-env-changed=BUILD_HASH");
}

/// Stage the rendered `OpenAPI` document under its versioned name so the
/// package globs ship exactly one file: `tab-atelier-<hash>-<date>-openapi.yml`.
///
/// `asset` and `dist_dir` are relative to the including package, like
/// `git_head_log`. The document itself is generated code (see
/// `src/api/spec.rs`); the build only names it for the package that ships it.
/// A previous name is removed so a rebuild on a new date or commit never leaves
/// two matches for the packaging glob.
fn install_openapi_doc(asset: &str, dist_dir: &str) {
    println!("cargo:rerun-if-changed={asset}");
    let Ok(bytes) = std::fs::read(asset) else {
        return;
    };
    let name = format!("tab-atelier-{}-{}-openapi.yml", build_identity(), build_date());
    let dir = std::path::Path::new(dist_dir);
    let _ = std::fs::create_dir_all(dir);
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if file_name.starts_with("tab-atelier-") && file_name.ends_with("-openapi.yml") && file_name != name {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let target = dir.join(&name);
    if std::fs::read(&target).ok().as_deref() != Some(bytes.as_slice()) {
        let _ = std::fs::write(&target, &bytes);
    }
}
