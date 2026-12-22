//! Running one command and collecting its output.

use std::fs::{self, File};
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use tokio::process::Child;
use tokio::sync::{oneshot, watch};

use crate::platform::{self, ProcessTree};
use crate::protocol::{JobResult, Status};
use crate::shell::Shell;

/// If a command leaves a background child holding its output, the result is
/// reported this long after the shell itself has exited.
pub const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// Why a running command should end early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// Keep running.
    No,
    Cancelled,
    /// The daemon is stopping.
    Shutdown,
}

/// A request with its options resolved and checked.
#[derive(Clone, Debug)]
pub struct JobSpec {
    pub id: String,
    /// The program and its arguments.
    pub argv: Vec<String>,
    pub shell: Shell,
    /// The command line as the request gave it; `cmd` on Windows needs it.
    pub command_line: Option<String>,
    /// A script to write to this file before the command starts.
    pub script: Option<(PathBuf, String)>,
    pub dir: PathBuf,
    /// Added to the daemon's environment.
    pub env: Vec<(String, String)>,
    pub stdin: String,
    pub timeout: Duration,
    pub max_output: usize,
    /// Where the full output goes.
    pub log_path: PathBuf,
    /// The same, relative to the pmq folder.
    pub log_rel: String,
    pub max_log: u64,
    /// Also keep stdout and stderr apart.
    pub split: bool,
}

/// Keeps the first and the last bytes written to it, `max` in total. Build
/// and test failures are at the end of the output, so the end matters at
/// least as much as the start.
pub struct HeadTail {
    max: usize,
    head_cap: usize,
    head: Vec<u8>,
    /// The most recent bytes after the head; trimmed lazily.
    tail: Vec<u8>,
    total: u64,
}

/// The longest prefix of `bytes` that does not end inside a character.
fn without_cut_character(bytes: &[u8]) -> &[u8] {
    for back in 1..=bytes.len().min(4) {
        let at = bytes.len() - back;
        let lead = bytes[at];
        if lead & 0xC0 == 0x80 {
            continue;
        }
        let needs = match lead {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        return if back < needs { &bytes[..at] } else { bytes };
    }
    bytes
}

impl HeadTail {
    pub fn new(max: usize) -> HeadTail {
        HeadTail { max, head_cap: max / 4, head: Vec::new(), tail: Vec::new(), total: 0 }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn write(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        let room = self.head_cap.saturating_sub(self.head.len());
        if room > 0 {
            let taken = room.min(data.len());
            self.head.extend_from_slice(&data[..taken]);
            data = &data[taken..];
        }
        let tail_cap = self.max - self.head_cap;
        if data.len() >= tail_cap {
            self.tail.clear();
            self.tail.extend_from_slice(&data[data.len() - tail_cap..]);
            return;
        }
        self.tail.extend_from_slice(data);
        if self.tail.len() > 2 * tail_cap + 4096 {
            let excess = self.tail.len() - tail_cap;
            self.tail.drain(..excess);
        }
    }

    /// Returns what was kept as valid UTF-8 and whether anything was dropped.
    /// It is at most `max` bytes, unless the output held invalid bytes or
    /// `max` is smaller than the marker alone. If bytes
    /// were dropped, one marker line between the head and the tail says how
    /// many.
    pub fn render(&self, file: &str) -> (String, bool) {
        if self.total <= self.max as u64 {
            let mut all = self.head.clone();
            all.extend_from_slice(&self.tail);
            return (String::from_utf8_lossy(&all).into_owned(), false);
        }
        let place = if file.is_empty() { String::new() } else { format!("; full output in {file}") };
        let marker = |dropped: u64| format!("\n[pmq: {dropped} bytes dropped here{place}]\n");
        // The marker for the total is the longest it can be. With a very
        // small limit it leaves less room than the head would take.
        let room = self.max.saturating_sub(marker(self.total).len());
        let head = without_cut_character(&self.head[..self.head.len().min(room)]);
        let keep = room - head.len();
        let mut tail = &self.tail[self.tail.len().saturating_sub(keep)..];
        for _ in 0..3 {
            match tail.first() {
                Some(byte) if byte & 0xC0 == 0x80 => tail = &tail[1..],
                _ => break,
            }
        }
        let dropped = self.total - head.len() as u64 - tail.len() as u64;
        let mut all = head.to_vec();
        all.extend_from_slice(marker(dropped).as_bytes());
        all.extend_from_slice(tail);
        (String::from_utf8_lossy(&all).into_owned(), true)
    }
}

/// One destination of output: a bounded copy for the result and a file.
struct Stream {
    keep: HeadTail,
    file: Option<File>,
}

impl Stream {
    fn open(path: &PathBuf, max_output: usize) -> (Stream, Option<io::Error>) {
        let (file, error) = match File::create(path) {
            Ok(file) => (Some(file), None),
            Err(error) => (None, Some(error)),
        };
        (Stream { keep: HeadTail::new(max_output), file }, error)
    }

    fn write(&mut self, data: &[u8], file_max: u64) {
        if let Some(file) = &mut self.file {
            let room = file_max.saturating_sub(self.keep.total());
            let fits = &data[..data.len().min(usize::try_from(room).unwrap_or(usize::MAX))];
            if !fits.is_empty() && file.write_all(fits).is_err() {
                self.file = None;
            }
        }
        self.keep.write(data);
    }
}

struct SinkState {
    combined: Stream,
    /// stdout and stderr, when the request asked for them apart.
    parts: Option<[Stream; 2]>,
    file_max: u64,
    closed: bool,
}

/// Receives a command's output from the threads that read its pipes.
struct Sink {
    state: Mutex<SinkState>,
    name: String,
}

struct Collected {
    output: String,
    truncated: bool,
    total: u64,
    parts: Option<[String; 2]>,
}

const STDOUT: usize = 0;
const STDERR: usize = 1;

impl Sink {
    fn lock(&self) -> std::sync::MutexGuard<'_, SinkState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Takes in output. Returns false once the sink is closed.
    fn write(&self, part: usize, data: &[u8]) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let file_max = state.file_max;
        state.combined.write(data, file_max);
        if let Some(parts) = &mut state.parts {
            parts[part].write(data, file_max);
        }
        true
    }

    /// Adds a line from pmq itself to the output.
    fn note(&self, text: &str) {
        self.write(STDERR, format!("pmq: {text}\n").as_bytes());
    }

    fn finish(&self) -> Collected {
        let mut state = self.lock();
        state.closed = true;
        state.combined.file = None;
        let (output, truncated) = state.combined.keep.render(&self.name);
        let total = state.combined.keep.total();
        let parts = state.parts.as_mut().map(|parts| {
            parts[STDOUT].file = None;
            parts[STDERR].file = None;
            [parts[STDOUT].keep.render("").0, parts[STDERR].keep.render("").0]
        });
        Collected { output, truncated, total, parts }
    }
}

/// Copies a pipe into the sink on its own thread until the pipe ends or the
/// sink is closed. A thread, not a task, because a pipe read cannot be
/// cancelled; nothing ever waits for the thread itself.
fn drain(mut pipe: PipeReader, sink: Arc<Sink>, part: usize) -> oneshot::Receiver<()> {
    let (ended, done) = oneshot::channel();
    let spawned = thread::Builder::new().name("pmq-output".to_string()).spawn(move || {
        let mut buffer = vec![0u8; 64 << 10];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    if !sink.write(part, &buffer[..count]) {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = ended.send(());
    });
    drop(spawned);
    done
}

struct Started {
    child: Child,
    readers: Vec<oneshot::Receiver<()>>,
}

fn start(spec: &JobSpec, sink: &Arc<Sink>) -> Result<Started, String> {
    if let Some((path, text)) = &spec.script {
        fs::write(path, text).map_err(|error| format!("cannot write the script file: {error}"))?;
    }
    let pipe = || io::pipe().map_err(|error| format!("cannot create a pipe: {error}"));
    let cloned = |writer: &PipeWriter| writer.try_clone().map_err(|error| format!("cannot create a pipe: {error}"));

    let mut command = platform::build_command(&spec.argv, spec.shell, spec.command_line.as_deref());
    let mut pipes = Vec::with_capacity(2);
    if spec.split {
        let (out_reader, out_writer) = pipe()?;
        let (err_reader, err_writer) = pipe()?;
        command.stdout(out_writer).stderr(err_writer);
        pipes.push((out_reader, STDOUT));
        pipes.push((err_reader, STDERR));
    } else {
        // One pipe for both, so the two streams keep their exact order.
        let (reader, writer) = pipe()?;
        command.stdout(cloned(&writer)?).stderr(writer);
        pipes.push((reader, STDOUT));
    }
    command
        .current_dir(&spec.dir)
        .envs(spec.env.iter().map(|(name, value)| (name, value)))
        .stdin(if spec.stdin.is_empty() { Stdio::null() } else { Stdio::piped() });

    let child = command.spawn().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound if spec.dir.is_dir() => {
            format!("cannot start {:?}: it is not installed on the host, or not on its PATH", spec.argv[0])
        }
        _ => format!("cannot start {:?}: {error}", spec.argv[0]),
    })?;
    // The command value still holds this side's copies of the pipe ends the
    // child writes to; the pipes cannot end until they are closed.
    drop(command);
    let readers = pipes.into_iter().map(|(reader, part)| drain(reader, sink.clone(), part)).collect();
    Ok(Started { child, readers })
}

/// Resolves once `stop` asks the command to end.
async fn stop_requested(stop: &mut watch::Receiver<Stop>) -> Stop {
    loop {
        let now = *stop.borrow_and_update();
        if now != Stop::No {
            return now;
        }
        if stop.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[derive(Clone, Copy)]
enum Ended {
    ByItself,
    TimeLimit,
    Stopped(Stop),
}

/// Runs `spec` to completion and returns its final line. It writes nothing
/// but the job's own files.
pub async fn run_job(spec: JobSpec, mut stop: watch::Receiver<Stop>) -> JobResult {
    let began = Instant::now();
    let mut result = JobResult {
        id: spec.id.clone(),
        status: Status::Failed,
        exit: -1,
        duration_ms: 0,
        output: String::new(),
        truncated: false,
        output_bytes: 0,
        output_file: spec.log_rel.clone(),
        stdout: None,
        stderr: None,
        time: String::new(),
    };

    let (combined, no_file) = Stream::open(&spec.log_path, spec.max_output);
    let parts = spec.split.then(|| {
        [
            Stream::open(&spec.log_path.with_extension("out"), spec.max_output).0,
            Stream::open(&spec.log_path.with_extension("err"), spec.max_output).0,
        ]
    });
    let sink = Arc::new(Sink {
        state: Mutex::new(SinkState { combined, parts, file_max: spec.max_log, closed: false }),
        name: spec.log_rel.clone(),
    });
    if let Some(error) = no_file {
        result.output_file.clear();
        sink.note(&format!("no output file: {error}"));
    }

    let mut ended = Ended::ByItself;
    match start(&spec, &sink) {
        Err(reason) => sink.note(&reason),
        Ok(Started { mut child, readers }) => {
            let mut tree = ProcessTree::attach(&child);
            if let Some(mut stdin) = child.stdin.take() {
                let text = spec.stdin.clone().into_bytes();
                tokio::spawn(async move {
                    let _ = stdin.write_all(&text).await;
                    let _ = stdin.shutdown().await;
                });
            }
            let waited = tokio::select! {
                waited = child.wait() => Some(waited),
                () = tokio::time::sleep(spec.timeout) => {
                    ended = Ended::TimeLimit;
                    None
                }
                why = stop_requested(&mut stop) => {
                    ended = Ended::Stopped(why);
                    None
                }
            };
            let waited = match waited {
                Some(waited) => waited,
                None => {
                    tree.kill();
                    child.wait().await
                }
            };
            tree.release();
            match waited {
                Ok(status) => result.exit = status.code().unwrap_or(-1),
                Err(error) => sink.note(&format!("cannot wait for the command: {error}")),
            }
            // A background child may hold the pipe open for as long as it
            // lives; the command's own output has long been written by then.
            let all_read = async {
                for reader in readers {
                    let _ = reader.await;
                }
            };
            if tokio::time::timeout(OUTPUT_GRACE, all_read).await.is_err() {
                sink.note("a process the command left behind still holds its output; not waiting for it");
            }
        }
    }

    // A clean exit wins even if a time limit or a cancel raced with it: the
    // command did complete.
    result.status = match ended {
        _ if result.exit == 0 => Status::Done,
        Ended::Stopped(Stop::Shutdown) => Status::Interrupted,
        Ended::Stopped(_) => Status::Cancelled,
        Ended::TimeLimit => Status::Timeout,
        Ended::ByItself => Status::Failed,
    };
    if !matches!(result.status, Status::Done | Status::Failed) {
        result.exit = -1;
    }
    let collected = sink.finish();
    result.output = collected.output;
    result.truncated = collected.truncated;
    result.output_bytes = collected.total;
    if let Some([stdout, stderr]) = collected.parts {
        result.stdout = Some(stdout);
        result.stderr = Some(stderr);
    }
    result.duration_ms = began.elapsed().as_millis() as u64;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_output_is_kept_whole() {
        let mut keep = HeadTail::new(100);
        keep.write(b"hello ");
        keep.write(b"world");
        assert_eq!(keep.render("jobs/a.log"), ("hello world".to_string(), false));
    }

    #[test]
    fn long_output_keeps_its_start_and_its_end() {
        let mut keep = HeadTail::new(200);
        for line in 0..1000 {
            keep.write(format!("line {line}\n").as_bytes());
        }
        let (text, truncated) = keep.render("jobs/a.log");
        assert!(truncated);
        assert!(text.len() <= 200, "{}", text.len());
        assert!(text.starts_with("line 0\nline 1\n"));
        assert!(text.ends_with("line 999\n"));
        assert!(text.contains("bytes dropped here; full output in jobs/a.log]"));
        let dropped: u64 = text.split("[pmq: ").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
        let marker = format!("\n[pmq: {dropped} bytes dropped here; full output in jobs/a.log]\n");
        assert_eq!(dropped + (text.len() - marker.len()) as u64, keep.total());
    }

    #[test]
    fn one_huge_write_is_handled() {
        let mut keep = HeadTail::new(64);
        keep.write(&[b'x'; 10_000]);
        let (text, truncated) = keep.render("");
        assert!(truncated);
        assert!(text.len() <= 64);
        assert!(text.contains("bytes dropped here]"));
    }

    #[test]
    fn characters_are_never_cut_in_half() {
        for max in 40..120 {
            let mut keep = HeadTail::new(max);
            for _ in 0..200 {
                keep.write("héllo wörld ✓ 日本語 🎉 ".as_bytes());
            }
            let (text, truncated) = keep.render("");
            assert!(truncated);
            assert!(!text.contains('\u{FFFD}'), "max {max}: {text:?}");
            assert!(text.len() <= max, "max {max}: {}", text.len());
        }
    }

    #[test]
    fn invalid_bytes_become_replacement_characters() {
        let mut keep = HeadTail::new(100);
        keep.write(b"ok \xff\xfe end");
        let (text, _) = keep.render("");
        assert!(text.starts_with("ok ") && text.ends_with(" end") && text.contains('\u{FFFD}'));
    }
}
