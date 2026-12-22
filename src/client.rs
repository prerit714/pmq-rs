//! The client side: talking to a running daemon through its files. A client
//! only ever reads the daemon's files and appends whole lines to the inbox,
//! so it works from inside a sandbox that shares the folder.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;

use crate::protocol::{INBOX, JOBS, JobResult, Kind, OUTBOX, Request, Status, job_file_name};
use crate::status::read_status;
use crate::util::{Shutdown, parse_rfc3339};

// Exit codes of the client commands, besides a command's own exit code.

/// The wait ran out and the command is still running.
pub const EXIT_WAITING: i32 = 123;
/// The command hit its time limit.
pub const EXIT_TIMEOUT: i32 = 124;
/// Cancelled, rejected or interrupted.
pub const EXIT_STOPPED: i32 = 125;
/// pmq itself failed: no daemon, bad usage.
pub const EXIT_PMQ: i32 = 126;

#[derive(Debug, PartialEq, Eq)]
pub enum ClientError {
    NoDaemon,
    /// The wait ran out first; the command is left alone.
    StillRunning,
    Io(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NoDaemon => {
                f.write_str("the pmq daemon is not running for this folder; start `pmq-rs` on the host")
            }
            ClientError::StillRunning => f.write_str("still running"),
            ClientError::Io(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for ClientError {}

/// One request as `ps` and `status` list it.
#[derive(Clone, Debug, PartialEq)]
pub struct Listing {
    pub id: String,
    pub status: Status,
    pub cmd: String,
    pub exit: i32,
    pub duration_ms: u64,
    pub bg: bool,
    /// When it started, for one that is running.
    pub started: Option<SystemTime>,
}

#[derive(Clone, Debug)]
pub struct Client {
    pub dir: PathBuf,
}

impl Client {
    pub fn new(dir: impl Into<PathBuf>) -> Client {
        Client { dir: dir.into() }
    }

    /// Whether a daemon is serving the folder.
    pub fn alive(&self) -> Result<(), ClientError> {
        match read_status(&self.dir) {
            Some(status) if status.alive() => Ok(()),
            _ => Err(ClientError::NoDaemon),
        }
    }

    /// Appends `request` to the inbox as one line in one write.
    pub fn submit(&self, request: &Request) -> Result<(), ClientError> {
        self.alive()?;
        let io_error = |error: io::Error| ClientError::Io(format!("cannot write the inbox: {error}"));
        let mut line = serde_json::to_vec(request).map_err(|error| ClientError::Io(error.to_string()))?;
        line.push(b'\n');
        let path = self.dir.join(INBOX);
        let mut inbox = OpenOptions::new().append(true).create(true).open(&path).map_err(io_error)?;
        // A previous writer may have left a line without its newline.
        if let Ok(mut reader) = File::open(&path)
            && reader.seek(SeekFrom::End(-1)).is_ok()
        {
            let mut last = [0u8; 1];
            if reader.read_exact(&mut last).is_ok() && last[0] != b'\n' {
                line.insert(0, b'\n');
            }
        }
        inbox.write_all(&line).map_err(io_error)
    }

    /// The final line of `id`, if it has one yet.
    pub fn result(&self, id: &str) -> Option<JobResult> {
        let data = fs::read(self.dir.join(JOBS).join(format!("{}.json", job_file_name(id)))).ok()?;
        serde_json::from_slice::<JobResult>(&data).ok().filter(|result| result.id == id)
    }

    /// Waits until `id` has a final line, `limit` runs out or the daemon
    /// goes away. It looks often at first, so a short command is noticed at
    /// once, and less often the longer it waits.
    pub async fn wait(&self, id: &str, limit: Option<Duration>) -> Result<JobResult, ClientError> {
        let began = Instant::now();
        let mut delay = Duration::from_millis(1);
        let mut checked = Instant::now();
        loop {
            if let Some(result) = self.result(id) {
                return Ok(result);
            }
            if checked.elapsed() > Duration::from_secs(3) {
                checked = Instant::now();
                if let Err(error) = self.alive() {
                    // It may have finished just before the daemon stopped.
                    return self.result(id).ok_or(error);
                }
            }
            let mut pause = delay;
            if let Some(limit) = limit {
                let left = limit.saturating_sub(began.elapsed());
                if left.is_zero() {
                    return Err(ClientError::StillRunning);
                }
                pause = pause.min(left);
            }
            tokio::time::sleep(pause).await;
            delay = (delay * 3 / 2).min(Duration::from_millis(100));
        }
    }

    /// The output file of `id`: everything, or one stream of a request that
    /// asked for `split`.
    pub fn output_path(&self, id: &str, stream: Stream) -> PathBuf {
        let extension = match stream {
            Stream::All => "log",
            Stream::Stdout => "out",
            Stream::Stderr => "err",
        };
        self.dir.join(JOBS).join(format!("{}.{extension}", job_file_name(id)))
    }

    /// Reads the inbox and the outbox and returns every request, in the
    /// order the inbox has them, followed by ids only the outbox knows.
    pub fn list(&self) -> Vec<Listing> {
        let mut rows: Vec<Listing> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let inbox = fs::read(self.dir.join(INBOX)).unwrap_or_default();
        for line in inbox.split(|byte| *byte == b'\n') {
            let Ok(request) = serde_json::from_slice::<Request>(line) else {
                continue;
            };
            let Some(kind) = request.kind() else { continue };
            if index.contains_key(&request.id) {
                continue;
            }
            let cmd = match kind {
                Kind::Command => request.summary(),
                Kind::Cancel | Kind::Clean => format!("({})", request.summary()),
            };
            index.insert(request.id.clone(), rows.len());
            rows.push(Listing {
                id: request.id,
                status: Status::Queued,
                cmd,
                exit: 0,
                duration_ms: 0,
                bg: request.bg,
                started: None,
            });
        }
        // The output can be large and is not needed here.
        #[derive(Deserialize)]
        struct Line {
            id: String,
            status: Status,
            #[serde(default)]
            exit: i32,
            #[serde(default)]
            duration_ms: u64,
            #[serde(default)]
            time: String,
        }
        let outbox = fs::read(self.dir.join(OUTBOX)).unwrap_or_default();
        for line in outbox.split(|byte| *byte == b'\n') {
            let Ok(line) = serde_json::from_slice::<Line>(line) else {
                continue;
            };
            if line.id.is_empty() {
                continue;
            }
            let at = *index.entry(line.id.clone()).or_insert_with(|| {
                rows.push(Listing {
                    id: line.id.clone(),
                    status: Status::Queued,
                    cmd: String::new(),
                    exit: 0,
                    duration_ms: 0,
                    bg: false,
                    started: None,
                });
                rows.len() - 1
            });
            let row = &mut rows[at];
            row.status = line.status;
            row.exit = line.exit;
            row.duration_ms = line.duration_ms;
            if line.status == Status::Started {
                row.started = parse_rfc3339(&line.time);
            }
        }
        rows
    }
}

/// Which of a command's outputs to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    All,
    Stdout,
    Stderr,
}

/// Maps a result to the exit code a client command ends with.
pub fn exit_code(result: &JobResult) -> i32 {
    match result.status {
        Status::Done => 0,
        Status::Failed if result.exit > 0 => result.exit,
        Status::Failed => EXIT_PMQ,
        Status::Timeout => EXIT_TIMEOUT,
        _ => EXIT_STOPPED,
    }
}

/// The last `max` bytes of a file as text, and whether more came before.
pub fn read_tail(path: &Path, max: u64) -> io::Result<(String, bool)> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let from = size.saturating_sub(max);
    file.seek(SeekFrom::Start(from))?;
    let mut data = Vec::with_capacity((size - from) as usize);
    file.read_to_end(&mut data)?;
    // Do not start in the middle of a character.
    let skip = if from > 0 { data.iter().take(3).take_while(|byte| *byte & 0xC0 == 0x80).count() } else { 0 };
    Ok((String::from_utf8_lossy(&data[skip..]).into_owned(), from > 0))
}

/// The last `count` lines of `text`.
pub fn last_lines(text: &str, count: usize) -> &str {
    if count == 0 {
        return "";
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    match body.rmatch_indices('\n').nth(count - 1) {
        Some((at, _)) => &text[at + 1..],
        None => text,
    }
}

/// The last `count` lines of a file, and whether more came before.
pub fn tail_lines(path: &Path, count: usize) -> io::Result<(String, bool)> {
    let mut window = 16 << 10;
    loop {
        let (text, cut) = read_tail(path, window)?;
        let lines = text.strip_suffix('\n').unwrap_or(&text).matches('\n').count() + 1;
        if !cut || lines > count {
            let kept = last_lines(&text, count);
            let more = cut || kept.len() < text.len();
            return Ok((kept.to_string(), more));
        }
        window *= 4;
    }
}

/// Copies a file to `out` as it grows, from `offset` on, until `stop` says so.
pub async fn follow(path: PathBuf, mut offset: u64, mut out: impl Write, mut stop: Shutdown) {
    let mut buffer = vec![0u8; 32 << 10];
    let mut copy_new = |offset: &mut u64| {
        let Ok(mut file) = File::open(&path) else {
            return;
        };
        if file.seek(SeekFrom::Start(*offset)).is_err() {
            return;
        }
        loop {
            match file.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let _ = out.write_all(&buffer[..count]);
                    *offset += count as u64;
                }
            }
        }
        let _ = out.flush();
    };
    loop {
        copy_new(&mut offset);
        if stop.is_stopped() {
            return;
        }
        tokio::select! {
            () = stop.wait() => {}
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_lines_counts_lines_not_newlines() {
        assert_eq!(last_lines("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(last_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(last_lines("a\nb\nc\n", 9), "a\nb\nc\n");
        assert_eq!(last_lines("a\n", 1), "a\n");
        assert_eq!(last_lines("", 3), "");
        assert_eq!(last_lines("a\nb\n", 0), "");
    }

    #[test]
    fn tail_lines_reads_only_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.log");
        let text: String = (0..5000).map(|n| format!("line {n} with some padding to make it longer\n")).collect();
        fs::write(&path, &text).unwrap();
        let (tail, more) = tail_lines(&path, 3).unwrap();
        assert!(more);
        assert_eq!(
            tail.lines().collect::<Vec<_>>(),
            [
                "line 4997 with some padding to make it longer",
                "line 4998 with some padding to make it longer",
                "line 4999 with some padding to make it longer",
            ]
        );
        let (all, more) = tail_lines(&path, 100_000).unwrap();
        assert!(!more);
        assert_eq!(all, text);
        let (tail, more) = tail_lines(&path, 2000).unwrap();
        assert!(more);
        assert_eq!(tail.lines().count(), 2000);
    }

    #[test]
    fn read_tail_does_not_split_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.log");
        fs::write(&path, "ab€€€").unwrap();
        for max in 1..=11 {
            let (text, _) = read_tail(&path, max).unwrap();
            assert!(!text.contains('\u{FFFD}'), "{max}: {text:?}");
        }
    }
}
