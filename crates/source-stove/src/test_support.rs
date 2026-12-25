// SPDX-License-Identifier: MPL-2.0

//! Shared test fixtures (unit and integration tests).

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::server::AppState;

/// A temporary directory removed when dropped.
pub struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    /// Create a uniquely named scratch directory.
    pub fn new(name: &str) -> Self {
        let unique = crate::util::random_hex(6).expect("random suffix");
        let path = std::env::temp_dir().join(format!("source-stove-{name}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Self { path }
    }

    /// The directory path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Build an app state backed by a scratch directory and a tiny web root.
pub fn test_app(name: &str) -> (ScratchDir, Arc<AppState>) {
    let dir = ScratchDir::new(name);
    let web_root = dir.path().join("web");
    std::fs::create_dir_all(&web_root).expect("create web root");
    std::fs::write(web_root.join("index.html"), "<html><body>test ui</body></html>").expect("write index");
    let state = AppState::new(dir.path().join("state"), web_root).expect("state");
    (dir, Arc::new(state))
}
