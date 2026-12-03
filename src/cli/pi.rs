// SPDX-License-Identifier: MPL-2.0

//! `tab-atelier pi [ARGS…]` — a thin launcher for the `pi` coding agent.
//!
//! Claude is wired into a tab by managed hook settings; `pi` has no such
//! system-wide file, and it ignores `ANTHROPIC_BASE_URL`, so both halves of
//! "behave like a claude tab" live in one extension we ship and hand to pi on
//! the command line (see `assets/pi-extension.js`):
//!
//! 1. **status hooks** — pi reports thinking/waiting, its session id and the
//!    submitted prompt over `set-status`/`set-context`, so the tab gets the
//!    LED, the hover label and `--session` auto-resume like a claude tab.
//! 2. **gateway** — when `ANTHROPIC_BASE_URL` is set (relay mode exports it in
//!    every tab, and a per-tab env can point it at `tab-atelier-proxy`), pi's
//!    built-in `anthropic` provider is redirected there.
//!
//! Every argument passes through verbatim, so `tab-atelier pi --session <id>`
//! resumes a session exactly like `pi --session <id>`.

use std::path::PathBuf;

/// Where the extension lands in an installed package.
const INSTALLED: &str = "/usr/share/tab-atelier/pi-extension.js";
/// Development fallback: the asset in the tree the binary was built from.
const IN_TREE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/pi-extension.js");

/// Exec `pi` with the tab-atelier extension loaded.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    let pre = extension_path().map_or_else(
        || {
            eprintln!(
                "tab-atelier pi: extension not found (looked for {INSTALLED}); \
                 running pi without tab integration — no status LED, no resume"
            );
            Vec::new()
        },
        |path| vec!["--extension".to_string(), path.display().to_string()],
    );
    super::agent::exec_program("pi", &pre, args)
}

/// Resolve the bridge extension: explicit override, install, then the tree.
fn extension_path() -> Option<PathBuf> {
    if let Ok(over) = std::env::var("TAB_ATELIER_PI_EXTENSION") {
        let path = PathBuf::from(over);
        if path.is_file() {
            return Some(path);
        }
    }
    [PathBuf::from(INSTALLED), PathBuf::from(IN_TREE)]
        .into_iter()
        .find(|path| path.is_file())
}
