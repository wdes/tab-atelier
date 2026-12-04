// SPDX-License-Identifier: MPL-2.0

// Integration test crate — `.unwrap()` is idiomatic here (the crate-wide deny
// in Cargo.toml also covers `tests/`, which never sets `cfg(test)`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The .deb we publish must install on every Debian we support, and the one
//! published nightly did not: it declared `libc6 (>= 2.43)` because it was
//! linked on `ubuntu-latest`, which had moved to a glibc newer than anything
//! Debian ships. The floor is a property of the *build machine*, not of the
//! Rust version: `cargo deb` derives `libc6 (>= X)` from the symbol versions
//! the binary needs, and the linker binds e.g. `sinf` to the version of the
//! libc it linked against. Downgrading the compiler does not move it.
//!
//! The fix is to link inside the distribution we ship to, so the workflows
//! build in a `rust:slim-trixie` container. A container job still declares
//! `runs-on`, but that host is only where the container runs: once a job has a
//! `container:`, the package's floor comes from the image, and the runner
//! image stops mattering.
//!
//! These tests are the cheap, offline half of the guard. They fail on the
//! template mistake that caused it (no container, so a floating runner image
//! decides the floor, or a floating compiler), which a workflow edit can
//! otherwise reintroduce with nothing in `cargo test` noticing.
//!
//! The expensive half is `scripts/check-deb-glibc.sh`, which reads the actual
//! built packages in CI; these tests keep its ceiling and its call sites
//! honest.

/// glibc in Debian trixie, the distribution the packages target. A package
/// that needs more than this installs nowhere.
const TRIXIE_GLIBC: &str = "2.41";

/// The build image, and the glibc it links against. Building here makes the
/// floor trixie's own: `libc6 (>= 2.41)`, which is exactly [`TRIXIE_GLIBC`].
const BUILD_IMAGE: &str = "rust:slim-trixie";

/// Images a .deb may be built in or on, and the glibc each provides.
///
/// `ubuntu-latest` is deliberately absent: GitHub moved it to 26.04 (glibc
/// 2.43) with no change on our side, which is the failure this list prevents.
/// The ubuntu entries remain legal only as `runs-on` hosts for jobs that have
/// no container; a job that has one is judged on the container alone.
const ALLOWED_IMAGES: &[(&str, &str)] = &[
    (BUILD_IMAGE, TRIXIE_GLIBC),
    ("debian:trixie-slim", TRIXIE_GLIBC),
    ("ubuntu-22.04", "2.35"),
    ("ubuntu-24.04", "2.39"),
];

/// Workflows that produce or ship .deb packages.
const DEB_WORKFLOWS: &[(&str, &str)] = &[
    ("build.yml", include_str!("../.github/workflows/build.yml")),
    ("release.yml", include_str!("../.github/workflows/release.yml")),
    ("apt-publish.yml", include_str!("../.github/workflows/apt-publish.yml")),
];

/// Naive numeric version compare, enough for `X.Y` glibc versions.
fn version_le(a: &str, b: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> { v.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    let (a, b) = (parse(a), parse(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x < y;
        }
    }
    true
}

/// `runs-on:` values in a workflow, trimmed.
fn runners(workflow: &str) -> Vec<&str> {
    workflow
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("runs-on:")?;
            Some(rest.trim())
        })
        .collect()
}

/// `image:` values of `container:` blocks, trimmed. In these workflows the only
/// `image:` key is a job container's (checked by `only_containers_use_image`),
/// so a plain scan is enough and stays readable.
fn containers(workflow: &str) -> Vec<&str> {
    workflow
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("image:")?;
            Some(rest.trim())
        })
        .collect()
}

fn glibc_of(name: &str) -> &'static str {
    let Some(&(_, glibc)) = ALLOWED_IMAGES.iter().find(|(allowed, _)| *allowed == name) else {
        panic!(
            "`{name}` is not a known build image. A package built there \
             demands that image's glibc at install time; if it is <= \
             trixie's {TRIXIE_GLIBC}, add it to ALLOWED_IMAGES with its \
             glibc version, otherwise do not build .debs there."
        )
    };
    glibc
}

#[test]
fn every_deb_is_linked_inside_the_distribution_we_ship_to() {
    // A container decides the floor; without one the runner does, and runner
    // images float. So: build in the container, and keep every image (of
    // either kind) at or below trixie's glibc.
    for (name, workflow) in DEB_WORKFLOWS {
        let containers = containers(workflow);
        assert!(
            !containers.is_empty(),
            "{name} builds .debs on a runner image, so the package's glibc \
             floor follows whatever `runs-on` resolves to. Build it in \
             `{BUILD_IMAGE}` instead."
        );
        for image in containers {
            let glibc = glibc_of(image);
            assert!(
                version_le(glibc, TRIXIE_GLIBC),
                "{name} builds in `{image}` (glibc {glibc}), newer than trixie's \
                 {TRIXIE_GLIBC}: the .deb would not install there"
            );
        }

        let runners = runners(workflow);
        assert!(!runners.is_empty(), "{name} has a job with no runner");
        for image in runners {
            // Hosts still have to be sane (a container job is launched by a
            // runner), but they no longer set the floor when a container is
            // present, which the assertion above guarantees.
            let glibc = glibc_of(image);
            assert!(
                version_le(glibc, TRIXIE_GLIBC),
                "{name} runs on `{image}` (glibc {glibc}), newer than trixie's \
                 {TRIXIE_GLIBC}"
            );
        }
    }
}

#[test]
fn only_containers_use_the_image_key() {
    // `containers()` scans for `image:`; that is only sound while no other
    // step or service uses the key. This keeps the parser honest.
    for (name, workflow) in DEB_WORKFLOWS {
        let image_lines = workflow.lines().filter(|l| l.trim().starts_with("image:")).count();
        assert_eq!(
            image_lines,
            containers(workflow).len(),
            "{name}: the `image:` scan missed a line"
        );
    }
}

#[test]
fn the_guard_ceiling_matches_the_debian_we_ship_to() {
    // The script's default is what CI enforces; if the two drift, either CI
    // lets a too-new package through or rejects a fine one.
    let script = include_str!("../scripts/check-deb-glibc.sh");
    let ceiling = script
        .split("DEB_GLIBC_CEILING:-")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("scripts/check-deb-glibc.sh must default DEB_GLIBC_CEILING");
    assert_eq!(
        ceiling, TRIXIE_GLIBC,
        "the guard's ceiling and the test's trixie version disagree"
    );
}

#[test]
fn every_deb_workflow_runs_the_guard() {
    // The container makes the floor predictable; running the script catches
    // the case the container cannot (a dependency that links a newer symbol
    // set on its own).
    for (name, workflow) in DEB_WORKFLOWS {
        assert!(
            workflow.contains("scripts/check-deb-glibc.sh"),
            "{name} builds .debs without running scripts/check-deb-glibc.sh"
        );
    }
}

#[test]
fn the_compiler_is_pinned_in_every_deb_workflow() {
    // A floating `@stable` is the second way to raise the floor without a diff
    // that looks like it: a new rustc can reference libc symbols that did not
    // exist when the floor was chosen.
    let mut versions = Vec::new();
    for &(name, workflow) in DEB_WORKFLOWS {
        let lines: Vec<&str> = workflow.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let is_action = line.trim_start().starts_with("uses: dtolnay/rust-toolchain");
            if !is_action {
                continue;
            }
            let pinned = lines[i + 1..lines.len().min(i + 5)]
                .iter()
                .any(|l| l.trim_start().starts_with("toolchain:"));
            assert!(
                pinned,
                "{name}:{}: rust-toolchain is used without an explicit \
                 `toolchain:` pin",
                i + 1
            );
        }
        if let Some(v) = workflow.lines().find_map(|l| l.trim().strip_prefix("RUST_VERSION:")) {
            versions.push((name, v.trim().trim_matches('"')));
        }
    }
    // Missing pins must not read as "nothing to disagree with": every workflow
    // that builds a package declares the compiler it used.
    for (name, version) in &versions {
        assert!(!version.is_empty(), "{name} declares an empty RUST_VERSION");
    }
    let pinned_in: Vec<&str> = versions.iter().map(|(name, _)| *name).collect();
    for &(name, _) in DEB_WORKFLOWS {
        assert!(
            pinned_in.contains(&name),
            "{name} builds .debs but never declares RUST_VERSION"
        );
    }
    let first = versions.first().map(|(_, version)| *version);
    for (name, version) in &versions {
        assert_eq!(
            Some(*version),
            first,
            "{name} pins a different compiler than {}; the package CI tests is \
             then not the package CI ships",
            versions.first().map_or(*name, |(n, _)| n)
        );
    }
}
