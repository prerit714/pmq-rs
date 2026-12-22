<h1 align="center">pmq-rs</h1>

<p align="center">
  <b>Run commands on your host machine from a sandbox that can only touch files.</b>
</p>

<p align="center">
  <a href="https://github.com/prerit714/pmq-rs/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/prerit714/pmq-rs/ci.yml?branch=main&label=ci&style=flat-square" alt="ci"></a>
  <img src="https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust&style=flat-square" alt="Rust 1.89 or later">
  <img src="https://img.shields.io/badge/platform-linux%20%7C%20macOS%20%7C%20windows-informational?style=flat-square" alt="Linux, macOS and Windows">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT licence"></a>
</p>

<p align="center">
  <img src="docs/tui.svg" alt="The pmq-rs TUI: the status, queue, history and events panels on the left, the output of a running build on the right" width="868">
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#the-tui">The TUI</a> ·
  <a href="#commands">Commands</a> ·
  <a href="#giving-it-to-an-ai-assistant">For AI assistants</a> ·
  <a href="#protocol">Protocol</a> ·
  <a href="#speed">Speed</a>
</p>

AI desktop apps work on your repository inside a Linux sandbox. The sandbox can read and
write the repo's files, but it cannot reach your real toolchain, your Docker daemon, your
devices or your network. pmq-rs bridges that gap with files in the shared folder:

<p align="center">
  <img src="docs/how-it-works.svg" alt="The AI assistant in the sandbox appends requests to inbox.jsonl in the shared folder; pmq-rs on the host polls it, runs each command in your shell and writes results to outbox.jsonl and jobs, which the assistant reads" width="868">
</p>

The assistant appends a request to `.pmq/inbox.jsonl`. pmq-rs, running on the host, sees
it, runs the command in your shell and writes the result to `.pmq/outbox.jsonl` and
`.pmq/jobs/`, where the assistant reads it.

Every request gets exactly one result, matched by `id`. One program, no database, no
network, no background service.

> [!WARNING]
> pmq-rs executes whatever is written to the inbox, with your user's permissions. It is a
> deliberate hole in the sandbox. Only run it against a folder shared with a sandbox you
> would trust with your shell, stop it when you are done, and consider `--approve`, which
> makes every command wait for your yes.

## Why pmq-rs

pmq-rs is [pmq](https://github.com/prerit714/pmq) written again from scratch in Rust
(tokio, clap, ratatui, serde). It speaks the same protocol and keeps the same files, so a
caller of one works with the other.

- **Fast.** A command comes back about 3 ms after it is sent, where pmq takes 250 ms. The
  program is 2.6 MB and starts in under 2 ms. See [Speed](#speed).
- **Waits that fit a tool's time limit.** `wait ID --timeout 170s` returns the moment the
  job ends, or says it is still running and lets you wait again.
- **No quoting.** `run -f build.sh` sends a script as data; the host runs it from a file.
- **A TUI with vim keys.** Counts, visual mode, search, a command line, the mouse.
- **Nothing assumed.** The helper script, the install scripts and the daemon check for
  every tool they use and name the one that is missing.
- **Tested where it runs.** Linux, macOS and Windows on every push, with the TUI drawn at
  every window size from 1×1 to 120×50.

[What is new compared with pmq](#what-is-new-compared-with-pmq) has the whole list.

## Install

You need [Rust](https://rustup.rs) 1.89 or later and git.

```sh
cargo install --git https://github.com/prerit714/pmq-rs
```

Or with the install script, which clones, builds and puts `pmq-rs` on your PATH. It checks
for each tool it needs and says which one is missing:

```sh
curl -fsSL https://raw.githubusercontent.com/prerit714/pmq-rs/main/install.sh | sh
```

```powershell
irm https://raw.githubusercontent.com/prerit714/pmq-rs/main/install.ps1 | iex
```

From a clone: `cargo build --release`, then copy `target/release/pmq-rs` where you like.

## Quick start

On the host, in the repository the sandbox shares:

```sh
pmq-rs                 # serve ./.pmq; shows the TUI
```

In the sandbox, or in any other terminal:

```sh
pmq-rs run 'cargo test'                  # prints the output, exits with the exit code
sh .pmq/pmq.sh run 'cargo test'          # the same where only sh is available
```

Add `.pmq/` to your `.gitignore`.

## What is new compared with pmq

| Need | pmq-rs |
| --- | --- |
| Wait for a long job without polling, within a tool's time limit | `pmq-rs wait ID --timeout 170s` returns as soon as the job ends, with its exit code and output. If the wait runs out first it prints the output so far and exits **123**; the job keeps running and `wait` picks it up again. `run --wait 170s` does both steps in one. |
| See what a job has written so far | `pmq-rs tail ID [-n 40] [-f]` prints the end of the output without waiting. `pmq-rs status` lists what is running, since when. |
| Stop fighting the quoting | `pmq-rs run -f build.sh [ARG…]` sends a script file (`-f -` reads standard input). Its text travels as data and the host runs it from a file, so nothing is quoted. A `#!` line picks the shell (`bash`, `sh`, `pwsh`), or `--shell bash` does. |
| Tell stdout from stderr | `--split`: the result gains `stdout` and `stderr`, and the program prints each to its own stream. |
| Quiet noisy tools | `--preset quiet-npm` sets npm's log level to errors only; `--preset ci` sets `CI=true NO_COLOR=1 TERM=dumb`. Your own presets go in `.pmq/presets.json`. |
| Run several commands at once | `pmq-rs batch 'npm test' 'cargo test' 'go vet ./...'` runs them side by side, prints each result and exits non-zero if any failed. |
| Ids in any case | `pmq.sh -i jestA` uses `jesta` and says so, instead of refusing. |
| Missing tools | Nothing is assumed to be installed. `pmq.sh` checks for each tool before a command uses it and names the one that is missing; the daemon looks for its shell when it starts and warns if it is not there. |

All of these are in the program, in `pmq.sh` and in the MCP tools.

**One thing is stricter.** In pmq, `-allow` looks only at the command text, so an allowed
command with a hostile `PATH` in `env` runs without asking. In pmq-rs a request that
carries `env`, `preset`, `shell` or `script` always waits for approval when approval is
on, and the TUI shows all of them, and the whole script, before you answer.

Flags are written the usual way (`--dir`, not `-dir`), and `-f` now means a script file;
output is followed with `--follow`.

## The TUI

`pmq-rs` in a terminal shows what the daemon is doing and lets you steer it. It is laid out
like lazygit: numbered panels on the left, a main view on the right, one line of keys at
the bottom.

- **Status** is the daemon: serving or paused, approval on or off, the epoch, counts.
- **Queue** holds what is waiting or running, oldest first. **History** holds what has
  ended, newest first. **Events** is the log.
- The **main view** shows the selected request: its output as it grows, or, for a request
  that waits for approval, everything it would do.

**Read output like a file.** `l` enters the main view, which is a read-only vim buffer:
`j` `k` `gg` `G`, `ctrl+d` `ctrl+u`, `/` to search, `n` and `N` for the next match, `V` to
select lines and `y` to copy them.

<p align="center">
  <img src="docs/tui-search.svg" alt="A failed test run in the main view, with both matches of a search for FAILED highlighted" width="868">
</p>

**See everything before you say yes.** With `--approve`, a request waits until you press
`space` (run it) or `dd` (reject it). The main view shows its options and the whole
script, numbered.

<p align="center">
  <img src="docs/tui-approve.svg" alt="A deploy script waiting for approval: its preset, its time limit and every line of the script are shown" width="868">
</p>

**Any window size.** Below 80 columns the views are stacked, in a short window one view is
shown at a time, and below 30×10 it says the window is too small. `+` and `_` zoom the
focused view.

<p align="center">
  <img src="docs/tui-small.svg" alt="The same TUI in a window of 46 by 16 cells, its four panels stacked" width="414">
</p>

### Keys

Keys follow vim. A number before a key is a count: `3j` moves three rows, `4G` goes to
row four, `3dd` cancels three requests. `V` selects several rows, or several lines of
output, and `d`, `y`, `r` or `space` then act on all of them. After a prefix such as `g`,
`y`, `z` or `ctrl+w`, the bottom line lists what can follow. `?` lists every key that
applies where you are, and `/` filters that list:

<p align="center">
  <img src="docs/tui-keys.svg" alt="The key menu, opened with a question mark: each key and what it does" width="868">
</p>

<details>
<summary><b>Every key, as a table</b></summary>

<!-- keys:start -->
| Key | What it does | Where |
| --- | --- | --- |
| `space` | approve the selected requests | Queue, History |
| `d` | cancel or reject the selected requests | Queue, History |
| `r` | run the selected requests again | Queue, History |
| `y` | copy the selected commands or lines | lists, main view |
| `V esc` | stop selecting | lists, main view |
| `space` | approve | Queue, History, main view |
| `dd` | reject | Queue, History, main view |
| `dd` | cancel | Queue, History, main view |
| `r` | run again | Queue, History, main view |
| `R` | edit the command, then run it | Queue, History, main view |
| `y` | copy: yy yc yi yo yp | Queue, History, main view |
| `yy` | copy the command | Queue, History |
| `yy` | copy the line | Events, main view |
| `yc` | copy the command | Queue, History, main view |
| `yi` | copy the id | Queue, History, main view |
| `yo` | copy the output | Queue, History, main view |
| `yp` | copy the path of the output file | Queue, History, main view |
| `f` | follow the output as it grows, or stop | Queue, History, main view |
| `l enter` | into the main view | panels |
| `h esc` | back to the panel | main view |
| `esc` | clear the filter, the search, then the zoom | panels |
| `tab` | next panel | everywhere |
| `S-tab` | previous panel | everywhere |
| `g1-g4` | go to a panel by its number | everywhere |
| `^W w` | next view, the main view included | everywhere |
| `^W j k` | the panel below, or above | everywhere |
| `^W h l` | the panels, or the main view | everywhere |
| `^W o` | only this view: zoom all the way | everywhere |
| `^W =` | every view at its usual size | everywhere |
| `+ _` | zoom in, or out | everywhere |
| `3j 4G` | a number before a key repeats it or names a row | everywhere |
| `j ↓` | down | everywhere |
| `k ↑` | up | everywhere |
| `gg` | the first row, or the row of the number before it | everywhere |
| `G` | the last row, or the row of the number before it | everywhere |
| `ctrl+d u` | half a page down, or up | everywhere |
| `ctrl+f b` | a page down, or up | everywhere |
| `H M L` | the top, middle or bottom row on the screen | lists, main view |
| `{ }` | the previous or next request that needs a look | Queue, History, main view |
| `zt zz zb` | scroll the cursor's line to the top, middle or bottom | main view |
| `ctrl+e y` | scroll a line down, or up | main view |
| `zh zl` | scroll sideways, after :set nowrap | main view |
| `V` | select rows or lines; then d, y, r or space | lists, main view |
| `/` | filter the lists | Queue, History, Events |
| `/` | search the main view | Status, main view |
| `n N` | the next match, or the previous | Status, main view |
| `a` | ask before each command, or stop asking | everywhere |
| `p` | pause the queue, or resume it | everywhere |
| `C` | clean: archive everything, start a new epoch | everywhere |
| `!` | run a command | everywhere |
| `:` | the command line | everywhere |
| `?` | every key | everywhere |
| `q ZZ` | quit | everywhere |
| `ZQ` | quit without asking | everywhere |
<!-- keys:end -->

</details>

`^W` is `ctrl+w`. The arrow keys, `home`, `end`, `pgup` and `pgdown` work where `h j k l`,
`gg`, `G`, `ctrl+b` and `ctrl+f` do, and `x` does what `dd` does. The mouse works too: a
click focuses a view and selects a row, the wheel scrolls.

### The command line

`:` opens it. `up` and `down` recall earlier lines, `tab` completes commands and ids,
`ctrl+w` and `ctrl+u` delete a word or the line.

| Command | What it does |
| --- | --- |
| `:run CMD`, `:!CMD` | queue a command |
| `:bg CMD` | start a command beside the queue |
| `:cancel ID` | stop a request |
| `:approve ID`, `:reject ID` | answer a request that waits for approval |
| `:approve on`, `:approve off` | ask before each command, or stop asking |
| `:pause`, `:resume` | stop starting new commands, or go on |
| `:clean`, `:clean!` | archive everything; with `!` cancel what is unfinished first |
| `:set wrap`, `:set nowrap` | wrap long lines in the main view, or scroll sideways with `zh` `zl` |
| `:noh` | forget the search |
| `:N` | go to row or line N |
| `:q`, `:q!` | quit; with `!` without asking |
| `:help` | list these commands |

Copying (`y…`) uses OSC 52, so it reaches your clipboard over SSH too, if your terminal
allows it. Colours are the terminal's own 16; `NO_COLOR` switches them off.

## Commands

```
pmq-rs [OPTIONS]                serve the folder: a TUI in a terminal, plain logs otherwise
pmq-rs run [OPTIONS] COMMAND    queue COMMAND, wait, print its output, exit with its code
pmq-rs run -f FILE [ARG…]       the same for a script file; "-" reads standard input
pmq-rs start [OPTIONS] COMMAND  start COMMAND in the background and print its id
pmq-rs batch 'CMD' 'CMD' …      run several commands side by side, print each result
pmq-rs wait ID [--timeout D]    wait for ID, print its output, exit with its code
pmq-rs tail ID [-n N] [-f]      print the end of what ID has written so far
pmq-rs logs ID [-f]             print everything ID has written so far
pmq-rs cancel ID                stop ID, running or queued
pmq-rs ps [-a]                  list requests and their state
pmq-rs status [--json]          is the daemon alive, what is it running
pmq-rs clean [--force] [--purge]  archive the queue and start fresh
pmq-rs presets                  list the environment presets
pmq-rs mcp                      serve these as tools to an AI assistant (MCP over stdio)
pmq-rs docs                     print this document
pmq-rs version
```

Every command takes `--dir` (default `.pmq`). `pmq-rs COMMAND --help` lists its flags.

Options of `run`, `start` and `batch`:

| Option | Meaning |
| --- | --- |
| `--timeout 90s` | time limit for the command |
| `--cwd DIR` | working directory on the host |
| `--shell bash` | `sh`, `bash`, `powershell`, `pwsh` or `cmd` |
| `--preset NAME` | environment preset; may be repeated |
| `-e NAME=VALUE` | extra environment variable; may be repeated |
| `--max-output BYTES` | bytes of output to return |
| `--id ID` | request id; for `batch` the prefix of `ID-1`, `ID-2`, … |
| `-f FILE` | run a script file instead of a command (`run`, `start`) |
| `--stdin TEXT` | text for the command's standard input (`run`, `start`) |
| `--split` | keep stdout and stderr apart (`run`, `start`) |
| `--bg` | run beside the queue instead of in it (`run`) |
| `--wait 170s` | stop waiting after this long and exit 123 (`run`, `batch`) |
| `--follow` | print output while the command runs (`run`) |
| `--full` | print the whole output file, not the bounded output (`run`, `wait`) |
| `--tail N` | print only the last N lines (`run`, `wait`, `batch`) |

Exit codes:

| Code | Meaning |
| --- | --- |
| the command's own | it ran to its end |
| 123 | still running when `--wait` or `--timeout` ran out; `wait ID` picks it up again |
| 124 | killed at its time limit |
| 125 | cancelled, rejected or interrupted |
| 126 | pmq-rs itself failed: the daemon is not running, or the command line is wrong |

### Flags for serving

| Flag | Default | Meaning |
| --- | --- | --- |
| `--dir DIR` | `.pmq` | folder holding the inbox, the outbox and everything else |
| `--timeout D` | `5m` | time limit per command |
| `--max-timeout D` | none | the most a request may ask for with `timeout` |
| `--shell SHELL` | `sh`; on Windows `powershell` | shell that runs the commands |
| `--jobs N` | 4 | background commands that may run at once |
| `--approve` | off | ask before running each command |
| `--allow PREFIXES` | none | comma-separated command prefixes that need no approval |
| `--max-output BYTES` | 65536 | bytes of output kept in a result line |
| `--max-log BYTES` | 268435456 | bytes of output kept in a command's output file |
| `--poll D` | `100ms` | how often to look at the inbox when idle |
| `--no-tui` | off | print logs instead of showing the TUI |
| `--log-format F` | `auto` | without the TUI: `pretty`, `json`, or `auto` (pretty on a terminal) |

Commands run in the directory `pmq-rs` was started in.

### Approval

With `--approve` (or `a` in the TUI) every command waits as `pending` until you approve it
(`space`) or reject it (`dd`). Without the TUI, pmq-rs asks on the terminal.

`--allow "cargo test,git status"` lets commands that start with one of these prefixes run
without asking. A command is never let through if it contains anything that could chain a
second command (`; & | < > $ ( ) { }`, a backquote or a line break), or if the request
carries `env`, `preset`, `shell` or `script`: each could turn an allowed command into
something else.

### Presets

A preset is a named set of environment variables. Two are built in:

| Preset | Sets |
| --- | --- |
| `ci` | `CI=true`, `NO_COLOR=1`, `TERM=dumb` |
| `quiet-npm` | `npm_config_loglevel=error`, and progress, fund, audit and update notices off |

Your own go in `.pmq/presets.json`, and may replace a built-in one:

```json
{"compose": {"COMPOSE_FILE": "ci.yaml", "DOCKER_BUILDKIT": "1"}}
```

A request may name several; later ones win over earlier ones, and its own `env` wins over
all of them. `pmq-rs presets` lists them.

### Starting fresh

`pmq-rs clean` moves the inbox, the outbox, the log and every job file to
`.pmq/archive/<time>-epoch<n>/` and starts a new epoch, in which old ids may be used
again. It refuses while requests are unfinished unless you add `--force`, which cancels
them first. `--purge` deletes instead of archiving. It works with and without a running
daemon.

## Giving it to an AI assistant

Three ways, from least to most setup:

1. **`pmq.sh`.** The daemon writes this script into its folder. An assistant whose sandbox
   has `sh` runs `sh .pmq/pmq.sh run 'cargo test'` and gets the output and the exit code.
   It never writes JSON, never polls and never reads the outbox. Tell the assistant to run
   `sh .pmq/pmq.sh help`, or paste the Protocol section below.
2. **MCP.** `pmq-rs mcp --dir /path/to/repo/.pmq` is an MCP server on stdio with the tools
   `run`, `start`, `batch`, `wait`, `output`, `cancel`, `status` and `clean`. It needs the
   program where the assistant's MCP servers run, and that place must see the folder.

   ```json
   {"mcpServers": {"pmq": {"command": "pmq-rs", "args": ["mcp", "--dir", "/path/to/repo/.pmq"]}}}
   ```
3. **The files.** Anything that can append a line to a file and read another can use the
   protocol directly.

To put this document where the assistant can read it:

```sh
pmq-rs docs > PMQ.md
```

## Protocol

*This section is self-contained. Paste it into the AI's instructions.*

pmq runs shell commands on the user's host machine, outside your sandbox. Its folder,
`.pmq/` in the repository, is how you talk to it.

**If you have `sh`, use the helper** and skip the rest of this section:

```sh
sh .pmq/pmq.sh run 'cargo test'              # prints the output, exits with the exit code
sh .pmq/pmq.sh run -t 10m -d api 'make'      # time limit, working directory
sh .pmq/pmq.sh run -w 170 'npm test'         # give up waiting after 170 s (exit 123); it keeps running
sh .pmq/pmq.sh wait -w 170 ID                # wait again for what is still running
sh .pmq/pmq.sh run -f build.sh ARG           # run a script file: nothing to quote
sh .pmq/pmq.sh run -s bash -p quiet-npm 'npm ci'   # another shell, an environment preset
sh .pmq/pmq.sh start 'npm run dev'           # background; prints an id
sh .pmq/pmq.sh tail -n 40 ID                 # the end of what ID has written so far
sh .pmq/pmq.sh output ID                     # all of it
sh .pmq/pmq.sh cancel ID
sh .pmq/pmq.sh status                        # host OS, shell, limits, what is running
```

Exit codes: the command's own; 123 still running when the wait ran out; 124 time limit;
125 cancelled, rejected or interrupted; 126 pmq failed (for example the daemon is not
running: ask the user to start `pmq-rs`; or a tool the helper needs is not installed: the
message names it).

**Without the helper,** read `.pmq/status.json` first. It names the host's `os`, the
`shell` your commands run in, the working directory, the limits, the `presets` and what is
running. If `state` is not `running`, or `heartbeat` is more than 10 seconds old, the
daemon is not running: ask the user to start `pmq-rs` on the host.

To run a command, append **one line** to `.pmq/inbox.jsonl`:

```json
{"id":"build-1","cmd":"cargo test"}
```

- `id`: any string you have not used before; a reused id is ignored. Prefer lower-case
  letters, digits, `.`, `_` and `-`, starting with a letter or digit: then the files below
  are named after it.
- `cmd`: a command for the host's shell, run from the directory pmq was started in,
  normally the repository root.
- The line must be valid JSON and end with a newline. Never write to `outbox.jsonl`.

Instead of `cmd` you may send a whole script, which needs no shell quoting, only JSON's:

```json
{"id":"build-2","script":"#!/usr/bin/env bash\nset -euo pipefail\nfor d in api web; do (cd \"$d\" && make); done\n","args":["--fast"]}
```

Optional fields:

| field        | meaning                                                                    |
|--------------|----------------------------------------------------------------------------|
| `script`     | text of a script to run instead of `cmd`; its first line may name the shell (`#!/bin/bash`) |
| `args`       | array of arguments for the script                                          |
| `bg`         | `true`: start now and run beside the queue (servers, watchers)             |
| `timeout`    | time limit such as `"90s"` or `"10m"`; the default is in `status.json`     |
| `cwd`        | working directory, absolute or relative to the daemon's                    |
| `env`        | object of extra environment variables                                      |
| `preset`     | name, or array of names, of environment presets listed in `status.json`    |
| `shell`      | `sh`, `bash`, `powershell`, `pwsh` or `cmd`                                |
| `max_output` | bytes of output to return in the result                                    |
| `stdin`      | text for the command's standard input                                      |
| `split`      | `true`: also return `stdout` and `stderr` apart                            |

A bad value (unknown shell or preset, missing directory, malformed duration) gives a
`failed` result that says what was wrong; the command is not run.

Then wait for the file `.pmq/jobs/<id>.json`. It appears, complete, when the command has
ended, and holds the result:

```json
{"id":"build-1","status":"done","exit":0,"duration_ms":1240,"output":"ok\n","truncated":false,"output_bytes":3,"output_file":"jobs/build-1.log","time":"2026-12-16T15:30:13Z"}
```

| status        | meaning                                                              |
|---------------|----------------------------------------------------------------------|
| `done`        | exit code 0                                                          |
| `failed`      | non-zero exit code, in `exit`; or the request could not be run (`exit` is -1) |
| `timeout`     | killed at its time limit; `exit` is -1                               |
| `cancelled`   | stopped by a cancel request or by the user; `exit` is -1             |
| `rejected`    | the user refused it; it never ran; `exit` is -1                      |
| `interrupted` | the daemon stopped while it ran; it will not be re-run; `exit` is -1 |

- `output` is stdout and stderr combined, in the order they were written. If it was longer
  than the limit, `truncated` is `true` and `output` holds the start and the end around a
  line that says how many bytes were dropped. All of it is in `.pmq/jobs/<id>.log`, which
  is written while the command runs: read that file to follow a long build or a background
  command.
- With `"split":true` the result also has `stdout` and `stderr`, and the files
  `jobs/<id>.out` and `jobs/<id>.err` hold all of each. `output` still has both, but their
  order relative to each other is then only approximate.
- Commands without `bg` run one at a time, in the order they appear in the inbox. To run
  several at once, give each `"bg":true`.
- To retry a command, send it again under a new `id`.
- A message from pmq itself, rather than from the command, starts with `pmq: `.
- In PowerShell, an error that does not stop the script does not fail the command: the
  result is `done` unless the last statement failed or the script called `exit N`. Check
  the output, or add `-ErrorAction Stop`.

To stop a command, running or waiting, or to empty the queue:

```json
{"id":"c1","cancel":"build-1"}
{"id":"z1","clean":true}
```

Each gets its own result. A cancelled command ends with status `cancelled`. `clean`
archives all requests and results; afterwards old ids may be used again. It refuses while
requests are unfinished unless you add `"force":true`.

The same results are also appended to `.pmq/outbox.jsonl`, one line each, after a
`{"id":…,"status":"started"}` line when the command begins (and a `"pending"` line if the
user must approve it first). Reading the per-request file is cheaper than re-reading the
outbox.

## Guarantees

- **One-to-one.** Every valid inbox line gets exactly one final outbox line.
- **At most once.** `started` is recorded before a command runs, and an id that has a
  `started` or a final line is never run again: across restarts, crashes, Ctrl-C,
  duplicate ids, and the inbox being rewritten, reordered or deleted. A command that was
  cut off is reported as `interrupted`, never silently repeated. The one exception is
  deliberate: after a clean, ids start over.
- **The outbox is the only state.** On start the daemon rebuilds everything from the inbox
  and the outbox. The status file, the job files and the log are conveniences; losing them
  loses no request.
- **No locks between sandbox and host.** Each outbox line is one complete line written
  with a single `write` from a single task. Callers only append whole lines to the inbox.
  The one lock, `daemon.lock`, is local to the host and keeps a second daemon out.
- **Tolerant reader.** A line without a trailing newline is treated as still being written
  and left alone. An invalid line is logged once and skipped; later lines still run.
- **Whole files or nothing.** `status.json` and `jobs/<id>.json` are written to a temporary
  file and renamed into place, so a reader never sees half of one.
- **Clean kills.** Timeout, cancel and Ctrl-C kill the command's whole process group (on
  Windows, its Job Object, which also catches detached children).
- **Paths stay inside.** An id is used as a file name only if it is a plain lower-case
  name; any other id is hashed, so no id can write outside `.pmq/jobs/`.
- **A failure is still an answer.** If the task that runs a command fails inside pmq-rs,
  the request still gets its final line, and the daemon keeps serving.

Each of these has a test that starts a real daemon and runs real commands.

## Speed

State stays in JSON lines: live state is in memory, the files are only appended to, and a
caller needs nothing but `sh` to read and write them. The time goes into waiting, so that
is where the work went:

- **Adaptive polling.** File events do not cross sandbox mounts, so the inbox is polled.
  For three seconds after any activity it is checked every 2 ms, then every 100 ms
  (`--poll`). A check is one `stat`.
- **Only new lines are parsed.** The daemon remembers how far it has read. If the inbox
  only grew, it parses what was added; if it was rewritten, it reads it all again, which
  ids make safe.
- **A fast restart.** Rebuilding from the outbox reads only ids, statuses and times; the
  output text in each line is skipped without being copied.
- **Fast clients.** `run`, `wait` and the others start a single-thread runtime and look for
  the result every millisecond at first, more slowly the longer they wait.
- **The TUI** draws at most 60 times a second, only what changed, and loads only the end
  of a long output.

Measured on Linux (x86-64) against pmq 0.2.0, both through the same files, with
`cargo run --release --example bench -- --go /path/to/pmq`:

| What | pmq-rs | pmq (Go) |
| --- | ---: | ---: |
| 100 commands in a row, each (median) | 3.3 ms | 250.0 ms |
| 100 commands in a row, each (slowest) | 5.3 ms | 252.1 ms |
| one command after the daemon was idle (median of 5) | 16.7 ms | 248.8 ms |
| 1000 commands sent at once, all | 1.43 s | 1.86 s |
| `run true` from the command line (median of 50) | 6.7 ms | 208.8 ms |
| start-up of the program (`version`) | 1.7 ms | 4.5 ms |
| restart on 10,000 old requests, to the first new result | 72.5 ms | 369.7 ms |
| size of the program | 2.6 MB | 9.0 MB |

The command is `true`, so this is the cost of pmq itself. A command sent to an idle daemon
waits up to the idle interval, 100 ms; 16.7 ms is what five tries happened to give. The
thousand at once are bound by how fast the machine starts a shell (about 1.4 ms each
here), not by the queue.

## Why these choices

- **JSONL, not a database or one JSON document.** A JSON-lines file can be appended to,
  each line is either complete or not, and it stays readable with `sh`, `cat` and an
  editor. Serialising is not what takes the time: a result line is written in microseconds.
- **Polling, not inotify.** File events generally do not cross sandbox mounts (virtiofs,
  9p, bind mounts).
- **Ids, not byte offsets, decide what has run.** AI edit tools often rewrite a file
  instead of appending, which makes offsets meaningless. The offset is only a shortcut;
  ids make re-reading safe.
- **A file per result.** A caller that re-reads the whole outbox on every poll pays for
  every earlier result again; an AI caller pays in context. `jobs/<id>.json` costs one
  read, and the helper needs no JSON parser to wait for it.
- **Head and tail.** Compiler and test failures are at the end of the output, so a cap
  that keeps only the start throws away what matters.
- **One pipe for stdout and stderr.** Both write to the same pipe unless `split` is asked
  for, so the combined output is in exactly the order the command wrote it.
- **Scripts as data.** A script travels in a JSON string and is run from a file, so it
  passes through no shell on the way and nothing in it needs quoting.
- **PowerShell through a wrapper.** Windows PowerShell 5.1 writes errors as CLIXML,
  encodes output in the console code page and reports a failed native program as exit
  code 1. pmq-rs runs commands so that errors are plain text, output is UTF-8 and the
  native exit code comes through.
- **Panics unwind.** A release build that aborted on a panic would take the daemon down
  and orphan the commands it started. Here the failing task is reported and the rest goes
  on.

## Files

Everything is in the pmq folder, `.pmq/` by default:

| File | Written by | What it is |
| --- | --- | --- |
| `inbox.jsonl` | callers | requests, one JSON object per line |
| `outbox.jsonl` | daemon | `pending`, `started` and final lines; the only state |
| `jobs/<id>.log` | daemon | a command's whole output, while it runs |
| `jobs/<id>.out`, `jobs/<id>.err` | daemon | stdout and stderr apart, for a request with `split` |
| `jobs/<id>.json` | daemon | the final line again, written whole when the command has ended |
| `jobs/<id>.script.*` | daemon | the script of a request that sent one |
| `status.json` | daemon | who the daemon is and what it is doing; rewritten every 2 s |
| `presets.json` | you | your environment presets (optional) |
| `pmq.sh` | daemon | the helper script |
| `pmq.log`, `pmq.log.1` | daemon | the event log, JSON lines, at most 10 MiB each |
| `daemon.lock` | daemon | keeps a second daemon out of the folder |
| `archive/` | daemon | what `clean` moved away |

An id that is not a plain lower-case name gets a hashed file name, `_h_` and 32 hex
digits; the result's `output_file` says which.

## Logs

Without the TUI, events go to stderr: one readable line each on a terminal, JSON lines when
piped. They are always written to `.pmq/pmq.log` as JSON lines:

```json
{"time":"2026-12-22T03:59:53.684Z","level":"INFO","msg":"command_done","id":"t1","status":"done","exit":0,"duration_ms":1,"output_bytes":0,"truncated":false}
```

The events are `daemon_start`, `daemon_stop`, `command_start`, `command_done`,
`approval_pending`, `approved`, `rejected`, `cancel`, `clean`, `clean_refused`, `pause`,
`approve_mode`, `bad_request`, `inbox_bad_line`, `recovered_interrupted`, `shell_not_found`
and `error`.

## Limits

- One daemon per folder, one folder per daemon.
- A script is at most 1 MiB.
- Output in a result is cut to 64 KiB by default (`--max-output`, or `max_output` up to
  1 MiB per request). The output file is cut at 256 MiB (`--max-log`).
- A command that ends while a child it left behind still holds its output is reported
  two seconds later, with a note; the child keeps running.
- If the daemon is killed outright (`kill -9`, power loss), a command that was running is
  reported as `interrupted` by the next daemon. On Windows the commands die with it; on
  Unix they may live on.
- Commands are not sandboxed, limited or isolated in any way. That is the point.
- Windows and macOS are built and tested by CI; day-to-day use so far has been on Linux.

## Development

```sh
cargo test                                   # everything; about a minute
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo run --release --example bench          # the numbers under Speed
UPDATE_SNAPSHOTS=1 cargo test --test tui     # after a deliberate change to the screen or the keys
cargo run --example screenshots              # draw the pictures in docs/ again
```

The tests start real daemons that run real commands in temporary folders, and say which
program is missing if one of the few they need (`sh`, `bash`, `sleep`, `cat`, `head`, `tr`)
is not installed. The TUI is drawn at every window size from 1×1 to 120×50 in fourteen
states with three sets of data, and checked each time: borders closed, views tiling the
window, the selected row in sight, nothing wider than the window.

| File | What is in it |
| --- | --- |
| `src/protocol.rs` | the request, the result, statuses, file names |
| `src/daemon.rs` | the loop that owns all state |
| `src/job.rs` | running one command: pipes, time limit, head-and-tail output |
| `src/shell.rs`, `src/platform/` | shells, and what differs between Unix and Windows |
| `src/client.rs`, `src/cli.rs` | the commands a caller uses |
| `src/mcp.rs` | the MCP server |
| `src/tui/` | the TUI: `model` (state), `keys` (every key), `command` (`:`), `pager` (the main view's text), `view` (drawing) |
| `assets/pmq.sh` | the helper script the daemon installs |
| `examples/` | `bench` measures speed; `screenshots` draws the real TUI as the SVG pictures in `docs/` |

## Licence

MIT. See [LICENSE](LICENSE).
