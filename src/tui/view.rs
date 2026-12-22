//! How the TUI is drawn: where everything goes, and what goes there.
//!
//! The layout follows lazygit: numbered panels stacked on the left, a main
//! view on the right for whatever is selected, one line of keys at the
//! bottom. A window too narrow for two columns stacks them, and one too
//! small for that shows a single view at a time.

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::logging::Level;
use crate::protocol::{JobInfo, Kind, Status};

use super::keys;
use super::model::{
    Area, EVENTS, HISTORY, MIN_HEIGHT, MIN_WIDTH, Mode, Model, PANEL_COUNT, PANEL_NAMES, Popup, QUEUE, STATUS, Shown,
    Zoom, one_line, uptime,
};

type Spans = Vec<(String, Style)>;

pub fn status_icon(status: Status) -> &'static str {
    match status {
        Status::Done => "✓",
        Status::Failed => "✗",
        Status::Timeout => "◷",
        Status::Cancelled | Status::Rejected => "⊘",
        Status::Interrupted => "!",
        Status::Started => "▶",
        Status::Pending => "?",
        Status::Queued => "·",
    }
}

/// Cells a piece of text takes on the screen.
pub fn cells(text: &str) -> usize {
    text.graphemes(true).map(|grapheme| if grapheme.contains(char::is_control) { 0 } else { grapheme.width() }).sum()
}

/// Makes `text` exactly `width` cells wide: cut with an ellipsis, or padded.
pub fn fit(text: &str, width: usize) -> String {
    let mut out = String::with_capacity(width);
    let mut used = 0;
    if cells(text) <= width {
        out.extend(text.graphemes(true).filter(|grapheme| !grapheme.contains(char::is_control)));
        used = cells(text);
    } else if width > 0 {
        for grapheme in text.graphemes(true) {
            if grapheme.contains(char::is_control) {
                continue;
            }
            let wide = grapheme.width();
            if used + wide > width - 1 {
                break;
            }
            out.push_str(grapheme);
            used += wide;
        }
        out.push('…');
        used += 1;
    }
    out.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    out
}

// --- layout ---

impl Model {
    /// Decides where everything goes: the side panels, the main view, and
    /// how many rows each can show. A view that is not drawn gets an empty
    /// area.
    pub(super) fn layout(&mut self) {
        self.rects = [Area::default(); PANEL_COUNT];
        self.rows = [0; PANEL_COUNT];
        self.main_at = Area::default();
        if self.width < MIN_WIDTH || self.height < MIN_HEIGHT {
            return;
        }
        let (width, height) = (self.width, self.height - 1);
        let wide = width >= 80;
        // The Status panel is two fixed lines; its substance is in the main view.
        let on_main = self.in_main || self.panel == STATUS;
        let (mut side, mut main) = (true, true);
        if self.zoom == Zoom::Full || (!wide && height < 22) {
            side = !on_main;
            main = on_main;
        }
        let whole = Area { x: 0, y: 0, w: width, h: height };
        let (side_at, main_at) = match (side, main) {
            (true, true) if wide => {
                let left = match self.zoom {
                    Zoom::Half if on_main => (width / 5).max(20),
                    Zoom::Half => width / 2,
                    _ => (width / 3).clamp(28, 48),
                };
                (Area { w: left, ..whole }, Area { x: left, w: width - left, ..whole })
            }
            // Too narrow for two columns: one above the other.
            (true, true) => {
                let top = if self.zoom == Zoom::Half && on_main { (height / 3).max(9) } else { height / 2 };
                (Area { h: top, ..whole }, Area { y: top, h: height - top, ..whole })
            }
            (true, false) => (whole, Area::default()),
            _ => (Area::default(), whole),
        };
        if side {
            self.layout_side(side_at);
        }
        if main {
            self.main_at = main_at;
            // Inside the borders, under the line with the command.
            self.pager.set_size(main_at.w.saturating_sub(2) as usize, main_at.h.saturating_sub(3) as usize);
        }
    }

    /// Stacks the panels in `area`. The focused list gets the spare rows.
    fn layout_side(&mut self, area: Area) {
        let mut heights = [0u16; PANEL_COUNT];
        let focused = self.panel != STATUS;
        if self.zoom == Zoom::Full && focused {
            heights[self.panel] = area.h;
        } else {
            let mut rest = area.h;
            if area.h >= 13 {
                heights[STATUS] = 4;
                rest -= 4;
            }
            let mut small = (rest / 5).max(3);
            if !focused || rest < 2 * small + 3 {
                small = rest / 3;
            }
            for panel in [QUEUE, HISTORY, EVENTS] {
                heights[panel] = small;
            }
            // Rounding goes to the last one.
            let big = if focused { self.panel } else { EVENTS };
            heights[big] = rest - 2 * small;
        }
        let mut y = area.y;
        for (panel, height) in heights.into_iter().enumerate() {
            if height > 0 {
                self.rects[panel] = Area { x: area.x, y, w: area.w, h: height };
                self.rows[panel] = height.saturating_sub(2) as usize;
                y += height;
            }
        }
    }
}

// --- drawing ---

/// The colours, which are the terminal's own 16 so the TUI follows its theme.
#[derive(Clone, Copy)]
struct Paint {
    color: bool,
}

impl Paint {
    fn fg(self, color: Color) -> Style {
        if self.color { Style::new().fg(color) } else { Style::new() }
    }

    fn dim(self) -> Style {
        if self.color { Style::new().fg(Color::DarkGray) } else { Style::new().add_modifier(Modifier::DIM) }
    }

    fn bold(self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    fn selected(self) -> Style {
        Style::new().add_modifier(Modifier::REVERSED)
    }

    fn edge(self, on: bool) -> Style {
        if on { self.fg(Color::Cyan).add_modifier(Modifier::BOLD) } else { self.dim() }
    }

    fn key(self) -> Style {
        self.fg(Color::Cyan)
    }

    fn notice(self) -> Style {
        self.fg(Color::Yellow)
    }

    fn warn(self) -> Style {
        if self.color {
            Style::new().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD)
        } else {
            Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        }
    }

    fn found(self, current: bool) -> Style {
        match (self.color, current) {
            (true, true) => Style::new().fg(Color::Black).bg(Color::LightYellow).add_modifier(Modifier::BOLD),
            (true, false) => Style::new().fg(Color::Black).bg(Color::Yellow),
            (false, true) => Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD | Modifier::UNDERLINED),
            (false, false) => Style::new().add_modifier(Modifier::REVERSED | Modifier::UNDERLINED),
        }
    }

    fn status(self, status: Status) -> Style {
        match status {
            Status::Done => self.fg(Color::Green),
            Status::Failed | Status::Rejected => self.fg(Color::Red),
            Status::Timeout | Status::Cancelled | Status::Interrupted | Status::Pending => self.fg(Color::Yellow),
            Status::Started => self.fg(Color::Blue),
            Status::Queued => self.dim(),
        }
    }
}

/// The screen, written only inside its bounds.
struct Canvas<'a> {
    buf: &'a mut Buffer,
    width: u16,
    height: u16,
    paint: Paint,
}

impl Canvas<'_> {
    /// Writes text at a cell, at most `max` cells of it, and returns how
    /// many cells it took.
    fn put(&mut self, x: u16, y: u16, max: usize, text: &str, style: Style) -> u16 {
        if y >= self.height || x >= self.width || max == 0 {
            return 0;
        }
        let max = max.min((self.width - x) as usize);
        let (x0, y0) = (self.buf.area.x, self.buf.area.y);
        let (end, _) = self.buf.set_stringn(x0 + x, y0 + y, text, max, style);
        end - x0 - x
    }

    fn put_spans(&mut self, x: u16, y: u16, max: usize, spans: &[(String, Style)]) -> u16 {
        let mut used = 0u16;
        for (text, style) in spans {
            if used as usize >= max {
                break;
            }
            used += self.put(x + used, y, max - used as usize, text, *style);
        }
        used
    }

    /// Like `put_spans`, but when not everything fits, only whole spans are
    /// written and an ellipsis stands for the rest: nothing is cut mid-word.
    fn put_spans_cut(&mut self, x: u16, y: u16, max: usize, spans: &[(String, Style)]) {
        let needed: usize = spans.iter().map(|(text, _)| cells(text)).sum();
        if needed <= max || max == 0 {
            self.put_spans(x, y, max, spans);
            return;
        }
        let mut used = 0;
        for (text, style) in spans {
            if used + cells(text) + 1 > max {
                break;
            }
            used += self.put(x + used as u16, y, max - used, text, *style) as usize;
        }
        let ellipsis = self.paint.dim();
        self.put(x + used as u16, y, 1, "…", ellipsis);
    }

    /// Fills a row of cells with a style, keeping what is written there.
    fn tint(&mut self, x: u16, y: u16, width: u16, style: Style) {
        for column in x..(x + width).min(self.width) {
            if y < self.height
                && let Some(cell) = self.buf.cell_mut((self.buf.area.x + column, self.buf.area.y + y))
            {
                cell.set_style(style);
            }
        }
    }

    fn clear(&mut self, at: Area) {
        for y in at.y..(at.y + at.h).min(self.height) {
            for x in at.x..(at.x + at.w).min(self.width) {
                if let Some(cell) = self.buf.cell_mut((self.buf.area.x + x, self.buf.area.y + y)) {
                    cell.reset();
                }
            }
        }
    }

    /// Draws a border around `at`, with a title in its top edge and a note
    /// in its bottom edge.
    fn frame(&mut self, at: Area, title: &[(String, Style)], foot: &[(String, Style)], on: bool) {
        if at.w < 2 || at.h < 2 {
            return;
        }
        let edge = self.paint.edge(on);
        let inner = (at.w - 2) as usize;
        let (right, bottom) = (at.x + at.w - 1, at.y + at.h - 1);
        let dashes = "─".repeat(inner);
        self.put(at.x, at.y, 1, "┌", edge);
        self.put(at.x + 1, at.y, inner, &dashes, edge);
        self.put(right, at.y, 1, "┐", edge);
        self.put_spans(at.x + 2, at.y, inner.saturating_sub(2), title);
        self.put(at.x, bottom, 1, "└", edge);
        self.put(at.x + 1, bottom, inner, &dashes, edge);
        self.put(right, bottom, 1, "┘", edge);
        let room = inner.saturating_sub(2);
        let wanted: usize = foot.iter().map(|(text, _)| cells(text)).sum();
        if wanted > 0 && room > 0 {
            let taken = wanted.min(room);
            self.put_spans(right - 1 - taken as u16, bottom, taken, foot);
        }
        for y in at.y + 1..bottom {
            self.put(at.x, y, 1, "│", edge);
            self.put(right, y, 1, "│", edge);
        }
    }
}

fn job_title(model: &Model, job: &JobInfo, paint: Paint) -> Spans {
    let dot = || (" · ".to_string(), paint.dim());
    let mut title = vec![
        (fit(&job.id, cells(&job.id)), paint.bold()),
        dot(),
        (job.status.as_str().to_string(), paint.status(job.status)),
    ];
    if job.status.is_final() && job.kind == Kind::Command && job.status != Status::Done {
        title.push(dot());
        title.push((format!("exit {}", job.exit), Style::new()));
    }
    let duration = model.job_duration(job);
    if !duration.is_empty() {
        title.push(dot());
        title.push((duration, Style::new()));
    }
    if job.bg {
        title.push(dot());
        title.push(("background".to_string(), Style::new()));
    }
    title
}

fn draw_panel(canvas: &mut Canvas, model: &Model, panel: usize) {
    let at = model.rects[panel];
    let paint = canvas.paint;
    let on = model.panel == panel && !model.in_main;
    let inner = at.w.saturating_sub(2) as usize;
    let name = format!("[{}] {}", panel + 1, PANEL_NAMES[panel]);
    let title = vec![(name, if on { paint.edge(true) } else { Style::new() })];
    let cursor = model.cursor(panel);
    let mut foot = String::new();
    if panel != STATUS && !model.filter.is_empty() {
        foot.push_str(&format!("/{}  ", model.filter));
    }
    if let Some(cursor) = cursor {
        foot.push_str(&format!("{} of {}", cursor + 1, model.length(panel)));
    }
    canvas.frame(at, &title, &[(foot.trim_end().to_string(), Style::new())], on);

    let (x, top_y) = (at.x + 1, at.y + 1);
    // The rows being selected, if this is the list they are selected in.
    let range = if on && model.visual.is_some() { model.selected_rows() } else { None };
    let row_style = |row: usize| -> Option<Style> {
        let picked = range.is_some_and(|(first, last)| row >= first && row <= last);
        match (Some(row) == cursor, picked, on) {
            (true, true, _) => Some(paint.selected().add_modifier(Modifier::BOLD)),
            (true, false, true) | (false, true, _) => Some(paint.selected()),
            (true, false, false) => Some(paint.bold()),
            _ => None,
        }
    };
    match panel {
        STATUS => {
            let mut state: Spans = Vec::new();
            if model.state.paused {
                state.push((" PAUSED ".to_string(), paint.warn()));
            } else {
                state.push(("■ serving".to_string(), paint.status(Status::Done)));
            }
            if model.state.approve {
                state.push((" ".to_string(), Style::new()));
                state.push((" APPROVE ".to_string(), paint.warn()));
            }
            let up = uptime(model.now.duration_since(model.started).unwrap_or_default());
            state.push((format!("  epoch {}", model.state.epoch), paint.dim()));
            state.push((format!("  up {up}"), paint.dim()));
            canvas.put_spans_cut(x, top_y, inner, &state);
            let groups: [(&str, &[Status]); 6] = [
                ("running", &[Status::Started]),
                ("pending", &[Status::Pending]),
                ("queued", &[Status::Queued]),
                ("done", &[Status::Done]),
                ("failed", &[Status::Failed, Status::Timeout, Status::Rejected]),
                ("stopped", &[Status::Cancelled, Status::Interrupted]),
            ];
            let mut counts: Spans = Vec::new();
            for (label, statuses) in groups {
                let count = model.tally(statuses);
                if count > 0 {
                    if !counts.is_empty() {
                        counts.push((" ".to_string(), Style::new()));
                    }
                    counts.push((format!("{count} {label}"), paint.status(statuses[0])));
                }
            }
            if counts.is_empty() {
                counts.push(("no requests yet".to_string(), paint.dim()));
            }
            if at.h > 3 {
                canvas.put_spans_cut(x, top_y + 1, inner, &counts);
            }
        }
        QUEUE | HISTORY => {
            let list = model.list(panel);
            // The columns are as wide as what is in sight needs, so that a
            // narrow panel keeps as much of the command as it can.
            let shown = || (model.top[panel]..list.len()).take(model.rows[panel]).map(|row| &model.jobs[list[row]]);
            let longest_id = shown().map(|job| cells(&job.id)).max().unwrap_or(0);
            let id_width = longest_id.clamp(4, (inner / 3).clamp(6, 16));
            let time_width = shown().map(|job| model.job_duration(job).len() + 1).max().unwrap_or(0).clamp(5, 8);
            let command_width = inner.saturating_sub(2 + id_width + 1 + time_width);
            for (line, row) in (model.top[panel]..list.len()).take(model.rows[panel]).enumerate() {
                let job = &model.jobs[list[row]];
                let mut command = one_line(&job.cmd);
                if job.bg {
                    command = format!("[bg] {command}");
                }
                let icon = status_icon(job.status);
                let text = format!(
                    "{icon} {} {}{:>time_width$}",
                    fit(&job.id, id_width),
                    fit(&command, command_width),
                    model.job_duration(job)
                );
                let y = top_y + line as u16;
                match row_style(row) {
                    Some(style) => {
                        canvas.put(x, y, inner, &fit(&text, inner), style);
                    }
                    None => {
                        canvas.put(x, y, inner, &text, Style::new());
                        canvas.put(x, y, 1, icon, paint.status(job.status));
                    }
                }
            }
            if list.is_empty() && model.rows[panel] > 0 {
                let empty = match (model.filter.is_empty(), panel) {
                    (false, _) => "nothing matches the filter",
                    (true, QUEUE) => "nothing waiting or running",
                    _ => "nothing finished yet",
                };
                canvas.put(x, top_y, inner, empty, paint.dim());
            }
        }
        _ => {
            let list = model.list(EVENTS);
            for (line, row) in (model.top[panel]..list.len()).take(model.rows[panel]).enumerate() {
                let event = &model.events[list[row]];
                let style = row_style(row).unwrap_or(match event.level {
                    Level::Error => paint.status(Status::Failed),
                    Level::Warn => paint.status(Status::Pending),
                    Level::Info => paint.dim(),
                });
                canvas.put(x, top_y + line as u16, inner, &fit(&event.text, inner), style);
            }
            if list.is_empty() && model.rows[panel] > 0 {
                let empty = if model.filter.is_empty() { "no events" } else { "nothing matches the filter" };
                canvas.put(x, top_y, inner, empty, paint.dim());
            }
        }
    }
}

fn draw_main(canvas: &mut Canvas, model: &Model) {
    let at = model.main_at;
    let paint = canvas.paint;
    let pager = &model.pager;
    let inner = at.w.saturating_sub(2) as usize;

    let mut title = match &model.shown {
        Shown::Job(job) => job_title(model, &model.jobs[*job], paint),
        Shown::Daemon => vec![("pmq-rs".to_string(), paint.bold())],
        Shown::Event => vec![("Event".to_string(), Style::new())],
        Shown::Empty => vec![(PANEL_NAMES[model.panel].to_string(), Style::new())],
    };
    match model.zoom {
        Zoom::Half => title.push(("  (half)".to_string(), paint.dim())),
        Zoom::Full => title.push(("  (full)".to_string(), paint.dim())),
        Zoom::Normal => {}
    }
    let mut foot: Spans = Vec::new();
    let mut add = |text: String, style: Style| {
        if !foot.is_empty() {
            foot.push(("  ".to_string(), Style::new()));
        }
        foot.push((text, style));
    };
    if !model.search.is_empty() {
        add(format!("/{} ({})", model.search, pager.match_count()), Style::new());
    }
    if model.shows_job() && !model.follow {
        add("f follows".to_string(), paint.notice());
    }
    if !pager.wraps() {
        add("nowrap".to_string(), paint.dim());
    }
    if model.in_main {
        add(format!("line {} of {}", pager.cursor() + 1, pager.line_count()), Style::new());
    }
    if pager.scrollable() {
        add(format!("{}%", pager.percent()), Style::new());
    }
    canvas.frame(at, &title, &foot, model.in_main);
    if at.h < 3 {
        return;
    }
    let (x, top_y) = (at.x + 1, at.y + 1);
    canvas.put(x, top_y, inner, &model.sub, paint.dim());

    let (first, last) = pager.selection();
    let body = at.h.saturating_sub(3) as usize;
    for (offset, row) in pager.shown().iter().take(body).enumerate() {
        let y = top_y + 1 + offset as u16;
        let line = pager.line(row.line);
        let on_cursor = model.in_main && row.line == pager.cursor();
        let picked = pager.selecting() && row.line >= first && row.line <= last;
        let base = match (on_cursor, picked) {
            (true, true) => paint.selected().add_modifier(Modifier::BOLD),
            (true, false) | (false, true) => paint.selected(),
            _ => Style::new(),
        };
        // The piece of the line on this row, split where a match begins or ends.
        let found: Vec<_> = pager.matches_on(row.line).collect();
        let mut skip = if pager.wraps() { 0 } else { pager.left() };
        let mut used = 0u16;
        let mut at_byte = row.start;
        while at_byte < row.end && (used as usize) < inner {
            let inside = found.iter().find(|(spot, _)| spot.start <= at_byte && at_byte < spot.end);
            let (end, style) = match inside {
                Some((spot, current)) => (spot.end.min(row.end), paint.found(*current)),
                None => {
                    let next = found.iter().map(|(spot, _)| spot.start).filter(|start| *start > at_byte).min();
                    (next.unwrap_or(row.end).min(row.end), base)
                }
            };
            let mut piece = &line[at_byte..end];
            // Columns scrolled away to the left are dropped from the front.
            if skip > 0 {
                let mut cut = 0;
                for grapheme in piece.graphemes(true) {
                    if skip == 0 {
                        break;
                    }
                    skip = skip.saturating_sub(grapheme.width().max(1));
                    cut += grapheme.len();
                }
                piece = &piece[cut..];
            }
            used += canvas.put(x + used, y, inner - used as usize, piece, style);
            at_byte = end;
        }
        if on_cursor || picked {
            canvas.tint(x + used, y, inner as u16 - used.min(inner as u16), base);
        }
    }
}

/// One line with four uses: what is being typed, a note, the keys that can
/// follow a prefix, or the keys that apply right now.
fn draw_bottom(canvas: &mut Canvas, model: &Model) {
    let paint = canvas.paint;
    let y = model.height - 1;
    let width = model.width as usize;
    if model.mode != Mode::Keys {
        let prefix = if model.mode == Mode::Command { ":" } else { "/" };
        canvas.put(0, y, 1, prefix, paint.key());
        // Keep the cursor in sight: drop text from the front if need be.
        let room = width.saturating_sub(2);
        let before = &model.input.text[..model.input.at];
        let mut start = 0;
        while cells(&before[start..]) > room {
            start += before[start..].graphemes(true).next().map_or(1, str::len);
        }
        let used = canvas.put(1, y, room, &model.input.text[start..model.input.at], Style::new());
        let rest = &model.input.text[model.input.at..];
        let under = rest.graphemes(true).next().unwrap_or(" ");
        let cursor = canvas.put(1 + used, y, 2, under, paint.selected());
        if !rest.is_empty() {
            canvas.put(
                1 + used + cursor,
                y,
                room.saturating_sub((used + cursor) as usize),
                &rest[under.len()..],
                Style::new(),
            );
        }
        return;
    }
    if let Some(note) = model.fresh_note() {
        canvas.put(1, y, width.saturating_sub(1), note, paint.notice());
        return;
    }
    let parts: Vec<(String, &str)>;
    let mut last: Vec<(String, &str)> = Vec::new();
    match &model.popup {
        Some(popup) if popup.menu => {
            parts = vec![("enter".into(), "run"), ("/".into(), "filter"), ("esc".into(), "close")];
        }
        Some(_) => parts = vec![("enter".into(), "yes"), ("esc".into(), "no")],
        None if !model.pending.is_empty() => parts = keys::hints(model),
        None => {
            let (first, kept) = keys::bar(model);
            parts = first.into_iter().map(|(label, short)| (label.to_string(), short)).collect();
            last = kept.into_iter().map(|(label, short)| (label.to_string(), short)).collect();
        }
    }
    // Like vim's showcmd: the count and the half-typed sequence, on the right.
    let typed = keys::typed_so_far(model);
    let mut right: Spans = Vec::new();
    for (label, short) in &last {
        right.push((format!("  {label}"), paint.key()));
        right.push((format!(" {short}"), paint.dim()));
    }
    right.push((" ".to_string(), Style::new()));
    if !typed.is_empty() {
        right.push((format!("{typed} "), paint.bold()));
    }
    let right_width: usize = right.iter().map(|(text, _)| cells(text)).sum();
    let limit = width.saturating_sub(right_width);
    canvas.put_spans(limit as u16, y, right_width, &right);

    let mut x = 1usize;
    if model.selecting() {
        let mark = "-- VISUAL --";
        if x + mark.len() <= limit {
            canvas.put(x as u16, y, mark.len(), mark, paint.bold());
            x += mark.len() + 2;
        }
    }
    for (index, (label, short)) in parts.iter().enumerate() {
        let needed = cells(label) + 1 + cells(short);
        if x + needed > limit {
            // What does not fit whole is left out, and said to be.
            if index < parts.len() && x < limit {
                canvas.put(x as u16, y, 1, "…", paint.dim());
            }
            break;
        }
        let used = canvas.put(x as u16, y, limit - x, label, paint.key());
        canvas.put(x as u16 + used + 1, y, limit - x - used as usize - 1, short, paint.dim());
        x += needed + 2;
    }
}

/// Draws the popup over the middle of the screen.
fn draw_popup(canvas: &mut Canvas, model: &Model, popup: &Popup) {
    let paint = canvas.paint;
    let (width, height) = (model.width as usize, model.height as usize - 1);
    let title = vec![(popup.title.clone(), paint.edge(true))];
    if popup.menu {
        let rows = keys::menu_rows(model);
        let cursor = popup.cur.min(rows.len().saturating_sub(1));
        let shown = rows.len().clamp(1, height.saturating_sub(4).max(1));
        let first = cursor.saturating_sub(shown / 2).min(rows.len().saturating_sub(shown));
        let box_width = (width - 4).min(64);
        let box_height = (shown + 2).min(height);
        let at = Area {
            x: ((width - box_width) / 2) as u16,
            y: ((height - box_height) / 2) as u16,
            w: box_width as u16,
            h: box_height as u16,
        };
        let mut foot = String::new();
        if !popup.query.is_empty() {
            foot.push_str(&format!("/{}  ", popup.query));
        }
        if !rows.is_empty() {
            foot.push_str(&format!("{} of {}", cursor + 1, rows.len()));
        }
        canvas.clear(at);
        canvas.frame(at, &title, &[(foot.trim_end().to_string(), Style::new())], true);
        let inner = box_width - 2;
        for (line, row) in (first..rows.len()).take(box_height - 2).enumerate() {
            let y = at.y + 1 + line as u16;
            let label = format!(" {} ", fit(rows[row].label, 9));
            let desc = fit(rows[row].desc, inner.saturating_sub(11));
            if row == cursor {
                canvas.put(at.x + 1, y, inner, &fit(&format!("{label}{desc}"), inner), paint.selected());
            } else {
                canvas.put(at.x + 1, y, inner, &label, paint.key());
                canvas.put(at.x + 12, y, inner.saturating_sub(11), &desc, Style::new());
            }
        }
        if rows.is_empty() {
            canvas.put(at.x + 1, at.y + 1, inner, " no key matches", paint.dim());
        }
        return;
    }
    let widest = popup.lines.iter().map(|line| cells(line) + 4).max().unwrap_or(0);
    let box_width = widest.min(width - 4).max(34.min(width - 4));
    let box_height = (popup.lines.len() + 2).min(height);
    let at = Area {
        x: ((width - box_width) / 2) as u16,
        y: ((height - box_height) / 2) as u16,
        w: box_width as u16,
        h: box_height as u16,
    };
    canvas.clear(at);
    canvas.frame(at, &title, &[("enter yes · esc no".to_string(), Style::new())], true);
    let inner = box_width - 2;
    for (line, text) in popup.lines.iter().take(box_height - 2).enumerate() {
        canvas.put(
            at.x + 2,
            at.y + 1 + line as u16,
            inner.saturating_sub(2),
            &fit(text, inner.saturating_sub(2)),
            Style::new(),
        );
    }
}

/// Draws the whole screen. The model must have been synced at the size of
/// the buffer.
pub fn draw(model: &Model, buf: &mut Buffer) {
    let (width, height) = (model.width.min(buf.area.width), model.height.min(buf.area.height));
    let mut canvas = Canvas { buf, width, height, paint: Paint { color: model.color } };
    if width == 0 || height == 0 {
        return;
    }
    if model.width < MIN_WIDTH || model.height < MIN_HEIGHT || (width, height) != (model.width, model.height) {
        canvas.put(0, 0, width as usize, "pmq-rs: the window is too small", Style::new());
        return;
    }
    for panel in 0..PANEL_COUNT {
        if model.rects[panel].h > 0 {
            draw_panel(&mut canvas, model, panel);
        }
    }
    if model.main_at.h > 0 {
        draw_main(&mut canvas, model);
    }
    draw_bottom(&mut canvas, model);
    if let Some(popup) = &model.popup {
        draw_popup(&mut canvas, model, popup);
    }
}

/// The screen as text, one string per row: what tests and bug reports read.
pub fn screen_text(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    let mut lines = Vec::with_capacity(area.height as usize);
    for y in area.y..area.y + area.height {
        let mut line = String::new();
        let mut skip = 0usize;
        for x in area.x..area.x + area.width {
            let symbol = buf[(x, y)].symbol();
            // A wide character owns the cells after it.
            if skip > 0 {
                skip -= 1;
                continue;
            }
            line.push_str(symbol);
            skip = symbol.width().saturating_sub(1);
        }
        lines.push(line);
    }
    lines
}
