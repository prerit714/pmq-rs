//! The daemon: one task that owns all state.
//!
//! How it works:
//!
//! - Callers append requests to `inbox.jsonl`; only the daemon writes
//!   `outbox.jsonl`, from this one task, one write per line.
//! - The outbox is the only state. An id that has a `started` or a final
//!   line in it is never run again. On start everything is rebuilt from the
//!   files, and an id left at `started` is closed as `interrupted`.
//! - The inbox is polled: quickly while there is activity, slowly when idle.
//!   Only the lines added since the last look are parsed; if the file was
//!   rewritten instead of appended to, all of it is read again, which is safe
//!   because ids are never run twice.
//! - Commands in the queue run one at a time, in file order. A command with
//!   `bg` runs beside the queue, up to `Config::jobs` at once.
//! - Each command runs in its own task (`job.rs`) and reports back on a
//!   channel. The loop writes `started` before the command begins and the
//!   final line when it ends.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::job::{JobSpec, Stop, run_job};
use crate::logging::Logger;
use crate::platform;
use crate::presets;
use crate::protocol::{
    ARCHIVE, Action, DaemonState, Event, EventKind, HELPER, INBOX, JOBS, JobInfo, JobResult, Kind, LOCK, MAX_SCRIPT,
    OUTBOX, OutboxEntry, Progress, Request, STATUS, Status, VERSION, job_file_name,
};
use crate::shell::{SHELL_NAMES, Shell};
use crate::status::{RunningJob, StatusFile, read_status};
use crate::util::{
    Shutdown, compact_time, copy_if_present, format_duration, now_rfc3339, parse_duration, parse_rfc3339, rfc3339,
    write_atomic,
};

/// The helper script the daemon writes into its folder.
pub const HELPER_SCRIPT: &str = include_str!("../assets/pmq.sh");

/// How long the inbox keeps being polled quickly after something happened.
const ACTIVE_FOR: Duration = Duration::from_secs(3);

/// A file changed less than this long ago can change again without its size
/// or time stamp showing it, so only an older file is trusted to be unchanged.
const SETTLED_AFTER: Duration = Duration::from_secs(3);

/// Everything the daemon needs.
#[derive(Clone)]
pub struct Config {
    /// Holds the inbox, the outbox, the log and the job files.
    pub dir: PathBuf,
    /// Where commands run.
    pub cwd: PathBuf,
    pub shell: Shell,
    /// Per command, unless the request says otherwise.
    pub timeout: Duration,
    /// Upper bound for a request's `timeout`.
    pub max_timeout: Option<Duration>,
    /// How often the inbox is checked when nothing is going on.
    pub poll: Duration,
    /// How often it is checked while there is activity.
    pub poll_active: Duration,
    /// How often the status file is refreshed.
    pub heartbeat: Duration,
    /// Bytes of output in a result line.
    pub max_output: usize,
    /// The most a request's `max_output` may ask for.
    pub max_output_limit: usize,
    /// Bytes kept in a job's output file.
    pub max_log: u64,
    /// Background commands that may run at once.
    pub jobs: usize,
    /// Commands wait for approval.
    pub approve: bool,
    /// Command prefixes that need no approval.
    pub allow: Vec<String>,
    pub log: Logger,
    /// Receives everything an observer needs to mirror the daemon's state.
    pub events: Option<mpsc::UnboundedSender<Event>>,
}

impl Config {
    pub fn new(dir: impl Into<PathBuf>) -> Config {
        Config {
            dir: dir.into(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            shell: Shell::platform_default(),
            timeout: Duration::from_secs(300),
            max_timeout: None,
            poll: Duration::from_millis(100),
            poll_active: Duration::from_millis(10),
            heartbeat: Duration::from_secs(2),
            max_output: 64 << 10,
            max_output_limit: 1 << 20,
            max_log: 256 << 20,
            jobs: 4,
            approve: false,
            allow: Vec::new(),
            log: Logger::discard(),
            events: None,
        }
    }
}

/// A command that has been read from the inbox and has no final line yet.
struct Job {
    request: Request,
    info: JobInfo,
    /// Set while the command runs.
    stop: Option<watch::Sender<Stop>>,
}

struct Daemon {
    cfg: Config,
    log: Logger,
    dir: PathBuf,
    inbox: PathBuf,
    /// Opened for appending; `None` only while a clean moves the file.
    outbox: Option<File>,

    /// Ids that have a `started` or a final line.
    handled: HashSet<String>,
    /// Ids that are queued, pending or running.
    jobs: HashMap<String, Job>,
    /// Not started yet, in arrival order.
    queue: Vec<String>,
    /// Running, in start order.
    running: Vec<String>,
    /// The running command of the serial queue, if any.
    foreground: Option<String>,
    /// Number of running background commands.
    background: usize,
    /// Ids whose `pending` line is in the outbox.
    noted: HashSet<String>,
    /// Ids from an earlier daemon whose command is not known yet.
    history: HashMap<String, JobInfo>,
    /// Bad inbox lines already logged.
    warned: HashSet<Vec<u8>>,

    done: mpsc::UnboundedSender<(String, JobResult)>,

    approve: bool,
    paused: bool,
    /// A clean waiting for running commands to end.
    cleaning: Option<Request>,
    epoch: u64,
    /// The status file is out of date.
    dirty: bool,
    started: SystemTime,
    shell_version: String,

    // The inbox as last read: enough to skip reading it when nothing
    // changed, and to parse only what was added when something did.
    inbox_size: u64,
    inbox_modified: Option<SystemTime>,
    inbox_settled: bool,
    /// The complete lines read so far.
    inbox_seen: Vec<u8>,
    /// How many lines that is.
    inbox_lines: usize,

    last_activity: Instant,
}

fn text(value: impl Into<String>) -> Value {
    Value::String(value.into())
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().append(true).create(true).open(path)
}

/// Serves the inbox until `shutdown` says stop. It returns an error only if
/// the daemon cannot work.
pub async fn run(config: Config, mut actions: Option<mpsc::Receiver<Action>>, mut shutdown: Shutdown) -> Result<()> {
    let dir = config.dir.clone();
    fs::create_dir_all(dir.join(JOBS)).with_context(|| format!("cannot create {}", dir.display()))?;

    // One daemon per folder: two would run every command twice. The lock is
    // released when the file is closed or the process dies.
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join(LOCK))?;
    let log = config.log.clone();
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let who = read_status(&dir)
                .filter(StatusFile::alive)
                .map(|status| format!(" (pid {})", status.pid))
                .unwrap_or_default();
            return Err(anyhow!("another pmq{who} is already serving {}", dir.display()));
        }
        // A file system without locks: a second daemon is not detected.
        Err(TryLockError::Error(error)) => {
            log.warn("error", &[("op", text("lock")), ("err", text(error.to_string()))]);
        }
    }

    let (done, mut finished) = mpsc::unbounded_channel();
    let mut daemon = Daemon {
        approve: config.approve,
        log: log.clone(),
        inbox: dir.join(INBOX),
        dir: dir.clone(),
        cfg: config,
        outbox: None,
        handled: HashSet::new(),
        jobs: HashMap::new(),
        queue: Vec::new(),
        running: Vec::new(),
        foreground: None,
        background: 0,
        noted: HashSet::new(),
        history: HashMap::new(),
        warned: HashSet::new(),
        done,
        paused: false,
        cleaning: None,
        epoch: read_status(&dir).map(|status| status.epoch).unwrap_or(0),
        dirty: true,
        started: SystemTime::now(),
        shell_version: String::new(),
        inbox_size: 0,
        inbox_modified: None,
        inbox_settled: false,
        inbox_seen: Vec::new(),
        inbox_lines: 0,
        last_activity: Instant::now(),
    };

    // Create the inbox if missing so callers have a file to append to.
    open_append(&daemon.inbox)?;
    let helper = dir.join(HELPER);
    if fs::write(&helper, HELPER_SCRIPT).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&helper, fs::Permissions::from_mode(0o755));
        }
    }
    daemon.open_outbox()?;

    log.info(
        "daemon_start",
        &[
            ("dir", text(dir.display().to_string())),
            ("cwd", text(daemon.cfg.cwd.display().to_string())),
            ("shell", text(daemon.cfg.shell.as_str())),
            ("timeout", text(format_duration(daemon.cfg.timeout))),
            ("pid", std::process::id().into()),
            ("version", text(VERSION)),
        ],
    );
    daemon.emit(EventKind::State);

    let (version_found, mut version) = oneshot::channel();
    tokio::spawn(probe_shell(daemon.cfg.shell, version_found));
    let mut version_pending = true;

    let mut beat = tokio::time::interval(daemon.cfg.heartbeat);
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Scan first, then wait: requests already in the inbox start at once.
    let mut next_scan = tokio::time::Instant::now();
    let mut outcome = daemon.scan_inbox();
    let outcome = loop {
        if outcome.is_ok() {
            outcome = daemon.schedule();
        }
        if outcome.is_err() {
            break outcome;
        }
        if daemon.dirty {
            daemon.write_status("running");
        }
        tokio::select! {
            () = shutdown.wait() => break Ok(()),
            () = tokio::time::sleep_until(next_scan) => {
                outcome = daemon.scan_inbox();
                next_scan = tokio::time::Instant::now() + daemon.poll_delay();
            }
            Some((id, result)) = finished.recv() => outcome = daemon.finish(&id, result),
            action = next_action(&mut actions) => match action {
                Some(action) => outcome = daemon.act(action),
                None => actions = None,
            },
            found = &mut version, if version_pending => {
                version_pending = false;
                match found {
                    Ok(Some(version)) => daemon.shell_version = version,
                    // Nothing is assumed to be installed: say so now, not
                    // only when the first command fails.
                    Ok(None) => {
                        daemon.shell_version = "not installed".to_string();
                        daemon.log.warn(
                            "shell_not_found",
                            &[
                                ("shell", daemon.cfg.shell.as_str().into()),
                                ("hint", "commands fail until it is installed; --shell picks another".into()),
                            ],
                        );
                    }
                    Err(_) => {}
                }
                daemon.dirty = true;
            }
            _ = beat.tick() => daemon.dirty = true,
        }
        // Whatever just happened, a caller may be about to follow it up.
        if daemon.last_activity.elapsed() < daemon.cfg.poll_active {
            next_scan = next_scan.min(tokio::time::Instant::now() + daemon.cfg.poll_active);
        }
    };

    if let Err(error) = &outcome {
        log.error("error", &[("op", text("serve")), ("err", text(format!("{error:#}")))]);
    }
    daemon.shutdown(&mut finished).await;
    if outcome.is_ok() {
        log.info("daemon_stop", &[("reason", text("signal"))]);
    }
    drop(lock);
    outcome
}

async fn next_action(actions: &mut Option<mpsc::Receiver<Action>>) -> Option<Action> {
    match actions {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// Looks for the shell and asks it for its version. Sends `None` if the
/// shell is not installed, and "" if it is but does not say its version.
async fn probe_shell(shell: Shell, found: oneshot::Sender<Option<String>>) {
    let Some(program) = platform::find_program(shell.as_str()) else {
        let _ = found.send(None);
        return;
    };
    let mut version = String::new();
    if let Some(script) = shell.version_script()
        && let Ok(argv) = shell.command(script)
    {
        let mut command = tokio::process::Command::new(program);
        command.args(&argv[1..]).stdin(std::process::Stdio::null()).kill_on_drop(true);
        if let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(20), command.output()).await {
            version = String::from_utf8_lossy(&output.stdout).trim().to_string();
        }
    }
    let _ = found.send(Some(version));
}

impl Daemon {
    fn active(&mut self) {
        self.last_activity = Instant::now();
    }

    fn poll_delay(&self) -> Duration {
        if self.last_activity.elapsed() < ACTIVE_FOR { self.cfg.poll_active.min(self.cfg.poll) } else { self.cfg.poll }
    }

    /// Empties everything that describes the current inbox and outbox.
    fn reset(&mut self) {
        self.handled.clear();
        self.jobs.clear();
        self.queue.clear();
        self.noted.clear();
        self.history.clear();
        self.warned.clear();
        self.forget_inbox();
    }

    fn forget_inbox(&mut self) {
        self.inbox_size = 0;
        self.inbox_modified = None;
        self.inbox_settled = false;
        self.inbox_seen.clear();
        self.inbox_lines = 0;
    }

    /// Stops every running command, records each as interrupted and marks
    /// the daemon stopped. Queued requests are left for the next daemon.
    async fn shutdown(&mut self, finished: &mut mpsc::UnboundedReceiver<(String, JobResult)>) {
        for id in &self.running {
            if let Some(stop) = self.jobs.get(id).and_then(|job| job.stop.as_ref()) {
                let _ = stop.send(Stop::Shutdown);
            }
        }
        while !self.running.is_empty() {
            match finished.recv().await {
                Some((id, result)) => {
                    let _ = self.finish(&id, result);
                }
                None => break,
            }
        }
        self.write_status("stopped");
    }

    fn state(&self) -> DaemonState {
        DaemonState { approve: self.approve, paused: self.paused, epoch: self.epoch }
    }

    fn emit(&self, kind: EventKind) {
        if let Some(events) = &self.cfg.events {
            let _ = events.send(Event { kind, state: self.state() });
        }
    }

    fn outbox_path(&self) -> PathBuf {
        self.dir.join(OUTBOX)
    }

    /// Opens the outbox for appending, loads the handled ids from it and
    /// closes any id that was left at `started` by a previous daemon.
    fn open_outbox(&mut self) -> Result<()> {
        let path = self.outbox_path();
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error).context("cannot read the outbox"),
        };
        let mut outbox = open_append(&path).context("cannot open the outbox")?;
        // A previous daemon may have died mid-write; keep the next line valid.
        if data.last().is_some_and(|last| *last != b'\n') {
            outbox.write_all(b"\n")?;
        }
        self.outbox = Some(outbox);

        // Lines that do not parse (a torn write) are ignored. Only the last
        // line of an id counts.
        let mut last: HashMap<String, OutboxEntry> = HashMap::new();
        let mut order = Vec::new();
        for line in data.split(|byte| *byte == b'\n') {
            let Ok(entry) = serde_json::from_slice::<OutboxEntry>(line) else {
                continue;
            };
            if entry.id.is_empty() {
                continue;
            }
            if !last.contains_key(&entry.id) {
                order.push(entry.id.clone());
            }
            last.insert(entry.id.clone(), entry);
        }
        for id in order {
            let Some(entry) = last.remove(&id) else {
                continue;
            };
            if entry.status == Status::Pending {
                // Never started: it is queued again when the inbox is read.
                self.noted.insert(id);
                continue;
            }
            self.handled.insert(id.clone());
            let mut info = JobInfo::new(&id, Kind::Command, entry.status);
            info.exit = entry.exit;
            info.duration_ms = entry.duration_ms;
            info.end = parse_rfc3339(&entry.time);
            if entry.status == Status::Started {
                info.start = info.end.take();
                let mut result = JobResult::without_exit(
                    &id,
                    Status::Interrupted,
                    "daemon stopped while this command was running; it was not re-run",
                );
                result.output_file = entry.output_file;
                info = self.finalize(info, result)?;
                self.log.warn("recovered_interrupted", &[("id", text(id.as_str()))]);
            } else {
                self.emit(EventKind::Job(info.clone()));
            }
            self.history.insert(id, info);
        }
        Ok(())
    }

    /// Reads what was added to the inbox and takes in every request it has
    /// not seen, in file order. The inbox may be appended to or rewritten
    /// freely.
    fn scan_inbox(&mut self) -> Result<()> {
        if self.cleaning.is_some() {
            return Ok(()); // the inbox is about to be emptied
        }
        let metadata = match fs::metadata(&self.inbox) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.forget_inbox();
                return Ok(());
            }
            Err(error) => return Err(error).context("cannot look at the inbox"),
        };
        let modified = metadata.modified().ok();
        if self.inbox_settled && metadata.len() == self.inbox_size && modified == self.inbox_modified {
            return Ok(());
        }
        let data = match fs::read(&self.inbox) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.forget_inbox();
                return Ok(());
            }
            Err(error) => return Err(error).context("cannot read the inbox"),
        };
        self.inbox_size = metadata.len();
        self.inbox_modified = modified;
        self.inbox_settled = modified.and_then(|at| at.elapsed().ok()).is_some_and(|age| age > SETTLED_AFTER);

        // What follows the last newline is a line still being written.
        let complete = data.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1);
        let complete = &data[..complete];
        let from = if complete.starts_with(&self.inbox_seen) {
            self.inbox_seen.len()
        } else {
            // Rewritten, not appended to: look at every line again.
            self.inbox_lines = 0;
            0
        };
        if from == complete.len() {
            self.inbox_seen.truncate(from);
            return Ok(());
        }
        self.active();
        let added = complete[from..].to_vec();
        self.inbox_seen = complete.to_vec();

        for line in added.split(|byte| *byte == b'\n') {
            self.inbox_lines += 1;
            let line = line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            let request = match serde_json::from_slice::<Request>(line) {
                Err(error) => Err(error.to_string()),
                Ok(request) if request.id.is_empty() => Err("\"id\" is required".to_string()),
                Ok(request) => match request.kind() {
                    Some(kind) => Ok((request, kind)),
                    None => Err("exactly one of \"cmd\", \"script\", \"cancel\" and \"clean\" is required".to_string()),
                },
            };
            let (request, kind) = match request {
                Ok(valid) => valid,
                Err(reason) => {
                    // Log a bad line once, not every time the file is read.
                    if self.warned.insert(line.to_vec()) {
                        self.log.warn("inbox_bad_line", &[("line", self.inbox_lines.into()), ("reason", text(reason))]);
                    }
                    continue;
                }
            };
            if self.handled.contains(&request.id) {
                self.backfill(&request, kind);
                continue;
            }
            if self.jobs.contains_key(&request.id) {
                continue;
            }
            match kind {
                Kind::Command => self.enqueue(request)?,
                Kind::Cancel => self.cancel_request(&request)?,
                Kind::Clean => self.clean_request(request)?,
            }
            if self.cleaning.is_some() {
                return Ok(()); // the rest of this inbox is being discarded
            }
        }
        Ok(())
    }

    /// Tells observers the command of a request that an earlier daemon
    /// handled: the outbox has its status, only the inbox has its command.
    fn backfill(&mut self, request: &Request, kind: Kind) {
        let Some(mut info) = self.history.remove(&request.id) else {
            return;
        };
        info.kind = kind;
        info.bg = request.bg;
        info.cmd = request.summary();
        info.request = Some(Arc::new(request.clone()));
        self.emit(EventKind::Job(info));
    }

    /// Puts a command in the queue, or holds it for approval.
    fn enqueue(&mut self, request: Request) -> Result<()> {
        let id = request.id.clone();
        let mut info = JobInfo::new(&id, Kind::Command, Status::Queued);
        info.cmd = request.summary();
        info.request = Some(Arc::new(request.clone()));
        info.bg = request.bg;
        if self.approve && !self.allowed(&request) {
            info.status = Status::Pending;
            if !self.noted.contains(&id) {
                self.append_outbox(&Progress {
                    id: id.clone(),
                    status: Status::Pending,
                    output_file: String::new(),
                    time: now_rfc3339(),
                })?;
                self.noted.insert(id.clone());
            }
            self.log.info("approval_pending", &[("id", text(id.as_str())), ("cmd", text(info.cmd.as_str()))]);
        }
        self.emit(EventKind::Job(info.clone()));
        self.jobs.insert(id.clone(), Job { request, info, stop: None });
        self.queue.push(id);
        self.dirty = true;
        Ok(())
    }

    /// Whether a request may run without approval: its command starts with
    /// an allowed prefix and has nothing in it that could chain a second
    /// command, and the request changes nothing about how the command runs.
    /// A script, extra environment variables or another shell could each
    /// turn an allowed command into something else.
    fn allowed(&self, request: &Request) -> bool {
        if !request.script.is_empty()
            || !request.env.is_empty()
            || !request.preset.is_empty()
            || !request.shell.is_empty()
        {
            return false;
        }
        let command = request.cmd.trim();
        if command.contains([';', '&', '|', '<', '>', '`', '$', '\n', '\r', '(', ')', '{', '}']) {
            return false;
        }
        self.cfg.allow.iter().map(|prefix| prefix.trim()).any(|prefix| {
            !prefix.is_empty()
                && (command == prefix || command.strip_prefix(prefix).is_some_and(|rest| rest.starts_with(' ')))
        })
    }

    /// Starts every queued command that may run now.
    fn schedule(&mut self) -> Result<()> {
        if self.cleaning.is_some() {
            if !self.running.is_empty() {
                return Ok(());
            }
            return match self.cleaning.take() {
                Some(request) => self.clean(&request),
                None => Ok(()),
            };
        }
        if self.paused || self.queue.is_empty() {
            return Ok(());
        }
        let mut foreground_free = self.foreground.is_none();
        let waiting = std::mem::take(&mut self.queue);
        let mut keep = Vec::new();
        let mut outcome = Ok(());
        for id in waiting {
            let Some(job) = self.jobs.get(&id) else {
                continue;
            };
            let background = job.request.bg;
            let wait = if outcome.is_err() || job.info.status == Status::Pending {
                true
            } else if background {
                self.background >= self.cfg.jobs
            } else {
                !foreground_free
            };
            if wait {
                if !background {
                    foreground_free = false; // nothing in the serial queue may overtake it
                }
                keep.push(id);
                continue;
            }
            match self.start(&id) {
                Ok(started) => {
                    if started && !background {
                        foreground_free = false;
                    }
                }
                Err(error) => outcome = Err(error),
            }
        }
        self.queue = keep;
        outcome
    }

    /// Checks a request's options and fills in the defaults.
    fn resolve(&self, request: &Request, name: &str) -> Result<JobSpec, String> {
        let mut shell = self.cfg.shell;
        if !request.shell.is_empty() {
            shell = Shell::parse(&request.shell)
                .ok_or_else(|| format!("bad \"shell\" {:?}: want {SHELL_NAMES}", request.shell))?;
        } else if let Some(named) = Shell::from_shebang(&request.script) {
            shell = named;
        }

        let mut timeout = self.cfg.timeout;
        if !request.timeout.is_empty() {
            timeout = parse_duration(&request.timeout).ok().filter(|timeout| !timeout.is_zero()).ok_or_else(|| {
                format!("bad \"timeout\" {:?}: want a duration such as \"90s\" or \"10m\"", request.timeout)
            })?;
        }
        if let Some(most) = self.cfg.max_timeout {
            timeout = timeout.min(most);
        }

        let mut max_output = self.cfg.max_output;
        if request.max_output < 0 {
            return Err(format!("bad \"max_output\" {}: want a positive number of bytes", request.max_output));
        }
        if request.max_output > 0 {
            max_output = usize::try_from(request.max_output).unwrap_or(usize::MAX).min(self.cfg.max_output_limit);
        }

        let mut dir = self.cfg.cwd.clone();
        if !request.cwd.is_empty() {
            dir = dir.join(&request.cwd);
            if !dir.is_dir() {
                return Err(format!("bad \"cwd\" {:?}: not a directory", request.cwd));
            }
        }

        let mut env = presets::resolve(&self.dir, &request.preset)?;
        for (name, value) in &request.env {
            if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
                return Err(format!("bad \"env\" name {name:?}"));
            }
            env.push((name.clone(), value.clone()));
        }

        let log_rel = format!("{JOBS}/{name}.log");
        let jobs = self.dir.join(JOBS);
        let (argv, script) = if request.script.is_empty() {
            if !request.args.is_empty() {
                return Err("\"args\" needs \"script\"; put a command's arguments in \"cmd\"".to_string());
            }
            (shell.command(&request.cmd)?, None)
        } else {
            if request.script.len() > MAX_SCRIPT {
                return Err(format!("\"script\" is {} bytes; the most is {MAX_SCRIPT}", request.script.len()));
            }
            // The command may run in another directory, so the shell is
            // given the script's full path.
            let file = jobs.join(format!("{name}.script.{}", shell.script_extension()));
            let file = std::path::absolute(&file).unwrap_or(file);
            (shell.script(&file, &request.args)?, Some((file, request.script.clone())))
        };

        Ok(JobSpec {
            id: request.id.clone(),
            argv,
            shell,
            command_line: (!request.cmd.is_empty()).then(|| request.cmd.clone()),
            script,
            dir,
            env,
            stdin: request.stdin.clone(),
            timeout,
            max_output,
            log_path: jobs.join(format!("{name}.log")),
            log_rel,
            max_log: self.cfg.max_log,
            split: request.split,
        })
    }

    /// Begins a command. A request with bad options gets its final line here
    /// and is not started. The returned error is only about the outbox: if
    /// results cannot be recorded, the daemon must stop.
    fn start(&mut self, id: &str) -> Result<bool> {
        let Some(job) = self.jobs.get(id) else {
            return Ok(false);
        };
        let spec = match self.resolve(&job.request, &job.info.name) {
            Ok(spec) => spec,
            Err(reason) => {
                self.log.warn("bad_request", &[("id", text(id)), ("reason", text(reason.as_str()))]);
                let info = job.info.clone();
                self.finalize(info, JobResult::without_exit(id, Status::Failed, &reason))?;
                return Ok(false);
            }
        };
        // An old result file would look like this run's result to a reader.
        let _ = fs::remove_file(self.dir.join(JOBS).join(format!("{}.json", job.info.name)));

        // Record `started` before running: from here on this id is never run
        // again, even if the daemon is killed before the command finishes.
        let began = SystemTime::now();
        self.append_outbox(&Progress {
            id: id.to_string(),
            status: Status::Started,
            output_file: spec.log_rel.clone(),
            time: rfc3339(began),
        })?;
        self.handled.insert(id.to_string());

        let (stop, stopped) = watch::channel(Stop::No);
        let Some(job) = self.jobs.get_mut(id) else {
            return Ok(false);
        };
        job.info.start = Some(began);
        job.info.status = Status::Started;
        job.stop = Some(stop);
        let background = job.request.bg;
        let info = job.info.clone();
        self.log.info(
            "command_start",
            &[
                ("id", text(id)),
                ("cmd", text(info.cmd.as_str())),
                ("bg", background.into()),
                ("shell", text(spec.shell.as_str())),
                ("timeout", text(format_duration(spec.timeout))),
            ],
        );

        self.running.push(id.to_string());
        if background {
            self.background += 1;
        } else {
            self.foreground = Some(id.to_string());
        }
        self.dirty = true;
        self.active();
        self.emit(EventKind::Job(info));

        let done = self.done.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            // The command runs in a task of its own, so that if it panics
            // the request still gets its one final line.
            let result = match tokio::spawn(run_job(spec, stopped)).await {
                Ok(result) => result,
                Err(error) => JobResult::without_exit(&id, Status::Failed, &format!("internal error: {error}")),
            };
            let _ = done.send((id, result));
        });
        Ok(true)
    }

    /// Records the result of a command that has ended.
    fn finish(&mut self, id: &str, result: JobResult) -> Result<()> {
        self.running.retain(|running| running != id);
        let Some(job) = self.jobs.get(id) else {
            return Ok(());
        };
        if job.request.bg {
            self.background = self.background.saturating_sub(1);
        } else if self.foreground.as_deref() == Some(id) {
            self.foreground = None;
        }
        let info = job.info.clone();
        let fields = [
            ("id", text(id)),
            ("status", text(result.status.as_str())),
            ("exit", result.exit.into()),
            ("duration_ms", result.duration_ms.into()),
            ("output_bytes", result.output_bytes.into()),
            ("truncated", result.truncated.into()),
        ];
        let outcome = self.finalize(info, result);
        self.log.info("command_done", &fields);
        outcome.map(|_| ())
    }

    /// Writes the one final line of an id, to the outbox and to its result
    /// file, and tells observers.
    fn finalize(&mut self, mut info: JobInfo, mut result: JobResult) -> Result<JobInfo> {
        result.time = now_rfc3339();
        self.append_outbox(&result)?;
        self.handled.insert(result.id.clone());
        self.jobs.remove(&result.id);
        self.dirty = true;
        self.active();

        // The result file is a convenience for callers; the outbox is the record.
        if let Ok(mut line) = serde_json::to_vec(&result) {
            line.push(b'\n');
            let _ = write_atomic(&self.dir.join(JOBS).join(format!("{}.json", job_file_name(&result.id))), &line);
        }

        info.status = result.status;
        info.exit = result.exit;
        info.duration_ms = result.duration_ms;
        info.end = Some(SystemTime::now());
        self.emit(EventKind::Job(info.clone()));
        Ok(info)
    }

    /// Writes the final line of a cancel or clean request.
    fn control(&mut self, request: &Request, kind: Kind, ok: bool, message: &str) -> Result<()> {
        let mut info = JobInfo::new(&request.id, kind, Status::Done);
        info.cmd = request.summary();
        info.start = Some(SystemTime::now());
        let mut result = JobResult::without_exit(&request.id, Status::Done, message);
        result.exit = 0;
        if !ok {
            result.status = Status::Failed;
            result.exit = 1;
        }
        self.finalize(info, result).map(|_| ())
    }

    /// Removes a command that has not started and gives it a final line.
    fn unqueue(&mut self, id: &str, status: Status, message: &str) -> Result<()> {
        self.queue.retain(|queued| queued != id);
        let Some(job) = self.jobs.get(id) else {
            return Ok(());
        };
        let info = job.info.clone();
        self.finalize(info, JobResult::without_exit(id, status, message)).map(|_| ())
    }

    /// Stops the command with the given id if it has not ended. It reports
    /// what it did and whether there was anything to cancel.
    fn cancel_job(&mut self, id: &str) -> Result<(String, bool)> {
        match self.jobs.get(id) {
            Some(Job { stop: Some(stop), .. }) => {
                // Its final line is written when the process tree is gone.
                let _ = stop.send(Stop::Cancelled);
                Ok((format!("cancelling {id:?}, which was running"), true))
            }
            Some(_) => {
                self.unqueue(id, Status::Cancelled, "cancelled before it started")?;
                Ok((format!("cancelled {id:?} before it started"), true))
            }
            None if self.handled.contains(id) => Ok((format!("nothing to cancel: {id:?} has already ended"), false)),
            None => Ok((format!("nothing to cancel: no request with id {id:?}"), false)),
        }
    }

    fn cancel_request(&mut self, request: &Request) -> Result<()> {
        let (message, ok) = self.cancel_job(&request.cancel)?;
        self.log.info(
            "cancel",
            &[
                ("id", text(request.id.as_str())),
                ("target", text(request.cancel.as_str())),
                ("result", text(message.as_str())),
            ],
        );
        self.control(request, Kind::Cancel, ok, &message)
    }

    /// Starts a clean: it stops everything, and `schedule` does the rest
    /// once nothing is running.
    fn clean_request(&mut self, request: Request) -> Result<()> {
        let (running, waiting) = (self.running.len(), self.queue.len());
        if running + waiting > 0 && !request.force {
            self.log.warn(
                "clean_refused",
                &[("id", text(request.id.as_str())), ("running", running.into()), ("waiting", waiting.into())],
            );
            let message = format!("not cleaned: {running} running, {waiting} waiting; cancel them or use \"force\"");
            return self.control(&request, Kind::Clean, false, &message);
        }
        while let Some(id) = self.queue.first().cloned() {
            self.unqueue(&id, Status::Cancelled, "cancelled by a clean")?;
        }
        for id in &self.running {
            if let Some(stop) = self.jobs.get(id).and_then(|job| job.stop.as_ref()) {
                let _ = stop.send(Stop::Cancelled);
            }
        }
        self.cleaning = Some(request);
        Ok(())
    }

    /// Archives (or deletes) the inbox, the outbox and the job files and
    /// starts a new epoch, in which ids may be used again.
    fn clean(&mut self, request: &Request) -> Result<()> {
        self.outbox = None;
        let archived = archive_queue(&self.dir, self.epoch, request.purge);
        self.outbox = Some(open_append(&self.outbox_path()).context("cannot reopen the outbox")?);
        let archive = match archived {
            Ok(archive) => archive,
            Err(error) => {
                return self.control(request, Kind::Clean, false, &format!("not cleaned: {error}"));
            }
        };
        self.reset();
        self.epoch += 1;
        let mut message = format!("cleaned; epoch {}", self.epoch);
        if !archive.is_empty() {
            message.push_str(&format!("; old files are in {archive}"));
        }
        self.log.info(
            "clean",
            &[("id", text(request.id.as_str())), ("epoch", self.epoch.into()), ("archive", text(archive.as_str()))],
        );
        self.emit(EventKind::Clean);
        self.control(request, Kind::Clean, true, &message)
    }

    /// Carries out an operator's command.
    fn act(&mut self, action: Action) -> Result<()> {
        self.dirty = true;
        self.active();
        match action {
            Action::Cancel(id) => {
                let (message, _) = self.cancel_job(&id)?;
                self.log.info("cancel", &[("id", text("")), ("target", text(id)), ("result", text(message))]);
            }
            Action::Approve(id) => {
                if let Some(job) = self.jobs.get_mut(&id).filter(|job| job.info.status == Status::Pending) {
                    job.info.status = Status::Queued;
                    let info = job.info.clone();
                    self.log.info("approved", &[("id", text(id))]);
                    self.emit(EventKind::Job(info));
                }
            }
            Action::Reject(id) => {
                if self.jobs.get(&id).is_some_and(|job| job.info.status == Status::Pending) {
                    self.log.info("rejected", &[("id", text(id.as_str()))]);
                    self.unqueue(&id, Status::Rejected, "rejected by the operator; the command was not run")?;
                }
            }
            Action::ApproveMode(on) => {
                self.approve = on;
                if !on {
                    let mut released = Vec::new();
                    for id in &self.queue {
                        if let Some(job) = self.jobs.get_mut(id).filter(|job| job.info.status == Status::Pending) {
                            job.info.status = Status::Queued;
                            released.push(job.info.clone());
                        }
                    }
                    for info in released {
                        self.emit(EventKind::Job(info));
                    }
                }
                self.log.info("approve_mode", &[("on", on.into())]);
                self.emit(EventKind::State);
            }
            Action::Pause(on) => {
                self.paused = on;
                self.log.info("pause", &[("on", on.into())]);
                self.emit(EventKind::State);
            }
            Action::Clean { force, purge } => {
                let millis = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|since| since.as_millis())
                    .unwrap_or(0);
                let request =
                    Request { id: format!("clean-{millis}"), clean: true, force, purge, ..Request::default() };
                return self.clean_request(request);
            }
        }
        Ok(())
    }

    /// Writes `line` as one JSON line with a single write call, so a reader
    /// never finds half a line unless the daemon is killed mid-write.
    fn append_outbox<T: Serialize>(&mut self, line: &T) -> Result<()> {
        let mut bytes = serde_json::to_vec(line)?;
        bytes.push(b'\n');
        let written = match &mut self.outbox {
            Some(outbox) => outbox.write_all(&bytes),
            None => Err(io::Error::other("the outbox is not open")),
        };
        written.map_err(|error| {
            self.log.error("error", &[("op", text("append_outbox")), ("err", text(error.to_string()))]);
            anyhow!("cannot write the outbox: {error}")
        })
    }

    fn write_status(&mut self, state: &str) {
        let mut status = StatusFile {
            state: state.to_string(),
            heartbeat: now_rfc3339(),
            pid: std::process::id(),
            version: VERSION.to_string(),
            started: rfc3339(self.started),
            os: platform::OS_NAME.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            shell: self.cfg.shell.as_str().to_string(),
            shell_version: self.shell_version.clone(),
            cwd: self.cfg.cwd.display().to_string(),
            default_timeout: format_duration(self.cfg.timeout),
            max_timeout: self.cfg.max_timeout.map(format_duration).unwrap_or_default(),
            max_output: self.cfg.max_output,
            max_output_limit: self.cfg.max_output_limit,
            bg_jobs: self.cfg.jobs,
            epoch: self.epoch,
            approve: self.approve,
            paused: self.paused,
            presets: presets::load(&self.dir).0.into_keys().collect(),
            ..StatusFile::default()
        };
        for id in &self.queue {
            match self.jobs.get(id) {
                Some(job) if job.info.status == Status::Pending => status.pending.push(id.clone()),
                _ => status.queued += 1,
            }
        }
        for id in &self.running {
            status.running.push(id.clone());
            if let Some(job) = self.jobs.get(id) {
                status.jobs.push(RunningJob {
                    id: id.clone(),
                    cmd: job.info.cmd.clone(),
                    bg: job.info.bg,
                    since: job.info.start.map(rfc3339).unwrap_or_default(),
                });
            }
        }
        // A failure here (a reader holding the file open on Windows) is
        // repaired by the next heartbeat.
        if let Ok(mut data) = serde_json::to_vec_pretty(&status) {
            data.push(b'\n');
            let _ = write_atomic(&self.dir.join(STATUS), &data);
        }
        self.dirty = false;
    }
}

/// Moves the inbox, the outbox and the job files of `dir` into a new folder
/// under `archive/` (or deletes them, with `purge`) and leaves an empty queue
/// behind. It returns the archive folder, relative to `dir`. Nothing may have
/// the outbox open for writing.
pub fn archive_queue(dir: &Path, epoch: u64, purge: bool) -> io::Result<String> {
    let (inbox, outbox, jobs) = (dir.join(INBOX), dir.join(OUTBOX), dir.join(JOBS));
    let mut archive = String::new();
    if !purge {
        archive = format!("{ARCHIVE}/{}-epoch{epoch}", compact_time(SystemTime::now()));
        let mut into = dir.join(ARCHIVE).join(&archive[ARCHIVE.len() + 1..]);
        // Two cleans within one second must not share a folder.
        let mut attempt = 1;
        while into.exists() {
            attempt += 1;
            archive = format!("{ARCHIVE}/{}-epoch{epoch}-{attempt}", compact_time(SystemTime::now()));
            into = dir.join(ARCHIVE).join(&archive[ARCHIVE.len() + 1..]);
        }
        fs::create_dir_all(&into)?;
        // The inbox is copied and emptied in place, so a caller that holds
        // it open keeps appending to the same file.
        copy_if_present(&inbox, &into.join(INBOX))?;
        if fs::rename(&outbox, into.join(OUTBOX)).is_err() {
            copy_if_present(&outbox, &into.join(OUTBOX))?;
        }
        let _ = fs::rename(&jobs, into.join(JOBS));
    }
    let _ = fs::remove_dir_all(&jobs);
    match OpenOptions::new().write(true).open(&inbox).and_then(|file| file.set_len(0)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    if fs::remove_file(&outbox).is_err() {
        // Held open by a reader: empty it instead.
        let _ = OpenOptions::new().write(true).open(&outbox).and_then(|file| file.set_len(0));
    }
    fs::create_dir_all(&jobs)?;
    Ok(archive)
}
