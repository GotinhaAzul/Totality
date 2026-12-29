//! Totality: a local-first agent harness for coding and security work.
//!
//! The library exposes the harness core for embedding and forking. The binary
//! in `main.rs` is a thin wrapper.

mod acp;
pub mod agent;
pub mod app;
mod bonk;
mod changes;
pub mod cli;
pub mod config;
pub mod context;
mod doctor;
mod events;
mod external;
mod git;
mod hooks;
mod host;
mod html_text;
mod init;
mod json_store;
pub mod mcp;
mod media;
pub mod paths;
pub mod platform;
pub mod policy;
pub mod provenance;
pub mod provider;
mod sandbox;
mod sanitize;
pub mod security;
mod serve;
pub mod session;
mod settings;
pub mod skills;
mod text;
pub mod tools;
mod turn_text;
pub mod ui;
mod verify_setup;
pub mod workflows;

pub use agent::{Core, run_turn};
pub use config::Config;
/// Native PCM/device and explicit local-file helpers for embedding clients.
/// These do not call a model; use the realtime provider/harness separately.
pub use media::{audio as omni_audio, realtime_files as omni_media};
pub use paths::Paths;
pub use provider::{OpenAiCompatProvider, Provider};
pub use session::Session;
pub use tools::{Tool, ToolContext, ToolRegistry, ToolResult};
