//! The terminal UI: the daemon's state, live, with keys to steer it.
//!
//! The daemon runs in the same process. It reports through its event
//! channel and its logger; the TUI answers through the action channel.
//! Output is read from the job files, the same ones a caller reads.
//!
//! - `model.rs`    the state and what changes it
//! - `keys.rs`     every key, in one table
//! - `command.rs`  the `:` command line
//! - `pager.rs`    the text of the main view
//! - `view.rs`     where everything goes and how it is drawn
//! - this file     the terminal, and the loop that connects it all

pub mod command;
pub mod keys;
pub mod model;
pub mod pager;
pub mod view;

use std::io::{self, Write};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event as TermEvent,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, SetTitle, disable_raw_mode, enable_raw_mode};
use crossterm::{cursor, execute};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

use crate::client::Client;
use crate::daemon::{self, Config};
use crate::logging::Logger;
use crate::protocol::Action;
use crate::util::{Shutdown, ShutdownHandle, base64};

use model::{Effect, Model, Msg};

/// How often the clock moves on: durations, the uptime, growing output.
const TICK: Duration = Duration::from_millis(200);
/// The least time between two redraws, so a flood of events is drawn in
/// batches.
const FRAME: Duration = Duration::from_millis(16);

/// The name of a key, as the binding table spells it.
pub fn key_name(key: KeyEvent) -> Option<String> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let name = match key.code {
        KeyCode::Char(ch) if ctrl => format!("ctrl+{}", ch.to_ascii_lowercase()),
        KeyCode::Char(ch) if alt => format!("alt+{ch}"),
        KeyCode::Char(' ') => "space".to_string(),
        KeyCode::Char(ch) => ch.to_string(),
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Esc => "esc".to_string(),
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => "shift+tab".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::BackTab => "shift+tab".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::PageUp => "pgup".to_string(),
        KeyCode::PageDown => "pgdown".to_string(),
        _ => return None,
    };
    Some(name)
}

/// Turns what the terminal reports into a message for the model.
pub fn translate(event: TermEvent) -> Option<Msg> {
    match event {
        TermEvent::Key(key) => key_name(key).map(Msg::Key),
        TermEvent::Paste(text) => Some(Msg::Paste(text)),
        TermEvent::Resize(width, height) => Some(Msg::Resize(width, height)),
        TermEvent::Mouse(mouse) => match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => Some(Msg::Click { x: mouse.column, y: mouse.row }),
            MouseEventKind::ScrollDown => Some(Msg::Wheel { x: mouse.column, y: mouse.row, down: true }),
            MouseEventKind::ScrollUp => Some(Msg::Wheel { x: mouse.column, y: mouse.row, down: false }),
            _ => None,
        },
        _ => None,
    }
}

/// Puts the terminal back the way it was found.
fn restore() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, cursor::Show);
}

/// The terminal while the TUI owns it. Dropping it gives the terminal back,
/// also when the TUI ends with an error or a panic.
struct Screen {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl Screen {
    fn enter() -> Result<Screen> {
        enable_raw_mode().context("cannot switch the terminal to raw mode")?;
        let entered = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            cursor::Hide,
            SetTitle("pmq-rs")
        );
        let terminal = entered.and_then(|()| Terminal::new(CrosstermBackend::new(io::stdout())));
        match terminal {
            Ok(terminal) => {
                let earlier = std::panic::take_hook();
                std::panic::set_hook(Box::new(move |info| {
                    restore();
                    earlier(info);
                }));
                Ok(Screen { terminal })
            }
            Err(error) => {
                restore();
                Err(error).context("cannot draw on the terminal")
            }
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        restore();
    }
}

/// Sends text to the clipboard of the terminal the user sits at, which works
/// over SSH too (OSC 52).
fn copy_to_clipboard(text: &str) {
    let mut out = io::stdout();
    let _ = write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()));
    let _ = out.flush();
}

/// Runs the daemon with the TUI in front of it, until the user quits, a
/// signal stops it or the daemon cannot go on.
pub async fn serve(
    mut config: Config,
    act: mpsc::Sender<Action>,
    actions: mpsc::Receiver<Action>,
    stop: ShutdownHandle,
    stopped: Shutdown,
) -> Result<()> {
    let (log_lines, mut logs) = mpsc::unbounded_channel();
    let (job_events, mut events) = mpsc::unbounded_channel();
    let logger = Logger::open(&config.dir, None, Some(log_lines))
        .with_context(|| format!("cannot open the log in {}", config.dir.display()))?;
    config.log = logger.clone();
    config.events = Some(job_events);
    let client = Client::new(config.dir.clone());
    let mut model = Model::new(config.dir.clone(), config.cwd.clone(), SystemTime::now());
    model.color = std::env::var_os("NO_COLOR").is_none();

    let mut daemon = tokio::spawn(daemon::run(config, Some(actions), stopped));
    // A daemon that cannot even start (the folder is taken, say) should say
    // so on the terminal as it is, not behind a screen that flashes by.
    tokio::time::sleep(Duration::from_millis(30)).await;
    if daemon.is_finished() {
        return daemon.await.context("the daemon failed")?;
    }

    let mut screen = Screen::enter()?;
    let mut keys = EventStream::new();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut drawn = Instant::now() - FRAME;
    let mut dirty = true;
    let outcome = loop {
        if dirty && drawn.elapsed() >= FRAME {
            let draw = screen.terminal.draw(|frame| {
                let area = frame.area();
                if (area.width, area.height) != (model.width, model.height) {
                    model.update(Msg::Resize(area.width, area.height));
                }
                view::draw(&model, frame.buffer_mut());
            });
            if let Err(error) = draw {
                break Err(error).context("cannot draw on the terminal");
            }
            drawn = Instant::now();
            dirty = false;
        }
        let msg = tokio::select! {
            ended = &mut daemon => break ended.context("the daemon failed").and_then(|result| result),
            Some(event) = events.recv() => Msg::Event(event),
            Some(line) = logs.recv() => Msg::Log(line),
            input = keys.next() => match input {
                Some(Ok(event)) => match translate(event) {
                    Some(msg) => msg,
                    None => continue,
                },
                Some(Err(error)) => break Err(error).context("cannot read the terminal"),
                None => break Ok(()),
            },
            _ = tick.tick() => Msg::Tick,
            // Something is waiting to be drawn: wake up when it may be.
            _ = tokio::time::sleep(FRAME.saturating_sub(drawn.elapsed())), if dirty => continue,
        };
        model.now = SystemTime::now();
        model.apply(msg);
        // Whatever else has arrived is applied before anything is drawn.
        for _ in 0..4096 {
            if let Ok(event) = events.try_recv() {
                model.apply(Msg::Event(event));
            } else if let Ok(line) = logs.try_recv() {
                model.apply(Msg::Log(line));
            } else {
                break;
            }
        }
        model.sync();
        dirty = true;

        let mut quit = false;
        for effect in model.take_effects() {
            match effect {
                Effect::Act(action) => {
                    if act.try_send(action).is_err() {
                        model.say("the daemon is busy; try again");
                    }
                }
                Effect::Submit(request) => {
                    if let Err(error) = client.submit(&request) {
                        model.say(format!("not queued: {error}"));
                    }
                }
                Effect::Copy(text) => copy_to_clipboard(&text),
                Effect::Quit => quit = true,
            }
        }
        if quit {
            break Ok(());
        }
    };
    drop(screen);

    // If the daemon ended by itself, `outcome` is how. Otherwise it is
    // still running: stop it and wait until every command it started has
    // its final line.
    let outcome = if daemon.is_finished() {
        outcome
    } else {
        stop.stop();
        let ended = daemon.await.context("the daemon failed").and_then(|result| result);
        outcome.and(ended)
    };
    if let Err(error) = &outcome {
        logger.error("daemon_stop", &[("reason", format!("{error:#}").into())]);
    }
    outcome
}
