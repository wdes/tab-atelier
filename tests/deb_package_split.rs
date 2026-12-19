// SPDX-License-Identifier: MPL-2.0

// Integration test crate — `.unwrap()` is idiomatic here (the crate-wide deny
// in Cargo.toml also covers `tests/`, which never sets `cfg(test)`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

//! `catbus-agent` is its own Debian package, and the two app packages depend on
//! it instead of bundling the binary.
//!
//! These assert the manifests, offline. `scripts/check-deb-split.sh` asserts
//! the built packages; this catches a manifest mistake before a 20-minute CI
//! run, which is the failure mode that matters: a `cargo deb` that quietly
//! re-bundles the binary produces a package apt refuses to install over the
//! previous one.
//!
//! Reads only tracked, non-`export-ignore` files. `.github/` is deliberately
//! never read - a GitHub tarball checkout does not contain it (see
//! `tests/deb_glibc_floor.rs` for the whole story).

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
const AGENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/crates/catbus-agent/Cargo.toml");
const DOCS_LIST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/packaging/docs.list");
const PACKAGE_DEB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/package-deb.sh");

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
}

#[test]
fn the_app_packages_do_not_ship_the_agent_binary() {
    let root = read(ROOT);
    assert!(
        !root.contains("[\"target/release/catbus-agent\""),
        "an app package still bundles catbus-agent; it must depend on the package instead"
    );
    // Both debs (gui and the headless variant) must pull it in.
    let depends: Vec<&str> = root
        .lines()
        .filter_map(|line| line.trim().strip_prefix("depends = "))
        .collect();
    assert_eq!(depends.len(), 2, "expected exactly two deb depends lines");
    for line in depends {
        assert!(
            line.contains("catbus-agent"),
            "an app package does not depend on catbus-agent: {line}"
        );
    }
}

#[test]
fn the_app_packages_still_exclude_each_other() {
    // The reason changed, not the outcome: they share pi-extension.js, the
    // /etc config files and the single-instance lock.
    let root = read(ROOT);
    assert_eq!(
        root.matches("conflicts = \"tab-atelier-headless\"").count(),
        1,
        "the gui package must still conflict with the headless one"
    );
    assert_eq!(
        root.matches("conflicts = \"tab-atelier\"").count(),
        1,
        "the headless package must still conflict with the gui one"
    );
}

#[test]
fn the_agent_package_declares_what_it_needs() {
    let agent = read(AGENT);
    for needle in [
        "[package.metadata.deb]",
        "name = \"catbus-agent\"",
        "section = \"utils\"",
        "priority = \"optional\"",
        "[\"target/release/catbus-agent\", \"/usr/bin/\", \"755\"]",
        "depends = \"$auto, libgcc-s1\"",
        "replaces = \"tab-atelier, tab-atelier-headless\"",
        "docs/catbus-cache.md",
        "examples/tools.json",
    ] {
        assert!(agent.contains(needle), "agent manifest is missing {needle}");
    }
    // The Arch packages ship the same documents as the deb.
    for pkgbuild in ["packaging/arch/PKGBUILD", "packaging/arch/PKGBUILD.git"] {
        assert!(
            read(pkgbuild).contains("docs/catbus-cache.md"),
            "{pkgbuild} does not install the cache document"
        );
    }
    // It owns a binary, not a service.
    assert!(!agent.contains("systemd-units"));
    assert!(!agent.contains("maintainer-scripts"));
}

#[test]
fn the_breaks_bound_cannot_hit_the_new_app_packages() {
    // 0.7.0~nightly... sorts ABOVE 0.7.0~, so a bound of (<< 0.7.0) would match
    // the new app package that depends on the agent, and apt would drop one of
    // them. The bound must end in `~`.
    let agent = read(AGENT);
    let breaks = agent
        .lines()
        .find(|line| line.trim_start().starts_with("breaks = "))
        .expect("the agent must declare Breaks on the old app packages");
    assert!(
        breaks.contains("0.7.0~"),
        "Breaks must be bounded below 0.7.0~, not 0.7.0: {breaks}"
    );
    assert!(
        !breaks.contains("(<< 0.7.0),") && !breaks.trim_end().ends_with(')'),
        "a Breaks ending at 0.7.0 would match the new nightly app: {breaks}"
    );
}

#[test]
fn every_package_reports_one_version() {
    let version = |body: &str| -> String {
        body.lines()
            .find_map(|line| line.trim().strip_prefix("version = "))
            .map(|v| v.trim_matches('"').to_owned())
            .expect("a version line")
    };
    assert_eq!(
        version(&read(ROOT)),
        version(&read(AGENT)),
        "the app and the agent must ship as the same version; the app debs pin \
         `catbus-agent (>= X~)` and the release tag names one number"
    );
}

#[test]
fn the_agent_handbook_moved_with_it() {
    // tools.json is the agent's example config and now ships in its package.
    // Leaving it in docs.list would put it in both app packages, where it
    // documents a binary they no longer ship.
    assert!(
        !read(DOCS_LIST).contains("crates/catbus-agent/examples/tools.json"),
        "tools.json must not be in the app packages' doc list"
    );
    assert!(
        read(AGENT).contains("examples/tools.json"),
        "the agent package must ship its own example config"
    );
}

#[test]
fn the_local_build_script_builds_both() {
    // After the split, `cargo deb -p tab-atelier` alone yields a package apt
    // cannot install. The convenience script has to build the pair.
    assert!(
        read(PACKAGE_DEB).contains("cargo deb -p catbus-agent"),
        "scripts/package-deb.sh must build the agent package too"
    );
}
