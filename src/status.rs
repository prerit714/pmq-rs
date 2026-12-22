//! `status.json`: what the host is and whether the daemon is alive, for a
//! caller that can only read files.

use std::fs;
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::protocol::STATUS;
use crate::util::parse_rfc3339;

/// A heartbeat older than this means the daemon is not running.
pub const STALE_AFTER: Duration = Duration::from_secs(10);

/// A command that is running now.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunningJob {
    pub id: String,
    pub cmd: String,
    pub bg: bool,
    /// RFC 3339, UTC; when it started.
    pub since: String,
}

/// The content of `status.json`. The daemon replaces the file on every
/// heartbeat and whenever something changes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusFile {
    /// `running` or `stopped`.
    pub state: String,
    /// RFC 3339, UTC; stale by more than 10 s means not running.
    pub heartbeat: String,
    pub pid: u32,
    pub version: String,
    pub started: String,
    pub os: String,
    pub arch: String,
    /// The default shell for commands.
    pub shell: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub shell_version: String,
    /// Where commands run.
    pub cwd: String,
    pub default_timeout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub max_timeout: String,
    /// Default bytes of output in a result line.
    pub max_output: usize,
    /// The most a request may ask for.
    pub max_output_limit: usize,
    /// Background commands that may run at once.
    pub bg_jobs: usize,
    /// Goes up by one on every clean.
    pub epoch: u64,
    /// Commands wait for the operator's approval.
    pub approve: bool,
    pub paused: bool,
    /// Ids of the commands that are running.
    pub running: Vec<String>,
    /// Ids waiting for approval.
    pub pending: Vec<String>,
    pub queued: usize,
    /// The running commands in more detail.
    pub jobs: Vec<RunningJob>,
    /// Names a request may give in `preset`.
    pub presets: Vec<String>,
}

impl StatusFile {
    /// Whether the daemon that wrote this is still serving.
    pub fn alive(&self) -> bool {
        self.state == "running"
            && parse_rfc3339(&self.heartbeat)
                .is_some_and(|beat| SystemTime::now().duration_since(beat).unwrap_or_default() < STALE_AFTER)
    }
}

/// Reads `status.json`, or `None` if there is no readable one.
pub fn read_status(dir: &Path) -> Option<StatusFile> {
    // On Windows the file cannot be opened for the instant the daemon is
    // replacing it, so a failure is only believed after a few tries.
    for attempt in 0..5 {
        match fs::read(dir.join(STATUS)) {
            Ok(data) => {
                if let Ok(status) = serde_json::from_slice(&data) {
                    return Some(status);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(_) => {}
        }
        if attempt < 4 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    None
}
