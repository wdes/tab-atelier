// SPDX-License-Identifier: MPL-2.0

//! Standalone Source Stove workflow worker.

use std::path::PathBuf;

use clap::Parser;
use source_stove::config::{resolve_state_dir, resolve_worker_socket};
use source_stove::workers::{default_worker_id, run_worker_client_loop};

#[derive(Parser)]
#[command(name = "source-stove-worker", version, about = "Source Stove workflow worker")]
struct Cli {
    /// Path to the service workflow Unix socket.
    #[arg(long, env = "SOURCE_STOVE_WORKER_SOCKET")]
    socket: Option<PathBuf>,
    /// Stable worker identifier.
    #[arg(long, env = "SOURCE_STOVE_WORKER_ID")]
    id: Option<String>,
    /// Display name shown in the worker pool.
    #[arg(long, env = "SOURCE_STOVE_WORKER_NAME")]
    name: Option<String>,
}

fn main() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).try_init();
    let cli = Cli::parse();
    let socket = cli.socket.unwrap_or_else(|| {
        let state = resolve_state_dir(None);
        resolve_worker_socket(&state)
    });
    let worker_id = cli
        .id
        .unwrap_or_else(|| default_worker_id().unwrap_or_else(|_| format!("worker-{}", std::process::id())));
    let name = cli.name.unwrap_or_else(|| worker_id.clone());
    println!("source-stove-worker {worker_id} connecting to {}", socket.display());
    run_worker_client_loop(&socket, &worker_id, &name);
}
