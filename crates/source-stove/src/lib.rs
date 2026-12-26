// SPDX-License-Identifier: MPL-2.0

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
//! `source-stove` is a repository dashboard with pluggable source providers.
//!
//! It keeps user accounts, source credentials, projects and repository state in
//! a small JSON data directory, serves a Vue/Vite/Bootstrap front end through
//! `tab-atelier-web`, and polls IMAP folders for new repository activity.

pub mod audit;
pub mod auth;
pub mod config;
pub mod data;
pub mod events;
pub mod icons;
pub mod imap;
pub mod openapi;
pub mod providers;
pub mod realtime;
pub mod review;
mod routes;
pub mod server;
pub mod service;
pub mod users;
pub mod util;
pub mod workers;
pub mod workflows;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
