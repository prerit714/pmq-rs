//! Serving a folder in the foreground: with the TUI in a terminal, with
//! plain logs otherwise.

use std::collections::HashSet;
use std::io::{BufRead, IsTerminal, Write};
use std::thread;

use tokio::sync::mpsc;

use crate::cli::{LogFormat, ServeArgs, interactive};
use crate::daemon::{self, Config};
use crate::logging::{Console, Logger};
use crate::platform;
use crate::protocol::{Action, Event, EventKind, Status};
use crate::shell::Shell;
use crate::tui;
use crate::util::{ShutdownHandle, shutdown_channel};

/// Builds the daemon's configuration from the command line.
pub fn config(args: &ServeArgs) -> Config {
    let mut config = Config::new(&args.dir);
    config.shell = args.shell.unwrap_or_else(Shell::platform_default);
    config.timeout = args.timeout;
    config.max_timeout = args.max_timeout;
    config.poll = args.poll;
    config.max_output = args.max_output;
    config.max_output_limit = config.max_output_limit.max(args.max_output);
    config.max_log = args.max_log as u64;
    config.jobs = args.jobs;
    config.approve = args.approve;
    config.allow = args.allow.clone();
    config
}

/// Stops the daemon on Ctrl-C and, on Unix, on SIGTERM.
async fn stop_on_signal(stop: ShutdownHandle) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    stop.stop();
}

/// Runs the daemon in the foreground until it is told to stop.
pub async fn serve(args: ServeArgs) -> i32 {
    let mut config = config(&args);
    let (act, actions) = mpsc::channel(64);
    let (stop, stopped) = shutdown_channel();
    tokio::spawn(stop_on_signal(stop.clone()));

    if !args.no_tui && interactive() {
        return match tui::serve(config, act, actions, stop, stopped).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("pmq-rs: {error:#}");
                1
            }
        };
    }

    let terminal = std::io::stderr().is_terminal();
    let pretty =
        || Console::Pretty { color: terminal && std::env::var_os("NO_COLOR").is_none() && platform::ansi_colors() };
    let console = match args.log_format {
        LogFormat::Json => Console::Json,
        LogFormat::Pretty => pretty(),
        LogFormat::Auto if terminal => pretty(),
        LogFormat::Auto => Console::Json,
    };
    let logger = match Logger::open(&args.dir, Some(console), None) {
        Ok(logger) => logger,
        Err(error) => {
            eprintln!("pmq-rs: cannot open the log in {}: {error}", args.dir.display());
            return 1;
        }
    };
    config.log = logger.clone();
    if args.approve {
        let (events, seen) = mpsc::unbounded_channel();
        config.events = Some(events);
        approve_on_terminal(std::io::BufReader::new(std::io::stdin()), std::io::stderr(), seen, act);
    }
    match daemon::run(config, Some(actions), stopped).await {
        Ok(()) => 0,
        Err(error) => {
            logger.error("daemon_stop", &[("reason", format!("{error:#}").into())]);
            1
        }
    }
}

/// Asks about each pending command on the terminal and sends the answer to
/// the daemon. It is the approval prompt without the TUI. When the input
/// ends, nothing more can be approved and what is pending stays pending.
pub fn approve_on_terminal(
    mut input: impl BufRead + Send + 'static,
    mut output: impl Write + Send + 'static,
    mut events: mpsc::UnboundedReceiver<Event>,
    actions: mpsc::Sender<Action>,
) {
    let (ask, questions) = std::sync::mpsc::channel::<(String, String)>();
    thread::spawn(move || {
        for (id, command) in questions {
            let _ = write!(output, "\napprove {id:?}?  {command}\n[y/N] ");
            let _ = output.flush();
            let mut answer = String::new();
            match input.read_line(&mut answer) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let yes = matches!(answer.trim().to_lowercase().as_str(), "y" | "yes");
            let action = if yes { Action::Approve(id) } else { Action::Reject(id) };
            if actions.blocking_send(action).is_err() {
                return;
            }
        }
    });
    tokio::spawn(async move {
        let mut asked = HashSet::new();
        while let Some(event) = events.recv().await {
            match event.kind {
                EventKind::Clean => asked.clear(),
                EventKind::Job(job) if job.status == Status::Pending && asked.insert(job.id.clone()) => {
                    // Everything that decides what would run is shown, not
                    // only the command line.
                    let mut question = job.cmd.clone();
                    if let Some(request) = &job.request {
                        for option in request.options() {
                            question.push_str(&format!("\n    {option}"));
                        }
                        for line in request.script.lines() {
                            question.push_str(&format!("\n    | {line}"));
                        }
                    }
                    let _ = ask.send((job.id, question));
                }
                _ => {}
            }
        }
    });
}
