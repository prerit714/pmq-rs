//! The `:` command line of the TUI.

use crate::protocol::{Action, Request, Status};

use super::keys;
use super::model::{Model, plural};

/// Shown for `:help` and after a command that is not one.
pub const HELP: &str = ":run CMD  :bg CMD  :cancel ID  :approve ID|on|off  :reject ID  :clean[!]  :pause  :resume  :set [no]wrap  :noh  :N  :q[!]";

/// The commands, for completion.
const NAMES: [&str; 14] =
    ["approve", "bg", "cancel", "clean", "clean!", "help", "noh", "pause", "q", "q!", "reject", "resume", "run", "set"];

/// Runs one line typed after `:`.
pub fn execute(model: &mut Model, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    // `:!cmd` needs no space, as in vim.
    let line = match line.strip_prefix('!') {
        Some(command) => format!("run {command}"),
        None => line.to_string(),
    };
    let (name, argument) = line.split_once(' ').unwrap_or((&line, ""));
    let argument = argument.trim();
    let needs = |model: &mut Model, what: &str| {
        if argument.is_empty() {
            model.say(format!(":{name} needs {what}"));
        }
        !argument.is_empty()
    };
    match name {
        "q" | "quit" => model.quit(false),
        "q!" | "quit!" => model.quit(true),
        "run" | "bg" => {
            if needs(model, "a command") {
                model.submit(Request { cmd: argument.to_string(), bg: name == "bg", ..Request::default() });
            }
        }
        "cancel" => {
            if needs(model, "an id") {
                model.send(Action::Cancel(argument.to_string()));
                model.say(format!("cancelling {argument}"));
            }
        }
        "approve" => match argument {
            "on" | "off" => model.send(Action::ApproveMode(argument == "on")),
            "" => model.say(":approve needs an id, or on or off"),
            id => {
                model.send(Action::Approve(id.to_string()));
                model.say(format!("approved {id}"));
            }
        },
        "reject" => {
            if needs(model, "an id") {
                model.send(Action::Reject(argument.to_string()));
                model.say(format!("rejected {argument}"));
            }
        }
        "clean" => {
            // Without `!` the daemon refuses while requests are unfinished;
            // say so here instead of leaving it to a line among the events.
            let busy = model.tally(&[Status::Started, Status::Queued, Status::Pending]);
            if busy > 0 {
                model.say(format!("not cleaned: {}; :clean! cancels them first", plural(busy, "unfinished request")));
            } else {
                model.send(Action::Clean { force: false, purge: false });
            }
        }
        "clean!" => model.send(Action::Clean { force: true, purge: false }),
        "pause" => model.send(Action::Pause(true)),
        "resume" => model.send(Action::Pause(false)),
        "noh" | "nohlsearch" => model.set_search(""),
        "set" => match argument {
            "wrap" => model.pager.set_wrap(true),
            "nowrap" => model.pager.set_wrap(false),
            "wrap!" | "invwrap" => {
                let wrap = !model.pager.wraps();
                model.pager.set_wrap(wrap);
            }
            _ => model.say(":set needs wrap or nowrap"),
        },
        "help" | "h" => model.say(HELP),
        _ => match name.parse::<usize>() {
            Ok(row) if argument.is_empty() => keys::jump(model, row),
            _ => model.say(format!("not a command: {name}    {HELP}")),
        },
    }
}

/// What the tab key offers for the line typed so far: whole lines, to step
/// through.
pub fn candidates(model: &Model, line: &str) -> Vec<String> {
    let Some((name, argument)) = line.split_once(' ') else {
        return NAMES.iter().filter(|known| known.starts_with(line)).map(|known| known.to_string()).collect();
    };
    let argument = argument.trim_start();
    let mut words: Vec<String> = Vec::new();
    let ids = |keep: fn(Status) -> bool| -> Vec<String> {
        model.jobs.iter().rev().filter(|job| keep(job.status)).map(|job| job.id.clone()).collect()
    };
    match name {
        "cancel" => words = ids(|status| !status.is_final()),
        "reject" => words = ids(|status| status == Status::Pending),
        "approve" => {
            words = ids(|status| status == Status::Pending);
            words.extend(["on".to_string(), "off".to_string()]);
        }
        "set" => words = vec!["wrap".to_string(), "nowrap".to_string()],
        _ => {}
    }
    words.into_iter().filter(|word| word.starts_with(argument)).map(|word| format!("{name} {word}")).collect()
}
