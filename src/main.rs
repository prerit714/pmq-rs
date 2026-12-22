//! pmq-rs runs shell commands requested through a JSONL file and appends
//! their results to another. See README.md, or run `pmq-rs docs`.

use std::future::Future;
use std::io::Write;

use clap::Parser;
use pmq_rs::cli::{self, Cli, Command};
use pmq_rs::client::{Client, EXIT_PMQ};
use pmq_rs::{DOCS, mcp, protocol, serve};

/// A runtime for a client command: one thread, nothing to start up.
fn light<F: Future<Output = i32>>(command: F) -> i32 {
    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime.block_on(command),
        Err(error) => {
            eprintln!("pmq-rs: {error}");
            EXIT_PMQ
        }
    }
}

/// A runtime for the daemon: commands run in parallel on every core.
fn full<F: Future<Output = i32>>(daemon: F) -> i32 {
    match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => {
            let code = runtime.block_on(daemon);
            // A thread still reading the output of a process some command
            // left behind must not keep the daemon from exiting.
            runtime.shutdown_background();
            code
        }
        Err(error) => {
            eprintln!("pmq-rs: {error}");
            1
        }
    }
}

fn main() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            // A caller in a sandbox tells "pmq failed" from "the command
            // failed" by the exit code, also when it got the flags wrong.
            let serving = std::env::args().nth(1).is_none_or(|first| first.starts_with('-') || first == "serve");
            std::process::exit(match (error.use_stderr(), serving) {
                (false, _) => 0,
                (true, true) => 2,
                (true, false) => EXIT_PMQ,
            });
        }
    };
    let code = match cli.command {
        None => full(serve::serve(cli.serve)),
        Some(Command::Serve(args)) => full(serve::serve(args)),
        Some(Command::Run(args)) => light(cli::run(args)),
        Some(Command::Start(args)) => cli::start(args),
        Some(Command::Batch(args)) => light(cli::batch(args)),
        Some(Command::Wait(args)) => light(cli::wait(args)),
        Some(Command::Tail(args)) => light(cli::tail(args)),
        Some(Command::Logs(args)) => light(cli::logs(args)),
        Some(Command::Cancel(args)) => light(cli::cancel(args)),
        Some(Command::Ps(args)) => cli::ps(args),
        Some(Command::Status(args)) => cli::status(args),
        Some(Command::Clean(args)) => light(cli::clean(args)),
        Some(Command::Presets(args)) => cli::presets(args),
        Some(Command::Mcp(args)) => light(async move {
            let input = tokio::io::BufReader::new(tokio::io::stdin());
            match mcp::serve(&Client::new(&args.dir), input, std::io::stdout()).await {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("pmq-rs: {error}");
                    1
                }
            }
        }),
        Some(Command::Docs) => {
            let _ = std::io::stdout().write_all(DOCS.as_bytes());
            0
        }
        Some(Command::Version) => {
            println!("pmq-rs {}", protocol::VERSION);
            0
        }
    };
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}
