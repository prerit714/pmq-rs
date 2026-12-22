//! Every key of the TUI, in one table. Key handling, the line of keys at the
//! bottom, the hints after a prefix, the `?` menu and the table in the README
//! are all read from it, so they cannot disagree.
//!
//! Keys follow vim: a number before a key is a count (`3j`, `4G`, `3dd`),
//! operators are doubled (`dd`, `yy`), `V` selects rows or lines, and
//! `ctrl+w` moves between views as it moves between vim's windows.

use std::sync::LazyLock;

use crate::protocol::{Action, Request, Status};

use super::model::{EVENTS, Effect, HISTORY, Mode, Model, PANEL_COUNT, QUEUE, STATUS, Zoom, one_line, plural};
use super::pager::Place;

// Where a key applies.
pub const IN_STATUS: u8 = 1;
pub const IN_QUEUE: u8 = 2;
pub const IN_HISTORY: u8 = 4;
pub const IN_EVENTS: u8 = 8;
pub const IN_MAIN: u8 = 16;
pub const IN_JOBS: u8 = IN_QUEUE | IN_HISTORY;
pub const IN_LISTS: u8 = IN_JOBS | IN_EVENTS;
pub const IN_SIDE: u8 = IN_LISTS | IN_STATUS;
pub const ANYWHERE: u8 = IN_SIDE | IN_MAIN;

/// One key, or one line of the key menu.
pub struct Binding {
    /// The key sequences, each as a list of key names. Empty for a line that
    /// only explains.
    pub keys: Vec<Vec<String>>,
    /// How the key is shown.
    pub label: &'static str,
    /// What it does. A binding without a description is an alias: it works,
    /// and the line above it in the table speaks for it.
    pub desc: &'static str,
    /// What the bottom line calls it; empty if it is not shown there.
    pub short: &'static str,
    /// Kept at the right end of the bottom line.
    pub last: bool,
    pub context: u8,
    pub when: Option<fn(&Model) -> bool>,
    pub run: Option<fn(&mut Model)>,
}

impl Binding {
    pub fn applies(&self, model: &Model) -> bool {
        self.context & context(model) != 0 && self.when.is_none_or(|when| when(model))
    }

    fn when(mut self, when: fn(&Model) -> bool) -> Binding {
        self.when = Some(when);
        self
    }

    /// Shows the key in the bottom line under this name.
    fn bar(mut self, short: &'static str) -> Binding {
        self.short = short;
        self
    }

    fn last(mut self) -> Binding {
        self.last = true;
        self
    }
}

/// Splits vim's notation into key names: `gg` is two keys, `<c-w>j` is
/// `ctrl+w` then `j`, `<lt>` is a literal `<`.
pub fn parse_keys(notation: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = notation;
    while let Some(ch) = rest.chars().next() {
        if ch == '<'
            && let Some(end) = rest.find('>')
        {
            let name = rest[1..end].to_lowercase();
            let key = match name.as_str() {
                "cr" | "enter" | "return" => "enter".to_string(),
                "esc" => "esc".to_string(),
                "space" => "space".to_string(),
                "tab" => "tab".to_string(),
                "s-tab" => "shift+tab".to_string(),
                "bs" => "backspace".to_string(),
                "del" => "delete".to_string(),
                "lt" => "<".to_string(),
                "up" | "down" | "left" | "right" | "home" | "end" | "pgup" | "pgdown" => name.clone(),
                other => match other.strip_prefix("c-") {
                    Some(letter) => format!("ctrl+{letter}"),
                    None => other.to_string(),
                },
            };
            keys.push(key);
            rest = &rest[end + 1..];
            continue;
        }
        keys.push(if ch == ' ' { "space".to_string() } else { ch.to_string() });
        rest = &rest[ch.len_utf8()..];
    }
    keys
}

fn key(keys: &[&str], label: &'static str, desc: &'static str, context: u8, run: fn(&mut Model)) -> Binding {
    Binding {
        keys: keys.iter().map(|notation| parse_keys(notation)).collect(),
        label,
        desc,
        short: "",
        last: false,
        context,
        when: None,
        run: Some(run),
    }
}

/// A line of the menu that explains keys without being one.
fn note(label: &'static str, desc: &'static str, context: u8) -> Binding {
    Binding { keys: Vec::new(), label, desc, short: "", last: false, context, when: None, run: None }
}

pub fn context(model: &Model) -> u8 {
    if model.in_main { IN_MAIN } else { 1 << model.panel }
}

// --- conditions ---

fn job_is(model: &Model, test: fn(Status) -> bool) -> bool {
    model.job().is_some_and(|at| test(model.jobs[at].status))
}

fn has_job(model: &Model) -> bool {
    model.job().is_some()
}

fn is_pending(model: &Model) -> bool {
    !model.selecting() && job_is(model, |status| status == Status::Pending)
}

fn is_live(model: &Model) -> bool {
    !model.selecting() && job_is(model, |status| !status.is_final() && status != Status::Pending)
}

fn has_ended(model: &Model) -> bool {
    !model.selecting() && job_is(model, Status::is_final)
}

fn can_run_again(model: &Model) -> bool {
    !model.selecting() && model.job().is_some_and(|at| model.jobs[at].request.is_some())
}

fn selecting(model: &Model) -> bool {
    model.selecting()
}

fn not_selecting(model: &Model) -> bool {
    !model.selecting()
}

fn searching(model: &Model) -> bool {
    !model.search.is_empty()
}

// --- what the keys do ---

/// Cancels the commands among the targets and rejects the pending ones,
/// after asking.
fn remove(model: &mut Model) {
    let targets = model.targets();
    let (mut effects, mut lines, mut cancels, mut rejects) = (Vec::new(), Vec::new(), 0, 0);
    for at in targets {
        let job = &model.jobs[at];
        if job.status.is_final() {
            continue;
        }
        if job.status == Status::Pending {
            rejects += 1;
            effects.push(Effect::Act(Action::Reject(job.id.clone())));
        } else {
            cancels += 1;
            effects.push(Effect::Act(Action::Cancel(job.id.clone())));
        }
        lines.push(format!("{}  $ {}", job.id, one_line(&job.cmd)));
    }
    model.visual = None;
    if effects.is_empty() {
        model.say("nothing here is waiting or running");
        return;
    }
    let (title, what, note) = match (cancels, rejects) {
        (0, 1) => ("Reject", "It will not run.".to_string(), "rejected".to_string()),
        (0, _) => ("Reject", "They will not run.".to_string(), format!("rejected {}", plural(rejects, "request"))),
        (1, 0) => ("Cancel", "Its whole process tree is killed.".to_string(), "cancelling".to_string()),
        (_, 0) => (
            "Cancel",
            "Their whole process trees are killed.".to_string(),
            format!("cancelling {}", plural(cancels, "request")),
        ),
        _ => (
            "Cancel and reject",
            format!("{cancels} to cancel, {rejects} to reject."),
            format!("stopping {}", plural(cancels + rejects, "request")),
        ),
    };
    // A long list is counted instead of shown.
    if lines.len() > 6 {
        let more = lines.len() - 5;
        lines.truncate(5);
        lines.push(format!("… and {more} more"));
    }
    lines.push(String::new());
    lines.push(what);
    model.ask(title, lines, effects, note);
}

fn approve(model: &mut Model) {
    let mut approved = Vec::new();
    for at in model.targets() {
        if model.jobs[at].status == Status::Pending {
            approved.push(model.jobs[at].id.clone());
        }
    }
    model.visual = None;
    match approved.len() {
        0 => model.say("nothing here waits for approval"),
        1 => model.say(format!("approved {}", approved[0])),
        count => model.say(format!("approved {}", plural(count, "request"))),
    }
    for id in approved {
        model.send(Action::Approve(id));
    }
}

fn run_again(model: &mut Model) {
    let mut requests: Vec<Request> = Vec::new();
    for at in model.targets() {
        if let Some(request) = &model.jobs[at].request {
            requests.push(Request::clone(request));
        }
    }
    model.visual = None;
    let count = requests.len();
    if count == 0 {
        model.say("what this request ran is not known any more");
        return;
    }
    for request in requests {
        model.submit(request);
    }
    if count > 1 {
        model.say(format!("queued {} again", plural(count, "request")));
    }
}

/// Puts the command in the command line, to change it before it runs.
fn edit_and_run(model: &mut Model) {
    let Some(at) = model.job() else {
        return;
    };
    let job = &model.jobs[at];
    match &job.request {
        Some(request) if request.script.is_empty() && !request.cmd.is_empty() => {
            let line = format!("{} {}", if job.bg { "bg" } else { "run" }, one_line(&request.cmd));
            model.open_input(Mode::Command, &line);
        }
        Some(_) => model.say("a script cannot be edited here; r runs it again as it is"),
        None => model.say("what this request ran is not known any more"),
    }
}

fn yank_command(model: &mut Model) {
    let mut commands = Vec::new();
    for at in model.targets() {
        commands.push(model.jobs[at].cmd.clone());
    }
    model.visual = None;
    let what = if commands.len() > 1 { "the commands" } else { "the command" };
    model.yank(what, &commands.join("\n"));
}

fn yank_id(model: &mut Model) {
    let ids: Vec<String> = model.targets().into_iter().map(|at| model.jobs[at].id.clone()).collect();
    model.visual = None;
    model.yank(if ids.len() > 1 { "the ids" } else { "the id" }, &ids.join("\n"));
}

fn yank_output(model: &mut Model) {
    let text = model.pager.text();
    model.yank("the output", &text);
}

fn yank_path(model: &mut Model) {
    if let Some(at) = model.job() {
        let path = model.log_path(&model.jobs[at]).display().to_string();
        model.yank("the path of the output file", &path);
    }
}

/// Copies event lines, or lines of the main view.
fn yank_lines(model: &mut Model) {
    if model.in_main {
        let (first, last) = model.pager.selection();
        let last =
            if model.pager.selecting() { last } else { (first + model.count1() - 1).min(model.pager.line_count() - 1) };
        let lines: Vec<&str> = (first..=last).map(|line| model.pager.line(line)).collect();
        let text = lines.join("\n");
        model.pager.end_selection();
        model.yank(if first == last { "the line" } else { "the lines" }, &text);
        return;
    }
    let Some((first, last)) = model.selected_rows() else {
        model.say("nothing to copy");
        return;
    };
    let rows = &model.list(EVENTS)[first..=last];
    let text = rows.iter().map(|at| model.events[*at].text.as_str()).collect::<Vec<_>>().join("\n");
    model.visual = None;
    model.yank(if first == last { "the event" } else { "the events" }, &text);
}

/// `y` on a selection: commands of requests, or lines.
fn yank_selection(model: &mut Model) {
    if !model.in_main && (model.panel == QUEUE || model.panel == HISTORY) {
        yank_command(model);
    } else {
        yank_lines(model);
    }
}

fn toggle_visual(model: &mut Model) {
    if model.in_main {
        if model.pager.selecting() {
            model.pager.end_selection();
        } else {
            model.pager.start_selection();
            model.follow = false;
        }
        return;
    }
    model.visual = match model.visual {
        Some(_) => None,
        None => model.cursor(model.panel),
    };
}

/// Moves the cursor of the focused view by rows.
fn step(model: &mut Model, rows: isize) {
    if model.in_main {
        model.pager.move_cursor(rows);
        model.follow = model.pager.at_bottom();
    } else if let Some(cursor) = model.cursor(model.panel) {
        model.set_cursor(model.panel, cursor.saturating_add_signed(rows));
    }
}

/// Goes to a row, counted from 1.
pub fn jump(model: &mut Model, row: usize) {
    if model.in_main {
        model.pager.cursor_to(row.saturating_sub(1));
        model.follow = model.pager.at_bottom();
    } else {
        model.set_cursor(model.panel, row.saturating_sub(1));
    }
}

fn first(model: &mut Model) {
    if model.count == 0 && model.in_main {
        model.pager.goto_top();
        model.follow = model.pager.at_bottom();
    } else {
        jump(model, model.count1());
    }
}

fn last(model: &mut Model) {
    if model.count > 0 {
        jump(model, model.count);
    } else if model.in_main {
        model.pager.goto_bottom();
        model.follow = true;
    } else {
        jump(model, usize::MAX);
    }
}

/// Moves by parts of a page: `halves` is 1 for half a page, 2 for a whole,
/// and negative to go up.
fn page(model: &mut Model, halves: isize) {
    let visible = if model.in_main { model.pager.height() } else { model.rows[model.panel] };
    let rows = (visible * halves.unsigned_abs() / 2).max(1) as isize * halves.signum() * model.count1() as isize;
    if model.in_main {
        model.pager.page(rows);
        model.follow = model.pager.at_bottom();
    } else {
        step(model, rows);
    }
}

fn to_place(model: &mut Model, place: Place) {
    if model.in_main {
        model.pager.cursor_to_place(place);
        model.follow = model.pager.at_bottom();
        return;
    }
    let panel = model.panel;
    let shown = model.rows[panel].min(model.length(panel).saturating_sub(model.top[panel]));
    if shown == 0 {
        return;
    }
    let row = match place {
        Place::Top => 0,
        Place::Middle => (shown - 1) / 2,
        Place::Bottom => shown - 1,
    };
    model.set_cursor(panel, model.top[panel] + row);
}

fn align(model: &mut Model, place: Place) {
    model.pager.align(place);
    model.follow = model.pager.at_bottom();
}

fn scroll(model: &mut Model, rows: isize) {
    model.pager.scroll(rows * model.count1() as isize);
    model.follow = model.pager.at_bottom();
}

fn sideways(model: &mut Model, columns: isize) {
    if model.pager.wraps() {
        model.say("lines are wrapped; :set nowrap lets them run off the side");
    } else {
        model.pager.shift(columns * model.count1() as isize * 8);
    }
}

/// Goes to the next or the previous request that needs attention: one that
/// did not succeed, or one that waits for approval.
fn to_trouble(model: &mut Model, forward: bool) {
    let panel = if model.panel == HISTORY { HISTORY } else { QUEUE };
    // With the Queue empty the main view shows the newest of History.
    let panel = if panel == QUEUE && model.length(QUEUE) == 0 { HISTORY } else { panel };
    let Some(mut row) = model.cursor(panel) else {
        return;
    };
    let troubled = |model: &Model, row: usize| {
        !matches!(model.jobs[model.list(panel)[row]].status, Status::Done | Status::Queued | Status::Started)
    };
    let mut found = None;
    for _ in 0..model.count1() {
        let next = if forward {
            (row + 1..model.length(panel)).find(|row| troubled(model, *row))
        } else {
            (0..row).rev().find(|row| troubled(model, *row))
        };
        match next {
            Some(next) => {
                row = next;
                found = Some(next);
            }
            None => break,
        }
    }
    match found {
        Some(row) => {
            if model.panel != panel {
                model.panel = panel;
            }
            model.set_cursor(panel, row);
        }
        None => model.say(format!("no {} request that needs a look", if forward { "later" } else { "earlier" })),
    }
}

fn next_match(model: &mut Model, forward: bool) {
    if model.search.is_empty() {
        model.say("nothing to search for; / starts a search");
        return;
    }
    for _ in 0..model.count1() {
        if !model.pager.next_match(forward) {
            model.say(format!("not found: {}", model.search));
            return;
        }
    }
    model.follow = false;
}

fn clear(model: &mut Model) {
    if !model.filter.is_empty() {
        model.set_filter("");
    } else if !model.search.is_empty() {
        model.set_search("");
    } else {
        model.zoom = Zoom::Normal;
    }
}

fn zoom(model: &mut Model, closer: bool) {
    model.zoom = match (model.zoom, closer) {
        (Zoom::Normal, true) | (Zoom::Full, false) => Zoom::Half,
        (Zoom::Half, true) | (Zoom::Full, true) => Zoom::Full,
        (Zoom::Half, false) | (Zoom::Normal, false) => Zoom::Normal,
    };
}

/// The next view in order: the four panels, then the main view.
fn next_view(model: &mut Model) {
    if model.in_main {
        model.focus(STATUS);
    } else if model.panel + 1 == PANEL_COUNT {
        model.in_main = true;
        model.visual = None;
    } else {
        model.focus(model.panel + 1);
    }
}

fn clean(model: &mut Model) {
    let busy = model.tally(&[Status::Started, Status::Queued, Status::Pending]);
    let mut lines = vec![
        "Every request and its output is moved to".to_string(),
        "archive/, and ids can be used again.".to_string(),
    ];
    if busy > 0 {
        lines.push(String::new());
        lines.push(format!(
            "{} cancelled first.",
            if busy == 1 { "1 unfinished request is".to_string() } else { format!("{busy} unfinished requests are") }
        ));
    }
    model.ask("Clean", lines, vec![Effect::Act(Action::Clean { force: busy > 0, purge: false })], String::new());
}

fn bindings() -> Vec<Binding> {
    let jobs_or_main = IN_JOBS | IN_MAIN;
    vec![
        // While rows or lines are selected, these replace the keys below.
        key(&["<space>"], "space", "approve the selected requests", IN_JOBS, approve).when(selecting).bar("approve"),
        key(&["d", "x"], "d", "cancel or reject the selected requests", IN_JOBS, remove).when(selecting).bar("cancel"),
        key(&["r"], "r", "run the selected requests again", IN_JOBS, run_again).when(selecting).bar("run again"),
        key(&["y"], "y", "copy the selected commands or lines", IN_LISTS | IN_MAIN, yank_selection)
            .when(selecting)
            .bar("copy"),
        key(&["V", "<esc>"], "V esc", "stop selecting", IN_LISTS | IN_MAIN, toggle_visual)
            .when(selecting)
            .bar("stop selecting"),
        // What can be done to the selected request comes first: these are
        // the keys the bottom line has room for.
        key(&["<space>"], "space", "approve", jobs_or_main, approve).when(is_pending).bar("approve"),
        key(&["dd", "x"], "dd", "reject", jobs_or_main, remove).when(is_pending).bar("reject"),
        key(&["dd", "x"], "dd", "cancel", jobs_or_main, remove).when(is_live).bar("cancel"),
        key(&["dd", "x"], "", "", jobs_or_main, |model| model.say("it has already ended")).when(has_ended),
        key(&["r"], "r", "run again", jobs_or_main, run_again).when(can_run_again).bar("run again"),
        key(&["R"], "R", "edit the command, then run it", jobs_or_main, edit_and_run).when(can_run_again),
        note("y", "copy: yy yc yi yo yp", jobs_or_main).when(has_job).bar("copy"),
        key(&["yy"], "yy", "copy the command", IN_JOBS, yank_command).when(has_job),
        key(&["yy"], "yy", "copy the line", IN_EVENTS | IN_MAIN, yank_lines).when(not_selecting),
        key(&["yc"], "yc", "copy the command", jobs_or_main, yank_command).when(has_job),
        key(&["yi"], "yi", "copy the id", jobs_or_main, yank_id).when(has_job),
        key(&["yo"], "yo", "copy the output", jobs_or_main, yank_output).when(has_job),
        key(&["yp"], "yp", "copy the path of the output file", jobs_or_main, yank_path).when(has_job),
        key(&["f"], "f", "follow the output as it grows, or stop", jobs_or_main, |model| {
            model.follow = !model.follow;
            if model.follow {
                model.pager.goto_bottom();
            }
            model.say(if model.follow { "following the output" } else { "not following the output" });
        })
        .when(has_job),
        // Moving between views.
        key(&["l", "<right>", "<enter>"], "l enter", "into the main view", IN_SIDE, |model| {
            model.in_main = true;
            model.visual = None;
        })
        .bar("view"),
        key(&["h", "<left>", "<esc>"], "h esc", "back to the panel", IN_MAIN, |model| model.in_main = false)
            .when(not_selecting)
            .bar("back"),
        key(&["<esc>"], "esc", "clear the filter, the search, then the zoom", IN_SIDE, clear),
        key(&["<tab>"], "tab", "next panel", ANYWHERE, |model| model.focus(model.panel + 1)).bar("panel"),
        key(&["<s-tab>"], "S-tab", "previous panel", ANYWHERE, |model| model.focus(model.panel + PANEL_COUNT - 1)),
        key(&["g1"], "g1-g4", "go to a panel by its number", ANYWHERE, |model| model.focus(STATUS)),
        key(&["g2"], "", "", ANYWHERE, |model| model.focus(QUEUE)),
        key(&["g3"], "", "", ANYWHERE, |model| model.focus(HISTORY)),
        key(&["g4"], "", "", ANYWHERE, |model| model.focus(EVENTS)),
        key(&["<c-w>w", "<c-w><c-w>"], "^W w", "next view, the main view included", ANYWHERE, next_view),
        key(&["<c-w>j", "<c-w><down>"], "^W j k", "the panel below, or above", ANYWHERE, |model| {
            model.focus((model.panel + 1).min(PANEL_COUNT - 1));
        }),
        key(&["<c-w>k", "<c-w><up>"], "", "", ANYWHERE, |model| model.focus(model.panel.saturating_sub(1))),
        key(&["<c-w>l", "<c-w><right>"], "^W h l", "the panels, or the main view", ANYWHERE, |model| {
            model.in_main = true;
            model.visual = None;
        }),
        key(&["<c-w>h", "<c-w><left>"], "", "", ANYWHERE, |model| model.in_main = false),
        key(&["<c-w>o"], "^W o", "only this view: zoom all the way", ANYWHERE, |model| model.zoom = Zoom::Full),
        key(&["<c-w>="], "^W =", "every view at its usual size", ANYWHERE, |model| model.zoom = Zoom::Normal),
        key(&["+"], "+ _", "zoom in, or out", ANYWHERE, |model| zoom(model, true)),
        key(&["_"], "", "", ANYWHERE, |model| zoom(model, false)),
        // Moving inside a view.
        note("3j 4G", "a number before a key repeats it or names a row", ANYWHERE),
        key(&["j", "<down>"], "j ↓", "down", ANYWHERE, |model| step(model, model.count1() as isize)),
        key(&["k", "<up>"], "k ↑", "up", ANYWHERE, |model| step(model, -(model.count1() as isize))),
        key(&["gg", "<home>"], "gg", "the first row, or the row of the number before it", ANYWHERE, first),
        key(&["G", "<end>"], "G", "the last row, or the row of the number before it", ANYWHERE, last),
        key(&["<c-d>"], "ctrl+d u", "half a page down, or up", ANYWHERE, |model| page(model, 1)),
        key(&["<c-u>"], "", "", ANYWHERE, |model| page(model, -1)),
        key(&["<c-f>", "<pgdown>"], "ctrl+f b", "a page down, or up", ANYWHERE, |model| page(model, 2)),
        key(&["<c-b>", "<pgup>"], "", "", ANYWHERE, |model| page(model, -2)),
        key(&["H"], "H M L", "the top, middle or bottom row on the screen", IN_LISTS | IN_MAIN, |model| {
            to_place(model, Place::Top);
        }),
        key(&["M"], "", "", IN_LISTS | IN_MAIN, |model| to_place(model, Place::Middle)),
        key(&["L"], "", "", IN_LISTS | IN_MAIN, |model| to_place(model, Place::Bottom)),
        key(&["}"], "{ }", "the previous or next request that needs a look", jobs_or_main, |model| {
            to_trouble(model, true);
        }),
        key(&["{"], "", "", jobs_or_main, |model| to_trouble(model, false)),
        key(&["zt"], "zt zz zb", "scroll the cursor's line to the top, middle or bottom", IN_MAIN, |model| {
            align(model, Place::Top);
        }),
        key(&["zz"], "", "", IN_MAIN, |model| align(model, Place::Middle)),
        key(&["zb"], "", "", IN_MAIN, |model| align(model, Place::Bottom)),
        key(&["<c-e>"], "ctrl+e y", "scroll a line down, or up", IN_MAIN, |model| scroll(model, 1)),
        key(&["<c-y>"], "", "", IN_MAIN, |model| scroll(model, -1)),
        key(&["zl"], "zh zl", "scroll sideways, after :set nowrap", IN_MAIN, |model| sideways(model, 1)),
        key(&["zh"], "", "", IN_MAIN, |model| sideways(model, -1)),
        key(&["V"], "V", "select rows or lines; then d, y, r or space", IN_LISTS | IN_MAIN, toggle_visual)
            .when(not_selecting),
        key(&["/"], "/", "filter the lists", IN_LISTS, |model| {
            let filter = model.filter.clone();
            model.open_input(Mode::Filter, &filter);
        })
        .bar("filter"),
        key(&["/"], "/", "search the main view", IN_MAIN | IN_STATUS, |model| model.open_input(Mode::Search, ""))
            .bar("search"),
        key(&["n"], "n N", "the next match, or the previous", IN_MAIN | IN_STATUS, |model| next_match(model, true))
            .when(searching),
        key(&["N"], "", "", IN_MAIN | IN_STATUS, |model| next_match(model, false)).when(searching),
        // The daemon.
        key(&["a"], "a", "ask before each command, or stop asking", ANYWHERE, |model| {
            model.send(Action::ApproveMode(!model.state.approve));
        }),
        key(&["p"], "p", "pause the queue, or resume it", ANYWHERE, |model| {
            model.send(Action::Pause(!model.state.paused))
        }),
        key(&["C"], "C", "clean: archive everything, start a new epoch", ANYWHERE, clean),
        key(&["!"], "!", "run a command", ANYWHERE, |model| model.open_input(Mode::Command, "run ")),
        key(&[":"], ":", "the command line", ANYWHERE, |model| model.open_input(Mode::Command, "")),
        key(&["?"], "?", "every key", ANYWHERE, Model::open_menu).bar("keys").last(),
        key(&["q", "ZZ", "<c-c>"], "q ZZ", "quit", ANYWHERE, |model| model.quit(false)).bar("quit").last(),
        key(&["ZQ"], "ZQ", "quit without asking", ANYWHERE, |model| model.quit(true)),
    ]
}

static TABLE: LazyLock<Vec<Binding>> = LazyLock::new(bindings);

pub fn table() -> &'static [Binding] {
    &TABLE
}

/// Handles one key in a view: a digit of a count, a step of a sequence, or a
/// whole key.
pub fn dispatch(model: &mut Model, key: &str) {
    let digit = key.parse::<usize>().ok().filter(|_| key.len() == 1);
    if model.pending.is_empty()
        && let Some(digit) = digit
        && (digit > 0 || model.count > 0)
    {
        model.count = (model.count * 10 + digit).min(99_999);
        return;
    }
    let mut typed = std::mem::take(&mut model.pending);
    typed.push(key.to_string());
    let mut prefix = false;
    for binding in table() {
        if !binding.applies(model) {
            continue;
        }
        for keys in &binding.keys {
            if *keys == typed {
                if let Some(run) = binding.run {
                    run(model);
                }
                model.count = 0;
                return;
            }
            prefix |= keys.len() > typed.len() && keys.starts_with(&typed);
        }
    }
    if prefix {
        model.pending = typed;
    } else {
        model.count = 0;
    }
}

/// The lines of the key menu: the keys that apply now, narrowed by what was
/// typed after `/`.
pub fn menu_rows(model: &Model) -> Vec<&'static Binding> {
    let query = model.popup.as_ref().map(|popup| popup.query.to_lowercase()).unwrap_or_default();
    table()
        .iter()
        .filter(|binding| !binding.desc.is_empty() && binding.applies(model))
        .filter(|binding| {
            query.is_empty()
                || binding.label.to_lowercase().contains(&query)
                || binding.desc.to_lowercase().contains(&query)
        })
        .collect()
}

/// A key and what the bottom line calls it.
pub type BarKey = (&'static str, &'static str);

/// The keys for the bottom line: those to cut off first, then those that
/// stay at the right end.
pub fn bar(model: &Model) -> (Vec<BarKey>, Vec<BarKey>) {
    let (mut parts, mut last) = (Vec::new(), Vec::new());
    for binding in table() {
        if binding.short.is_empty() || !binding.applies(model) {
            continue;
        }
        if binding.last {
            last.push((binding.label, binding.short))
        } else {
            parts.push((binding.label, binding.short))
        }
    }
    (parts, last)
}

fn shown_key(key: &str) -> String {
    match key.strip_prefix("ctrl+") {
        Some(letter) => format!("^{}", letter.to_uppercase()),
        None => key.to_string(),
    }
}

/// What can follow the keys typed so far, for the bottom line. Keys that
/// share a description share a hint: `j k  the panel below, or above`.
pub fn hints(model: &Model) -> Vec<(String, &'static str)> {
    let mut hints: Vec<(String, &'static str)> = Vec::new();
    if model.pending.is_empty() {
        return hints;
    }
    let mut speaker = "";
    for binding in table() {
        // An alias is explained by the line above it.
        if !binding.desc.is_empty() {
            speaker = binding.desc;
        }
        if !binding.applies(model) {
            continue;
        }
        // The first way to type it is enough; the others are the same key
        // on another part of the keyboard.
        if let Some(keys) = binding.keys.iter().find(|keys| keys.starts_with(&model.pending)) {
            if keys.len() <= model.pending.len() {
                continue;
            }
            let rest: String = keys[model.pending.len()..].iter().map(|key| shown_key(key)).collect();
            if hints.iter().any(|(known, _)| known.split(' ').any(|key| key == rest)) {
                continue;
            }
            match hints.iter_mut().find(|(_, desc)| *desc == speaker) {
                Some((known, _)) => {
                    known.push(' ');
                    known.push_str(&rest);
                }
                None => hints.push((rest, speaker)),
            }
        }
    }
    hints
}

/// The keys typed so far, as vim's showcmd would show them.
pub fn typed_so_far(model: &Model) -> String {
    let mut text = if model.count > 0 { model.count.to_string() } else { String::new() };
    for key in &model.pending {
        text.push_str(&shown_key(key));
    }
    text
}

/// Where a binding applies, in words.
fn places(context: u8) -> &'static str {
    match context {
        ANYWHERE => "everywhere",
        IN_SIDE => "panels",
        IN_MAIN => "main view",
        IN_JOBS => "Queue, History",
        IN_LISTS => "Queue, History, Events",
        IN_EVENTS => "Events",
        context if context == IN_JOBS | IN_MAIN => "Queue, History, main view",
        context if context == IN_LISTS | IN_MAIN => "lists, main view",
        context if context == IN_EVENTS | IN_MAIN => "Events, main view",
        context if context == IN_MAIN | IN_STATUS => "Status, main view",
        _ => "some views",
    }
}

/// The table of keys for the README, one row per line of the key menu.
pub fn markdown_table() -> String {
    let mut text = String::from("| Key | What it does | Where |\n| --- | --- | --- |\n");
    for binding in table() {
        if binding.desc.is_empty() {
            continue;
        }
        let label = binding.label.replace('|', "\\|");
        text.push_str(&format!("| `{label}` | {} | {} |\n", binding.desc, places(binding.context)));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notation_is_split_into_keys() {
        assert_eq!(parse_keys("gg"), ["g", "g"]);
        assert_eq!(parse_keys("<c-w>j"), ["ctrl+w", "j"]);
        assert_eq!(parse_keys("3dd<enter>"), ["3", "d", "d", "enter"]);
        assert_eq!(parse_keys(":run a b<CR>"), [":", "r", "u", "n", "space", "a", "space", "b", "enter"]);
        assert_eq!(parse_keys("<s-tab><esc><lt>x>"), ["shift+tab", "esc", "<", "x", ">"]);
        assert_eq!(parse_keys("a<b"), ["a", "<", "b"]);
    }

    #[test]
    fn every_binding_can_be_reached() {
        // A sequence must not hide behind a shorter one that applies in the
        // same place under the same condition.
        let all = table();
        for (index, binding) in all.iter().enumerate() {
            assert!(binding.keys.is_empty() == binding.run.is_none(), "{}", binding.label);
            for keys in &binding.keys {
                assert!(!keys.is_empty());
                for other in &all[..index] {
                    if other.context & binding.context == 0 || other.when.is_some() || binding.when.is_some() {
                        continue;
                    }
                    for shorter in &other.keys {
                        assert!(!keys.starts_with(shorter), "{keys:?} is hidden by {shorter:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_readme_table_lists_every_described_key() {
        let table = markdown_table();
        for binding in super::table() {
            if !binding.desc.is_empty() {
                assert!(table.contains(binding.desc), "{}", binding.desc);
            }
        }
        assert!(!table.contains("some views"), "a context has no name:\n{table}");
    }
}
