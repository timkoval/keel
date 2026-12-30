//! SQLite schema, item and job transitions, and the local daemon.
//! The CLI talks to the daemon over a Unix socket. It does not open the database.
//! The document port is GET-only.

pub(crate) mod adapters;
pub(crate) mod ask;
pub(crate) mod calendar;
pub(crate) mod claim;
pub mod cli;
pub(crate) mod config;
pub(crate) mod daemon;
pub mod db;
pub(crate) mod doctor;
pub(crate) mod git;
pub(crate) mod herdr;
pub(crate) mod http;
pub(crate) mod intake;
pub(crate) mod mcp;
pub(crate) mod orchestrator_bridge;
pub(crate) mod md;
pub(crate) mod proc;
pub(crate) mod project;
pub(crate) mod pr;
pub(crate) mod psinfo;
pub(crate) mod render;
pub mod state;
pub mod remote;
pub mod artifacts;
pub mod firmware;
pub mod wire_client;
pub mod serial;
pub mod flash;
pub(crate) mod teams;
pub(crate) mod tui;

pub use db::{open, Error, Result};
