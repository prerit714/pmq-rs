//! The event log: JSON lines in `<dir>/pmq.log`, and the same events on the
//! terminal or in the TUI.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::platform;
use crate::protocol::{LOG, Status};
use crate::util::rfc3339_millis;

/// The log file moves to `pmq.log.1` when it reaches this size.
pub const MAX_LOG_FILE: u64 = 10 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

/// How events are printed on the terminal when there is no TUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Console {
    Json,
    Pretty { color: bool },
}

/// One event, as the TUI shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub level: Level,
    pub text: String,
}

/// The fields of an event, in the order they are written.
pub type Fields<'a> = &'a [(&'a str, Value)];

/// An append-only file that moves itself to `<path>.1` when it reaches `max`
/// bytes, so the log never grows without bound.
pub struct RotatingFile {
    path: PathBuf,
    max: u64,
    file: Option<File>,
    size: u64,
}

impl RotatingFile {
    pub fn open(path: &Path, max: u64) -> io::Result<RotatingFile> {
        let mut rotating = RotatingFile { path: path.to_path_buf(), max, file: None, size: 0 };
        rotating.reopen()?;
        Ok(rotating)
    }

    fn reopen(&mut self) -> io::Result<()> {
        let file = OpenOptions::new().append(true).create(true).open(&self.path)?;
        self.size = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }

    pub fn write_line(&mut self, line: &[u8]) {
        if self.file.is_none() {
            return;
        }
        if self.size > 0 && self.size + line.len() as u64 > self.max {
            self.file = None;
            let mut older = self.path.as_os_str().to_owned();
            older.push(".1");
            let _ = fs::remove_file(&older);
            let _ = fs::rename(&self.path, &older);
            if self.reopen().is_err() {
                return;
            }
        }
        if let Some(file) = &mut self.file
            && file.write_all(line).is_ok()
        {
            self.size += line.len() as u64;
        }
    }
}

struct Sinks {
    file: Option<Mutex<RotatingFile>>,
    console: Option<Console>,
    tap: Option<UnboundedSender<LogLine>>,
}

/// Writes events. Cloning is cheap, and every clone writes to the same places.
#[derive(Clone)]
pub struct Logger {
    sinks: Arc<Sinks>,
}

impl Logger {
    /// A logger that writes nowhere.
    pub fn discard() -> Logger {
        Logger { sinks: Arc::new(Sinks { file: None, console: None, tap: None }) }
    }

    /// A logger that appends to `<dir>/pmq.log`, prints to stderr if
    /// `console` says how, and sends each event to `tap` if there is one.
    pub fn open(dir: &Path, console: Option<Console>, tap: Option<UnboundedSender<LogLine>>) -> io::Result<Logger> {
        Logger::open_with_limit(dir, console, tap, MAX_LOG_FILE)
    }

    pub fn open_with_limit(
        dir: &Path,
        console: Option<Console>,
        tap: Option<UnboundedSender<LogLine>>,
        max_file: u64,
    ) -> io::Result<Logger> {
        fs::create_dir_all(dir)?;
        let file = RotatingFile::open(&dir.join(LOG), max_file)?;
        Ok(Logger { sinks: Arc::new(Sinks { file: Some(Mutex::new(file)), console, tap }) })
    }

    pub fn info(&self, message: &str, fields: Fields) {
        self.write(Level::Info, message, fields);
    }

    pub fn warn(&self, message: &str, fields: Fields) {
        self.write(Level::Warn, message, fields);
    }

    pub fn error(&self, message: &str, fields: Fields) {
        self.write(Level::Error, message, fields);
    }

    fn write(&self, level: Level, message: &str, fields: Fields) {
        let sinks = &self.sinks;
        if sinks.file.is_none() && sinks.console.is_none() && sinks.tap.is_none() {
            return;
        }
        let json = || json_line(SystemTime::now(), level, message, fields);
        if let Some(file) = &sinks.file
            && let Ok(mut file) = file.lock()
        {
            file.write_line(json().as_bytes());
        }
        match sinks.console {
            Some(Console::Json) => {
                let _ = io::stderr().write_all(json().as_bytes());
            }
            Some(Console::Pretty { color }) => {
                let line = pretty_line(platform::local_clock(), level, message, fields, color);
                let _ = io::stderr().write_all(format!("{line}\n").as_bytes());
            }
            None => {}
        }
        if let Some(tap) = &sinks.tap {
            let text = pretty_line(platform::local_clock(), level, message, fields, false);
            let _ = tap.send(LogLine { level, text });
        }
    }
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

/// `{"time":"…","level":"INFO","msg":"command_done","id":"t1",…}` and a newline.
pub fn json_line(time: SystemTime, level: Level, message: &str, fields: Fields) -> String {
    let mut line =
        format!("{{\"time\":\"{}\",\"level\":\"{}\",\"msg\":{}", rfc3339_millis(time), level.as_str(), quoted(message));
    for (key, value) in fields {
        line.push(',');
        line.push_str(&quoted(key));
        line.push(':');
        line.push_str(&value.to_string());
    }
    line.push_str("}\n");
    line
}

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const BLUE: &str = "\x1b[34m";
const CYAN: &str = "\x1b[36m";

/// The ANSI colour that stands for a request status in log lines.
fn status_color(status: &str) -> &'static str {
    match status {
        s if s == Status::Done.as_str() => GREEN,
        s if s == Status::Failed.as_str() || s == Status::Rejected.as_str() => RED,
        s if s == Status::Started.as_str() => BLUE,
        "timeout" | "cancelled" | "interrupted" | "pending" => YELLOW,
        _ => "",
    }
}

/// One aligned line for people:
///
/// ```text
/// 15:04:05 INFO  command_done   id=t1 status=done exit=0 duration_ms=12
/// ```
pub fn pretty_line(clock: (u32, u32, u32), level: Level, message: &str, fields: Fields, color: bool) -> String {
    let paint = |code: &str, text: &str| {
        if color && !code.is_empty() { format!("{code}{text}{RESET}") } else { text.to_string() }
    };
    let level_color = match level {
        Level::Info => CYAN,
        Level::Warn => YELLOW,
        Level::Error => RED,
    };
    let mut line = format!(
        "{} {} {}",
        paint(DIM, &format!("{:02}:{:02}:{:02}", clock.0, clock.1, clock.2)),
        paint(level_color, &format!("{:<5}", level.as_str())),
        paint(BOLD, &format!("{message:<14}")),
    );
    for (key, value) in fields {
        let mut text = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if text.is_empty() {
            continue;
        }
        if text.contains([' ', '\t', '\n', '"', '=']) {
            text = quoted(&text);
        }
        if *key == "status" {
            text = paint(status_color(value.as_str().unwrap_or("")), &text);
        }
        line.push(' ');
        line.push_str(&paint(DIM, &format!("{key}=")));
        line.push_str(&text);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn json_lines_keep_field_order() {
        let time = UNIX_EPOCH + Duration::from_millis(1_797_435_013_250);
        let line = json_line(time, Level::Warn, "bad_request", &[("id", "a b".into()), ("exit", 3.into())]);
        assert_eq!(
            line,
            "{\"time\":\"2026-12-16T15:30:13.250Z\",\"level\":\"WARN\",\"msg\":\"bad_request\",\"id\":\"a b\",\"exit\":3}\n"
        );
    }

    #[test]
    fn pretty_lines_align_and_quote() {
        let fields: Fields = &[
            ("id", "t1".into()),
            ("status", "done".into()),
            ("cmd", "echo hi".into()),
            ("empty", "".into()),
            ("bg", false.into()),
        ];
        assert_eq!(
            pretty_line((9, 4, 5), Level::Info, "command_done", fields, false),
            "09:04:05 INFO  command_done   id=t1 status=done cmd=\"echo hi\" bg=false"
        );
        let colored = pretty_line((9, 4, 5), Level::Error, "error", fields, true);
        assert!(colored.contains("\x1b[31mERROR\x1b[0m"));
        assert!(colored.contains("\x1b[32mdone\x1b[0m"));
    }
}
