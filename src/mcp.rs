//! `pmq-rs mcp`: the client commands as tools for an AI assistant, speaking
//! the Model Context Protocol (JSON-RPC 2.0, one message per line) on stdin
//! and stdout. Like every client it only reads the daemon's files and appends
//! to the inbox, so it works from inside a sandbox that shares the folder.

use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

use crate::client::{Client, ClientError, Stream, last_lines, read_tail, tail_lines};
use crate::protocol::{JobResult, Request, Status, VERSION};
use crate::status::read_status;
use crate::util::{format_duration, new_id};

const INSTRUCTIONS: &str = "pmq runs shell commands on the user's host machine, outside your sandbox. \
Call status first to learn the host's OS and shell. Use run for ordinary commands, start for ones that keep running, \
and batch for several that can run side by side. For anything with awkward quoting, pass it as `script` instead of `command`. \
A long command returns its id when wait_seconds runs out; call wait with that id instead of sleeping. \
Each command runs with the user's permissions: run only what the task needs.";

/// How long `run` and `wait` wait unless told otherwise.
const DEFAULT_WAIT_SECONDS: u64 = 120;

fn tools() -> Value {
    let command_options = json!({
        "command": {"type": "string", "description": "Shell command to run on the host, in the host's shell (see the status tool)."},
        "script": {"type": "string", "description": "Instead of command: the text of a script. It is written to a file on the host and run from there, so nothing in it needs quoting. A first line such as #!/usr/bin/env bash picks the shell."},
        "args": {"type": "array", "items": {"type": "string"}, "description": "Arguments for the script."},
        "timeout": {"type": "string", "description": "Time limit such as \"90s\" or \"10m\". Default: the daemon's."},
        "cwd": {"type": "string", "description": "Working directory on the host, absolute or relative to the daemon's."},
        "shell": {"type": "string", "description": "sh, bash, powershell, pwsh or cmd. Default: the daemon's."},
        "stdin": {"type": "string", "description": "Text for the command's standard input."},
        "max_output": {"type": "integer", "description": "Bytes of output to return; longer output is cut to its start and end."},
        "env": {"type": "object", "description": "Extra environment variables.", "additionalProperties": {"type": "string"}},
        "preset": {"type": "array", "items": {"type": "string"}, "description": "Named sets of environment variables to apply; the status tool lists them. quiet-npm silences npm's verbose logging."},
        "split": {"type": "boolean", "description": "Return stdout and stderr separately instead of combined."}
    });
    let with = |extra: Value| {
        let mut all = command_options.as_object().cloned().unwrap_or_default();
        all.extend(extra.as_object().cloned().unwrap_or_default());
        Value::Object(all)
    };
    let wait_seconds = json!({"type": "integer", "description": "How long to wait for the result before returning with the command still running. Default 120."});
    let tail_lines =
        json!({"type": "integer", "description": "Return only this many lines from the end of the output."});
    let object =
        |required: Value, properties: Value| json!({"type": "object", "properties": properties, "required": required});
    json!([
        {
            "name": "run",
            "description": "Run a command or a script on the host and return its output and exit status. Commands run one at a time, in order. If it is still running after wait_seconds, the id is returned; call wait with it.",
            "inputSchema": object(json!([]), with(json!({"wait_seconds": wait_seconds, "tail_lines": tail_lines}))),
        },
        {
            "name": "start",
            "description": "Start a long-running command (a server, a watcher, a long build) in the background on the host and return its id at once. Follow it with wait or output, stop it with cancel.",
            "inputSchema": object(json!([]), with(json!({}))),
        },
        {
            "name": "batch",
            "description": "Run several independent commands side by side on the host and return each result. Takes as long as the slowest.",
            "inputSchema": object(json!(["commands"]), json!({
                "commands": {"type": "array", "items": {"type": "string"}, "description": "The commands, one shell command each."},
                "timeout": command_options["timeout"],
                "cwd": command_options["cwd"],
                "shell": command_options["shell"],
                "env": command_options["env"],
                "preset": command_options["preset"],
                "wait_seconds": wait_seconds,
                "tail_lines": tail_lines,
            })),
        },
        {
            "name": "wait",
            "description": "Wait for a command started earlier. Returns as soon as it ends, with its output and exit status; if it is still running after wait_seconds, returns the end of its output so far.",
            "inputSchema": object(json!(["id"]), json!({
                "id": {"type": "string", "description": "The command's id."},
                "wait_seconds": {"type": "integer", "description": "How long to wait. Default 120."},
                "tail_lines": tail_lines,
            })),
        },
        {
            "name": "output",
            "description": "Return what a command has written so far, running or finished, without waiting.",
            "inputSchema": object(json!(["id"]), json!({
                "id": {"type": "string", "description": "The command's id."},
                "tail_bytes": {"type": "integer", "description": "How much of the end of the output to return. Default 16384."},
                "tail_lines": {"type": "integer", "description": "Instead of tail_bytes: how many lines from the end."},
                "stream": {"type": "string", "enum": ["all", "stdout", "stderr"], "description": "Which output, for a command that was run with split. Default all."},
            })),
        },
        {
            "name": "cancel",
            "description": "Stop a command that is running or waiting. Its whole process tree is killed.",
            "inputSchema": object(json!(["id"]), json!({"id": {"type": "string", "description": "The command's id."}})),
        },
        {
            "name": "status",
            "description": "Describe the host (OS, shell, working directory, limits, presets), what is running and for how long, and list recent commands with their state.",
            "inputSchema": object(json!([]), json!({})),
        },
        {
            "name": "clean",
            "description": "Archive every request and result and start with an empty queue. Ids can be reused afterwards.",
            "inputSchema": object(json!([]), json!({
                "force": {"type": "boolean", "description": "Also cancel commands that are running or waiting."},
                "purge": {"type": "boolean", "description": "Delete the old files instead of archiving them."},
            })),
        },
    ])
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ToolArguments {
    command: String,
    script: String,
    args: Vec<String>,
    commands: Vec<String>,
    timeout: String,
    cwd: String,
    shell: String,
    stdin: String,
    max_output: i64,
    env: BTreeMap<String, String>,
    #[serde(deserialize_with = "name_or_names")]
    preset: Vec<String>,
    split: bool,
    wait_seconds: u64,
    id: String,
    tail_bytes: u64,
    tail_lines: usize,
    stream: String,
    force: bool,
    purge: bool,
}

fn name_or_names<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Names {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<Names>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(Names::One(name)) => vec![name],
        Some(Names::Many(names)) => names,
    })
}

/// The text of a tool's answer and whether it is an error.
type Answer = (String, bool);

fn problem(error: impl std::fmt::Display) -> Answer {
    (format!("pmq: {error}"), true)
}

fn with_newline(mut text: String) -> String {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// Renders a result for the model: the output, then one status line.
fn describe(result: &JobResult, tail: usize) -> Answer {
    let cut = |text: &str| {
        if tail > 0 { last_lines(text, tail).to_string() } else { text.to_string() }
    };
    let mut text = match (&result.stdout, &result.stderr) {
        (Some(stdout), Some(stderr)) => {
            format!("--- stdout ---\n{}--- stderr ---\n{}", with_newline(cut(stdout)), with_newline(cut(stderr)))
        }
        _ => with_newline(cut(&result.output)),
    };
    text.push_str(&format!("[{}: {}", result.id, result.status));
    if result.status == Status::Failed && result.exit >= 0 {
        text.push_str(&format!(", exit {}", result.exit));
    }
    text.push_str(&format!(", {}", format_duration(Duration::from_millis(result.duration_ms))));
    if result.truncated {
        text.push_str(&format!(", output cut from {} bytes; the output tool returns more", result.output_bytes));
    }
    text.push(']');
    (text, result.status != Status::Done)
}

/// Waits up to `seconds` for `id` and describes where it stands.
async fn wait_for(client: &Client, id: &str, seconds: u64, tail: usize) -> Answer {
    let seconds = if seconds == 0 { DEFAULT_WAIT_SECONDS } else { seconds };
    match client.wait(id, Some(Duration::from_secs(seconds))).await {
        Ok(result) => describe(&result, tail),
        Err(ClientError::StillRunning) => {
            let so_far = tail_lines(&client.output_path(id, Stream::All), if tail > 0 { tail } else { 20 })
                .map(|(text, _)| with_newline(text))
                .unwrap_or_default();
            (
                format!("{so_far}[{id}: still running after {seconds}s; call wait with this id, or output, or cancel]"),
                false,
            )
        }
        Err(error) => problem(error),
    }
}

fn command_request(id: String, arguments: &ToolArguments, command: &str, bg: bool) -> Request {
    Request {
        id,
        cmd: command.to_string(),
        bg,
        timeout: arguments.timeout.clone(),
        cwd: arguments.cwd.clone(),
        shell: arguments.shell.clone(),
        env: arguments.env.clone(),
        preset: arguments.preset.clone(),
        ..Request::default()
    }
}

fn status_text(client: &Client) -> Answer {
    let Some(status) = read_status(&client.dir).filter(|status| status.alive()) else {
        return problem(ClientError::NoDaemon);
    };
    let mut text = format!(
        "host: {}/{}, shell {} {}\ncwd: {}\n",
        status.os, status.arch, status.shell, status.shell_version, status.cwd
    );
    text.push_str(&format!(
        "limits: default timeout {}, {} bytes of output per result, {} background commands\n",
        status.default_timeout, status.max_output, status.bg_jobs
    ));
    text.push_str(&format!("presets: {}\n", status.presets.join(", ")));
    if status.approve {
        text.push_str("approval: on; each command waits until the user approves it\n");
    }
    if status.paused {
        text.push_str("paused: the user has paused the queue; nothing new starts\n");
    }
    if !status.jobs.is_empty() {
        text.push_str("running now:\n");
        for job in &status.jobs {
            let since = crate::util::parse_rfc3339(&job.since)
                .and_then(|at| at.elapsed().ok())
                .map(|since| format!(" for {}", format_duration(Duration::from_secs(since.as_secs()))))
                .unwrap_or_default();
            text.push_str(&format!("  {}{since}  {}\n", job.id, shorten(&job.cmd, 70)));
        }
    }
    let rows = client.list();
    text.push_str("recent commands:\n");
    for row in rows.iter().skip(rows.len().saturating_sub(15)) {
        text.push_str(&format!("  {}  {}  {}\n", row.id, row.status, shorten(&row.cmd, 70)));
    }
    if rows.is_empty() {
        text.push_str("  (none)\n");
    }
    (text.trim_end().to_string(), false)
}

fn shorten(text: &str, most: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > most {
        let cut: String = line.chars().take(most - 3).collect();
        return format!("{cut}...");
    }
    line
}

/// Runs one tool.
async fn call_tool(client: &Client, name: &str, arguments: ToolArguments) -> Answer {
    let need_id = || (!arguments.id.is_empty()).then_some(()).ok_or_else(|| problem("\"id\" is required"));
    match name {
        "run" | "start" => {
            let background = name == "start";
            let mut request = command_request(new_id("m"), &arguments, &arguments.command, background);
            request.script = arguments.script.clone();
            request.args = arguments.args.clone();
            request.stdin = arguments.stdin.clone();
            request.max_output = arguments.max_output;
            request.split = arguments.split;
            match (request.cmd.is_empty(), request.script.is_empty()) {
                (true, true) => return problem("\"command\" or \"script\" is required"),
                (false, false) => return problem("give \"command\" or \"script\", not both"),
                _ => {}
            }
            if let Err(error) = client.submit(&request) {
                return problem(error);
            }
            if background {
                return (
                    format!(
                        "[{}: started in the background; follow it with wait or output, stop it with cancel]",
                        request.id
                    ),
                    false,
                );
            }
            wait_for(client, &request.id, arguments.wait_seconds, arguments.tail_lines).await
        }
        "batch" => {
            if arguments.commands.is_empty() {
                return problem("\"commands\" is required");
            }
            let prefix = new_id("m");
            let mut ids = Vec::new();
            for (index, command) in arguments.commands.iter().enumerate() {
                let request = command_request(format!("{prefix}-{}", index + 1), &arguments, command, true);
                if let Err(error) = client.submit(&request) {
                    return problem(error);
                }
                ids.push(request.id);
            }
            let seconds = if arguments.wait_seconds == 0 { DEFAULT_WAIT_SECONDS } else { arguments.wait_seconds };
            let began = std::time::Instant::now();
            let (mut text, mut bad) = (String::new(), false);
            for (id, command) in ids.iter().zip(&arguments.commands) {
                let left = seconds.saturating_sub(began.elapsed().as_secs()).max(1);
                let (answer, failed) = wait_for(client, id, left, arguments.tail_lines).await;
                text.push_str(&format!("==> {}\n{answer}\n\n", shorten(command, 100)));
                bad |= failed;
            }
            (text.trim_end().to_string(), bad)
        }
        "wait" => match need_id() {
            Ok(()) => wait_for(client, &arguments.id, arguments.wait_seconds, arguments.tail_lines).await,
            Err(answer) => answer,
        },
        "output" => {
            if let Err(answer) = need_id() {
                return answer;
            }
            let stream = match arguments.stream.as_str() {
                "" | "all" => Stream::All,
                "stdout" => Stream::Stdout,
                "stderr" => Stream::Stderr,
                other => {
                    return problem(format!("bad \"stream\" {other:?}: want all, stdout or stderr"));
                }
            };
            let path = client.output_path(&arguments.id, stream);
            let read = if arguments.tail_lines > 0 {
                tail_lines(&path, arguments.tail_lines)
            } else {
                read_tail(&path, if arguments.tail_bytes == 0 { 16 << 10 } else { arguments.tail_bytes })
            };
            let Ok((mut text, cut)) = read else {
                return problem(format!("no output for {:?}", arguments.id));
            };
            let state = match client.result(&arguments.id) {
                Some(result) => result.status.to_string(),
                None => "still running".to_string(),
            };
            if cut {
                text.insert_str(0, "[earlier output not shown]\n");
            }
            (format!("{}[{}: {state}]", with_newline(text), arguments.id), false)
        }
        "cancel" | "clean" => {
            let mut request = Request { id: new_id(name), ..Request::default() };
            if name == "cancel" {
                if let Err(answer) = need_id() {
                    return answer;
                }
                request.cancel = arguments.id.clone();
            } else {
                request.clean = true;
                request.force = arguments.force;
                request.purge = arguments.purge;
            }
            if let Err(error) = client.submit(&request) {
                return problem(error);
            }
            match client.wait(&request.id, None).await {
                Ok(result) => (result.output.trim().to_string(), result.status != Status::Done),
                Err(error) => problem(error),
            }
        }
        "status" => status_text(client),
        _ => problem(format!("unknown tool {name:?}")),
    }
}

#[derive(Deserialize)]
struct RpcRequest {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct ToolCall {
    name: String,
    #[serde(default)]
    arguments: Option<ToolArguments>,
}

fn send(out: &mut impl Write, id: &Value, body: Result<Value, (i32, String)>) -> std::io::Result<()> {
    let message = match body {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    };
    let mut line = message.to_string();
    line.push('\n');
    out.write_all(line.as_bytes())?;
    out.flush()
}

/// Answers requests from `input` on `out` until `input` ends.
pub async fn serve(client: &Client, input: impl AsyncBufRead + Unpin, mut out: impl Write) -> std::io::Result<()> {
    let mut lines = input.lines();
    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<RpcRequest>(line) else {
            send(&mut out, &Value::Null, Err((-32700, "parse error".to_string())))?;
            continue;
        };
        // A message without an id is a notification: nothing to answer.
        let Some(id) = request.id else { continue };
        let body = match request.method.as_str() {
            "initialize" => {
                let version = request.params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2025-06-18");
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "pmq-rs", "version": VERSION},
                    "instructions": INSTRUCTIONS,
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            "tools/call" => match serde_json::from_value::<ToolCall>(request.params) {
                Ok(call) => {
                    let (text, is_error) = call_tool(client, &call.name, call.arguments.unwrap_or_default()).await;
                    Ok(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
                }
                Err(error) => Err((-32602, format!("invalid params: {error}"))),
            },
            other => Err((-32601, format!("method not found: {other}"))),
        };
        send(&mut out, &id, body)?;
    }
    Ok(())
}
