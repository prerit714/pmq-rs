//! The state of the TUI and everything that changes it.
//!
//! Nothing here touches the terminal. Messages come in, the state changes,
//! and what must happen outside (an action for the daemon, a new request, a
//! copy to the clipboard) is collected as effects for whoever runs the TUI.
//! That keeps every key testable without a terminal or a daemon.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::client::read_tail;
use crate::logging::LogLine;
use crate::protocol::{Action, DaemonState, Event, EventKind, JOBS, JobInfo, JobResult, Kind, Request, Status};
use crate::status::{StatusFile, read_status};
use crate::util::{new_id, short_duration};

use super::command;
use super::keys;
use super::pager::Pager;

// The panels, in the order they are stacked and numbered.
pub const STATUS: usize = 0;
pub const QUEUE: usize = 1;
pub const HISTORY: usize = 2;
pub const EVENTS: usize = 3;
pub const PANEL_COUNT: usize = 4;
pub const PANEL_NAMES: [&str; PANEL_COUNT] = ["Status", "Queue", "History", "Events"];

/// Below this size nothing is drawn but a note that says so.
pub const MIN_WIDTH: u16 = 30;
pub const MIN_HEIGHT: u16 = 10;

/// Log lines kept for the Events panel.
const MAX_EVENTS: usize = 1000;
/// How much of a long output the main view loads: its end.
const TAIL_BYTES: u64 = 256 << 10;
/// How long a note stays in the bottom line.
const NOTE_FOR: Duration = Duration::from_secs(4);
/// The most text sent to the clipboard at once; terminals refuse more.
const MAX_COPY: usize = 512 << 10;

/// What the bottom line is being used to type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Nothing: keys are commands.
    Keys,
    /// `/` in a list.
    Filter,
    /// `/` in the main view.
    Search,
    /// `:`.
    Command,
    /// `/` in the key menu.
    MenuFilter,
}

/// How much of the window the focused view gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zoom {
    Normal,
    Half,
    Full,
}

/// A rectangle of cells on the screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Area {
    pub fn has(&self, x: u16, y: u16) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// Something for the world outside the model to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Tell the daemon.
    Act(Action),
    /// Append a request to the inbox, as any client would.
    Submit(Box<Request>),
    /// Put text on the clipboard.
    Copy(String),
    Quit,
}

/// Something that happened.
#[derive(Clone, Debug)]
pub enum Msg {
    Resize(u16, u16),
    Tick,
    Event(Event),
    Log(LogLine),
    /// A key, by name: `j`, `G`, `enter`, `ctrl+w`, `shift+tab`.
    Key(String),
    Paste(String),
    Click {
        x: u16,
        y: u16,
    },
    Wheel {
        x: u16,
        y: u16,
        down: bool,
    },
}

/// A box over the screen: a question, or the key menu.
#[derive(Clone, Debug, Default)]
pub struct Popup {
    pub title: String,
    /// The text of a question.
    pub lines: Vec<String>,
    /// What answering yes does, and the note it leaves.
    pub effects: Vec<Effect>,
    pub note: String,
    /// The key menu: its rows come from the binding table.
    pub menu: bool,
    pub cur: usize,
    pub query: String,
}

/// A line of text being typed, with a cursor.
#[derive(Clone, Debug, Default)]
pub struct Input {
    pub text: String,
    /// Byte offset of the cursor.
    pub at: usize,
}

impl Input {
    pub fn set(&mut self, text: &str) {
        self.text = text.to_string();
        self.at = text.len();
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.at, text);
        self.at += text.len();
    }

    fn left(&mut self) {
        if let Some((at, _)) = self.text[..self.at].char_indices().next_back() {
            self.at = at;
        }
    }

    fn right(&mut self) {
        if let Some(ch) = self.text[self.at..].chars().next() {
            self.at += ch.len_utf8();
        }
    }

    fn backspace(&mut self) {
        if self.at > 0 {
            self.left();
            self.text.remove(self.at);
        }
    }

    fn delete(&mut self) {
        if self.at < self.text.len() {
            self.text.remove(self.at);
        }
    }

    /// Deletes the word before the cursor, as ctrl+w does in a shell.
    fn kill_word(&mut self) {
        let before = self.text[..self.at].trim_end();
        let start =
            before.char_indices().rev().find(|(_, ch)| ch.is_whitespace()).map_or(0, |(at, ch)| at + ch.len_utf8());
        self.text.replace_range(start..self.at, "");
        self.at = start;
    }

    fn kill_to_start(&mut self) {
        self.text.replace_range(..self.at, "");
        self.at = 0;
    }
}

/// What the main view shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shown {
    /// A request, by its place in `Model::jobs`.
    Job(usize),
    Daemon,
    Event,
    Empty,
}

pub struct Model {
    pub dir: PathBuf,
    pub cwd: PathBuf,
    /// The time, set by whoever runs the TUI before each message.
    pub now: SystemTime,
    pub started: SystemTime,
    /// Whether colours may be used.
    pub color: bool,

    /// Every request, in the order it arrived.
    pub jobs: Vec<JobInfo>,
    by_id: HashMap<String, usize>,
    /// The finished ones, in the order they finished.
    finished: Vec<usize>,
    pub state: DaemonState,
    /// Log lines, oldest first.
    pub events: Vec<LogLine>,
    /// What each panel lists after filtering: places in `jobs` or `events`.
    lists: [Vec<usize>; PANEL_COUNT],
    cursors: [Option<usize>; PANEL_COUNT],
    counts: [usize; 9],
    stale: bool,

    /// The focused panel.
    pub panel: usize,
    /// The main view has the focus instead.
    pub in_main: bool,
    pub zoom: Zoom,

    /// The selected id in Queue and History.
    sel: [String; PANEL_COUNT],
    /// The selected row; for requests, where to go if the id is gone.
    idx: [usize; PANEL_COUNT],
    /// The first row drawn.
    pub top: [usize; PANEL_COUNT],
    /// The user left the default row, so the cursor stays put.
    moved: [bool; PANEL_COUNT],
    /// Rows each panel can show, from the last layout.
    pub rows: [usize; PANEL_COUNT],
    /// Where each panel is, for the mouse.
    pub rects: [Area; PANEL_COUNT],
    pub main_at: Area,
    /// Where a visual selection in the focused list began.
    pub visual: Option<usize>,

    /// Narrows Queue, History and Events.
    pub filter: String,
    /// Marked in the main view.
    pub search: String,
    pub mode: Mode,
    pub input: Input,
    /// What `esc` puts back while typing a filter or a search.
    saved: String,
    history: [Vec<String>; 3],
    history_at: Option<usize>,
    draft: String,
    completion: Option<(Vec<String>, usize)>,

    /// A number typed before a key.
    pub count: usize,
    /// The start of a key sequence, such as `g` or `ctrl+w`.
    pub pending: Vec<String>,
    pub popup: Option<Popup>,

    /// The main view stays at the end of growing output.
    pub follow: bool,
    pub pager: Pager,
    pub shown: Shown,
    /// The line under the title of the main view.
    pub sub: String,
    out_key: String,
    out_subject: String,
    status_file: Option<StatusFile>,

    pub width: u16,
    pub height: u16,
    pub note: String,
    note_until: SystemTime,
    /// The last text sent to the clipboard.
    pub yanked: String,
    effects: Vec<Effect>,
}

fn slot(status: Status) -> usize {
    match status {
        Status::Queued => 0,
        Status::Pending => 1,
        Status::Started => 2,
        Status::Done => 3,
        Status::Failed => 4,
        Status::Timeout => 5,
        Status::Interrupted => 6,
        Status::Cancelled => 7,
        Status::Rejected => 8,
    }
}

/// `1 request`, `3 requests`.
pub fn plural(count: usize, what: &str) -> String {
    if count == 1 { format!("1 {what}") } else { format!("{count} {what}s") }
}

/// A command on one line.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn uptime(duration: Duration) -> String {
    if duration < Duration::from_secs(60) { format!("{}s", duration.as_secs()) } else { short_duration(duration) }
}

const EMPTY_HELP: &str = "Nothing here yet.

A request is one line in the inbox, for example:

  {\"id\":\"t1\",\"cmd\":\"echo hello\"}

From another terminal:   pmq-rs run \"echo hello\"
From here:               :run echo hello";

impl Model {
    pub fn new(dir: PathBuf, cwd: PathBuf, now: SystemTime) -> Model {
        Model {
            dir,
            cwd,
            now,
            started: now,
            color: true,
            jobs: Vec::new(),
            by_id: HashMap::new(),
            finished: Vec::new(),
            state: DaemonState::default(),
            events: Vec::new(),
            lists: Default::default(),
            cursors: [None; PANEL_COUNT],
            counts: [0; 9],
            stale: false,
            panel: QUEUE,
            in_main: false,
            zoom: Zoom::Normal,
            sel: Default::default(),
            idx: [0; PANEL_COUNT],
            top: [0; PANEL_COUNT],
            moved: [false; PANEL_COUNT],
            rows: [0; PANEL_COUNT],
            rects: [Area::default(); PANEL_COUNT],
            main_at: Area::default(),
            visual: None,
            filter: String::new(),
            search: String::new(),
            mode: Mode::Keys,
            input: Input::default(),
            saved: String::new(),
            history: Default::default(),
            history_at: None,
            draft: String::new(),
            completion: None,
            count: 0,
            pending: Vec::new(),
            popup: None,
            follow: true,
            pager: Pager::new(),
            shown: Shown::Empty,
            sub: String::new(),
            out_key: String::new(),
            out_subject: String::new(),
            status_file: None,
            width: 0,
            height: 0,
            note: String::new(),
            note_until: now,
            yanked: String::new(),
            effects: Vec::new(),
        }
    }

    // --- what the panels hold ---

    /// The rows of a panel: Queue holds the unfinished requests, oldest
    /// first; History the finished ones, newest first; Events the log.
    pub fn list(&self, panel: usize) -> &[usize] {
        &self.lists[panel]
    }

    pub fn length(&self, panel: usize) -> usize {
        self.lists[panel].len()
    }

    /// The selected row of a panel, if it has rows.
    pub fn cursor(&self, panel: usize) -> Option<usize> {
        self.cursors[panel]
    }

    /// How many requests have one of these statuses.
    pub fn tally(&self, statuses: &[Status]) -> usize {
        statuses.iter().map(|status| self.counts[slot(*status)]).sum()
    }

    fn reindex(&mut self) {
        self.stale = false;
        let needle = self.filter.to_lowercase();
        let job_matches = |job: &JobInfo| {
            needle.is_empty()
                || job.id.to_lowercase().contains(&needle)
                || job.cmd.to_lowercase().contains(&needle)
                || job.status.as_str().contains(&needle)
        };
        self.counts = [0; 9];
        for job in &self.jobs {
            self.counts[slot(job.status)] += 1;
        }
        self.lists[QUEUE] = (0..self.jobs.len())
            .filter(|at| !self.jobs[*at].status.is_final() && job_matches(&self.jobs[*at]))
            .collect();
        self.lists[HISTORY] = self.finished.iter().rev().copied().filter(|at| job_matches(&self.jobs[*at])).collect();
        self.lists[EVENTS] = (0..self.events.len())
            .filter(|at| needle.is_empty() || self.events[*at].text.to_lowercase().contains(&needle))
            .collect();
        for panel in 0..PANEL_COUNT {
            self.cursors[panel] = self.find_cursor(panel);
        }
        if let Some(anchor) = self.visual {
            match self.length(self.panel) {
                0 => self.visual = None,
                length => self.visual = Some(anchor.min(length - 1)),
            }
        }
    }

    fn find_cursor(&self, panel: usize) -> Option<usize> {
        let length = self.length(panel);
        if length == 0 {
            return None;
        }
        match panel {
            QUEUE | HISTORY => {
                if !self.sel[panel].is_empty()
                    && let Some(at) = self.by_id.get(&self.sel[panel])
                    && let Some(row) = self.lists[panel].iter().position(|listed| listed == at)
                {
                    return Some(row);
                }
                if !self.moved[panel] {
                    // Queue: what runs now. History: the newest.
                    return Some(0);
                }
            }
            EVENTS => {
                if !self.moved[panel] {
                    return Some(length - 1);
                }
            }
            _ => return None,
        }
        Some(self.idx[panel].min(length - 1))
    }

    pub fn set_cursor(&mut self, panel: usize, row: usize) {
        let length = self.length(panel);
        if length == 0 {
            return;
        }
        let row = row.min(length - 1);
        self.idx[panel] = row;
        match panel {
            QUEUE | HISTORY => {
                self.sel[panel] = self.jobs[self.lists[panel][row]].id.clone();
                self.moved[panel] = row != 0;
            }
            _ => self.moved[panel] = row != length - 1,
        }
        self.cursors[panel] = Some(row);
        self.follow = true;
    }

    /// The request the main view is about. With the Queue focused and empty
    /// that is the newest finished one: what a person watching wants to see.
    pub fn job(&self) -> Option<usize> {
        if self.panel != QUEUE && self.panel != HISTORY {
            return None;
        }
        if self.panel == QUEUE && self.length(QUEUE) == 0 && self.filter.is_empty() {
            return self.lists[HISTORY].first().copied();
        }
        self.cursor(self.panel).map(|row| self.lists[self.panel][row])
    }

    /// Whether rows of the focused list, or lines of the main view, are
    /// being selected.
    pub fn selecting(&self) -> bool {
        if self.in_main { self.pager.selecting() } else { self.visual.is_some() }
    }

    /// The first and the last selected row of the focused list.
    pub fn selected_rows(&self) -> Option<(usize, usize)> {
        let cursor = self.cursor(self.panel)?;
        let last = self.length(self.panel) - 1;
        Some(match self.visual {
            Some(anchor) => (anchor.min(cursor), anchor.max(cursor).min(last)),
            None => (cursor, (cursor + self.count1() - 1).min(last)),
        })
    }

    /// The requests a key applies to: the visual selection, as many rows as
    /// the count says, or the one the main view is about.
    pub fn targets(&self) -> Vec<usize> {
        let in_list = !self.in_main && (self.panel == QUEUE || self.panel == HISTORY);
        if in_list && let Some((first, last)) = self.selected_rows() {
            return self.lists[self.panel][first..=last].to_vec();
        }
        self.job().into_iter().collect()
    }

    pub fn count1(&self) -> usize {
        self.count.max(1)
    }

    // --- talking to the user and to the world ---

    pub fn say(&mut self, text: impl Into<String>) {
        self.note = text.into();
        self.note_until = self.now + NOTE_FOR;
    }

    /// The note to show now, if one is still fresh.
    pub fn fresh_note(&self) -> Option<&str> {
        (!self.note.is_empty() && self.now < self.note_until).then_some(self.note.as_str())
    }

    pub fn send(&mut self, action: Action) {
        self.effects.push(Effect::Act(action));
    }

    /// Queues a new request, as a client would.
    pub fn submit(&mut self, mut request: Request) {
        request.id = new_id("t");
        self.say(format!("queued as {}", request.id));
        self.effects.push(Effect::Submit(Box::new(request)));
    }

    pub fn yank(&mut self, what: &str, text: &str) {
        if text.is_empty() {
            self.say(format!("no {what} to copy"));
            return;
        }
        if text.len() > MAX_COPY {
            self.say(format!("{what} is too long to copy: {} bytes", text.len()));
            return;
        }
        self.yanked = text.to_string();
        self.effects.push(Effect::Copy(text.to_string()));
        self.say(format!("copied {what}"));
    }

    /// Opens a question. Answering yes causes `effects` and leaves `note`.
    pub fn ask(&mut self, title: &str, lines: Vec<String>, effects: Vec<Effect>, note: String) {
        self.popup = Some(Popup { title: title.to_string(), lines, effects, note, ..Popup::default() });
    }

    /// Quits, after asking if commands are still running.
    pub fn quit(&mut self, force: bool) {
        let running = self.tally(&[Status::Started]);
        if force || running == 0 {
            self.effects.push(Effect::Quit);
            return;
        }
        let lines = if running == 1 {
            vec!["1 command is still running.".to_string(), "Quitting interrupts it; it is not run again.".to_string()]
        } else {
            vec![
                format!("{running} commands are still running."),
                "Quitting interrupts them; they are not run again.".to_string(),
            ]
        };
        self.ask("Quit", lines, vec![Effect::Quit], String::new());
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    // --- updates ---

    /// Applies one message and brings everything derived in line with it.
    pub fn update(&mut self, msg: Msg) {
        self.apply(msg);
        self.sync();
    }

    /// Applies one message. Several may be applied before one `sync`.
    pub fn apply(&mut self, msg: Msg) {
        match msg {
            Msg::Resize(width, height) => {
                self.width = width;
                self.height = height;
            }
            Msg::Tick => self.status_file = None,
            Msg::Event(event) => self.on_event(event),
            Msg::Log(line) => {
                self.events.push(line);
                if self.events.len() > MAX_EVENTS + MAX_EVENTS / 4 {
                    let extra = self.events.len() - MAX_EVENTS;
                    self.events.drain(..extra);
                    self.idx[EVENTS] = self.idx[EVENTS].saturating_sub(extra);
                }
                self.stale = true;
            }
            Msg::Key(key) => {
                self.freshen();
                self.on_key(&key);
            }
            Msg::Paste(text) => {
                // Pasted text is only ever typed text, never keys.
                if self.mode != Mode::Keys {
                    let line: String = text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
                    self.input.insert(&line);
                    self.typed();
                }
            }
            Msg::Click { x, y } => {
                self.freshen();
                self.on_click(x, y);
            }
            Msg::Wheel { x, y, down } => {
                self.freshen();
                self.on_wheel(x, y, down);
            }
        }
    }

    fn freshen(&mut self) {
        if self.stale {
            self.reindex();
        }
    }

    /// Brings sizes, scroll positions and the main view in line with the
    /// state.
    pub fn sync(&mut self) {
        self.freshen();
        if self.width == 0 || self.height == 0 {
            return;
        }
        self.layout();
        for panel in 0..PANEL_COUNT {
            let rows = self.rows[panel].max(1);
            let Some(cursor) = self.cursor(panel) else {
                self.top[panel] = 0;
                continue;
            };
            let mut top = self.top[panel].min(self.length(panel).saturating_sub(rows));
            if cursor < top {
                top = cursor;
            }
            if cursor >= top + rows {
                top = cursor + 1 - rows;
            }
            self.top[panel] = top;
        }
        if self.popup.as_ref().is_some_and(|popup| popup.menu) {
            let last = keys::menu_rows(self).len().saturating_sub(1);
            if let Some(popup) = self.popup.as_mut() {
                popup.cur = popup.cur.min(last);
            }
        }
        self.refresh_main();
    }

    fn on_event(&mut self, event: Event) {
        self.state = event.state;
        match event.kind {
            EventKind::State => {}
            EventKind::Clean => {
                self.jobs.clear();
                self.by_id.clear();
                self.finished.clear();
                self.sel = Default::default();
                self.idx = [0; PANEL_COUNT];
                self.top = [0; PANEL_COUNT];
                self.moved = [false; PANEL_COUNT];
                self.visual = None;
                self.say(format!("queue cleaned; this is epoch {}", event.state.epoch));
            }
            EventKind::Job(mut job) => match self.by_id.get(&job.id) {
                Some(&at) => {
                    let known = &mut self.jobs[at];
                    // A later event may know less than an earlier one.
                    if job.cmd.is_empty() {
                        job.cmd = std::mem::take(&mut known.cmd);
                    }
                    if job.request.is_none() {
                        job.request = known.request.take();
                    }
                    let ended = job.status.is_final() && !known.status.is_final();
                    *known = job;
                    if ended {
                        self.finished.push(at);
                    }
                }
                None => {
                    let at = self.jobs.len();
                    self.by_id.insert(job.id.clone(), at);
                    if job.status.is_final() {
                        self.finished.push(at);
                    }
                    self.jobs.push(job);
                }
            },
        }
        self.stale = true;
    }

    // --- keys ---

    fn on_key(&mut self, key: &str) {
        self.note.clear();
        if self.mode != Mode::Keys {
            self.on_input_key(key);
        } else if self.popup.is_some() {
            self.on_popup_key(key);
        } else {
            keys::dispatch(self, key);
        }
    }

    fn on_popup_key(&mut self, key: &str) {
        let Some(popup) = self.popup.as_mut() else {
            return;
        };
        if !popup.menu {
            match key {
                "enter" | "y" => {
                    let popup = self.popup.take().unwrap_or_default();
                    self.effects.extend(popup.effects);
                    if !popup.note.is_empty() {
                        self.say(popup.note);
                    }
                }
                "esc" | "n" | "q" | "ctrl+c" => self.popup = None,
                _ => {}
            }
            return;
        }
        let rows = keys::menu_rows(self);
        let last = rows.len().saturating_sub(1);
        let Some(popup) = self.popup.as_mut() else {
            return;
        };
        match key {
            "j" | "down" | "ctrl+n" => popup.cur = (popup.cur + 1).min(last),
            "k" | "up" | "ctrl+p" => popup.cur = popup.cur.saturating_sub(1),
            "ctrl+d" | "pgdown" => popup.cur = (popup.cur + 8).min(last),
            "ctrl+u" | "pgup" => popup.cur = popup.cur.saturating_sub(8),
            "g" | "home" => popup.cur = 0,
            "G" | "end" => popup.cur = last,
            "/" => {
                let query = popup.query.clone();
                self.open_input(Mode::MenuFilter, &query);
            }
            "esc" | "q" | "?" | "ctrl+c" => self.popup = None,
            "enter" => {
                let cur = popup.cur;
                self.popup = None;
                if let Some(binding) = rows.get(cur)
                    && let Some(run) = binding.run
                {
                    run(self);
                }
            }
            _ => {}
        }
    }

    /// Opens the key menu.
    pub fn open_menu(&mut self) {
        self.popup = Some(Popup { title: "Keys".to_string(), menu: true, ..Popup::default() });
    }

    // --- typing in the bottom line ---

    pub fn open_input(&mut self, mode: Mode, text: &str) {
        self.mode = mode;
        self.input.set(text);
        self.saved = match mode {
            Mode::Filter => self.filter.clone(),
            Mode::Search => self.search.clone(),
            _ => String::new(),
        };
        self.history_at = None;
        self.completion = None;
        self.count = 0;
        self.pending.clear();
    }

    fn history_slot(&self) -> Option<usize> {
        match self.mode {
            Mode::Command => Some(0),
            Mode::Search => Some(1),
            Mode::Filter => Some(2),
            _ => None,
        }
    }

    fn recall(&mut self, older: bool) {
        let Some(slot) = self.history_slot() else {
            return;
        };
        let count = self.history[slot].len();
        let at = match (self.history_at, older) {
            (None, true) if count > 0 => {
                self.draft = self.input.text.clone();
                Some(count - 1)
            }
            (None, _) => return,
            (Some(at), true) => Some(at.saturating_sub(1)),
            (Some(at), false) if at + 1 < count => Some(at + 1),
            (Some(_), false) => None,
        };
        self.history_at = at;
        let text = match at {
            Some(at) => self.history[slot][at].clone(),
            None => self.draft.clone(),
        };
        self.input.set(&text);
    }

    fn remember(&mut self, text: &str) {
        if let Some(slot) = self.history_slot()
            && !text.is_empty()
            && self.history[slot].last().map(String::as_str) != Some(text)
        {
            self.history[slot].push(text.to_string());
        }
    }

    /// Narrows the lists to the rows that contain `text`.
    pub fn set_filter(&mut self, text: &str) {
        self.filter = text.to_string();
        self.visual = None;
        self.reindex();
    }

    /// Marks `text` in the main view.
    pub fn set_search(&mut self, text: &str) {
        self.search = text.to_string();
        self.pager.search(text);
    }

    /// What the text typed so far already changes.
    fn typed(&mut self) {
        let text = self.input.text.clone();
        match self.mode {
            Mode::Filter => self.set_filter(&text),
            Mode::Search => self.set_search(&text),
            Mode::MenuFilter => {
                if let Some(popup) = self.popup.as_mut() {
                    popup.query = text;
                    popup.cur = 0;
                }
            }
            _ => {}
        }
    }

    fn on_input_key(&mut self, key: &str) {
        if key != "tab" {
            self.completion = None;
        }
        match key {
            "esc" | "ctrl+c" => {
                let saved = std::mem::take(&mut self.saved);
                self.input.set(&saved);
                self.typed();
                self.mode = Mode::Keys;
                return;
            }
            "enter" => {
                let mode = self.mode;
                let text = self.input.text.clone();
                self.remember(&text);
                self.mode = Mode::Keys;
                match mode {
                    Mode::Command => command::execute(self, &text),
                    Mode::Search => {
                        if text.is_empty() {
                        } else if self.pager.match_count() == 0 {
                            self.say(format!("not found: {text}"));
                        } else {
                            self.pager.next_match(true);
                            self.follow = false;
                            let found = self.pager.match_count();
                            self.say(if found == 1 { "1 match".to_string() } else { format!("{found} matches") });
                        }
                    }
                    _ => {}
                }
                return;
            }
            // Deleting past the start leaves, as in vim.
            "backspace" if self.input.text.is_empty() => {
                self.mode = Mode::Keys;
                return;
            }
            "backspace" => self.input.backspace(),
            "delete" => self.input.delete(),
            "left" | "ctrl+b" => self.input.left(),
            "right" | "ctrl+f" => self.input.right(),
            "home" | "ctrl+a" => self.input.at = 0,
            "end" | "ctrl+e" => self.input.at = self.input.text.len(),
            "ctrl+w" => self.input.kill_word(),
            "ctrl+u" => self.input.kill_to_start(),
            "up" | "ctrl+p" => self.recall(true),
            "down" | "ctrl+n" => self.recall(false),
            "tab" if self.mode == Mode::Command => {
                let (candidates, at) = match self.completion.take() {
                    Some((candidates, at)) => {
                        let next = (at + 1) % candidates.len();
                        (candidates, next)
                    }
                    None => (command::candidates(self, &self.input.text), 0),
                };
                if !candidates.is_empty() {
                    self.input.set(&candidates[at]);
                    self.completion = Some((candidates, at));
                }
            }
            "space" => self.input.insert(" "),
            _ => {
                let mut chars = key.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) if !ch.is_control() => self.input.insert(key),
                    _ => return,
                }
            }
        }
        self.typed();
    }

    // --- the mouse ---

    fn on_click(&mut self, x: u16, y: u16) {
        if self.popup.is_some() || self.mode != Mode::Keys {
            return;
        }
        if self.main_at.has(x, y) {
            self.in_main = true;
            self.visual = None;
            // Under the border and the line with the command.
            if let Some(row) = y.checked_sub(self.main_at.y + 2)
                && let Some(shown) = self.pager.shown().get(row as usize)
            {
                self.pager.cursor_to(shown.line);
                self.follow = self.pager.at_bottom();
            }
            return;
        }
        for panel in 0..PANEL_COUNT {
            let area = self.rects[panel];
            if area.has(x, y) {
                self.focus(panel);
                if let Some(row) = y.checked_sub(area.y + 1)
                    && (row as usize) < self.rows[panel]
                {
                    self.set_cursor(panel, self.top[panel] + row as usize);
                }
                return;
            }
        }
    }

    fn on_wheel(&mut self, x: u16, y: u16, down: bool) {
        if self.mode != Mode::Keys {
            return;
        }
        if let Some(popup) = self.popup.as_mut() {
            if popup.menu {
                popup.cur = if down { popup.cur + 1 } else { popup.cur.saturating_sub(1) };
            }
            return;
        }
        for panel in 0..PANEL_COUNT {
            if self.rects[panel].has(x, y) {
                if let Some(cursor) = self.cursor(panel) {
                    self.set_cursor(panel, if down { cursor + 1 } else { cursor.saturating_sub(1) });
                }
                return;
            }
        }
        self.pager.scroll(if down { 3 } else { -3 });
        self.follow = self.pager.at_bottom();
    }

    /// Moves the focus to a panel.
    pub fn focus(&mut self, panel: usize) {
        self.panel = panel % PANEL_COUNT;
        self.in_main = false;
        self.follow = true;
        self.visual = None;
        self.pager.end_selection();
    }

    // --- the main view ---

    /// A request's duration so far, or in all.
    pub fn job_duration(&self, job: &JobInfo) -> String {
        match (job.status, job.start) {
            (Status::Started, Some(start)) => short_duration(self.now.duration_since(start).unwrap_or_default()),
            (status, _) if status.is_final() && (job.duration_ms > 0 || job.kind == Kind::Command) => {
                short_duration(Duration::from_millis(job.duration_ms))
            }
            _ => String::new(),
        }
    }

    /// Where a request's output is kept.
    pub fn log_path(&self, job: &JobInfo) -> PathBuf {
        self.dir.join(JOBS).join(format!("{}.log", job.name))
    }

    /// What to show for a request that has no output: why, and what it
    /// would run.
    fn waiting_text(&self, job: &JobInfo) -> String {
        let mut text = match job.status {
            Status::Pending => "Waiting for your approval.\n\n  space  run it\n  dd     reject it\n".to_string(),
            Status::Queued if self.state.paused => {
                "Waiting in the queue, which is paused.\n\n  p  resume it\n".to_string()
            }
            Status::Queued => "Waiting in the queue.\n".to_string(),
            _ => "(no output yet)\n".to_string(),
        };
        let Some(request) = &job.request else {
            return text;
        };
        // Everything that decides what would run is shown, not only the
        // command line.
        let options = request.options();
        if !options.is_empty() {
            text.push_str("\nIt sets:\n\n");
            for option in options {
                text.push_str(&format!("  {option}\n"));
            }
        }
        if !request.script.is_empty() {
            text.push_str("\nThe script:\n\n");
            for (number, line) in request.script.lines().enumerate() {
                text.push_str(&format!("{:>4} │ {line}\n", number + 1));
            }
        }
        text
    }

    fn status_text(&mut self) -> String {
        if self.status_file.is_none() {
            self.status_file = read_status(&self.dir);
        }
        let mut text = String::new();
        let mut row = |name: &str, value: String| text.push_str(&format!("{name:<10} {value}\n"));
        row("folder", self.dir.display().to_string());
        row("cwd", self.cwd.display().to_string());
        if let Some(status) = &self.status_file {
            row("daemon", format!("{}, pid {}, pmq-rs {}", status.state, status.pid, status.version));
            row("host", format!("{}/{}", status.os, status.arch));
            row("shell", format!("{} {}", status.shell, status.shell_version).trim().to_string());
            row("timeout", status.default_timeout.clone());
            row(
                "output",
                format!("{} bytes per result, at most {} on request", status.max_output, status.max_output_limit),
            );
            row("background", format!("{} at once", status.bg_jobs));
            row("presets", status.presets.join(", "));
        }
        let on_off = |on: bool| if on { "on" } else { "off" };
        row("epoch", self.state.epoch.to_string());
        row("approval", format!("{}   (a switches it)", on_off(self.state.approve)));
        row("paused", format!("{}   (p switches it)", on_off(self.state.paused)));
        row(
            "requests",
            format!(
                "{} running, {} pending, {} queued, {} finished",
                self.tally(&[Status::Started]),
                self.tally(&[Status::Pending]),
                self.tally(&[Status::Queued]),
                self.finished.len()
            ),
        );
        text.push_str("\nPress ? for the keys, : for the command line.");
        text
    }

    /// Loads what the main view should show, if that changed.
    fn refresh_main(&mut self) {
        // `subject` names the thing shown; `key` changes whenever its text
        // may have. Only the output of a request is followed to its end.
        let (subject, key, output, text);
        if let Some(at) = self.job() {
            let job = &self.jobs[at];
            let size = fs::metadata(self.log_path(job)).map(|meta| meta.len()).unwrap_or(0);
            self.sub = format!("$ {}", one_line(&job.cmd));
            self.shown = Shown::Job(at);
            subject = format!("job|{}", job.id);
            key = format!("{subject}|{}|{size}|{}", job.status.as_str(), self.state.paused);
            if key == self.out_key {
                return;
            }
            output = size > 0 || job.status.is_final();
            text = if size > 0 {
                let path = self.log_path(job);
                match read_tail(&path, TAIL_BYTES) {
                    Ok((tail, true)) => format!("[earlier output is in {}]\n{tail}", path.display()),
                    Ok((tail, false)) => tail,
                    Err(error) => format!("(cannot read the output: {error})"),
                }
            } else if job.status.is_final() {
                let path = self.dir.join(JOBS).join(format!("{}.json", job.name));
                let result = fs::read(path).ok().and_then(|data| serde_json::from_slice::<JobResult>(&data).ok());
                match result {
                    Some(result) if !result.output.is_empty() => result.output,
                    _ => "(no output)".to_string(),
                }
            } else {
                self.waiting_text(job)
            };
        } else if self.panel == STATUS {
            self.shown = Shown::Daemon;
            self.sub = format!("uptime {}", uptime(self.now.duration_since(self.started).unwrap_or_default()));
            text = self.status_text();
            subject = "status".to_string();
            key = format!("status|{text}");
            output = false;
        } else if self.panel == EVENTS {
            self.shown = Shown::Event;
            match self.cursor(EVENTS) {
                Some(row) => {
                    let at = self.lists[EVENTS][row];
                    text = self.events[at].text.clone();
                    self.sub = format!("event {} of {}", row + 1, self.length(EVENTS));
                    subject = format!("event|{at}");
                }
                None => {
                    text =
                        if self.filter.is_empty() { "No events." } else { "Nothing matches the filter." }.to_string();
                    self.sub = String::new();
                    subject = "event".to_string();
                }
            }
            key = format!("{subject}|{text}");
            output = false;
        } else {
            self.shown = Shown::Empty;
            self.sub = String::new();
            text = if self.filter.is_empty() { EMPTY_HELP } else { "Nothing matches the filter." }.to_string();
            subject = "empty".to_string();
            key = format!("empty|{}", self.filter);
            output = false;
        }
        if key == self.out_key {
            return;
        }
        let same = subject == self.out_subject;
        self.out_key = key;
        self.out_subject = subject;
        self.pager.set_content(&text, &self.search);
        if !same {
            self.pager.end_selection();
            self.pager.shift_home();
        }
        if output && (self.follow || !same) {
            self.pager.goto_bottom();
        } else if !same {
            self.pager.goto_top();
        }
    }

    /// Whether the main view shows the output of a request.
    pub fn shows_job(&self) -> bool {
        matches!(self.shown, Shown::Job(_))
    }
}
