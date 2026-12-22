//! Draws the TUI as it really is and saves the pictures the README shows.
//!
//!   cargo run --example screenshots
//!
//! The screen comes from the same model and the same drawing code the program
//! uses; only the last step differs: the cells are written as SVG instead of
//! being sent to a terminal. Borders are drawn as lines, not as characters, so
//! they join whatever font the reader has. Everything is square.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pmq_rs::logging::{Fields, Level, LogLine, pretty_line};
use pmq_rs::protocol::{DaemonState, Event, EventKind, JobInfo, Kind, Request, Status};
use pmq_rs::tui::keys::parse_keys;
use pmq_rs::tui::model::{Model, Msg};
use pmq_rs::tui::view::draw;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use serde_json::json;

// The size of one cell, in pixels, and the space around the screen.
const CELL_WIDTH: f64 = 8.4;
const CELL_HEIGHT: f64 = 19.0;
const FONT_SIZE: f64 = 14.0;
const MARGIN: f64 = 14.0;
const TITLE_BAR: f64 = 34.0;

const BACKGROUND: &str = "#0d1117";
const FOREGROUND: &str = "#c9d1d9";
const FRAME: &str = "#30363d";
const TITLE: &str = "#8b949e";

/// The colour of one of the terminal's sixteen, as a modern dark theme has it.
fn hex(color: Color) -> Option<&'static str> {
    Some(match color {
        Color::Reset => return None,
        Color::Black => BACKGROUND,
        Color::Red | Color::LightRed => "#ff7b72",
        Color::Green | Color::LightGreen => "#3fb950",
        Color::Yellow => "#d29922",
        Color::LightYellow => "#f2cc60",
        Color::Blue | Color::LightBlue => "#58a6ff",
        Color::Magenta | Color::LightMagenta => "#bc8cff",
        Color::Cyan | Color::LightCyan => "#39c5cf",
        Color::Gray => "#b1bac4",
        Color::DarkGray => "#6e7681",
        Color::White => "#f0f6fc",
        _ => FOREGROUND,
    })
}

/// How one cell looks, once reversing has been worked out.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    fg: &'static str,
    bg: Option<&'static str>,
    bold: bool,
    dim: bool,
    underlined: bool,
}

fn look(buffer: &Buffer, x: u16, y: u16) -> Look {
    let cell = &buffer[(x, y)];
    let (mut fg, mut bg) = (hex(cell.fg).unwrap_or(FOREGROUND), hex(cell.bg));
    if cell.modifier.contains(Modifier::REVERSED) {
        (fg, bg) = (bg.unwrap_or(BACKGROUND), Some(fg));
    }
    Look {
        fg,
        bg,
        bold: cell.modifier.contains(Modifier::BOLD),
        dim: cell.modifier.contains(Modifier::DIM),
        underlined: cell.modifier.contains(Modifier::UNDERLINED),
    }
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A corner of a border: whether it reaches up (or else down) and right (or
/// else left) from the middle of its cell.
fn corner(symbol: &str) -> Option<(bool, bool)> {
    Some(match symbol {
        "┌" => (false, true),
        "┐" => (false, false),
        "┘" => (true, false),
        "└" => (true, true),
        _ => return None,
    })
}

fn svg(buffer: &Buffer, title: &str) -> String {
    let (columns, rows) = (buffer.area.width, buffer.area.height);
    let width = f64::from(columns) * CELL_WIDTH + 2.0 * MARGIN;
    let height = f64::from(rows) * CELL_HEIGHT + TITLE_BAR + MARGIN;
    let left = |x: u16| MARGIN + f64::from(x) * CELL_WIDTH;
    let top = |y: u16| TITLE_BAR + f64::from(y) * CELL_HEIGHT;

    let mut out = String::new();
    let _ = writeln!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width:.1} {height:.1}" width="{width:.0}" height="{height:.0}" role="img" aria-label="{}">"#,
        escaped(title)
    );
    let _ = writeln!(
        out,
        r#"<style>text{{font-family:ui-monospace,SFMono-Regular,"SF Mono",Menlo,Consolas,"Liberation Mono","DejaVu Sans Mono",monospace;font-size:{FONT_SIZE}px;white-space:pre}}.b{{font-weight:700}}.d{{opacity:.6}}.u{{text-decoration:underline}}</style>"#
    );
    let _ = writeln!(
        out,
        r#"<rect x=".5" y=".5" width="{:.1}" height="{:.1}" fill="{BACKGROUND}" stroke="{FRAME}"/>"#,
        width - 1.0,
        height - 1.0
    );
    for (at, color) in ["#ff5f57", "#febc2e", "#28c840"].iter().enumerate() {
        let _ =
            writeln!(out, r#"<rect x="{:.1}" y="11" width="12" height="12" fill="{color}"/>"#, 14.0 + 20.0 * at as f64);
    }
    let _ = writeln!(
        out,
        r#"<text x="{:.1}" y="22" text-anchor="middle" fill="{TITLE}" style="font-size:13px">{}</text>"#,
        width / 2.0,
        escaped(title)
    );

    // Backgrounds first, one rectangle for each stretch of a colour.
    for y in 0..rows {
        let mut x = 0;
        while x < columns {
            let Some(bg) = look(buffer, x, y).bg else {
                x += 1;
                continue;
            };
            let from = x;
            while x < columns && look(buffer, x, y).bg == Some(bg) {
                x += 1;
            }
            let _ = writeln!(
                out,
                r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{CELL_HEIGHT}" fill="{bg}"/>"#,
                left(from),
                top(y),
                f64::from(x - from) * CELL_WIDTH
            );
        }
    }

    // Then what is written in the cells.
    for y in 0..rows {
        let middle = top(y) + CELL_HEIGHT / 2.0;
        let baseline = top(y) + CELL_HEIGHT * 0.72;
        let mut x = 0;
        while x < columns {
            let cell = &buffer[(x, y)];
            let style = look(buffer, x, y);
            let symbol = cell.symbol();
            if symbol.trim().is_empty() {
                x += 1;
                continue;
            }
            // Borders are lines from edge to edge of the cell, with square
            // corners. A run of ─ is one line.
            let center = left(x) + CELL_WIDTH / 2.0;
            let path = if symbol == "─" {
                let from = x;
                while x + 1 < columns && buffer[(x + 1, y)].symbol() == "─" && look(buffer, x + 1, y) == style {
                    x += 1;
                }
                Some(format!("M{:.1} {middle:.1}H{:.1}", left(from), left(x) + CELL_WIDTH))
            } else if symbol == "│" {
                Some(format!("M{center:.1} {:.1}V{:.1}", top(y), top(y) + CELL_HEIGHT))
            } else {
                corner(symbol).map(|(up, right)| {
                    let edge_y = if up { top(y) } else { top(y) + CELL_HEIGHT };
                    let edge_x = if right { left(x) + CELL_WIDTH } else { left(x) };
                    format!("M{center:.1} {edge_y:.1}V{middle:.1}H{edge_x:.1}")
                })
            };
            if let Some(path) = path {
                let _ = writeln!(out, r#"<path d="{path}" fill="none" stroke="{}"/>"#, style.fg);
                x += 1;
                continue;
            }
            let class = [(style.bold, "b"), (style.dim, "d"), (style.underlined, "u")]
                .iter()
                .filter(|(on, _)| *on)
                .map(|(_, name)| *name)
                .collect::<Vec<_>>()
                .join(" ");
            let class = if class.is_empty() { String::new() } else { format!(r#" class="{class}""#) };
            if !symbol.is_ascii() {
                // A symbol may come from another font, of another width: it
                // is centred in its own cell and never moves its neighbours.
                let _ = writeln!(
                    out,
                    r#"<text x="{:.1}" y="{baseline:.1}" text-anchor="middle" fill="{}"{class}>{}</text>"#,
                    left(x) + CELL_WIDTH / 2.0,
                    style.fg,
                    escaped(symbol)
                );
                x += 1;
                continue;
            }
            // Plain text of one look is one element, stretched to exactly
            // its cells so that columns stay aligned in any font.
            let from = x;
            let mut text = String::new();
            while x < columns {
                let next = buffer[(x, y)].symbol();
                if !next.is_ascii() || look(buffer, x, y) != style {
                    break;
                }
                text.push_str(next);
                x += 1;
            }
            let kept = text.trim_end();
            if kept.len() == 1 {
                let _ = writeln!(
                    out,
                    r#"<text x="{:.1}" y="{baseline:.1}" text-anchor="middle" fill="{}"{class}>{}</text>"#,
                    left(from) + CELL_WIDTH / 2.0,
                    style.fg,
                    escaped(kept)
                );
            } else {
                let _ = writeln!(
                    out,
                    r#"<text x="{:.1}" y="{baseline:.1}" textLength="{:.1}" fill="{}"{class} xml:space="preserve">{}</text>"#,
                    left(from),
                    kept.len() as f64 * CELL_WIDTH,
                    style.fg,
                    escaped(kept)
                );
            }
        }
    }
    out.push_str("</svg>\n");
    out
}

/// A model with a morning's work in it.
struct Scene {
    model: Model,
    state: DaemonState,
    clock: u64,
    _folder: tempfile::TempDir,
}

impl Scene {
    fn new(width: u16, height: u16) -> Scene {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path().join(".pmq");
        fs::create_dir_all(dir.join("jobs")).unwrap();
        // 09:41:00 UTC.
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000 - 1_800_000_000 % 86_400 + 9 * 3600 + 41 * 60);
        let mut model = Model::new(dir, "/home/you/project".into(), now);
        model.update(Msg::Resize(width, height));
        Scene { model, state: DaemonState::default(), clock: 0, _folder: folder }
    }

    fn now(&self) -> SystemTime {
        self.model.now
    }

    fn pass(&mut self, seconds: u64) {
        self.clock += seconds;
        self.model.now += Duration::from_secs(seconds);
        self.model.update(Msg::Tick);
    }

    fn log(&mut self, level: Level, message: &str, fields: Fields) {
        let seconds = 9 * 3600 + 41 * 60 + self.clock;
        let clock = ((seconds / 3600) as u32, (seconds / 60 % 60) as u32, (seconds % 60) as u32);
        let text = pretty_line(clock, level, message, fields, false);
        self.model.update(Msg::Log(LogLine { level, text }));
    }

    fn send(&mut self, job: JobInfo) {
        self.model.update(Msg::Event(Event { kind: EventKind::Job(job), state: self.state }));
    }

    fn job(&mut self, request: Request, status: Status) -> JobInfo {
        let mut job = JobInfo::new(&request.id, Kind::Command, status);
        job.cmd = request.summary();
        job.bg = request.bg;
        job.request = Some(Arc::new(request));
        job
    }

    /// A request that ran for `millis` and ended with `status`.
    fn ended(&mut self, id: &str, command: &str, status: Status, exit: i32, millis: u64, output: &str) {
        let request = Request { id: id.into(), cmd: command.into(), ..Request::default() };
        let mut job = self.job(request, status);
        job.start = Some(self.now());
        job.end = Some(self.now() + Duration::from_millis(millis));
        job.duration_ms = millis;
        job.exit = exit;
        fs::write(self.model.dir.join("jobs").join(format!("{id}.log")), output).unwrap();
        self.log(
            if status == Status::Done { Level::Info } else { Level::Warn },
            "command_done",
            &[
                ("id", id.into()),
                ("status", status.as_str().into()),
                ("exit", json!(exit)),
                ("duration_ms", json!(millis)),
            ],
        );
        self.send(job);
        self.pass(1 + millis / 1000);
    }

    fn running(&mut self, request: Request, output: &str) {
        let id = request.id.clone();
        let fields = [("id", json!(id)), ("cmd", json!(request.cmd)), ("bg", json!(request.bg))];
        let mut job = self.job(request, Status::Started);
        job.start = Some(self.now());
        fs::write(self.model.dir.join("jobs").join(format!("{id}.log")), output).unwrap();
        self.log(Level::Info, "command_start", &fields);
        self.send(job);
    }

    fn waiting(&mut self, request: Request, status: Status) {
        let id = request.id.clone();
        let job = self.job(request, status);
        if status == Status::Pending {
            self.log(Level::Info, "approval_pending", &[("id", id.into())]);
        }
        self.send(job);
    }

    fn keys(&mut self, notation: &str) {
        for key in parse_keys(notation) {
            self.model.update(Msg::Key(key));
        }
    }

    fn save(&self, folder: &Path, name: &str, title: &str) {
        let mut buffer = Buffer::empty(Rect::new(0, 0, self.model.width, self.model.height));
        draw(&self.model, &mut buffer);
        let path = folder.join(name);
        fs::write(&path, svg(&buffer, title)).unwrap();
        println!("wrote {}", path.display());
    }
}

const BUILD_OUTPUT: &str = concat!(
    "   Compiling proc-macro2 v1.0.103\n",
    "   Compiling serde v1.0.228\n",
    "   Compiling tokio v1.48.0\n",
    "   Compiling api v0.4.2 (/home/you/project/api)\n",
    "warning: unused variable: `tries`\n",
    "  --> api/src/client.rs:42:9\n",
    "   |\n",
    "42 |     let tries = config.retries;\n",
    "   |         ^^^^^ help: prefix it with an underscore: `_tries`\n",
    "   |\n",
    "   = note: `#[warn(unused_variables)]` on by default\n",
    "\n",
    "   Compiling worker v0.4.2 (/home/you/project/worker)\n",
    "    Building [=====================>   ] 212/238: worker(build)\n",
);

const TEST_OUTPUT: &str = "\
running 48 tests
test queue::keeps_order ... ok
test queue::retries_once ... ok
test api::rejects_bad_token ... FAILED

failures:

---- api::rejects_bad_token stdout ----
assertion `left == right` failed
  left: 200
 right: 401

test result: FAILED. 47 passed; 1 failed; finished in 3.21s
";

const DEPLOY_SCRIPT: &str = "\
#!/usr/bin/env bash
set -euo pipefail
tag=$(git describe --tags --always)
docker build -t registry.example/api:\"$tag\" api
docker push registry.example/api:\"$tag\"
kubectl set image deploy/api api=registry.example/api:\"$tag\"
";

/// What an assistant and a person did this morning.
fn morning(width: u16, height: u16) -> Scene {
    let mut scene = Scene::new(width, height);
    scene.log(
        Level::Info,
        "daemon_start",
        &[("dir", ".pmq".into()), ("shell", "sh".into()), ("timeout", "5m0s".into())],
    );
    scene.pass(4);
    scene.ended("status", "git status --short", Status::Done, 0, 38, " M api/src/client.rs\n");
    scene.ended("fmt", "cargo fmt --check", Status::Done, 0, 412, "");
    scene.ended("lint", "cargo clippy --all-targets", Status::Done, 0, 8_240, "    Finished `dev` profile in 8.11s\n");
    scene.ended("test-1", "cargo test", Status::Failed, 101, 3_530, TEST_OUTPUT);
    scene.ended("e2e", "npm run test:e2e", Status::Timeout, -1, 300_000, "Running 44 tests using 4 workers\n");
    scene.ended("psql", "psql -c 'select count(*) from jobs'", Status::Done, 0, 96, " count\n-------\n  1284\n");
    scene.ended("docker", "docker compose up -d --wait", Status::Done, 0, 14_700, " Container db  Healthy\n");
    scene.ended("migrate", "npm run db:migrate", Status::Cancelled, -1, 2_100, "");
    scene.ended("test-2", "cargo test", Status::Done, 0, 3_480, "test result: ok. 48 passed; 0 failed\n");
    scene.running(
        Request { id: "dev".into(), cmd: "npm run dev".into(), bg: true, ..Request::default() },
        "  VITE v7.2.4  ready in 312 ms\n\n  ➜  Local:   http://localhost:3000/\n",
    );
    scene.pass(187);
    scene.running(
        Request { id: "build".into(), cmd: "cargo build --release".into(), ..Request::default() },
        BUILD_OUTPUT,
    );
    scene.pass(12);
    scene.waiting(Request { id: "bench".into(), cmd: "cargo bench".into(), ..Request::default() }, Status::Queued);
    scene.waiting(
        Request { id: "size".into(), cmd: "ls -la target/release".into(), ..Request::default() },
        Status::Queued,
    );
    scene.pass(1);
    scene
}

fn main() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    fs::create_dir_all(&folder).unwrap();

    // The whole window: a build running, its output on the right.
    let mut scene = morning(100, 30);
    scene.keys("g2j");
    scene.save(&folder, "tui.svg", "pmq-rs — ~/project");

    // A failed test run, read in the main view with a search.
    let mut scene = morning(100, 30);
    scene.keys("g35jl/FAILED<cr>");
    scene.save(&folder, "tui-search.svg", "pmq-rs — ~/project");

    // Approval: a script waits for a yes, and all of it is shown first.
    let mut scene = morning(100, 30);
    scene.state.approve = true;
    scene.waiting(
        Request {
            id: "deploy".into(),
            script: DEPLOY_SCRIPT.into(),
            preset: vec!["ci".into()],
            timeout: "10m".into(),
            ..Request::default()
        },
        Status::Pending,
    );
    scene.keys("g2G");
    scene.save(&folder, "tui-approve.svg", "pmq-rs --approve — ~/project");

    // Every key, on one screen.
    let mut scene = morning(100, 30);
    scene.keys("g2?");
    scene.save(&folder, "tui-keys.svg", "pmq-rs — ~/project");

    // A small window: one view at a time.
    let mut scene = morning(46, 16);
    scene.keys("g3");
    scene.save(&folder, "tui-small.svg", "pmq-rs");
}
