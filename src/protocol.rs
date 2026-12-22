//! The file protocol: names, request and result shapes, statuses.
//!
//! The protocol is called pmq and its folder is `.pmq/`; this program,
//! pmq-rs, is one implementation of it.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// File names inside the pmq folder.
pub const INBOX: &str = "inbox.jsonl";
pub const OUTBOX: &str = "outbox.jsonl";
pub const LOG: &str = "pmq.log";
pub const STATUS: &str = "status.json";
pub const LOCK: &str = "daemon.lock";
pub const HELPER: &str = "pmq.sh";
pub const PRESETS: &str = "presets.json";
/// `<name>.log` (live output), `<name>.json` (final result) and, for a
/// request that carries a script, `<name>.script.*`.
pub const JOBS: &str = "jobs";
/// One folder per clean.
pub const ARCHIVE: &str = "archive";

/// The largest script a request may carry.
pub const MAX_SCRIPT: usize = 1 << 20;

/// The state of a request.
///
/// `Pending` and `Started` are progress lines in the outbox. `Queued` is
/// never written: it is a request that has been read and is waiting its turn.
/// Every id ends with exactly one of the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    /// Waiting for the operator's approval.
    Pending,
    /// Running now.
    Started,
    /// Exit code 0.
    Done,
    /// Non-zero exit code, could not start, or bad options.
    Failed,
    /// Killed after its time limit.
    Timeout,
    /// The daemon stopped or died mid-command.
    Interrupted,
    /// Stopped by a cancel request or the operator.
    Cancelled,
    /// Refused by the operator; never started.
    Rejected,
}

impl Status {
    pub fn is_final(self) -> bool {
        !matches!(self, Status::Queued | Status::Pending | Status::Started)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Pending => "pending",
            Status::Started => "started",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Timeout => "timeout",
            Status::Interrupted => "interrupted",
            Status::Cancelled => "cancelled",
            Status::Rejected => "rejected",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A missing field and an explicit `null` both mean "not given".
fn absent_or<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// `"preset":"ci"` and `"preset":["ci","quiet-npm"]` are both accepted.
fn one_or_many<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(OneOrMany::One(name)) => vec![name],
        Some(OneOrMany::Many(names)) => names,
    })
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

/// What a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Run a command or a script.
    Command,
    Cancel,
    Clean,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Command => "cmd",
            Kind::Cancel => "cancel",
            Kind::Clean => "clean",
        }
    }
}

/// One line of `inbox.jsonl`. `id` is required, together with exactly one of
/// `cmd`, `script`, `cancel` and `clean`. Everything else is optional.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Request {
    #[serde(deserialize_with = "absent_or")]
    pub id: String,

    /// A command line for the shell.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "String::is_empty")]
    pub cmd: String,
    /// The text of a script. The daemon writes it to a file and runs the
    /// shell on that file, so nothing in it needs quoting.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "String::is_empty")]
    pub script: String,
    /// Arguments for the script.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Run beside the queue instead of in it.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "is_false")]
    pub bg: bool,
    /// A duration such as `90s`.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "String::is_empty")]
    pub timeout: String,
    /// Relative to the daemon's directory, or absolute.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// Added to the daemon's environment.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Named sets of environment variables, applied before `env`.
    #[serde(deserialize_with = "one_or_many", skip_serializing_if = "Vec::is_empty")]
    pub preset: Vec<String>,
    /// sh, bash, powershell, pwsh or cmd.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "String::is_empty")]
    pub shell: String,
    /// Bytes of output kept in the result line.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "is_zero")]
    pub max_output: i64,
    /// Text fed to the command's standard input.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "String::is_empty")]
    pub stdin: String,
    /// Also return stdout and stderr separately.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "is_false")]
    pub split: bool,

    /// Cancel the request with this id.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "String::is_empty")]
    pub cancel: String,

    /// Archive the inbox, the outbox and the job files, and start empty.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "is_false")]
    pub clean: bool,
    /// Clean even if requests are running or queued.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "is_false")]
    pub force: bool,
    /// Delete instead of archiving.
    #[serde(deserialize_with = "absent_or", skip_serializing_if = "is_false")]
    pub purge: bool,
}

impl Request {
    /// What the request asks for, or `None` if it is not valid.
    pub fn kind(&self) -> Option<Kind> {
        let mut found = Vec::with_capacity(1);
        if !self.cmd.is_empty() {
            found.push(Kind::Command);
        }
        if !self.script.is_empty() {
            found.push(Kind::Command);
        }
        if !self.cancel.is_empty() {
            found.push(Kind::Cancel);
        }
        if self.clean {
            found.push(Kind::Clean);
        }
        if self.id.is_empty() || found.len() != 1 {
            return None;
        }
        found.pop()
    }

    /// Everything besides the command that changes how it runs, one line
    /// each: what a person must see before approving the request.
    pub fn options(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut add = |name: &str, value: String| lines.push(format!("{name:<8} {value}"));
        if !self.shell.is_empty() {
            add("shell", self.shell.clone());
        }
        if !self.cwd.is_empty() {
            add("cwd", self.cwd.clone());
        }
        if !self.preset.is_empty() {
            add("preset", self.preset.join(", "));
        }
        for (name, value) in &self.env {
            add("env", format!("{name}={value}"));
        }
        if !self.args.is_empty() {
            add("args", format!("{:?}", self.args));
        }
        if !self.timeout.is_empty() {
            add("timeout", self.timeout.clone());
        }
        if !self.stdin.is_empty() {
            add("stdin", format!("{} bytes", self.stdin.len()));
        }
        lines
    }

    /// One line that says what the request does, for lists and logs.
    pub fn summary(&self) -> String {
        match self.kind() {
            Some(Kind::Cancel) => format!("cancel {}", self.cancel),
            Some(Kind::Clean) => "clean".to_string(),
            _ if !self.script.is_empty() => {
                let first = self
                    .script
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !line.starts_with('#'))
                    .unwrap_or("");
                let more = if self.script.trim().lines().count() > 1 { " …" } else { "" };
                format!("[script] {first}{more}")
            }
            _ => self.cmd.clone(),
        }
    }
}

/// An outbox line written before the final one: `pending` while a request
/// waits for approval, `started` when its command begins. An id that has a
/// `started` line is never run again, whatever happens next.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Progress {
    pub id: String,
    pub status: Status,
    /// Live output, relative to the pmq folder.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_file: String,
    pub time: String,
}

/// The final outbox line for an id. The same JSON is written to
/// `jobs/<name>.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobResult {
    pub id: String,
    pub status: Status,
    /// -1 when there is no exit code (killed, never started).
    #[serde(default)]
    pub exit: i32,
    #[serde(default)]
    pub duration_ms: u64,
    /// stdout and stderr combined, valid UTF-8, bounded.
    #[serde(default)]
    pub output: String,
    /// `output` is a head and a tail of the full output.
    #[serde(default)]
    pub truncated: bool,
    /// Size of the full output.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub output_bytes: u64,
    /// Full output, relative to the pmq folder.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_file: String,
    /// Only for a request with `split`: what went to stdout, bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    /// Only for a request with `split`: what went to stderr, bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    /// RFC 3339, UTC; when the line was written.
    #[serde(default)]
    pub time: String,
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl JobResult {
    /// A result for a request that did not produce an exit code.
    pub fn without_exit(id: &str, status: Status, message: &str) -> JobResult {
        JobResult {
            id: id.to_string(),
            status,
            exit: -1,
            duration_ms: 0,
            output: format!("pmq: {message}\n"),
            truncated: false,
            output_bytes: 0,
            output_file: String::new(),
            stdout: None,
            stderr: None,
            time: String::new(),
        }
    }
}

/// The fields of an outbox line that describe an id, without its output.
/// Reading only these keeps a restart fast however much output was recorded.
#[derive(Clone, Debug, Deserialize)]
pub struct OutboxEntry {
    pub id: String,
    pub status: Status,
    #[serde(default)]
    pub exit: i32,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub output_file: String,
    #[serde(default)]
    pub time: String,
}

fn reserved_windows_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name);
    if matches!(base, "con" | "prn" | "aux" | "nul") {
        return true;
    }
    let bytes = base.as_bytes();
    bytes.len() == 4 && (base.starts_with("com") || base.starts_with("lpt")) && bytes[3].is_ascii_digit()
}

/// Whether an id can be used as a file name as it is: up to 64 of
/// `a-z 0-9 . _ -`, starting with a letter or digit.
pub fn is_plain_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let plain = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    !bytes.is_empty()
        && bytes.len() <= 64
        && plain(&bytes[0])
        && bytes.iter().all(|b| plain(b) || matches!(b, b'.' | b'_' | b'-'))
        && !id.ends_with('.')
        && !reserved_windows_name(id)
}

/// Maps a request id, which may be any string, to a file name that is safe on
/// every platform. Plain lower-case ids are used as they are, so a caller can
/// predict the name. Anything else (upper case, which would collide on
/// case-insensitive file systems; separators; `..`; reserved Windows names)
/// becomes `_h_` plus a hash. A plain name never starts with `_`, so the two
/// forms cannot collide.
pub fn job_file_name(id: &str) -> String {
    if is_plain_id(id) {
        return id.to_string();
    }
    let digest = Sha256::digest(id.as_bytes());
    format!("_h_{}", crate::util::hex(&digest[..16]))
}

/// One request, as an observer such as the TUI sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct JobInfo {
    pub id: String,
    /// One line describing the request; empty for a request recorded by an
    /// earlier daemon until the inbox is read.
    pub cmd: String,
    /// The whole request, once the inbox line was read: what is needed to
    /// show a person everything it would do, and to run it again.
    pub request: Option<Arc<Request>>,
    pub kind: Kind,
    pub status: Status,
    pub bg: bool,
    /// Base name of its files under `jobs/`.
    pub name: String,
    pub start: Option<SystemTime>,
    pub end: Option<SystemTime>,
    pub exit: i32,
    pub duration_ms: u64,
}

impl JobInfo {
    pub fn new(id: &str, kind: Kind, status: Status) -> JobInfo {
        JobInfo {
            id: id.to_string(),
            cmd: String::new(),
            request: None,
            kind,
            status,
            bg: false,
            name: job_file_name(id),
            start: None,
            end: None,
            exit: 0,
            duration_ms: 0,
        }
    }
}

/// The part of the daemon's state an observer can change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DaemonState {
    /// New commands wait for approval.
    pub approve: bool,
    /// Nothing new is started.
    pub paused: bool,
    /// Number of cleans so far.
    pub epoch: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EventKind {
    /// A request appeared or changed.
    Job(JobInfo),
    /// Only the daemon's state changed.
    State,
    /// Everything was archived; forget every request.
    Clean,
}

/// What the daemon tells its observer.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub kind: EventKind,
    pub state: DaemonState,
}

/// A command from the operator to the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Cancel(String),
    Approve(String),
    Reject(String),
    ApproveMode(bool),
    Pause(bool),
    Clean { force: bool, purge: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_need_an_id_and_one_verb() {
        let parse = |line: &str| serde_json::from_str::<Request>(line).unwrap();
        assert_eq!(parse(r#"{"id":"a","cmd":"true"}"#).kind(), Some(Kind::Command));
        assert_eq!(parse(r#"{"id":"a","script":"echo hi\n"}"#).kind(), Some(Kind::Command));
        assert_eq!(parse(r#"{"id":"a","cancel":"b"}"#).kind(), Some(Kind::Cancel));
        assert_eq!(parse(r#"{"id":"a","clean":true}"#).kind(), Some(Kind::Clean));
        assert_eq!(parse(r#"{"cmd":"true"}"#).kind(), None);
        assert_eq!(parse(r#"{"id":"a"}"#).kind(), None);
        assert_eq!(parse(r#"{"id":"a","cmd":"true","cancel":"b"}"#).kind(), None);
        assert_eq!(parse(r#"{"id":"a","cmd":"true","script":"x"}"#).kind(), None);
    }

    #[test]
    fn null_and_unknown_fields_are_tolerated() {
        let request: Request =
            serde_json::from_str(r#"{"id":"a","cmd":"true","timeout":null,"env":null,"later":[1,2]}"#).unwrap();
        assert_eq!(request.timeout, "");
        assert!(request.env.is_empty());
        assert!(serde_json::from_str::<Request>(r#"{"id":"a","cmd":"true","bg":"yes"}"#).is_err());
    }

    #[test]
    fn preset_is_a_name_or_a_list() {
        let one: Request = serde_json::from_str(r#"{"id":"a","cmd":"x","preset":"ci"}"#).unwrap();
        let many: Request = serde_json::from_str(r#"{"id":"a","cmd":"x","preset":["ci","quiet-npm"]}"#).unwrap();
        assert_eq!(one.preset, ["ci"]);
        assert_eq!(many.preset, ["ci", "quiet-npm"]);
    }

    #[test]
    fn a_request_writes_only_what_it_sets() {
        let request = Request { id: "a".into(), cmd: "true".into(), ..Request::default() };
        assert_eq!(serde_json::to_string(&request).unwrap(), r#"{"id":"a","cmd":"true"}"#);
    }

    #[test]
    fn job_file_names_stay_plain() {
        for id in ["build-1", "a", "0.x_y-z", &"a".repeat(64)] {
            assert_eq!(job_file_name(id), id);
        }
        for id in [
            "Build",
            "../etc/passwd",
            "a/b",
            "a\\b",
            "",
            ".hidden",
            "_h_x",
            "con",
            "com1.txt",
            "nul.log",
            "a.",
            &"a".repeat(65),
            "naïve",
        ] {
            let name = job_file_name(id);
            assert!(name.starts_with("_h_"), "{id:?} gave {name:?}");
            assert_eq!(name.len(), 3 + 32);
        }
        assert_ne!(job_file_name("A"), job_file_name("B"));
    }

    #[test]
    fn a_result_line_has_the_documented_shape() {
        let result = JobResult {
            id: "build-1".into(),
            status: Status::Done,
            exit: 0,
            duration_ms: 1240,
            output: "ok <&>\n".into(),
            truncated: false,
            output_bytes: 7,
            output_file: "jobs/build-1.log".into(),
            stdout: None,
            stderr: None,
            time: "2026-12-16T15:30:13Z".into(),
        };
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"id":"build-1","status":"done","exit":0,"duration_ms":1240,"output":"ok <&>\n","truncated":false,"output_bytes":7,"output_file":"jobs/build-1.log","time":"2026-12-16T15:30:13Z"}"#
        );
    }
}
