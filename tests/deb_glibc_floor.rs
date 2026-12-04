// SPDX-License-Identifier: MPL-2.0

// Integration test crate — `.unwrap()` is idiomatic here (the crate-wide deny
// in Cargo.toml also covers `tests/`, which never sets `cfg(test)`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The .deb we publish must install on every Debian we support, and one
//! nightly did not: it declared `libc6 (>= 2.43)` because it was linked on
//! `ubuntu-latest`, which had moved to a glibc newer than anything Debian
//! ships. The floor is a property of the *build machine*, not of the Rust
//! version — `cargo deb` derives `libc6 (>= X)` from the symbol versions the
//! binary needs, and the linker binds libm float functions to the version of
//! the libc it linked against. Downgrading the compiler does not move it.
//!
//! So the policy is data, not prose in a workflow: `scripts/libc-floor.conf`
//! states the ceiling and the images allowed to link packages. This test holds
//! that data to what we ship (trixie's glibc) and holds the scripts that
//! consume it to that same file.
//!
//! Deliberately reads nothing under `.github/`. That directory is
//! `export-ignore`d, and for good reason: `actions/checkout` falls back to
//! GitHub's REST tarball when the job container has no git, and that tarball is
//! `git archive` output. A test that read the workflow files compiled fine in
//! every clone and broke the moment it ran in the containerised build. What CI
//! actually needs to verify is the environment it is standing in, which
//! `scripts/check-build-env.sh` does at run time, and the artifact it produced,
//! which `scripts/check-deb-glibc.sh` does.

/// The floor file, and the two scripts that must agree with it.
const FLOOR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/libc-floor.conf");
const ARTIFACT_CHECK: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/check-deb-glibc.sh");
const ENV_CHECK: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/check-build-env.sh");

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
}

/// `KEY="value"` out of the shell-style floor file.
fn value(conf: &str, key: &str) -> String {
    conf.lines()
        .find_map(|line| {
            let line = line.trim();
            if line.starts_with('#') {
                return None;
            }
            let rest = line.strip_prefix(key)?.strip_prefix('=')?;
            Some(rest.trim().trim_matches('"').to_string())
        })
        .unwrap_or_else(|| panic!("scripts/libc-floor.conf does not define {key}"))
}

/// Naive numeric compare, enough for `X.Y` glibc versions.
fn version_gt(a: &str, b: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> { v.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    let (a, b) = (parse(a), parse(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// `image=glibc` entries from the floor file.
fn build_images(conf: &str) -> Vec<(String, String)> {
    let raw = value(conf, "DEB_BUILD_IMAGES");
    raw.split_whitespace()
        .map(|entry| {
            let (image, glibc) = entry
                .split_once('=')
                .unwrap_or_else(|| panic!("DEB_BUILD_IMAGES entry `{entry}` is not image=glibc"));
            (image.to_string(), glibc.to_string())
        })
        .collect()
}

#[test]
fn the_ceiling_is_the_debian_we_actually_ship_to() {
    let conf = read(FLOOR);
    let ceiling = value(&conf, "DEB_GLIBC_CEILING");
    // Bump this when we move to a newer Debian, in the same commit as the conf:
    // two sources that must agree, because a silently stale one either lets a
    // too-new package through or rejects a fine one.
    assert_eq!(
        ceiling, "2.41",
        "the ceiling moved; update this test to the new Debian's glibc so the \
         number is a deliberate decision rather than an edit"
    );
}

#[test]
fn every_allowed_image_can_install_on_the_ceiling() {
    let conf = read(FLOOR);
    let ceiling = value(&conf, "DEB_GLIBC_CEILING");
    let images = build_images(&conf);
    assert!(
        images.iter().any(|(image, _)| image == "rust:slim-trixie"),
        "the trixie container is the one that fixes the floor; it must stay allowed"
    );
    for (image, glibc) in images {
        assert!(
            !version_gt(&glibc, &ceiling),
            "`{image}` provides glibc {glibc}, above the ceiling {ceiling} \
             (Debian trixie): packages linked there would not install"
        );
    }
}

#[test]
fn the_artifact_check_consumes_the_floor_file() {
    // A hardcoded ceiling in the script would drift from the conf the moment
    // one is edited, and the script is the thing CI actually enforces.
    let script = read(ARTIFACT_CHECK);
    assert!(
        script.contains("libc-floor.conf"),
        "scripts/check-deb-glibc.sh must source scripts/libc-floor.conf"
    );
    assert!(
        script.contains("DEB_GLIBC_CEILING:?"),
        "scripts/check-deb-glibc.sh must refuse to run without a ceiling"
    );
    // It must also read both halves: what apt enforces, and what the binary
    // really needs. Checking only the control file would verify cargo-deb's
    // arithmetic rather than the linkage.
    assert!(script.contains("Depends:"), "the declared floor is not checked");
    assert!(script.contains("GLIBC_"), "the symbols actually needed are not checked");
}

#[test]
fn the_env_check_measures_this_machine() {
    // The regression was a runner silently moving to a newer glibc. A check
    // that reads /etc/os-release alone would believe a codename over the libc
    // that does the linking, so the loader is what must be consulted.
    let script = read(ENV_CHECK);
    assert!(
        script.contains("ldd --version"),
        "scripts/check-build-env.sh must read the glibc version from the loader"
    );
    assert!(
        script.contains("libc-floor.conf"),
        "scripts/check-build-env.sh must source scripts/libc-floor.conf"
    );
}

#[test]
fn the_archived_tree_carries_what_ci_needs() {
    // The trap that broke the build: `actions/checkout` falls back to GitHub's
    // REST tarball when the job container has no git, and that tarball is
    // `git archive` output, so every `export-ignore` path is simply absent.
    //
    // The primary assertion is therefore the direct one: the guard's inputs are
    // readable from THIS checkout. That holds in a clone and in a tarball
    // alike, and it is the property we actually care about - if any input were
    // export-ignored, this read would fail rather than a policy file reporting
    // on itself.
    for path in [
        FLOOR,
        ARTIFACT_CHECK,
        ENV_CHECK,
        // Not part of the packaging guard, but the same class of input: a file
        // the build reads. Rustfmt's width lives here, so a checkout without it
        // reformats the tree to the default 100 columns and `cargo fmt --check`
        // fails on code nobody touched. That is exactly what happened when CI
        // fell back to a tarball.
        concat!(env!("CARGO_MANIFEST_DIR"), "/rustfmt.toml"),
    ] {
        let _ = read(path);
    }

    // `.gitattributes` is itself `export-ignore`, so it is legitimately missing
    // in the tarball checkout. Inspect the exclusions only where the file
    // exists, instead of making the test depend on the thing it polices.
    let attrs_path = concat!(env!("CARGO_MANIFEST_DIR"), "/.gitattributes");
    let Ok(attrs) = std::fs::read_to_string(attrs_path) else {
        return; // tarball checkout: the readable-inputs check above is the proof
    };
    let ignored: Vec<&str> = attrs
        .lines()
        .filter(|line| line.trim_end().ends_with("export-ignore"))
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    for dir in [".claude/", ".github/"] {
        assert!(
            ignored.contains(&dir),
            "{dir} should stay export-ignored: a GitHub tarball checkout drops \
             it, so anything under it must not be a build input"
        );
    }
    for path in [
        "scripts/libc-floor.conf",
        "scripts/check-deb-glibc.sh",
        "scripts/check-build-env.sh",
    ] {
        assert!(
            !ignored.iter().any(|dir| path.starts_with(dir)),
            "{path} is an input of the packaging guard but sits under an \
             export-ignored path"
        );
    }
}
