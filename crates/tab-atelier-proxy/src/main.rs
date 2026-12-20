// SPDX-License-Identifier: MPL-2.0

//! The proxy service entry point.
//!
//! No CLI: the proxy runs as a Debian service and everything is configured from
//! the web interface.

mod cli;

fn main() {
    if let Err(e) = cli::serve(cli::LISTEN) {
        eprintln!("tab-atelier-proxy: {e}");
        std::process::exit(1);
    }
}
