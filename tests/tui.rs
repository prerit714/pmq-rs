//! The TUI, driven the way a person drives it: keys and mouse go in, the
//! screen and the effects come out. No terminal and no daemon are needed.

use std::fs;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pmq_rs::logging::{Level, LogLine};
use pmq_rs::protocol::{Action, DaemonState, Event, EventKind, JobInfo, Kind, Request, Status};
use pmq_rs::tui::keys::{self, parse_keys};
use pmq_rs::tui::model::{EVENTS, Effect, HISTORY, Mode, Model, Msg, PANEL_COUNT, QUEUE, STATUS, Zoom};
use pmq_rs::tui::view::{cells, draw, screen_text};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use tempfile::TempDir;

struct Ui {
    model: Model,
    root: TempDir,
    state: DaemonState,
}

fn start_of_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

impl Ui {
    fn new(width: u16, height: u16) -> Ui {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".pmq");
        fs::create_dir_all(dir.join("jobs")).unwrap();
        let mut model = Model::new(dir, "/work/project".into(), start_of_time());
        model.update(Msg::Resize(width, height));
        Ui { model, root, state: DaemonState::default() }
    }

    fn event(&mut self, kind: EventKind) {
        self.model.update(Msg::Event(Event { kind, state: self.state }));
    }

    /// A request appears, or changes its status.
    fn job(&mut self, id: &str, command: &str, status: Status) {
        let request = Request { id: id.to_string(), cmd: command.to_string(), ..Request::default() };
        self.request(request, status);
    }

    fn request(&mut self, request: Request, status: Status) {
        let mut job = JobInfo::new(&request.id, Kind::Command, status);
        job.cmd = request.summary();
        job.bg = request.bg;
        job.start = (status != Status::Queued && status != Status::Pending).then(start_of_time);
        if status.is_final() {
            job.duration_ms = 1234;
            job.exit = if status == Status::Done { 0 } else { 2 };
        }
        // A later event may come without the request, as one does for a
        // request an earlier daemon handled.
        if !request.cmd.is_empty() || !request.script.is_empty() {
            job.request = Some(Arc::new(request));
        }
        self.event(EventKind::Job(job));
    }

    fn log(&mut self, level: Level, text: &str) {
        self.model.update(Msg::Log(LogLine { level, text: text.to_string() }));
    }

    fn output(&mut self, id: &str, text: &str) {
        fs::write(self.model.dir.join("jobs").join(format!("{id}.log")), text).unwrap();
        self.model.update(Msg::Tick);
    }

    /// Types keys, in vim's notation.
    fn keys(&mut self, notation: &str) -> &mut Ui {
        for key in parse_keys(notation) {
            self.model.update(Msg::Key(key));
        }
        self
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.model.update(Msg::Resize(width, height));
    }

    fn later(&mut self, seconds: u64) {
        self.model.now += Duration::from_secs(seconds);
        self.model.update(Msg::Tick);
    }

    fn buffer(&self) -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, self.model.width, self.model.height));
        draw(&self.model, &mut buffer);
        buffer
    }

    fn screen(&self) -> Vec<String> {
        screen_text(&self.buffer())
    }

    fn text(&self) -> String {
        self.screen().join("\n")
    }

    fn bottom(&self) -> String {
        self.screen().pop().unwrap()
    }

    fn effects(&mut self) -> Vec<Effect> {
        self.model.take_effects()
    }

    fn actions(&mut self) -> Vec<Action> {
        self.effects()
            .into_iter()
            .filter_map(|effect| match effect {
                Effect::Act(action) => Some(action),
                _ => None,
            })
            .collect()
    }

    fn submitted(&mut self) -> Vec<Request> {
        self.effects()
            .into_iter()
            .filter_map(|effect| match effect {
                Effect::Submit(request) => Some(*request),
                _ => None,
            })
            .collect()
    }

    /// The id of the request the main view is about.
    fn selected(&self) -> String {
        self.model.job().map(|at| self.model.jobs[at].id.clone()).unwrap_or_default()
    }
}

/// A screen with something of everything on it.
fn busy(width: u16, height: u16) -> Ui {
    let mut ui = Ui::new(width, height);
    for n in 1..=12 {
        let status = match n % 6 {
            0 => Status::Failed,
            3 => Status::Timeout,
            5 => Status::Cancelled,
            _ => Status::Done,
        };
        ui.job(&format!("old{n}"), &format!("make step-{n}"), Status::Started);
        ui.job(&format!("old{n}"), "", status);
        ui.output(&format!("old{n}"), &(1..=40).map(|line| format!("old{n} output line {line}\n")).collect::<String>());
    }
    ui.job("build", "cargo build --release", Status::Started);
    ui.output("build", "   Compiling pmq-rs\n   Compiling ratatui\nwarning: unused variable\n");
    ui.request(
        Request { id: "serve".into(), cmd: "npm run dev".into(), bg: true, ..Request::default() },
        Status::Started,
    );
    ui.job("tests", "cargo test", Status::Queued);
    ui.job("lint", "cargo clippy", Status::Queued);
    for n in 1..=20 {
        let level = match n % 7 {
            0 => Level::Error,
            3 => Level::Warn,
            _ => Level::Info,
        };
        ui.log(level, &format!("12:00:{n:02} INFO  command_done   id=old{n} status=done exit=0 duration_ms=1234"));
    }
    ui
}

/// Ids, commands and output that are hard to fit: very long, and wide.
fn awkward(width: u16, height: u16) -> Ui {
    let mut ui = Ui::new(width, height);
    let long = "x".repeat(300);
    ui.job(&"very-long-id-".repeat(5)[..64], &format!("echo {long}"), Status::Started);
    ui.job("日本語のジョブ", "echo 日本語 のテキスト 🎉🎉🎉 を表示する ｆｕｌｌｗｉｄｔｈ", Status::Done);
    ui.job("emoji", "printf '👨‍👩‍👧 family 🇮🇳 flag e\u{301} accent'", Status::Failed);
    ui.job("ctl", "printf 'tab\there \u{1b}[31mred\u{1b}[0m \u{7}bell'", Status::Queued);
    ui.job("multi", "echo one\necho two\n\techo three", Status::Pending);
    ui.output("emoji", &format!("👨‍👩‍👧 family\n日本語 のテキスト 🎉\n{long}\n\tタブ\n\u{1b}[1mbold\u{1b}[0m\n"));
    ui.output("日本語のジョブ", &"全角文字の長い行です。".repeat(40));
    ui.log(Level::Warn, &format!("12:00:00 WARN  inbox_bad_line line=3 reason=\"{long}\""));
    ui.log(Level::Info, "12:00:01 INFO  日本語のイベント 🎉 ｗｉｄｅ");
    ui
}

/// Checks everything that must hold on any screen, at any size.
fn check(ui: &Ui, what: &str) {
    let model = &ui.model;
    let (width, height) = (model.width, model.height);
    let what = format!("{what} at {width}x{height}");
    let buffer = ui.buffer();
    let screen = screen_text(&buffer);
    assert_eq!(screen.len(), height as usize, "{what}");
    for (y, line) in screen.iter().enumerate() {
        assert_eq!(cells(line), width as usize, "{what}: row {y} is {line:?}");
        assert!(!line.contains(char::is_control), "{what}: row {y} has a control character: {line:?}");
    }
    if width < 30 || height < 10 {
        let said = "pmq-rs: the window is too small";
        let shown = &said[..said.len().min(width as usize)];
        assert!(screen[0].starts_with(shown), "{what}: {:?}", screen[0]);
        return;
    }
    // The views tile the window above the bottom line.
    let mut areas = Vec::new();
    for panel in 0..PANEL_COUNT {
        if model.rects[panel].h > 0 {
            areas.push((model.rects[panel], format!("panel {panel}")));
        }
    }
    if model.main_at.h > 0 {
        areas.push((model.main_at, "the main view".to_string()));
    }
    assert!(!areas.is_empty(), "{what}: nothing is shown");
    let mut covered = vec![false; width as usize * (height as usize - 1)];
    for (area, name) in &areas {
        assert!(area.w >= 20 && area.h >= 3, "{what}: {name} is {area:?}");
        assert!(area.x + area.w <= width && area.y + area.h < height, "{what}: {name} leaves the window: {area:?}");
        for y in area.y..area.y + area.h {
            for x in area.x..area.x + area.w {
                let at = y as usize * width as usize + x as usize;
                assert!(!covered[at], "{what}: {name} overlaps another view at {x},{y}");
                covered[at] = true;
            }
        }
    }
    assert!(covered.iter().all(|cell| *cell), "{what}: part of the window belongs to no view");

    // Borders are closed, unless a popup lies over them.
    if model.popup.is_none() {
        for (area, name) in &areas {
            let (right, bottom) = (area.x + area.w - 1, area.y + area.h - 1);
            let at = |x: u16, y: u16| buffer[(x, y)].symbol().to_string();
            assert_eq!(
                (at(area.x, area.y), at(right, area.y), at(area.x, bottom), at(right, bottom)),
                ("╭".to_string(), "╮".to_string(), "╰".to_string(), "╯".to_string()),
                "{what}: corners of {name}"
            );
            for y in area.y + 1..bottom {
                assert_eq!(
                    (at(area.x, y), at(right, y)),
                    ("│".to_string(), "│".to_string()),
                    "{what}: sides of {name}, row {y}"
                );
            }
            assert_eq!(at(area.x + 1, area.y), "─", "{what}: top edge of {name}");
            assert_eq!(at(right - 1, bottom), "─", "{what}: bottom edge of {name}");
        }
    }
    // The selected row of every list that is shown is on the screen.
    for panel in [QUEUE, HISTORY, EVENTS] {
        if model.rects[panel].h == 0 {
            continue;
        }
        assert_eq!(model.rows[panel], model.rects[panel].h as usize - 2, "{what}");
        if let Some(cursor) = model.cursor(panel) {
            let top = model.top[panel];
            assert!(
                cursor >= top && cursor < top + model.rows[panel],
                "{what}: row {cursor} of panel {panel} is out of sight"
            );
            assert!(cursor < model.length(panel), "{what}");
        }
    }
    if model.main_at.h > 0 {
        let pager = &model.pager;
        assert_eq!(pager.width(), model.main_at.w as usize - 2, "{what}");
        assert!(pager.shown().iter().any(|row| row.line == pager.cursor()), "{what}: the cursor line is out of sight");
    }
    // The focused view is one that is shown.
    if model.in_main {
        assert!(model.main_at.h > 0, "{what}: the main view has the focus but is not shown");
    } else if model.panel != STATUS {
        assert!(model.rects[model.panel].h > 0, "{what}: the focused panel is not shown");
    }
}

// --- what is shown ---

#[test]
fn the_panels_show_the_daemons_state() {
    let mut ui = Ui::new(150, 30);
    let text = ui.text();
    for expected in [
        "[1] Status",
        "[2] Queue",
        "[3] History",
        "[4] Events",
        "● serving",
        "no requests yet",
        "nothing waiting or running",
        "nothing finished yet",
        "no events",
        "Nothing here yet.",
        ":run echo hello",
    ] {
        assert!(text.contains(expected), "{expected:?} is missing:\n{text}");
    }
    ui.job("t1", "echo one", Status::Queued);
    ui.job("t1", "", Status::Started);
    ui.job("t2", "sleep 5", Status::Queued);
    ui.request(Request { id: "t3".into(), cmd: "npm start".into(), bg: true, ..Request::default() }, Status::Pending);
    ui.job("t0", "false", Status::Started);
    ui.job("t0", "", Status::Failed);
    ui.log(Level::Info, "12:00:00 INFO  command_start  id=t1");
    ui.later(3);
    let text = ui.text();
    for expected in [
        "1 running 1 pending 1 queued 1 failed",
        "▶ t1",
        "echo one",
        "3.0s",
        "· t2",
        "? t3",
        "[bg] npm start",
        "✗ t0",
        "false",
        "1.2s",
        "1 of 3",
        "command_start",
        "up 3s",
        "epoch 0",
    ] {
        assert!(text.contains(expected), "{expected:?} is missing:\n{text}");
    }
    // The main view is about what runs now.
    assert!(
        text.contains("t1 · started · 3.0s") && text.contains("$ echo one") && text.contains("(no output yet)"),
        "{text}"
    );

    ui.state = DaemonState { approve: true, paused: true, epoch: 2 };
    ui.event(EventKind::State);
    let text = ui.text();
    assert!(text.contains(" PAUSED ") && text.contains(" APPROVE ") && text.contains("epoch 2"), "{text}");
    check(&ui, "panels");
}

#[test]
fn a_finished_request_moves_to_history_newest_first() {
    let mut ui = Ui::new(100, 30);
    for id in ["a", "b", "c"] {
        ui.job(id, &format!("echo {id}"), Status::Started);
    }
    assert_eq!(ui.selected(), "a");
    ui.job("b", "", Status::Done);
    ui.job("a", "", Status::Failed);
    assert_eq!(ui.model.length(QUEUE), 1);
    assert_eq!(ui.selected(), "c");
    ui.job("c", "", Status::Done);
    // With nothing left in the queue, the newest result is shown.
    assert_eq!(ui.selected(), "c");
    let ids: Vec<&str> = ui.model.list(HISTORY).iter().map(|at| ui.model.jobs[*at].id.as_str()).collect();
    assert_eq!(ids, ["c", "a", "b"]);
    // An event that knows less does not erase what is known.
    assert_eq!(ui.model.jobs[0].cmd, "echo a");
    assert!(ui.model.jobs[0].request.is_some());

    ui.state.epoch = 1;
    ui.event(EventKind::Clean);
    assert_eq!((ui.model.jobs.len(), ui.model.length(HISTORY)), (0, 0));
    assert!(ui.bottom().contains("queue cleaned; this is epoch 1"));
}

#[test]
fn the_main_view_shows_output_and_follows_it() {
    let mut ui = Ui::new(100, 20);
    ui.job("t1", "make", Status::Started);
    ui.output("t1", &(1..=100).map(|n| format!("line {n}\n")).collect::<String>());
    let text = ui.text();
    assert!(text.contains("line 100") && !text.contains("line 50\n"), "the end of the output is shown:\n{text}");
    ui.output("t1", &(1..=120).map(|n| format!("line {n}\n")).collect::<String>());
    assert!(ui.text().contains("line 120"), "new output is followed");

    // Scrolling up stops following, and says how to resume.
    ui.keys("l<c-u>");
    assert!(!ui.model.follow);
    ui.output("t1", &(1..=140).map(|n| format!("line {n}\n")).collect::<String>());
    let text = ui.text();
    assert!(!text.contains("line 140") && text.contains("f follows"), "{text}");
    ui.keys("f");
    assert!(ui.text().contains("line 140"));
    ui.keys("ggG");
    assert!(ui.model.follow, "G follows again");

    // A finished request without an output file shows its result.
    ui.job("t2", "true", Status::Started);
    ui.job("t2", "", Status::Done);
    ui.keys("<esc>g3");
    assert!(ui.text().contains("(no output)"));
    fs::write(
        ui.model.dir.join("jobs/t2.json"),
        r#"{"id":"t2","status":"done","exit":0,"output":"pmq: from the result file\n"}"#,
    )
    .unwrap();
    ui.job("t2", "", Status::Done);
    ui.later(1);
    assert!(ui.text().contains("(no output)"), "nothing changed, so nothing is read again");
    fs::write(
        ui.model.dir.join("jobs/t3.json"),
        r#"{"id":"t3","status":"rejected","exit":-1,"output":"pmq: rejected by the operator\n"}"#,
    )
    .unwrap();
    ui.job("t3", "x", Status::Rejected);
    ui.keys("gg");
    assert_eq!(ui.selected(), "t3");
    assert!(ui.text().contains("pmq: rejected by the operator"), "{}", ui.text());
    assert!(ui.text().contains("t3 · rejected · exit 2 · 1.2s"));
}

#[test]
fn output_is_made_safe_and_long_output_is_cut_at_the_front() {
    let mut ui = Ui::new(80, 24);
    ui.job("t1", "printf", Status::Started);
    ui.output("t1", "\u{1b}[31mred\u{1b}[0m\ttabbed\r\n\u{1b}]0;title\u{7}plain \u{8}\n 10%\r 80%\rdone\n");
    let text = ui.text();
    assert!(text.contains("red    tabbed") && text.contains("plain") && text.contains("│done"), "{text}");
    assert!(!text.contains('\u{1b}') && !text.contains("10%"));
    let big: String = (0..40_000).map(|n| format!("row {n:05}\n")).collect();
    ui.output("t1", &big);
    ui.keys("lgg");
    let text = ui.text();
    assert!(text.contains("[earlier output is in ") && !text.contains("row 00000"), "{text}");
    ui.keys("G");
    assert!(ui.text().contains("row 39999"));
}

#[test]
fn a_pending_request_shows_everything_it_would_do() {
    let mut ui = Ui::new(100, 40);
    let mut request = Request {
        id: "p1".into(),
        script: "#!/bin/bash\nset -e\nrm -rf build\nmake all\n".into(),
        ..Request::default()
    };
    request.shell = "bash".into();
    request.cwd = "sub".into();
    request.env.insert("PATH".into(), "/tmp/evil:/usr/bin".into());
    request.preset = vec!["ci".into()];
    request.args = vec!["--fast".into()];
    request.stdin = "yes\n".into();
    ui.request(request, Status::Pending);
    let text = ui.text();
    for expected in [
        "Waiting for your approval.",
        "space  run it",
        "dd     reject it",
        "shell    bash",
        "cwd      sub",
        "preset   ci",
        "env      PATH=/tmp/evil:/usr/bin",
        "args     [\"--fast\"]",
        "stdin    4 bytes",
        "The script:",
        "1 │ #!/bin/bash",
        "3 │ rm -rf build",
        "4 │ make all",
        "$ [script] set -e …",
    ] {
        assert!(text.contains(expected), "{expected:?} is missing:\n{text}");
    }
    assert!(ui.bottom().contains("space approve") && ui.bottom().contains("dd reject"), "{}", ui.bottom());
    ui.keys("<space>");
    assert_eq!(ui.actions(), [Action::Approve("p1".into())]);
    ui.job("q1", "echo", Status::Queued);
    ui.state.paused = true;
    ui.event(EventKind::State);
    ui.keys("j");
    assert!(ui.text().contains("Waiting in the queue, which is paused."), "{}", ui.text());
}

#[test]
fn the_status_and_the_events_have_a_main_view_too() {
    let mut ui = busy(100, 30);
    fs::write(
        ui.model.dir.join("status.json"),
        r#"{"state":"running","heartbeat":"2099-01-01T00:00:00Z","pid":4242,"version":"9.9.9","started":"2099-01-01T00:00:00Z","os":"linux","arch":"x86_64","shell":"sh","shell_version":"dash 0.5","cwd":"/work","default_timeout":"5m0s","max_output":65536,"max_output_limit":1048576,"bg_jobs":4,"epoch":0,"approve":false,"paused":false,"running":[],"pending":[],"queued":0,"presets":["ci","quiet-npm"]}"#,
    )
    .unwrap();
    ui.keys("g1");
    let text = ui.text();
    for expected in [
        "pmq-rs",
        "uptime 0s",
        "folder",
        "cwd        /work/project",
        "daemon     running, pid 4242, pmq-rs 9.9.9",
        "host       linux/x86_64",
        "shell      sh dash 0.5",
        "timeout    5m0s",
        "background 4 at once",
        "presets    ci, quiet-npm",
        "approval   off   (a switches it)",
        "requests   2 running, 0 pending, 2 queued, 12 finished",
        "Press ? for the keys",
    ] {
        assert!(text.contains(expected), "{expected:?} is missing:\n{text}");
    }
    ui.keys("g4");
    let text = ui.text();
    assert!(text.contains("event 20 of 20") && text.contains("20 of 20"), "{text}");
    ui.keys("gg");
    assert!(ui.text().contains("event 1 of 20"));
    check(&ui, "events");
}

// --- moving ---

#[test]
fn focus_moves_between_the_views() {
    let mut ui = busy(120, 40);
    assert_eq!((ui.model.panel, ui.model.in_main), (QUEUE, false));
    ui.keys("<tab>");
    assert_eq!(ui.model.panel, HISTORY);
    ui.keys("<tab><tab>");
    assert_eq!(ui.model.panel, STATUS, "tab wraps around");
    ui.keys("<s-tab>");
    assert_eq!(ui.model.panel, EVENTS);
    for (keys, panel) in [("g1", STATUS), ("g2", QUEUE), ("g3", HISTORY), ("g4", EVENTS)] {
        ui.keys(keys);
        assert_eq!((ui.model.panel, ui.model.in_main), (panel, false), "{keys}");
    }
    // Into the main view and back, the way vim moves between windows.
    for into in ["l", "<enter>", "<right>", "<c-w>l"] {
        ui.keys(into);
        assert!(ui.model.in_main, "{into}");
        ui.keys(if into == "l" { "h" } else { "<esc>" });
        assert!(!ui.model.in_main, "back from {into}");
    }
    ui.keys("<c-w>l<c-w>h");
    assert!(!ui.model.in_main);
    ui.keys("g2<c-w>j");
    assert_eq!(ui.model.panel, HISTORY);
    ui.keys("<c-w>j<c-w>j");
    assert_eq!(ui.model.panel, EVENTS, "ctrl+w j stops at the last panel");
    ui.keys("<c-w>k<c-w>k<c-w>k<c-w>k");
    assert_eq!(ui.model.panel, STATUS);
    // ctrl+w w visits every view, the main one included.
    let mut seen = Vec::new();
    for _ in 0..5 {
        ui.keys("<c-w>w");
        seen.push((ui.model.panel, ui.model.in_main));
    }
    assert_eq!(seen, [(QUEUE, false), (HISTORY, false), (EVENTS, false), (EVENTS, true), (STATUS, false)]);
    // From the main view, tab goes on to the next panel.
    ui.keys("g2l<tab>");
    assert_eq!((ui.model.panel, ui.model.in_main), (HISTORY, false));
    // A number is a count, never a panel.
    ui.keys("g3gg3");
    assert_eq!(ui.model.panel, HISTORY);
    assert_eq!(ui.model.count, 3);
}

#[test]
fn motions_take_counts_like_vim() {
    let mut ui = busy(120, 40);
    ui.keys("g3");
    assert_eq!(ui.selected(), "old12");
    ui.keys("j");
    assert_eq!(ui.selected(), "old11");
    ui.keys("3j");
    assert_eq!(ui.selected(), "old8");
    ui.keys("2k");
    assert_eq!(ui.selected(), "old10");
    ui.keys("<down><down><up>");
    assert_eq!(ui.selected(), "old9");
    ui.keys("G");
    assert_eq!(ui.selected(), "old1");
    ui.keys("gg");
    assert_eq!(ui.selected(), "old12");
    ui.keys("5G");
    assert_eq!(ui.selected(), "old8", "5G is the fifth row");
    ui.keys("2gg");
    assert_eq!(ui.selected(), "old11");
    ui.keys("10j");
    assert_eq!(ui.selected(), "old1");
    ui.keys("99j99k");
    assert_eq!(ui.selected(), "old12", "a count past the end stops at the end");
    ui.keys(":7<enter>");
    assert_eq!(ui.selected(), "old6");
    ui.keys("<end><home>");
    assert_eq!(ui.selected(), "old12");
    // A count is forgotten once it was used, and when a key is not one.
    ui.keys("3jj");
    assert_eq!(ui.selected(), "old8");
    ui.keys("gg5~j");
    assert_eq!(ui.selected(), "old11");
    ui.keys("gg10");
    assert!(ui.bottom().trim_end().ends_with("10"), "the count is shown while it is typed: {:?}", ui.bottom());
    ui.keys("j");
    assert_eq!(ui.selected(), "old2");
}

#[test]
fn a_list_scrolls_to_keep_the_selected_row_in_sight() {
    let mut ui = busy(100, 24);
    ui.keys("g3");
    let rows = ui.model.rows[HISTORY];
    assert!(rows < 12, "the test needs a list longer than its panel");
    ui.keys("G");
    assert_eq!(ui.model.top[HISTORY], 12 - rows);
    check(&ui, "scrolled");
    ui.keys("H");
    assert_eq!(ui.model.cursor(HISTORY), Some(12 - rows));
    ui.keys("L");
    assert_eq!(ui.model.cursor(HISTORY), Some(11));
    ui.keys("M");
    assert_eq!(ui.model.cursor(HISTORY), Some(12 - rows + (rows - 1) / 2));
    ui.keys("gg<c-d>");
    assert_eq!(ui.model.cursor(HISTORY), Some((rows / 2).max(1)));
    ui.keys("<c-u><c-f>");
    assert_eq!(ui.model.cursor(HISTORY), Some(rows));
    ui.keys("<c-b>");
    assert_eq!(ui.model.cursor(HISTORY), Some(0));
    ui.keys("<pgdown><pgup>2<c-d>");
    assert_eq!(ui.model.cursor(HISTORY), Some(2 * (rows / 2).max(1)));
    // New results arrive at the top without moving what is selected.
    let selected = ui.selected();
    ui.job("build", "", Status::Done);
    assert_eq!(ui.selected(), selected);
    ui.keys("gg");
    assert_eq!(ui.selected(), "build");
    ui.job("serve", "", Status::Done);
    assert_eq!(ui.selected(), "build", "an id that was chosen stays chosen");
}

#[test]
fn the_main_view_moves_like_a_vim_buffer() {
    let mut ui = Ui::new(100, 24);
    ui.job("t1", "make", Status::Started);
    ui.job("t1", "", Status::Done);
    ui.output("t1", &(1..=200).map(|n| format!("line {n}\n")).collect::<String>());
    ui.keys("l");
    let height = ui.model.pager.height();
    assert_eq!(height, 20);
    assert_eq!(ui.model.pager.cursor(), 199, "the cursor starts where the output ends");
    assert!(ui.text().contains("line 200 of 200"));
    ui.keys("gg");
    assert_eq!((ui.model.pager.cursor(), ui.model.pager.top()), (0, 0));
    ui.keys("5j2k");
    assert_eq!(ui.model.pager.cursor(), 3);
    ui.keys("50G");
    assert_eq!(ui.model.pager.cursor(), 49);
    ui.keys("zt");
    assert_eq!(ui.model.pager.top(), 49);
    ui.keys("zz");
    assert_eq!(ui.model.pager.top(), 39);
    ui.keys("zb");
    assert_eq!(ui.model.pager.top(), 30);
    ui.keys("H");
    assert_eq!(ui.model.pager.cursor(), 30);
    ui.keys("L");
    assert_eq!(ui.model.pager.cursor(), 49);
    ui.keys("M");
    assert_eq!(ui.model.pager.cursor(), 39);
    ui.keys("<c-e>");
    assert_eq!((ui.model.pager.top(), ui.model.pager.cursor()), (31, 39));
    ui.keys("3<c-y>");
    assert_eq!(ui.model.pager.top(), 28);
    ui.keys("<c-d>");
    assert_eq!((ui.model.pager.top(), ui.model.pager.cursor()), (38, 49));
    ui.keys("<c-u><c-f>");
    assert_eq!(ui.model.pager.top(), 48);
    ui.keys("<c-b>:120<enter>");
    assert_eq!(ui.model.pager.cursor(), 119);
    ui.keys("G");
    assert_eq!(ui.model.pager.cursor(), 199);
    assert!(ui.text().contains("100%"));
    // The cursor line is marked while the main view has the focus.
    let buffer = ui.buffer();
    let row = (0..24).find(|y| screen_text(&buffer)[*y as usize].contains("line 200 ")).unwrap();
    let main_x = ui.model.main_at.x + 1;
    assert!(buffer[(main_x, row)].modifier.contains(Modifier::REVERSED));
    ui.keys("h");
    assert!(!ui.buffer()[(main_x, row)].modifier.contains(Modifier::REVERSED));
    check(&ui, "main view");
}

#[test]
fn long_lines_wrap_or_scroll_sideways() {
    let mut ui = Ui::new(80, 24);
    ui.job("t1", "make", Status::Done);
    ui.output("t1", &format!("start {} end\nshort\n", "wide ".repeat(40)));
    ui.keys("l");
    assert!(ui.text().contains(" end"), "a long line is wrapped");
    ui.keys("zl");
    assert!(ui.bottom().contains(":set nowrap"), "{}", ui.bottom());
    ui.keys(":set nowrap<enter>gg");
    let text = ui.text();
    assert!(text.contains("start wide") && !text.contains(" end") && text.contains("nowrap"), "{text}");
    ui.keys("20zl");
    let text = ui.text();
    assert!(text.contains(" end") && !text.contains("start"), "{text}");
    ui.keys("99zh");
    assert!(ui.text().contains("start wide"));
    ui.keys(":set wrap<enter>");
    assert!(ui.text().contains(" end"));
    ui.keys(":set<enter>");
    assert!(ui.bottom().contains(":set needs wrap or nowrap"));
    check(&ui, "nowrap");
}

#[test]
fn braces_jump_to_the_requests_that_need_a_look() {
    let mut ui = busy(120, 40);
    ui.keys("g3");
    assert_eq!(ui.selected(), "old12");
    ui.keys("}");
    assert_eq!(ui.selected(), "old11", "cancelled");
    ui.keys("}");
    assert_eq!(ui.selected(), "old9", "timeout");
    ui.keys("2}");
    assert_eq!(ui.selected(), "old5");
    ui.keys("{");
    assert_eq!(ui.selected(), "old6");
    ui.keys("9}");
    assert_eq!(ui.selected(), "old3", "it stops at the last one");
    ui.keys("}");
    assert!(ui.bottom().contains("no later request that needs a look"), "{}", ui.bottom());
    ui.keys("gg{");
    assert!(ui.bottom().contains("no earlier request"));
}

// --- acting ---

#[test]
fn dd_cancels_or_rejects_after_asking() {
    let mut ui = busy(120, 40);
    assert_eq!(ui.selected(), "build");
    ui.keys("d");
    assert!(ui.bottom().contains('d') && ui.model.popup.is_none(), "one d waits for the second");
    ui.keys("d");
    let text = ui.text();
    assert!(
        text.contains("Cancel")
            && text.contains("build  $ cargo build --release")
            && text.contains("Its whole process tree is killed.")
            && text.contains("enter yes · esc no"),
        "{text}"
    );
    check(&ui, "question");
    ui.keys("<esc>");
    assert!(ui.model.popup.is_none() && ui.actions().is_empty(), "esc answers no");
    ui.keys("ddn");
    assert!(ui.actions().is_empty());
    ui.keys("dd<enter>");
    assert_eq!(ui.actions(), [Action::Cancel("build".into())]);
    assert!(ui.bottom().contains("cancelling"));
    // x is the same key; y answers yes.
    ui.keys("jxy");
    assert_eq!(ui.actions(), [Action::Cancel("serve".into())]);

    // A count takes that many rows, and a pending one is rejected instead.
    ui.job("ask", "rm -rf /", Status::Pending);
    ui.keys("gg9dd");
    let text = ui.text();
    assert!(text.contains("Cancel and reject") && text.contains("4 to cancel, 1 to reject."), "{text}");
    ui.keys("<enter>");
    assert_eq!(
        ui.actions(),
        [
            Action::Cancel("build".into()),
            Action::Cancel("serve".into()),
            Action::Cancel("tests".into()),
            Action::Cancel("lint".into()),
            Action::Reject("ask".into())
        ]
    );
    ui.keys("Gdd");
    assert!(ui.text().contains("Reject") && ui.text().contains("It will not run."));
    ui.keys("<esc>");
    // What has ended cannot be cancelled, and says so.
    ui.keys("g3dd");
    assert!(ui.model.popup.is_none() && ui.bottom().contains("it has already ended"), "{}", ui.bottom());
    assert!(ui.effects().is_empty());
}

#[test]
fn visual_mode_acts_on_several_rows() {
    let mut ui = busy(120, 40);
    ui.keys("Vjj");
    assert_eq!(ui.model.selected_rows(), Some((0, 2)));
    assert!(
        ui.bottom().contains("-- VISUAL --") && ui.bottom().contains("d cancel") && ui.bottom().contains("y copy"),
        "{}",
        ui.bottom()
    );
    // Every selected row is marked.
    let buffer = ui.buffer();
    let area = ui.model.rects[QUEUE];
    for row in 0..4 {
        assert_eq!(buffer[(area.x + 3, area.y + 1 + row)].modifier.contains(Modifier::REVERSED), row < 3, "row {row}");
    }
    ui.keys("d");
    assert!(
        ui.text().contains("cancelling") || ui.text().contains("Their whole process trees are killed."),
        "{}",
        ui.text()
    );
    ui.keys("<enter>");
    assert_eq!(
        ui.actions(),
        [Action::Cancel("build".into()), Action::Cancel("serve".into()), Action::Cancel("tests".into())]
    );
    assert!(ui.model.visual.is_none(), "acting ends the selection");

    // Selecting upwards works the same; y copies the commands.
    ui.keys("GVky");
    assert_eq!(ui.effects(), [Effect::Copy("cargo test\ncargo clippy".into())]);
    assert!(ui.bottom().contains("copied the commands"));
    // r runs them all again, each under a new id.
    ui.keys("ggVjr");
    let again = ui.submitted();
    assert_eq!(
        again.iter().map(|request| request.cmd.as_str()).collect::<Vec<_>>(),
        ["cargo build --release", "npm run dev"]
    );
    assert!(again[1].bg && again[0].id != again[1].id && again[0].id.starts_with("t-"));
    // space approves every pending one in the selection.
    ui.job("p1", "one", Status::Pending);
    ui.job("p2", "two", Status::Pending);
    ui.keys("ggVG<space>");
    assert_eq!(ui.actions(), [Action::Approve("p1".into()), Action::Approve("p2".into())]);
    // esc and V leave; changing the panel does too.
    ui.keys("V<esc>");
    assert!(ui.model.visual.is_none());
    ui.keys("VV");
    assert!(ui.model.visual.is_none());
    ui.keys("V<tab>");
    assert!(ui.model.visual.is_none());

    // In the main view it selects lines of output.
    ui.keys("g3ggl");
    ui.keys("ggjVjj");
    assert!(ui.model.pager.selecting() && ui.bottom().contains("-- VISUAL --"));
    ui.keys("y");
    assert_eq!(ui.effects(), [Effect::Copy("old12 output line 2\nold12 output line 3\nold12 output line 4".into())]);
    assert!(!ui.model.pager.selecting());
    ui.keys("V<esc>");
    assert!(ui.model.in_main && !ui.model.pager.selecting(), "the first esc only ends the selection");
    ui.keys("<esc>");
    assert!(!ui.model.in_main);
}

#[test]
fn yanking_copies_what_was_asked_for() {
    let mut ui = busy(120, 40);
    ui.keys("y");
    let hints = ui.bottom();
    for hint in ["y c copy the command", "i copy the id", "o copy the output", "p copy the path"] {
        assert!(hints.contains(hint), "{hint:?} is not among the hints: {hints:?}");
    }
    ui.keys("y");
    assert_eq!(ui.effects(), [Effect::Copy("cargo build --release".into())]);
    assert_eq!(ui.model.yanked, "cargo build --release");
    ui.keys("yi");
    assert_eq!(ui.effects(), [Effect::Copy("build".into())]);
    ui.keys("yc");
    assert_eq!(ui.effects(), [Effect::Copy("cargo build --release".into())]);
    ui.keys("yo");
    assert_eq!(
        ui.effects(),
        [Effect::Copy("   Compiling pmq-rs\n   Compiling ratatui\nwarning: unused variable".into())]
    );
    ui.keys("yp");
    let path = ui.model.dir.join("jobs/build.log").display().to_string();
    assert_eq!(ui.effects(), [Effect::Copy(path)]);
    ui.keys("2yi");
    assert_eq!(ui.effects(), [Effect::Copy("build\nserve".into())]);
    // In the main view yy is a line of output; the others still mean the request.
    ui.keys("lggyy");
    assert_eq!(ui.effects(), [Effect::Copy("   Compiling pmq-rs".into())]);
    ui.keys("2yy");
    assert_eq!(ui.effects(), [Effect::Copy("   Compiling pmq-rs\n   Compiling ratatui".into())]);
    ui.keys("yi");
    assert_eq!(ui.effects(), [Effect::Copy("build".into())]);
    // In Events it is the event.
    ui.keys("g4yy");
    assert!(matches!(&ui.effects()[..], [Effect::Copy(text)] if text.contains("id=old20")));
    ui.keys("g1yy");
    assert!(ui.effects().is_empty(), "there is nothing to copy in the Status panel");
}

#[test]
fn requests_run_again_and_the_command_line_runs_new_ones() {
    let mut ui = busy(120, 40);
    ui.keys("r");
    let again = ui.submitted();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].cmd, "cargo build --release");
    assert!(ui.bottom().contains(&format!("queued as {}", again[0].id)), "{}", ui.bottom());
    // A script runs again with everything it had.
    let mut script =
        Request { id: "s1".into(), script: "echo hi\n".into(), args: vec!["a".into()], ..Request::default() };
    script.env.insert("K".into(), "v".into());
    ui.request(script, Status::Done);
    ui.keys("g3ggr");
    let again = ui.submitted();
    assert_eq!((again[0].script.as_str(), again[0].args.len(), again[0].env.len()), ("echo hi\n", 1, 1));
    assert_ne!(again[0].id, "s1");
    ui.keys("R");
    assert!(ui.bottom().contains("a script cannot be edited here"));

    // R puts the command in the command line to be changed first.
    ui.keys("jR");
    assert_eq!(ui.model.mode, Mode::Command);
    assert_eq!(ui.bottom().trim_end(), ":run make step-12");
    ui.keys("<bs>3 -j4<enter>");
    assert_eq!(ui.submitted()[0].cmd, "make step-13 -j4");
    ui.keys("g2jR");
    assert!(ui.bottom().starts_with(":bg npm run dev"), "a background command stays one");
    ui.keys("<esc>");

    ui.keys(":run echo 'a  b' | wc<enter>");
    let new = ui.submitted();
    assert_eq!((new[0].cmd.as_str(), new[0].bg), ("echo 'a  b' | wc", false));
    ui.keys(":bg npm start<enter>");
    assert!(ui.submitted()[0].bg);
    ui.keys(":!ls -la<enter>");
    assert_eq!(ui.submitted()[0].cmd, "ls -la");
    ui.keys("!");
    assert_eq!(ui.bottom().trim_end(), ":run");
    ui.keys("date<enter>");
    assert_eq!(ui.submitted()[0].cmd, "date");
    ui.keys(":run<enter>");
    assert!(ui.bottom().contains(":run needs a command") && ui.effects().is_empty());

    // A request recorded by an earlier daemon may have lost its command.
    ui.event(EventKind::Job(JobInfo::new("ghost", Kind::Command, Status::Done)));
    ui.keys("g3gg");
    assert_eq!(ui.selected(), "ghost");
    assert!(!ui.bottom().contains("run again"));
}

#[test]
fn the_command_line_steers_the_daemon() {
    let mut ui = busy(120, 40);
    for (line, expected) in [
        (":cancel build", Action::Cancel("build".into())),
        (":approve t9", Action::Approve("t9".into())),
        (":reject t9", Action::Reject("t9".into())),
        (":approve on", Action::ApproveMode(true)),
        (":approve off", Action::ApproveMode(false)),
        (":pause", Action::Pause(true)),
        (":resume", Action::Pause(false)),
        (":clean!", Action::Clean { force: true, purge: false }),
    ] {
        ui.keys(line).keys("<enter>");
        assert_eq!(ui.actions(), [expected], "{line}");
    }
    ui.keys(":clean<enter>");
    assert!(ui.actions().is_empty());
    assert!(ui.bottom().contains("not cleaned: 4 unfinished requests; :clean! cancels them first"), "{}", ui.bottom());
    for (line, said) in [
        (":cancel", ":cancel needs an id"),
        (":approve", ":approve needs an id, or on or off"),
        (":nonsense x", "not a command: nonsense"),
        (":help", ":run CMD  :bg CMD"),
    ] {
        ui.keys(line).keys("<enter>");
        assert!(ui.bottom().contains(said), "{line}: {}", ui.bottom());
        assert!(ui.effects().is_empty());
    }
    ui.keys(":<enter>:   <enter>");
    assert!(ui.effects().is_empty() && ui.model.mode == Mode::Keys);

    // The keys for the same things.
    ui.keys("a");
    assert_eq!(ui.actions(), [Action::ApproveMode(true)]);
    ui.state.approve = true;
    ui.event(EventKind::State);
    ui.keys("ap");
    assert_eq!(ui.actions(), [Action::ApproveMode(false), Action::Pause(true)]);
    ui.keys("C");
    let text = ui.text();
    assert!(text.contains("Clean") && text.contains("4 unfinished requests are cancelled first."), "{text}");
    ui.keys("<enter>");
    assert_eq!(ui.actions(), [Action::Clean { force: true, purge: false }]);
    let mut idle = Ui::new(100, 30);
    idle.keys("C<enter>");
    assert_eq!(idle.actions(), [Action::Clean { force: false, purge: false }]);
}

#[test]
fn typing_has_editing_history_and_completion() {
    let mut ui = busy(120, 40);
    ui.keys(":run one two  three<c-w>");
    assert_eq!(ui.model.input.text, "run one two  ");
    ui.keys("<c-w>");
    assert_eq!(ui.model.input.text, "run one ");
    ui.keys("<left><left>X<home>Y<end>Z<left><del>");
    assert_eq!(ui.model.input.text, "Yrun onXe ");
    ui.keys("<c-a><right><bs>");
    assert_eq!(ui.model.input.text, "run onXe ");
    ui.keys("<c-e><c-u>");
    assert_eq!(ui.model.input.text, "");
    ui.keys("<bs>");
    assert_eq!(ui.model.mode, Mode::Keys, "deleting past the start leaves");
    // The cursor is drawn, and a line longer than the window keeps it in sight.
    ui.resize(40, 12);
    ui.keys(":run ");
    ui.keys(&"word ".repeat(20));
    let bottom = ui.bottom();
    assert_eq!(cells(&bottom), 40);
    assert!(bottom.starts_with(':') && bottom.trim_end().ends_with("word"), "{bottom:?}");
    let buffer = ui.buffer();
    assert!((0..40).any(|x| buffer[(x, 11)].modifier.contains(Modifier::REVERSED)), "the cursor is shown");
    ui.keys("<esc>");
    ui.resize(120, 40);

    // History: what was run comes back with up and down.
    ui.keys(":run first<enter>:run second<enter>:dra");
    ui.keys("<up>");
    assert_eq!(ui.model.input.text, "run second");
    ui.keys("<up><up><up>");
    assert_eq!(ui.model.input.text, "run first");
    ui.keys("<down>");
    assert_eq!(ui.model.input.text, "run second");
    ui.keys("<down>");
    assert_eq!(ui.model.input.text, "dra", "what was being typed is kept");
    ui.keys("<down><esc>");
    ui.effects();
    ui.keys(":<up><enter>");
    assert_eq!(ui.submitted()[0].cmd, "second");

    // Completion: command names, then ids that fit the command.
    ui.keys(":cl<tab>");
    assert_eq!(ui.model.input.text, "clean");
    ui.keys("<tab>");
    assert_eq!(ui.model.input.text, "clean!");
    ui.keys("<tab>");
    assert_eq!(ui.model.input.text, "clean", "it goes around");
    ui.keys("<esc>:cancel <tab>");
    assert_eq!(ui.model.input.text, "cancel lint", "the newest unfinished request first");
    ui.keys("<tab><tab>");
    assert_eq!(ui.model.input.text, "cancel serve");
    ui.keys("<esc>:cancel b<tab><enter>");
    assert_eq!(ui.actions(), [Action::Cancel("build".into())]);
    ui.keys(":set no<tab>");
    assert_eq!(ui.model.input.text, "set nowrap");
    ui.keys("<esc>:approve o<tab>");
    assert_eq!(ui.model.input.text, "approve on");
    ui.keys("<esc>:zzz<tab>");
    assert_eq!(ui.model.input.text, "zzz", "nothing fits, nothing changes");
    ui.keys("<esc>");

    // Pasted text is typed text, and never keys.
    ui.model.update(Msg::Paste("ddZQ".into()));
    assert!(ui.effects().is_empty() && ui.model.popup.is_none(), "a paste outside the command line does nothing");
    ui.keys(":run ");
    ui.model.update(Msg::Paste("echo one\necho two".into()));
    assert_eq!(ui.model.input.text, "run echo one echo two");
}

#[test]
fn a_filter_narrows_the_lists() {
    let mut ui = busy(120, 40);
    ui.keys("/step-1");
    assert_eq!(ui.model.length(HISTORY), 4, "it narrows while it is typed");
    assert!(ui.bottom().starts_with("/step-1"));
    ui.keys("<enter>");
    assert_eq!(ui.model.mode, Mode::Keys);
    assert_eq!((ui.model.length(QUEUE), ui.model.length(HISTORY)), (0, 4));
    let text = ui.text();
    assert!(text.contains("nothing matches the filter") && text.contains("/step-1  1 of 4"), "{text}");
    assert!(text.contains("Nothing matches the filter."));
    // Status words and ids match too, in any case.
    ui.keys("/<c-u>TIMEOUT<enter>");
    assert_eq!(ui.model.length(HISTORY), 2);
    ui.keys("/<c-u>old1 <enter>");
    assert_eq!(ui.model.length(EVENTS), 1, "events are narrowed too");
    // esc while typing puts the old filter back; esc afterwards clears it.
    ui.keys("/<c-u>zzz");
    assert_eq!(ui.model.length(EVENTS), 0);
    ui.keys("<esc>");
    assert_eq!(ui.model.filter, "old1 ");
    ui.keys("<esc>");
    assert_eq!((ui.model.filter.as_str(), ui.model.length(HISTORY)), ("", 12));
    // What comes in later is filtered as well.
    ui.keys("/deploy<enter>");
    ui.job("d1", "./deploy.sh", Status::Started);
    ui.job("x1", "other", Status::Started);
    assert_eq!(ui.model.length(QUEUE), 1);
    check(&ui, "filter");
}

#[test]
fn search_marks_matches_in_the_main_view() {
    let mut ui = Ui::new(100, 24);
    ui.job("t1", "make", Status::Done);
    ui.output(
        "t1",
        &(1..=100)
            .map(|n| if n % 10 == 0 { format!("Error in step {n}\n") } else { format!("fine {n}\n") })
            .collect::<String>(),
    );
    ui.keys("lgg/error");
    assert!(ui.text().contains("/error (10)"), "matches are counted while typing:\n{}", ui.text());
    ui.keys("<enter>");
    assert_eq!(ui.model.pager.cursor(), 9);
    assert!(ui.bottom().contains("10 matches"));
    ui.keys("n");
    assert_eq!(ui.model.pager.cursor(), 19);
    ui.keys("3n");
    assert_eq!(ui.model.pager.cursor(), 49);
    ui.keys("N");
    assert_eq!(ui.model.pager.cursor(), 39);
    ui.keys("ggN");
    assert_eq!(ui.model.pager.cursor(), 99, "it wraps around");
    // The match is drawn differently from the text around it.
    let buffer = ui.buffer();
    let screen = screen_text(&buffer);
    let row = screen.iter().position(|line| line.contains("Error in step 100")).unwrap() as u16;
    let x = ui.model.main_at.x + 1;
    assert_ne!(buffer[(x, row)].style(), buffer[(x + 6, row)].style());
    // Capitals make it exact, as with vim's smartcase.
    ui.keys("/ERROR<enter>");
    assert!(ui.bottom().contains("not found: ERROR"));
    ui.keys("/Error in step 5<enter>");
    assert_eq!(ui.model.pager.cursor(), 49);
    ui.keys("/zzz<esc>");
    assert_eq!(ui.model.search, "Error in step 5", "esc keeps the earlier search");
    ui.keys(":noh<enter>");
    assert_eq!(ui.model.search, "");
    ui.keys("n");
    assert!(ui.bottom().contains("search"), "{}", ui.bottom());
    // From the Status panel, / searches its text.
    ui.keys("<esc>g1/epoch<enter>");
    assert_eq!(ui.model.search, "epoch");
    assert!(ui.text().contains("/epoch (1)"));
    // esc in a panel clears the search before the zoom.
    ui.keys("+<esc>");
    assert_eq!((ui.model.search.as_str(), ui.model.zoom), ("", Zoom::Half));
    ui.keys("<esc>");
    assert_eq!(ui.model.zoom, Zoom::Normal);
}

#[test]
fn the_key_menu_lists_the_keys_that_apply() {
    let mut ui = busy(120, 40);
    ui.keys("?");
    let text = ui.text();
    for expected in ["Keys", "dd", "cancel", "run again", "g1-g4", "^W w", "3j 4G", "1 of "] {
        assert!(text.contains(expected), "{expected:?} is missing:\n{text}");
    }
    assert!(ui.bottom().contains("enter run") && ui.bottom().contains("/ filter") && ui.bottom().contains("esc close"));
    check(&ui, "menu");
    ui.keys("G");
    assert!(ui.text().contains("ZQ        quit without asking"), "the end of the list:\n{}", ui.text());
    ui.keys("g");
    // Only what applies here is listed.
    assert!(!text.contains("zt zz zb") && !text.contains("approve  "), "{text}");
    ui.keys("<esc>l?");
    assert!(ui.text().contains("zt zz zb"));
    ui.keys("q");
    assert!(ui.model.popup.is_none());

    // It can be narrowed and a row can be run.
    ui.keys("<esc>?/pause");
    assert!(ui.text().contains("1 of 1") && ui.text().contains("/pause"), "{}", ui.text());
    ui.keys("<enter><enter>");
    assert_eq!(ui.actions(), [Action::Pause(true)]);
    assert!(ui.model.popup.is_none());
    ui.keys("?/zzzz<enter>");
    assert!(ui.text().contains("no key matches"));
    ui.keys("<enter>");
    assert!(ui.model.popup.is_none() && ui.effects().is_empty());
    // Moving in it; it scrolls in a short window.
    ui.resize(60, 12);
    ui.keys("?G");
    let rows = keys::menu_rows(&ui.model).len();
    assert_eq!(ui.model.popup.as_ref().unwrap().cur, rows - 1);
    assert!(
        ui.text().contains(&format!("{rows} of {rows}")) && ui.text().contains("quit without asking"),
        "{}",
        ui.text()
    );
    check(&ui, "menu in a short window");
    ui.keys("gjjk<c-d><c-u>");
    assert_eq!(ui.model.popup.as_ref().unwrap().cur, 1);
    ui.model.update(Msg::Wheel { x: 5, y: 5, down: true });
    assert_eq!(ui.model.popup.as_ref().unwrap().cur, 2);
    ui.keys("?");
    assert!(ui.model.popup.is_none());
}

#[test]
fn hints_follow_a_prefix() {
    let mut ui = busy(120, 40);
    ui.keys("g");
    let hints = ui.bottom();
    assert!(hints.contains("1 2 3 4 go to a panel by its number") && hints.contains("g the first row"), "{hints:?}");
    assert!(hints.trim_end().ends_with('g'), "the prefix is shown at the right: {hints:?}");
    ui.keys("<esc>");
    assert!(ui.model.pending.is_empty(), "esc drops a prefix");
    assert!(ui.bottom().contains("? keys"));
    ui.keys("<c-w>");
    let hints = ui.bottom();
    assert!(
        hints.contains("w next view")
            && hints.contains("j k the panel below, or above")
            && hints.contains("l h the panels, or the main view")
            && hints.trim_end().ends_with("^W"),
        "{hints:?}"
    );
    ui.keys("zz");
    assert!(ui.model.pending.is_empty());
    ui.keys("lz");
    assert!(ui.bottom().contains("t z b scroll the cursor's line"), "{}", ui.bottom());
    ui.keys("q");
    assert!(
        ui.effects().is_empty() && ui.model.pending.is_empty(),
        "a key that cannot follow ends the sequence and does nothing"
    );
    ui.keys("3d");
    assert!(ui.bottom().trim_end().ends_with("3d"), "{:?}", ui.bottom());
}

#[test]
fn quitting_asks_only_when_something_runs() {
    let mut ui = Ui::new(100, 30);
    for keys in ["q", "ZZ", ":q<enter>", "<c-c>", "ZQ", ":q!<enter>"] {
        ui.keys(keys);
        assert_eq!(ui.effects(), [Effect::Quit], "{keys}");
    }
    let mut ui = busy(100, 30);
    for keys in ["q", "ZZ", ":q<enter>", "<c-c>"] {
        ui.keys(keys);
        let text = ui.text();
        assert!(text.contains("Quit") && text.contains("2 commands are still running."), "{keys}:\n{text}");
        assert!(ui.effects().is_empty(), "{keys}");
        ui.keys("<esc>");
    }
    ui.keys("q<enter>");
    assert_eq!(ui.effects(), [Effect::Quit]);
    for keys in ["ZQ", ":q!<enter>"] {
        ui.keys(keys);
        assert_eq!(ui.effects(), [Effect::Quit], "{keys} does not ask");
    }
}

// --- layout ---

#[test]
fn zoom_and_the_mouse() {
    let mut ui = busy(120, 40);
    let normal = ui.model.rects[QUEUE];
    assert_eq!((normal.w, ui.model.main_at.x, ui.model.main_at.w), (40, 40, 80));
    ui.keys("+");
    assert_eq!((ui.model.zoom, ui.model.rects[QUEUE].w), (Zoom::Half, 60));
    ui.keys("+");
    assert_eq!((ui.model.zoom, ui.model.rects[QUEUE].w, ui.model.rects[QUEUE].h), (Zoom::Full, 120, 39));
    assert_eq!(ui.model.main_at.h, 0);
    check(&ui, "full zoom");
    ui.keys("l");
    assert_eq!((ui.model.main_at.w, ui.model.main_at.h), (120, 39));
    assert!(ui.text().contains("(full)"));
    check(&ui, "full zoom, main view");
    ui.keys("_");
    assert_eq!(ui.model.zoom, Zoom::Half);
    assert_eq!(ui.model.main_at.w, 96, "the focused main view gets the larger half");
    ui.keys("__");
    assert_eq!(ui.model.zoom, Zoom::Normal);
    ui.keys("<c-w>o");
    assert_eq!(ui.model.zoom, Zoom::Full);
    ui.keys("<c-w>=");
    assert_eq!(ui.model.zoom, Zoom::Normal);
    ui.keys("<esc>");

    // A click focuses a view and selects the row under it.
    let history = ui.model.rects[HISTORY];
    ui.model.update(Msg::Click { x: history.x + 5, y: history.y + 3 });
    assert_eq!((ui.model.panel, ui.model.cursor(HISTORY)), (HISTORY, Some(2)));
    // The focused list has grown, so its place is read again.
    let history = ui.model.rects[HISTORY];
    ui.keys("g2");
    ui.model.update(Msg::Click { x: history.x + 5, y: ui.model.rects[HISTORY].y });
    assert_eq!((ui.model.panel, ui.model.cursor(HISTORY)), (HISTORY, Some(2)), "a click on the border only focuses");
    ui.model.update(Msg::Wheel { x: history.x + 5, y: history.y + 1, down: true });
    assert_eq!(ui.model.cursor(HISTORY), Some(3));
    ui.model.update(Msg::Wheel { x: history.x + 5, y: history.y + 1, down: false });
    assert_eq!(ui.model.cursor(HISTORY), Some(2));
    let main = ui.model.main_at;
    ui.model.update(Msg::Click { x: main.x + 10, y: main.y + 2 });
    assert!(ui.model.in_main);
    assert_eq!(ui.model.pager.cursor(), ui.model.pager.shown()[0].line, "the clicked line gets the cursor");
    let top = ui.model.pager.top();
    ui.model.update(Msg::Wheel { x: main.x + 10, y: main.y + 5, down: false });
    assert_eq!(ui.model.pager.top(), top - 3);
    ui.model.update(Msg::Click { x: 0, y: 39 });
    assert!(ui.model.in_main, "a click on the bottom line does nothing");
    // While a question is open, the mouse does not reach what is under it.
    ui.keys("<esc>g2dd");
    ui.model.update(Msg::Click { x: history.x + 5, y: history.y + 3 });
    assert_eq!(ui.model.panel, QUEUE);
}

#[test]
fn narrow_windows_stack_the_views_and_small_ones_show_one() {
    // Wide: side by side.
    let ui = busy(80, 24);
    assert_eq!((ui.model.rects[QUEUE].w, ui.model.main_at.x), (28, 28));
    // Narrow but tall: one above the other.
    let mut ui = busy(60, 30);
    assert_eq!((ui.model.rects[STATUS].w, ui.model.main_at.x, ui.model.main_at.y, ui.model.main_at.h), (60, 0, 14, 15));
    check(&ui, "stacked");
    ui.keys("l+");
    assert_eq!((ui.model.main_at.y, ui.model.main_at.h), (9, 20));
    check(&ui, "stacked, half zoom");
    // Narrow and short: one view at a time.
    let mut ui = busy(60, 20);
    assert_eq!(ui.model.main_at.h, 0);
    assert_eq!(ui.model.rects[QUEUE].w, 60);
    ui.keys("l");
    assert_eq!((ui.model.main_at.h, ui.model.rects[QUEUE].h), (19, 0));
    check(&ui, "single view");
    ui.keys("<esc>g1");
    assert_eq!(ui.model.main_at.h, 19, "the Status panel is its main view");
    check(&ui, "single view, status");
    // Too small for anything.
    let mut ui = busy(29, 10);
    assert_eq!(ui.screen()[0], "pmq-rs: the window is too sma");
    ui.resize(31, 9);
    assert_eq!(ui.screen()[0], "pmq-rs: the window is too small");
    assert!(ui.screen()[1..].iter().all(|line| line.trim().is_empty()));
    ui.resize(30, 10);
    assert!(ui.text().contains("[2] Queue"));
    check(&ui, "smallest");
    // Keys still work while nothing can be drawn.
    ui.resize(10, 3);
    ui.keys("g3j");
    ui.resize(100, 30);
    assert_eq!((ui.model.panel, ui.model.cursor(HISTORY)), (HISTORY, Some(1)));
}

#[test]
fn the_bottom_line_drops_what_does_not_fit_but_keeps_the_last_keys() {
    let mut ui = busy(200, 30);
    let wide = ui.bottom();
    for part in ["dd cancel", "r run again", "y copy", "l enter view", "tab panel", "/ filter", "? keys", "q ZZ quit"] {
        assert!(wide.contains(part), "{part:?} is missing: {wide:?}");
    }
    ui.keys("l");
    assert!(ui.bottom().contains("h esc back") && !ui.bottom().contains("enter view"), "{}", ui.bottom());
    ui.keys("h");
    ui.resize(40, 30);
    let narrow = ui.bottom();
    assert!(narrow.contains("? keys") && narrow.contains("q ZZ quit") && narrow.contains("dd cancel"), "{narrow:?}");
    assert!(narrow.contains('…') && !narrow.contains("filter"), "{narrow:?}");
    assert_eq!(cells(&narrow), 40);
    // A note takes the line for a while, then the keys come back.
    ui.resize(120, 30);
    ui.keys("yi");
    assert!(ui.bottom().contains("copied the id") && !ui.bottom().contains("? keys"));
    ui.later(5);
    assert!(ui.bottom().contains("? keys"));
    ui.keys("yi");
    ui.keys("j");
    assert!(ui.bottom().contains("? keys"), "the next key clears a note");
}

#[test]
fn colours_can_be_switched_off() {
    let mut ui = busy(100, 30);
    ui.keys("lgg/old<enter>");
    let with_colour = ui.buffer();
    ui.model.color = false;
    let without = ui.buffer();
    assert_eq!(screen_text(&with_colour), screen_text(&without), "the text is the same");
    let coloured = |buffer: &Buffer| {
        buffer
            .content
            .iter()
            .filter(|cell| cell.fg != ratatui::style::Color::Reset || cell.bg != ratatui::style::Color::Reset)
            .count()
    };
    assert!(coloured(&with_colour) > 50);
    assert_eq!(coloured(&without), 0);
}

// --- every size ---

/// The states worth looking at in every window size.
const STATES: [(&str, &str); 14] = [
    ("queue", ""),
    ("status", "g1"),
    ("history", "g3"),
    ("history, scrolled", "g3G"),
    ("events", "g4"),
    ("main view", "l"),
    ("main view, top", "lgg5j"),
    ("half zoom", "+"),
    ("full zoom, main", "l++"),
    ("question", "dd"),
    ("key menu", "?"),
    ("typing a filter", "/old"),
    ("typing a command", ":run something rather long that goes on and on"),
    ("visual, no wrap", ":set nowrap<enter>g3VjjlV3k"),
];

fn every_size(make: fn(u16, u16) -> Ui, name: &str) {
    for (state, typed) in STATES {
        let mut ui = make(100, 30);
        ui.keys(typed);
        let what = format!("{name}, {state}");
        // Each height at each width, growing and shrinking by turns so that
        // every resize starts from a different size.
        for width in 1..=120u16 {
            for step in 0..50u16 {
                let height = if width % 2 == 0 { step + 1 } else { 50 - step };
                ui.resize(width, height);
                check(&ui, &what);
            }
        }
        for (width, height) in [(200, 60), (300, 100), (500, 200), (1, 1), (1000, 10), (30, 300)] {
            ui.resize(width, height);
            check(&ui, &what);
        }
    }
}

#[test]
fn it_fits_any_window_when_empty() {
    every_size(Ui::new, "empty");
}

#[test]
fn it_fits_any_window_when_busy() {
    every_size(busy, "busy");
}

#[test]
fn it_fits_any_window_with_awkward_text() {
    every_size(awkward, "awkward");
}

/// A small generator of numbers that is the same on every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }
}

#[test]
fn random_keys_resizes_and_events_never_break_it() {
    let all_keys = [
        "j",
        "k",
        "g",
        "G",
        "h",
        "l",
        "d",
        "x",
        "y",
        "c",
        "i",
        "o",
        "p",
        "r",
        "R",
        "V",
        "f",
        "a",
        "C",
        "H",
        "M",
        "L",
        "z",
        "t",
        "b",
        "n",
        "N",
        "w",
        "q",
        "Z",
        "Q",
        "{",
        "}",
        "+",
        "_",
        "/",
        ":",
        "?",
        "!",
        "=",
        "1",
        "2",
        "3",
        "4",
        "9",
        "0",
        "space",
        "enter",
        "esc",
        "tab",
        "shift+tab",
        "up",
        "down",
        "left",
        "right",
        "home",
        "end",
        "pgup",
        "pgdown",
        "backspace",
        "delete",
        "ctrl+w",
        "ctrl+d",
        "ctrl+u",
        "ctrl+f",
        "ctrl+b",
        "ctrl+e",
        "ctrl+y",
        "ctrl+c",
        "ctrl+a",
        "ctrl+n",
        "ctrl+p",
        "日",
        "🎉",
        "e\u{301}",
    ];
    let statuses = [
        Status::Queued,
        Status::Pending,
        Status::Started,
        Status::Done,
        Status::Failed,
        Status::Timeout,
        Status::Interrupted,
        Status::Cancelled,
        Status::Rejected,
    ];
    for seed in 1..=6u64 {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut ui = if seed % 2 == 0 { busy(100, 30) } else { awkward(100, 30) };
        for step in 0..4000 {
            match dice.roll(20) {
                0 => {
                    let (width, height) = if dice.roll(5) == 0 {
                        (1 + dice.roll(40) as u16, 1 + dice.roll(14) as u16)
                    } else {
                        (20 + dice.roll(160) as u16, 6 + dice.roll(60) as u16)
                    };
                    ui.resize(width, height);
                }
                1 | 2 => {
                    let id = format!("r{}", dice.roll(40));
                    let status = statuses[dice.roll(statuses.len())];
                    ui.job(&id, &format!("command {} {}", dice.roll(1000), "arg ".repeat(dice.roll(30))), status);
                    if dice.roll(3) == 0 {
                        ui.output(&id, &"some output 日本語\n".repeat(dice.roll(200)));
                    }
                }
                3 => ui
                    .log(Level::Info, &format!("12:00:00 INFO  event {step} {}", "field=value ".repeat(dice.roll(20)))),
                4 => {
                    let (x, y) =
                        (dice.roll(ui.model.width as usize + 2) as u16, dice.roll(ui.model.height as usize + 2) as u16);
                    match dice.roll(3) {
                        0 => ui.model.update(Msg::Click { x, y }),
                        side => ui.model.update(Msg::Wheel { x, y, down: side == 1 }),
                    }
                }
                5 if dice.roll(40) == 0 => {
                    ui.state.epoch += 1;
                    ui.event(EventKind::Clean);
                }
                5 => {
                    ui.state.paused = dice.roll(2) == 0;
                    ui.state.approve = dice.roll(2) == 0;
                    ui.event(EventKind::State);
                }
                6 => ui.later(1 + dice.roll(5) as u64),
                7 => ui.model.update(Msg::Paste("pasted\ttext\n".repeat(dice.roll(4)))),
                _ => ui.model.update(Msg::Key(all_keys[dice.roll(all_keys.len())].to_string())),
            }
            ui.effects();
            check(&ui, &format!("seed {seed}, step {step}"));
        }
    }
}

// --- whole screens ---

/// Compares the screen with a file of expected text. Run the tests with
/// `UPDATE_SNAPSHOTS=1` to write the files anew after a deliberate change.
fn snapshot(name: &str, ui: &Ui) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots").join(format!("{name}.txt"));
    let screen: String = ui.screen().iter().map(|line| format!("{}\n", line.trim_end())).collect();
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        fs::write(&path, &screen).unwrap();
    }
    let expected = fs::read_to_string(&path).unwrap_or_default().replace("\r\n", "\n");
    assert!(
        screen == expected,
        "the screen is not what {} says.\n--- screen ---\n{screen}\n--- expected ---\n{expected}",
        path.display()
    );
}

#[test]
fn whole_screens_look_as_expected() {
    let mut ui = busy(80, 24);
    snapshot("wide-80x24", &ui);
    ui.resize(120, 40);
    ui.keys("g3jjl");
    snapshot("history-120x40", &ui);
    ui.keys("<esc>g2");
    ui.resize(60, 30);
    snapshot("stacked-60x30", &ui);
    ui.resize(40, 12);
    snapshot("single-40x12", &ui);
    ui.resize(80, 24);
    ui.keys("?");
    snapshot("menu-80x24", &ui);
    ui.keys("<esc>dd");
    snapshot("question-80x24", &ui);
    drop(ui.root);
}

/// The table of keys in the README is the binding table, written out.
#[test]
fn the_readme_lists_the_keys_as_they_are() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md");
    let readme = fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
    let (start, end) = ("<!-- keys:start -->\n", "<!-- keys:end -->");
    let from = readme.find(start).expect("the README marks where the keys begin") + start.len();
    let to = readme.find(end).expect("the README marks where the keys end");
    let table = keys::markdown_table();
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        fs::write(&path, format!("{}{table}{}", &readme[..from], &readme[to..])).unwrap();
        return;
    }
    assert!(
        readme[from..to] == table,
        "the keys in the README are out of date; run the tests once with UPDATE_SNAPSHOTS=1"
    );
}
