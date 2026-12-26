//! Core library shared by the `baton` CLI and its MCP server.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod changes;
pub mod config;
pub mod doctor;
pub mod git;
pub mod init;
pub mod memory;
pub mod process;
pub mod redact;
pub mod server;
pub mod status;
pub mod store;
pub mod summary;
pub mod text;
pub mod trust;
pub mod verify;
pub mod watcher;
