//! A real daemon against a temporary folder, for the tests to talk to.
#![allow(dead_code)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use pmq_rs::client::Client;
use pmq_rs::daemon::{self, Config};
use pmq_rs::logging::Logger;
use pmq_rs::protocol::{Action, Event, EventKind, JobInfo, JobResult, Status, job_file_name};
use pmq_rs::status::read_status;
use pmq_rs::util::{ShutdownHandle, shutdown_channel};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// How long a test waits for something that should happen at once.
pub const PATIENCE: Duration = Duration::from_secs(20);

pub struct Harness {
    /// Where commands run.
    pub root: TempDir,
    /// The pmq folder, `<root>/.pmq`.
    pub dir: PathBuf,
    pub act: mpsc::Sender<Action>,
    pub events: mpsc::UnboundedReceiver<Event>,
    stop: ShutdownHandle,
    task: JoinHandle<anyhow::Result<()>>,
}

pub fn config(root: &Path) -> Config {
    let mut config = Config::new(root.join(".pmq"));
    config.cwd = root.to_path_buf();
    config.poll = Duration::from_millis(20);
    config.poll_active = Duration::from_millis(5);
    config.heartbeat = Duration::from_millis(100);
    config
}

pub async fn start() -> Harness {
    start_in(tempfile::tempdir().unwrap(), |_| {}).await
}

pub async fn start_with(tweak: impl FnOnce(&mut Config)) -> Harness {
    start_in(tempfile::tempdir().unwrap(), tweak).await
}

/// Starts a daemon on `root` and returns once it is serving.
pub async fn start_in(root: TempDir, tweak: impl FnOnce(&mut Config)) -> Harness {
    // What the commands in these tests are made of.
    #[cfg(unix)]
    require(&["sh", "sleep", "cat", "head", "tr", "ls", "basename"]);
    #[cfg(windows)]
    require(&["powershell", "cmd", "ping", "tasklist", "taskkill"]);
    let mut config = config(root.path());
    config.log = Logger::open(&config.dir, None, None).unwrap();
    let (events, seen) = mpsc::unbounded_channel();
    config.events = Some(events);
    tweak(&mut config);
    let dir = config.dir.clone();
    let (act, actions) = mpsc::channel(64);
    let (stop, stopped) = shutdown_channel();
    let task = tokio::spawn(daemon::run(config, Some(actions), stopped));
    let harness = Harness { root, dir, act, events: seen, stop, task };
    let began = Instant::now();
    loop {
        if read_status(&harness.dir).is_some_and(|status| status.alive() && status.pid == std::process::id()) {
            // A status file left by an earlier daemon on this folder says
            // "stopped" until the new one writes its own.
            break;
        }
        assert!(!harness.task.is_finished(), "the daemon stopped while starting");
        assert!(began.elapsed() < PATIENCE, "the daemon did not start");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    harness
}

impl Harness {
    pub fn path(&self, relative: &str) -> PathBuf {
        self.dir.join(relative)
    }

    pub fn client(&self) -> Client {
        Client::new(&self.dir)
    }

    /// Appends text to the inbox exactly as given.
    pub fn send_raw(&self, text: &str) {
        let mut inbox = OpenOptions::new().append(true).create(true).open(self.path("inbox.jsonl")).unwrap();
        inbox.write_all(text.as_bytes()).unwrap();
    }

    /// Appends one request line to the inbox.
    pub fn send(&self, request: Value) {
        self.send_raw(&format!("{request}\n"));
    }

    /// The final line of `id`, waiting for it if need be.
    pub async fn result(&self, id: &str) -> JobResult {
        let path = self.path(&format!("jobs/{}.json", job_file_name(id)));
        let began = Instant::now();
        loop {
            if let Ok(data) = fs::read(&path)
                && let Ok(result) = serde_json::from_slice::<JobResult>(&data)
                && result.id == id
            {
                return result;
            }
            assert!(began.elapsed() < PATIENCE, "no result for {id:?}; outbox:\n{}", self.outbox_text());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub fn outbox_text(&self) -> String {
        fs::read_to_string(self.path("outbox.jsonl")).unwrap_or_default()
    }

    /// Every outbox line, parsed. A line that is not JSON fails the test.
    pub fn outbox(&self) -> Vec<Value> {
        self.outbox_text().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    /// The statuses the outbox records for `id`, in order.
    pub fn statuses(&self, id: &str) -> Vec<String> {
        self.outbox()
            .iter()
            .filter(|line| line["id"] == id)
            .map(|line| line["status"].as_str().unwrap().to_string())
            .collect()
    }

    /// Every log event with this message.
    pub fn logged(&self, message: &str) -> Vec<Value> {
        fs::read_to_string(self.path("pmq.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["msg"] == message)
            .collect()
    }

    /// Waits until the daemon reports `id` with `status`.
    pub async fn until(&mut self, id: &str, status: Status) -> JobInfo {
        let waited = tokio::time::timeout(PATIENCE, async {
            loop {
                match self.events.recv().await {
                    Some(Event { kind: EventKind::Job(job), .. }) if job.id == id && job.status == status => {
                        return job;
                    }
                    Some(_) => {}
                    None => panic!("the daemon stopped before {id:?} was {status}"),
                }
            }
        })
        .await;
        waited.unwrap_or_else(|_| panic!("{id:?} never became {status}; outbox:\n{}", self.outbox_text()))
    }

    pub async fn action(&self, action: Action) {
        self.act.send(action).await.unwrap();
    }

    /// Stops the daemon and returns the folder it served.
    pub async fn stop(self) -> TempDir {
        self.stop.stop();
        tokio::time::timeout(PATIENCE, self.task).await.expect("the daemon did not stop").unwrap().unwrap();
        self.root
    }

    /// Runs the pmq-rs binary against this folder.
    pub async fn pmq(&self, args: &[&str]) -> Output {
        self.pmq_with_input(args, "").await
    }

    pub async fn pmq_with_input(&self, args: &[&str], input: &str) -> Output {
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_pmq-rs"))
            .args(args)
            .current_dir(self.root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).await.unwrap();
        drop(stdin);
        tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
            .await
            .expect("pmq-rs did not exit")
            .unwrap()
    }

    /// Runs the helper script the daemon wrote into its folder.
    pub async fn helper(&self, args: &[&str]) -> Output {
        self.helper_with_tools(None, args).await
    }

    /// Runs the helper script where only the programs in `tools` exist.
    pub async fn helper_with_tools(&self, tools: Option<&std::path::Path>, args: &[&str]) -> Output {
        let sh = find_program("sh").expect("sh");
        let mut command = tokio::process::Command::new(sh);
        if let Some(tools) = tools {
            command.env("PATH", tools);
        }
        let run =
            command.arg(self.path("pmq.sh")).args(args).current_dir(self.root.path()).stdin(Stdio::null()).output();
        tokio::time::timeout(Duration::from_secs(60), run).await.expect("pmq.sh did not exit").unwrap()
    }
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

pub fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

/// Runs a blocking call, such as waiting for a client process, without
/// holding up the daemon that runs in the same test.
pub async fn blocking<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(call).await.unwrap()
}

/// Waits until `check` holds.
pub async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let began = Instant::now();
    while !check() {
        assert!(began.elapsed() < PATIENCE, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Whether a process with this id exists.
#[cfg(unix)]
pub fn process_exists(pid: &str) -> bool {
    let pid: i32 = pid.trim().parse().expect("a process id");
    // Signal 0 checks without sending anything.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Ends a process the test left behind on purpose.
#[cfg(unix)]
pub fn end_process(pid: &str) {
    let pid: i32 = pid.trim().parse().expect("a process id");
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
}

/// Where a program is, if it is installed.
pub fn find_program(name: &str) -> Option<PathBuf> {
    pmq_rs::platform::find_program(name)
}

/// Stops the test with a clear message unless every one of these programs
/// is installed. The tests run real commands and take none of them for
/// granted.
pub fn require(tools: &[&str]) {
    for tool in tools {
        assert!(
            find_program(tool).is_some(),
            "this test runs real commands and needs `{tool}`, which was not found on PATH; install it to run the test"
        );
    }
}
