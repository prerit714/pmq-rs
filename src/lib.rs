//! pmq-rs runs shell commands requested through a JSONL file and appends
//! their results to another. See README.md, or run `pmq-rs docs`.

pub mod cli;
pub mod client;
pub mod daemon;
pub mod job;
pub mod logging;
pub mod mcp;
pub mod platform;
pub mod presets;
pub mod protocol;
pub mod serve;
pub mod shell;
pub mod status;
pub mod tui;
pub mod util;

/// The complete documentation, printed by `pmq-rs docs`.
pub const DOCS: &str = include_str!("../README.md");
