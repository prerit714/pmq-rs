//! The command line: every subcommand, its flags, and the client commands
//! themselves. They are what a person, a script or an AI assistant uses
//! instead of writing JSON by hand.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::client::{
    Client, ClientError, EXIT_PMQ, EXIT_WAITING, Listing, Stream, exit_code, follow, last_lines, tail_lines,
};
use crate::daemon::archive_queue;
use crate::presets;
use crate::protocol::{JobResult, LOCK, MAX_SCRIPT, Request, STATUS, Status, VERSION};
use crate::shell::{SHELL_NAMES, Shell};
use crate::status::read_status;
use crate::util::{format_duration, new_id, parse_duration, shutdown_channel, write_atomic};

const ABOUT: &str = "Runs commands on this machine for a sandbox that can only touch files.";

const AFTER_HELP: &str = "\
With no command, pmq-rs serves the folder: a TUI in a terminal, plain logs otherwise.
Every command takes --dir (default .pmq). `pmq-rs COMMAND --help` lists its flags.
`pmq-rs docs` prints the complete documentation.";

#[derive(Parser, Debug)]
#[command(
    name = "pmq-rs",
    version = VERSION,
    about = ABOUT,
    after_help = AFTER_HELP,
    args_conflicts_with_subcommands = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub serve: ServeArgs,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Serve the folder: a TUI in a terminal, plain logs otherwise
    Serve(ServeArgs),
    /// Queue COMMAND, wait, print its output, exit with its code
    Run(RunArgs),
    /// Start COMMAND in the background and print its id
    Start(StartArgs),
    /// Run several commands side by side and print each result
    Batch(BatchArgs),
    /// Wait for ID, print its output, exit with its code
    Wait(WaitArgs),
    /// Print the end of what ID has written so far, without waiting
    Tail(TailArgs),
    /// Print everything ID has written so far
    Logs(LogsArgs),
    /// Stop ID, running or queued
    Cancel(CancelArgs),
    /// List requests and their state
    Ps(PsArgs),
    /// Show whether the daemon is alive and what it is running
    Status(StatusArgs),
    /// Archive the queue and start fresh
    Clean(CleanArgs),
    /// List the environment presets a request may name
    Presets(DirArg),
    /// Serve these as tools to an AI assistant (MCP over stdio)
    Mcp(DirArg),
    /// Print the complete documentation (markdown)
    Docs,
    /// Print the version
    Version,
}

fn duration(text: &str) -> Result<Duration, String> {
    let duration = parse_duration(text)?;
    if duration.is_zero() {
        return Err("must be more than zero".to_string());
    }
    Ok(duration)
}

fn shell(text: &str) -> Result<Shell, String> {
    Shell::parse(text).ok_or_else(|| format!("want {SHELL_NAMES}"))
}

fn positive(text: &str) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(number) if number > 0 => Ok(number),
        _ => Err("must be a positive number".to_string()),
    }
}

#[derive(Args, Debug, Clone)]
pub struct DirArg {
    /// The pmq folder
    #[arg(long, default_value = ".pmq", value_name = "DIR")]
    pub dir: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum LogFormat {
    /// Pretty on a terminal, JSON when piped
    Auto,
    Pretty,
    Json,
}

#[derive(Args, Debug, Clone)]
pub struct ServeArgs {
    /// Folder holding the inbox, the outbox and everything else
    #[arg(long, default_value = ".pmq", value_name = "DIR")]
    pub dir: PathBuf,
    /// Time limit per command
    #[arg(long, default_value = "5m", value_parser = duration, value_name = "DURATION")]
    pub timeout: Duration,
    /// Most a request may ask for with "timeout"
    #[arg(long, value_parser = duration, value_name = "DURATION")]
    pub max_timeout: Option<Duration>,
    /// sh, bash, powershell, pwsh or cmd [default: sh; on Windows, powershell]
    #[arg(long, value_parser = shell)]
    pub shell: Option<Shell>,
    /// Background commands that may run at once
    #[arg(long, default_value = "4", value_parser = positive, value_name = "N")]
    pub jobs: usize,
    /// Ask before running each command
    #[arg(long)]
    pub approve: bool,
    /// Command prefixes that need no approval, e.g. "go test,git status"
    #[arg(long, value_delimiter = ',', value_name = "PREFIXES")]
    pub allow: Vec<String>,
    /// Bytes of output kept in a result line
    #[arg(long, default_value = "65536", value_parser = positive, value_name = "BYTES")]
    pub max_output: usize,
    /// Bytes of output kept in a command's output file
    #[arg(long, default_value = "268435456", value_parser = positive, value_name = "BYTES")]
    pub max_log: usize,
    /// How often to look at the inbox when idle; it is checked far more often while there is activity
    #[arg(long, default_value = "100ms", value_parser = duration, value_name = "DURATION")]
    pub poll: Duration,
    /// Print logs instead of showing the TUI
    #[arg(long)]
    pub no_tui: bool,
    /// Terminal log format without the TUI
    #[arg(long, value_enum, default_value = "auto")]
    pub log_format: LogFormat,
}

/// What a command can be given, shared by `run`, `start` and `batch`.
#[derive(Args, Debug, Clone, Default)]
pub struct CommandOptions {
    /// Time limit, e.g. 90s [default: the daemon's]
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<String>,
    /// Working directory on the host
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,
    /// sh, bash, powershell, pwsh or cmd [default: the daemon's, or the script's first line]
    #[arg(long)]
    pub shell: Option<String>,
    /// Environment preset to apply; may be repeated
    #[arg(long = "preset", value_name = "NAME")]
    pub presets: Vec<String>,
    /// Extra environment variable; may be repeated
    #[arg(short = 'e', long = "env", value_name = "NAME=VALUE")]
    pub env: Vec<String>,
    /// Bytes of output to return [default: the daemon's]
    #[arg(long, value_name = "BYTES")]
    pub max_output: Option<i64>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ScriptOptions {
    /// Request id [default: generated]
    #[arg(long)]
    pub id: Option<String>,
    /// Run this script file instead of a command; "-" reads it from standard input. What follows are its arguments
    #[arg(short = 'f', long = "file", value_name = "FILE")]
    pub file: Option<PathBuf>,
    /// Text for the command's standard input
    #[arg(long, value_name = "TEXT")]
    pub stdin: Option<String>,
    /// Keep stdout and stderr apart
    #[arg(long)]
    pub split: bool,
}

#[derive(Args, Debug, Clone)]
pub struct RunArgs {
    #[command(flatten)]
    pub dir: DirArg,
    #[command(flatten)]
    pub options: CommandOptions,
    #[command(flatten)]
    pub script: ScriptOptions,
    /// Run beside the queue instead of in it
    #[arg(long)]
    pub bg: bool,
    /// Stop waiting after this long and exit 123; the command keeps running
    #[arg(long, value_parser = duration, value_name = "DURATION")]
    pub wait: Option<Duration>,
    /// Print output while the command runs
    #[arg(long)]
    pub follow: bool,
    /// Print the whole output file, not the bounded output
    #[arg(long)]
    pub full: bool,
    /// Print only the last N lines of the output
    #[arg(long, value_name = "N")]
    pub tail: Option<usize>,
    /// The command, or with --file the script's arguments
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct StartArgs {
    #[command(flatten)]
    pub dir: DirArg,
    #[command(flatten)]
    pub options: CommandOptions,
    #[command(flatten)]
    pub script: ScriptOptions,
    /// The command, or with --file the script's arguments
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct BatchArgs {
    #[command(flatten)]
    pub dir: DirArg,
    #[command(flatten)]
    pub options: CommandOptions,
    /// Prefix of the request ids; each command gets PREFIX-1, PREFIX-2, …
    #[arg(long, value_name = "PREFIX")]
    pub id: Option<String>,
    /// Stop waiting after this long and exit 123; the commands keep running
    #[arg(long, value_parser = duration, value_name = "DURATION")]
    pub wait: Option<Duration>,
    /// Print only the last N lines of each output
    #[arg(long, value_name = "N")]
    pub tail: Option<usize>,
    /// The commands, each one argument: batch 'npm test' 'cargo test'
    #[arg(required = true, value_name = "COMMAND")]
    pub commands: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct WaitArgs {
    #[command(flatten)]
    pub dir: DirArg,
    /// Stop waiting after this long, print the output so far and exit 123; the command keeps running
    #[arg(long, value_parser = duration, value_name = "DURATION")]
    pub timeout: Option<Duration>,
    /// Print the whole output file, not the bounded output
    #[arg(long)]
    pub full: bool,
    /// Print only the last N lines of the output
    #[arg(long, value_name = "N")]
    pub tail: Option<usize>,
    pub id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StreamArg {
    All,
    Out,
    Err,
}

impl From<StreamArg> for Stream {
    fn from(stream: StreamArg) -> Stream {
        match stream {
            StreamArg::All => Stream::All,
            StreamArg::Out => Stream::Stdout,
            StreamArg::Err => Stream::Stderr,
        }
    }
}

#[derive(Args, Debug, Clone)]
pub struct TailArgs {
    #[command(flatten)]
    pub dir: DirArg,
    /// How many lines to print
    #[arg(short = 'n', long, default_value = "40", value_name = "N")]
    pub lines: usize,
    /// Keep printing until the command ends
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// Which output of a command that was run with --split
    #[arg(long, value_enum, default_value = "all")]
    pub stream: StreamArg,
    pub id: String,
}

#[derive(Args, Debug, Clone)]
pub struct LogsArgs {
    #[command(flatten)]
    pub dir: DirArg,
    /// Keep printing until the command ends
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// Which output of a command that was run with --split
    #[arg(long, value_enum, default_value = "all")]
    pub stream: StreamArg,
    pub id: String,
}

#[derive(Args, Debug, Clone)]
pub struct CancelArgs {
    #[command(flatten)]
    pub dir: DirArg,
    pub id: String,
}

#[derive(Args, Debug, Clone)]
pub struct PsArgs {
    #[command(flatten)]
    pub dir: DirArg,
    /// Show every request, not only the last 20
    #[arg(short = 'a', long)]
    pub all: bool,
}

#[derive(Args, Debug, Clone)]
pub struct StatusArgs {
    #[command(flatten)]
    pub dir: DirArg,
    /// Print status.json as it is
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CleanArgs {
    #[command(flatten)]
    pub dir: DirArg,
    /// Cancel whatever is running or queued first
    #[arg(long)]
    pub force: bool,
    /// Delete the old files instead of archiving them
    #[arg(long)]
    pub purge: bool,
}

// --- helpers ---

fn fail(message: impl std::fmt::Display) -> i32 {
    eprintln!("pmq-rs: {message}");
    EXIT_PMQ
}

/// Prints to standard output. A closed pipe is not worth a panic.
fn put(text: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn elapsed(millis: u64) -> String {
    format_duration(Duration::from_millis(millis))
}

/// One line that says how a request ended.
pub fn outcome(result: &JobResult) -> String {
    let mut line = format!("{} {}", result.id, result.status);
    if result.status == Status::Failed && result.exit >= 0 {
        line.push_str(&format!(" (exit {})", result.exit));
    }
    line.push_str(&format!(" after {}", elapsed(result.duration_ms)));
    line
}

/// Builds the request for a command or a script.
fn request(
    id: String,
    options: &CommandOptions,
    script: &ScriptOptions,
    words: &[String],
    bg: bool,
) -> Result<Request, String> {
    let mut request = Request {
        id,
        bg,
        timeout: options.timeout.clone().unwrap_or_default(),
        cwd: options.cwd.clone().unwrap_or_default(),
        shell: options.shell.clone().unwrap_or_default(),
        preset: options.presets.clone(),
        max_output: options.max_output.unwrap_or(0),
        stdin: script.stdin.clone().unwrap_or_default(),
        split: script.split,
        ..Request::default()
    };
    if !request.timeout.is_empty() {
        duration(&request.timeout).map_err(|reason| format!("bad --timeout {:?}: {reason}", request.timeout))?;
    }
    if !request.shell.is_empty() && Shell::parse(&request.shell).is_none() {
        return Err(format!("unknown --shell {:?}: want {SHELL_NAMES}", request.shell));
    }
    let mut env = BTreeMap::new();
    for pair in &options.env {
        match pair.split_once('=') {
            Some((name, value)) if !name.is_empty() => env.insert(name.to_string(), value.to_string()),
            _ => return Err(format!("bad --env {pair:?}: want NAME=VALUE")),
        };
    }
    request.env = env;

    match &script.file {
        Some(file) => {
            let text = if file.as_os_str() == "-" {
                let mut text = String::new();
                io::stdin()
                    .read_to_string(&mut text)
                    .map_err(|error| format!("cannot read the script from standard input: {error}"))?;
                text
            } else {
                fs::read_to_string(file).map_err(|error| format!("cannot read {}: {error}", file.display()))?
            };
            if text.trim().is_empty() {
                return Err("the script is empty".to_string());
            }
            if text.len() > MAX_SCRIPT {
                return Err(format!("the script is {} bytes; the most is {MAX_SCRIPT}", text.len()));
            }
            request.script = text;
            request.args = words.to_vec();
        }
        None => {
            request.cmd = words.join(" ");
            if request.cmd.trim().is_empty() {
                return Err("a command is required (or a script, with --file)".to_string());
            }
        }
    }
    Ok(request)
}

/// How a finished request is printed.
#[derive(Clone, Copy, Default)]
struct Show {
    full: bool,
    /// The output was printed while the command ran.
    followed: bool,
    tail: Option<usize>,
}

/// Prints a result the way `run` does and returns the exit code.
fn report(client: &Client, result: &JobResult, show: Show) -> i32 {
    let log = client.output_path(&result.id, Stream::All);
    let has_file = !result.output_file.is_empty();
    if show.followed && has_file {
        // Already on the screen.
    } else if let (Some(stdout), Some(stderr)) = (&result.stdout, &result.stderr) {
        // Each stream goes where the command sent it.
        let (mut stdout, mut stderr) = (stdout.clone(), stderr.clone());
        if show.full {
            stdout = fs::read_to_string(client.output_path(&result.id, Stream::Stdout)).unwrap_or(stdout);
            stderr = fs::read_to_string(client.output_path(&result.id, Stream::Stderr)).unwrap_or(stderr);
        }
        if let Some(count) = show.tail {
            stdout = last_lines(&stdout, count).to_string();
            stderr = last_lines(&stderr, count).to_string();
        }
        put(&stdout);
        eprint!("{stderr}");
    } else if let Some(count) = show.tail {
        match tail_lines(&log, count) {
            Ok((text, _)) if has_file => put(&text),
            _ => put(last_lines(&result.output, count)),
        }
    } else if show.full && has_file {
        if let Ok(mut file) = File::open(&log) {
            let _ = io::copy(&mut file, &mut io::stdout().lock());
        }
    } else {
        put(&result.output);
    }
    if result.status != Status::Done {
        eprintln!("pmq-rs: {}", outcome(result));
    }
    exit_code(result)
}

/// Says that a wait ran out, after showing where the output stands.
fn still_running(client: &Client, id: &str, limit: Option<Duration>, show: Show) -> i32 {
    if !show.followed
        && let Ok((text, _)) = tail_lines(&client.output_path(id, Stream::All), show.tail.unwrap_or(40))
    {
        put(&text);
        if !text.is_empty() && !text.ends_with('\n') {
            put("\n");
        }
    }
    let waited = limit.map(|limit| format!(" after {}", format_duration(limit))).unwrap_or_default();
    eprintln!("pmq-rs: {id} is still running{waited}; `pmq-rs wait {id}` waits for it again");
    EXIT_WAITING
}

// --- commands ---

pub async fn run(args: RunArgs) -> i32 {
    let client = Client::new(&args.dir.dir);
    let id = args.script.id.clone().unwrap_or_else(|| new_id("r"));
    let request = match request(id, &args.options, &args.script, &args.command, args.bg) {
        Ok(request) => request,
        Err(reason) => return fail(reason),
    };
    if let Err(error) = client.submit(&request) {
        return fail(error);
    }
    let show = Show { full: args.full, followed: args.follow, tail: args.tail };
    let (stop, stopped) = shutdown_channel();
    let following = args
        .follow
        .then(|| tokio::spawn(follow(client.output_path(&request.id, Stream::All), 0, io::stdout(), stopped)));
    let waited = client.wait(&request.id, args.wait).await;
    stop.stop();
    if let Some(following) = following {
        let _ = following.await;
    }
    match waited {
        Ok(result) => report(&client, &result, show),
        Err(ClientError::StillRunning) => still_running(&client, &request.id, args.wait, show),
        Err(error) => fail(error),
    }
}

pub fn start(args: StartArgs) -> i32 {
    let client = Client::new(&args.dir.dir);
    let id = args.script.id.clone().unwrap_or_else(|| new_id("r"));
    let request = match request(id, &args.options, &args.script, &args.command, true) {
        Ok(request) => request,
        Err(reason) => return fail(reason),
    };
    match client.submit(&request) {
        Ok(()) => {
            put(&format!("{}\n", request.id));
            0
        }
        Err(error) => fail(error),
    }
}

pub async fn batch(args: BatchArgs) -> i32 {
    let client = Client::new(&args.dir.dir);
    let prefix = args.id.clone().unwrap_or_else(|| new_id("b"));
    let mut requests = Vec::new();
    for (index, command) in args.commands.iter().enumerate() {
        let id = format!("{prefix}-{}", index + 1);
        match request(id, &args.options, &ScriptOptions::default(), std::slice::from_ref(command), true) {
            Ok(request) => requests.push(request),
            Err(reason) => return fail(reason),
        }
    }
    for request in &requests {
        if let Err(error) = client.submit(request) {
            return fail(error);
        }
    }
    // Every command is already running, so they are waited for in order;
    // the total time is that of the slowest.
    let began = std::time::Instant::now();
    let (mut failed, mut waiting) = (0, 0);
    for request in &requests {
        let left = args.wait.map(|limit| limit.saturating_sub(began.elapsed()));
        let waited = match left {
            Some(left) if left.is_zero() => client.result(&request.id).ok_or(ClientError::StillRunning),
            left => client.wait(&request.id, left).await,
        };
        put(&format!("==> {}: {}\n", request.id, request.cmd));
        match waited {
            Ok(result) => {
                let text = match args.tail {
                    Some(count) => last_lines(&result.output, count),
                    None => &result.output,
                };
                put(text);
                if !text.is_empty() && !text.ends_with('\n') {
                    put("\n");
                }
                put(&format!("<== {}\n", outcome(&result)));
                if result.status != Status::Done {
                    failed += 1;
                }
            }
            Err(ClientError::StillRunning) => {
                if let Ok((text, _)) =
                    tail_lines(&client.output_path(&request.id, Stream::All), args.tail.unwrap_or(40))
                {
                    put(&text);
                    if !text.is_empty() && !text.ends_with('\n') {
                        put("\n");
                    }
                }
                put(&format!("<== {} still running\n", request.id));
                waiting += 1;
            }
            Err(error) => return fail(error),
        }
    }
    if waiting > 0 {
        eprintln!("pmq-rs: {waiting} of {} still running; `pmq-rs wait ID` waits for one", requests.len());
        return EXIT_WAITING;
    }
    if failed > 0 {
        eprintln!("pmq-rs: {failed} of {} did not succeed", requests.len());
        return 1;
    }
    0
}

pub async fn wait(args: WaitArgs) -> i32 {
    let client = Client::new(&args.dir.dir);
    if client.result(&args.id).is_none()
        && let Err(error) = client.alive()
    {
        return fail(error);
    }
    let show = Show { full: args.full, followed: false, tail: args.tail };
    match client.wait(&args.id, args.timeout).await {
        Ok(result) => report(&client, &result, show),
        Err(ClientError::StillRunning) => still_running(&client, &args.id, args.timeout, show),
        Err(error) => fail(error),
    }
}

/// Where a request stands, in words.
fn standing(client: &Client, id: &str) -> String {
    if let Some(result) = client.result(id) {
        return outcome(&result);
    }
    match client.list().into_iter().find(|row| row.id == id) {
        Some(Listing { status: Status::Started, started, .. }) => {
            let running = started
                .and_then(|at| SystemTime::now().duration_since(at).ok())
                .map(|since| format!(" for {}", format_duration(Duration::from_secs(since.as_secs()))))
                .unwrap_or_default();
            format!("{id} running{running}")
        }
        Some(row) => format!("{id} {}", row.status),
        None => format!("{id} unknown"),
    }
}

pub async fn tail(args: TailArgs) -> i32 {
    let client = Client::new(&args.dir.dir);
    let path = client.output_path(&args.id, args.stream.into());
    let size = match tail_lines(&path, args.lines) {
        Ok((text, _)) => {
            put(&text);
            if !args.follow && !text.is_empty() && !text.ends_with('\n') {
                put("\n");
            }
            fs::metadata(&path).map(|metadata| metadata.len()).unwrap_or(0)
        }
        Err(_) => match client.result(&args.id) {
            // No command ran (bad options, cancelled early): pmq's message.
            Some(result) => {
                put(&result.output);
                0
            }
            None => return fail(format!("no output for {:?}", args.id)),
        },
    };
    if args.follow && client.result(&args.id).is_none() {
        let (stop, stopped) = shutdown_channel();
        let following = tokio::spawn(follow(path, size, io::stdout(), stopped));
        let _ = client.wait(&args.id, None).await;
        stop.stop();
        let _ = following.await;
    }
    eprintln!("[{}]", standing(&client, &args.id));
    0
}

pub async fn logs(args: LogsArgs) -> i32 {
    let client = Client::new(&args.dir.dir);
    let path = client.output_path(&args.id, args.stream.into());
    if !path.exists() {
        return fail(format!("no output for {:?}", args.id));
    }
    let (stop, stopped) = shutdown_channel();
    if !args.follow || client.result(&args.id).is_some() {
        stop.stop();
    }
    let following = tokio::spawn(follow(path, 0, io::stdout(), stopped));
    if args.follow {
        let _ = client.wait(&args.id, None).await;
    }
    stop.stop();
    let _ = following.await;
    0
}

/// Submits a cancel or clean request and prints the daemon's answer.
async fn control(client: &Client, request: Request) -> i32 {
    if let Err(error) = client.submit(&request) {
        return fail(error);
    }
    match client.wait(&request.id, None).await {
        Ok(result) => {
            put(result.output.strip_prefix("pmq: ").unwrap_or(&result.output));
            i32::from(result.status != Status::Done)
        }
        Err(error) => fail(error),
    }
}

pub async fn cancel(args: CancelArgs) -> i32 {
    let request = Request { id: new_id("cancel"), cancel: args.id, ..Request::default() };
    control(&Client::new(&args.dir.dir), request).await
}

/// Asks the daemon to clean, or does it directly if none is running.
pub async fn clean(args: CleanArgs) -> i32 {
    let client = Client::new(&args.dir.dir);
    if client.alive().is_ok() {
        let request =
            Request { id: new_id("clean"), clean: true, force: args.force, purge: args.purge, ..Request::default() };
        return control(&client, request).await;
    }
    // No daemon: nothing is running, so the files can be moved here. Holding
    // the lock keeps a daemon from starting halfway through.
    let Ok(lock) = OpenOptions::new().read(true).write(true).open(client.dir.join(LOCK)) else {
        return fail(format!("{} is not a pmq folder", client.dir.display()));
    };
    if matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)) {
        return fail("a daemon is starting or stopping; try again");
    }
    let mut status = read_status(&client.dir).unwrap_or_default();
    let archive = match archive_queue(&client.dir, status.epoch, args.purge) {
        Ok(archive) => archive,
        Err(error) => {
            eprintln!("pmq-rs: not cleaned: {error}");
            return 1;
        }
    };
    status.epoch += 1;
    status.state = "stopped".to_string();
    status.running.clear();
    status.pending.clear();
    status.jobs.clear();
    status.queued = 0;
    if let Ok(mut data) = serde_json::to_vec_pretty(&status) {
        data.push(b'\n');
        let _ = write_atomic(&client.dir.join(STATUS), &data);
    }
    let old = if archive.is_empty() { String::new() } else { format!("; old files are in {archive}") };
    put(&format!("cleaned; epoch {}{old}\n", status.epoch));
    0
}

fn one_line(text: &str, most: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > most {
        let cut: String = line.chars().take(most - 3).collect();
        return format!("{cut}...");
    }
    line
}

pub fn status(args: StatusArgs) -> i32 {
    let dir = &args.dir.dir;
    let Some(status) = read_status(dir) else {
        return fail(ClientError::NoDaemon);
    };
    if args.json {
        put(&fs::read_to_string(dir.join(STATUS)).unwrap_or_default());
        return i32::from(!status.alive());
    }
    let state = if status.state == "running" && !status.alive() {
        format!("not responding (last heartbeat {})", status.heartbeat)
    } else {
        status.state.clone()
    };
    let mut text = String::new();
    text.push_str(&format!(
        "daemon   {state}, pid {}, version {}, epoch {}\n",
        status.pid, status.version, status.epoch
    ));
    text.push_str(&format!(
        "host     {}/{}, shell {} {}\n",
        status.os, status.arch, status.shell, status.shell_version
    ));
    text.push_str(&format!("cwd      {}\n", status.cwd));
    text.push_str(&format!(
        "limits   timeout {}, output {} bytes, {} background\n",
        status.default_timeout, status.max_output, status.bg_jobs
    ));
    let mut modes = Vec::new();
    if status.approve {
        modes.push("approval is on: each command waits for the user");
    }
    if status.paused {
        modes.push("paused: nothing new starts");
    }
    if !modes.is_empty() {
        text.push_str(&format!("modes    {}\n", modes.join("; ")));
    }
    text.push_str(&format!("running  {}\n", status.running.len()));
    let widest = status.jobs.iter().map(|job| job.id.chars().count()).max().unwrap_or(0);
    for job in &status.jobs {
        let since = crate::util::parse_rfc3339(&job.since)
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .map(|since| format_duration(Duration::from_secs(since.as_secs())))
            .unwrap_or_default();
        let kind = if job.bg { "bg" } else { "  " };
        text.push_str(&format!("  {:<widest$}  {kind}  {since:>8}  {}\n", job.id, one_line(&job.cmd, 60)));
    }
    text.push_str(&format!(
        "waiting  {} queued, {} pending approval {}\n",
        status.queued,
        status.pending.len(),
        status.pending.join(" ")
    ));
    text.push_str(&format!("presets  {}\n", status.presets.join(", ")));
    put(&text);
    i32::from(!status.alive())
}

pub fn ps(args: PsArgs) -> i32 {
    let mut rows = Client::new(&args.dir.dir).list();
    if !args.all && rows.len() > 20 {
        rows.drain(..rows.len() - 20);
    }
    let mut table =
        vec![["ID".to_string(), "STATUS".to_string(), "EXIT".to_string(), "TIME".to_string(), "COMMAND".to_string()]];
    for row in rows {
        let (exit, time) = if row.status.is_final() {
            (row.exit.to_string(), elapsed(row.duration_ms))
        } else {
            (String::new(), String::new())
        };
        let mut command = one_line(&row.cmd, 60);
        if row.bg {
            command = format!("[bg] {command}");
        }
        table.push([row.id, row.status.to_string(), exit, time, command]);
    }
    let mut widths = [0usize; 4];
    for row in &table {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut text = String::new();
    for row in &table {
        for (width, cell) in widths.iter().zip(row) {
            text.push_str(&format!("{cell:<width$}  "));
        }
        text.push_str(&row[4]);
        text.push('\n');
    }
    put(&text);
    0
}

pub fn presets(args: DirArg) -> i32 {
    let (presets, problem) = presets::load(&args.dir);
    let mut text = String::new();
    for (name, variables) in &presets {
        text.push_str(name);
        text.push('\n');
        for (variable, value) in variables {
            text.push_str(&format!("  {variable}={value}\n"));
        }
    }
    put(&text);
    match problem {
        Some(problem) => {
            eprintln!("pmq-rs: {problem}");
            1
        }
        None => 0,
    }
}

/// Whether both ends of the terminal are there for a TUI.
pub fn interactive() -> bool {
    io::stdout().is_terminal() && io::stdin().is_terminal()
}
