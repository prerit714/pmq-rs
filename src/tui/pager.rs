//! The text of the main view: a read-only buffer with a line cursor, moved
//! and searched the way vim moves and searches.

use unicode_width::UnicodeWidthChar;

/// One row on the screen: a piece of a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub line: usize,
    /// Byte range of the piece within the line.
    pub start: usize,
    pub end: usize,
}

/// Where on the screen something should end up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Top,
    Middle,
    Bottom,
}

/// A piece of text found by a search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

pub struct Pager {
    lines: Vec<String>,
    rows: Vec<Row>,
    /// The first row of each line.
    first_row: Vec<usize>,
    width: usize,
    height: usize,
    wrap: bool,
    /// The first row shown.
    top: usize,
    /// Columns scrolled away to the left, when lines are not wrapped.
    left: usize,
    /// The line the cursor is on. It is always one of the lines shown.
    cursor: usize,
    /// Where a visual selection began.
    anchor: Option<usize>,
    matches: Vec<Match>,
    current: Option<usize>,
}

/// Removes escape sequences: colours, cursor movement, window titles.
fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek() {
            // CSI: parameters, then one final byte.
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&next) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or ESC \.
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\x07' {
                        break;
                    }
                    if next == '\x1b' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            Some(next) if ('\x40'..='\x5f').contains(next) || matches!(next, '(' | ')' | '=' | '>') => {
                let introducer = chars.next();
                // A character-set choice takes one more byte.
                if matches!(introducer, Some('(' | ')')) {
                    chars.next();
                }
            }
            _ => {}
        }
    }
    out
}

/// Makes command output safe to place inside the screen, one string per
/// line. Where a line was redrawn with carriage returns, as progress bars
/// do, what is kept is what a terminal would show last.
pub fn plain_lines(text: &str) -> Vec<String> {
    let text = strip_escapes(text);
    text.strip_suffix('\n')
        .unwrap_or(&text)
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let line = line.rsplit('\r').next().unwrap_or(line);
            let mut clean = String::with_capacity(line.len());
            for ch in line.chars() {
                match ch {
                    '\t' => clean.push_str("    "),
                    ch if ch.is_control() => {}
                    ch => clean.push(ch),
                }
            }
            clean
        })
        .collect()
}

fn fold(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

/// Every place `query` occurs in `line`, ignoring case if `ignore_case`.
fn find_all(line: &str, query: &str, ignore_case: bool) -> Vec<(usize, usize)> {
    if query.is_empty() {
        return Vec::new();
    }
    if !ignore_case {
        return line.match_indices(query).map(|(at, found)| (at, at + found.len())).collect();
    }
    let wanted: Vec<char> = query.chars().map(fold).collect();
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut found = Vec::new();
    let mut at = 0;
    while at + wanted.len() <= chars.len() {
        if chars[at..at + wanted.len()].iter().map(|(_, ch)| fold(*ch)).eq(wanted.iter().copied()) {
            let end = chars.get(at + wanted.len()).map_or(line.len(), |(byte, _)| *byte);
            found.push((chars[at].0, end));
            at += wanted.len();
        } else {
            at += 1;
        }
    }
    found
}

impl Default for Pager {
    fn default() -> Pager {
        Pager::new()
    }
}

impl Pager {
    pub fn new() -> Pager {
        Pager {
            lines: vec![String::new()],
            rows: vec![Row { line: 0, start: 0, end: 0 }],
            first_row: vec![0],
            width: 1,
            height: 1,
            wrap: true,
            top: 0,
            left: 0,
            cursor: 0,
            anchor: None,
            matches: Vec::new(),
            current: None,
        }
    }

    fn rewrap(&mut self) {
        self.rows.clear();
        self.first_row.clear();
        let width = self.width.max(1);
        for (index, line) in self.lines.iter().enumerate() {
            self.first_row.push(self.rows.len());
            // A character is never wider than it is long in bytes.
            if !self.wrap || line.len() <= width {
                self.rows.push(Row { line: index, start: 0, end: line.len() });
                continue;
            }
            let (mut start, mut used) = (0, 0);
            for (at, ch) in line.char_indices() {
                let cells = ch.width().unwrap_or(0);
                if used + cells > width && at > start {
                    self.rows.push(Row { line: index, start, end: at });
                    start = at;
                    used = 0;
                }
                used += cells;
            }
            self.rows.push(Row { line: index, start, end: line.len() });
        }
        self.top = self.top.min(self.max_top());
        self.keep_cursor_shown();
    }

    /// Replaces the text. The view stays where it was, as far as it can.
    pub fn set_content(&mut self, text: &str, query: &str) {
        self.lines = plain_lines(text);
        self.cursor = self.cursor.min(self.lines.len() - 1);
        self.anchor = self.anchor.map(|anchor| anchor.min(self.lines.len() - 1));
        self.rewrap();
        self.search(query);
    }

    pub fn set_size(&mut self, width: usize, height: usize) {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.width, self.height) {
            return;
        }
        // Keep the same text at the top across a change of width.
        let top_line = self.rows.get(self.top).map_or(0, |row| row.line);
        let rewrap = width != self.width && self.wrap;
        self.width = width;
        self.height = height;
        if rewrap {
            self.rewrap();
            self.top = self.first_row[top_line.min(self.lines.len() - 1)];
        }
        self.top = self.top.min(self.max_top());
        self.keep_cursor_shown();
    }

    pub fn wraps(&self) -> bool {
        self.wrap
    }

    pub fn set_wrap(&mut self, wrap: bool) {
        if wrap == self.wrap {
            return;
        }
        let top_line = self.rows.get(self.top).map_or(0, |row| row.line);
        self.wrap = wrap;
        self.left = 0;
        self.rewrap();
        self.top = self.first_row[top_line].min(self.max_top());
        self.reveal_cursor();
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub fn line(&self, index: usize) -> &str {
        &self.lines[index]
    }

    pub fn top(&self) -> usize {
        self.top
    }

    pub fn left(&self) -> usize {
        self.left
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    fn max_top(&self) -> usize {
        self.rows.len().saturating_sub(self.height)
    }

    pub fn at_bottom(&self) -> bool {
        self.top >= self.max_top()
    }

    pub fn scrollable(&self) -> bool {
        self.rows.len() > self.height
    }

    /// How far down the view is, from 0 to 100.
    pub fn percent(&self) -> usize {
        match self.max_top() {
            0 => 100,
            most => self.top * 100 / most,
        }
    }

    /// The rows on the screen now.
    pub fn shown(&self) -> &[Row] {
        &self.rows[self.top..(self.top + self.height).min(self.rows.len())]
    }

    fn last_row_of(&self, line: usize) -> usize {
        self.first_row.get(line + 1).map_or(self.rows.len(), |next| *next) - 1
    }

    /// Moves the cursor onto a line that is on the screen.
    fn keep_cursor_shown(&mut self) {
        let shown = self.shown();
        let (first, last) = (shown[0].line, shown[shown.len() - 1].line);
        self.cursor = self.cursor.clamp(first, last);
    }

    /// Scrolls so that the cursor's line is on the screen.
    fn reveal_cursor(&mut self) {
        let (first, last) = (self.first_row[self.cursor], self.last_row_of(self.cursor));
        if first < self.top {
            self.top = first;
        } else if last >= self.top + self.height {
            // A line taller than the screen is shown from its start.
            self.top = (last + 1 - self.height).min(first);
        }
        self.top = self.top.min(self.max_top());
    }

    pub fn goto_top(&mut self) {
        self.top = 0;
        self.cursor = 0;
    }

    pub fn goto_bottom(&mut self) {
        self.top = self.max_top();
        self.cursor = self.lines.len() - 1;
    }

    /// Scrolls by rows; the cursor follows only if it would leave the screen.
    pub fn scroll(&mut self, rows: isize) {
        self.top = self.top.saturating_add_signed(rows).min(self.max_top());
        self.keep_cursor_shown();
    }

    /// Moves the cursor by lines; the view follows.
    pub fn move_cursor(&mut self, lines: isize) {
        self.cursor_to(self.cursor.saturating_add_signed(lines));
    }

    pub fn cursor_to(&mut self, line: usize) {
        self.cursor = line.min(self.lines.len() - 1);
        self.reveal_cursor();
    }

    /// Scrolls by rows and moves the cursor as far, as ctrl+d does in vim.
    pub fn page(&mut self, rows: isize) {
        let before = self.top;
        self.top = self.top.saturating_add_signed(rows).min(self.max_top());
        if self.top == before {
            // Nothing left to scroll: go to the very end, or the start.
            self.cursor = if rows > 0 { self.lines.len() - 1 } else { 0 };
            self.reveal_cursor();
            return;
        }
        let target = self.first_row[self.cursor].saturating_add_signed(rows).min(self.rows.len() - 1);
        self.cursor = self.rows[target].line;
        self.keep_cursor_shown();
    }

    /// Scrolls so that the cursor's line is at this place on the screen.
    pub fn align(&mut self, place: Place) {
        let row = self.first_row[self.cursor];
        self.top = match place {
            Place::Top => row,
            Place::Middle => row.saturating_sub(self.height / 2),
            Place::Bottom => (row + 1).saturating_sub(self.height),
        }
        .min(self.max_top());
        self.keep_cursor_shown();
    }

    /// Puts the cursor on the line at this place on the screen.
    pub fn cursor_to_place(&mut self, place: Place) {
        let shown = self.shown();
        self.cursor = match place {
            Place::Top => shown[0].line,
            Place::Middle => shown[(shown.len() - 1) / 2].line,
            Place::Bottom => shown[shown.len() - 1].line,
        };
    }

    /// Scrolls sideways, when lines are not wrapped.
    pub fn shift(&mut self, columns: isize) {
        if !self.wrap {
            self.left = self.left.saturating_add_signed(columns);
        }
    }

    pub fn shift_home(&mut self) {
        self.left = 0;
    }

    // --- selection ---

    pub fn selecting(&self) -> bool {
        self.anchor.is_some()
    }

    pub fn start_selection(&mut self) {
        self.anchor = Some(self.cursor);
    }

    pub fn end_selection(&mut self) {
        self.anchor = None;
    }

    /// The first and the last selected line: the visual selection, or the
    /// cursor's line.
    pub fn selection(&self) -> (usize, usize) {
        let anchor = self.anchor.unwrap_or(self.cursor);
        (anchor.min(self.cursor), anchor.max(self.cursor))
    }

    pub fn selected_text(&self) -> String {
        let (first, last) = self.selection();
        self.lines[first..=last].join("\n")
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    // --- search ---

    /// Marks every occurrence of `query` and returns how many there are. As
    /// with vim's smartcase, a query without capitals ignores case.
    pub fn search(&mut self, query: &str) -> usize {
        self.matches.clear();
        self.current = None;
        let ignore_case = !query.chars().any(char::is_uppercase);
        for (line, text) in self.lines.iter().enumerate() {
            for (start, end) in find_all(text, query, ignore_case) {
                self.matches.push(Match { line, start, end });
            }
        }
        self.matches.len()
    }

    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// The matches on one line, and whether each is the one last jumped to.
    pub fn matches_on(&self, line: usize) -> impl Iterator<Item = (Match, bool)> + '_ {
        let from = self.matches.partition_point(|found| found.line < line);
        self.matches[from..]
            .iter()
            .enumerate()
            .take_while(move |(_, found)| found.line == line)
            .map(move |(offset, found)| (*found, self.current == Some(from + offset)))
    }

    /// Moves the cursor to the next match, or the previous one, wrapping
    /// around the ends. Returns whether there is any.
    pub fn next_match(&mut self, forward: bool) -> bool {
        let count = self.matches.len();
        if count == 0 {
            return false;
        }
        let next = match self.current.filter(|current| self.matches[*current].line == self.cursor) {
            Some(current) if forward => (current + 1) % count,
            Some(current) => (current + count - 1) % count,
            // Start from where the cursor is.
            None if forward => self.matches.partition_point(|found| found.line < self.cursor) % count,
            None => (self.matches.partition_point(|found| found.line <= self.cursor) + count - 1) % count,
        };
        self.current = Some(next);
        self.cursor_to(self.matches[next].line);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pager(text: &str, width: usize, height: usize) -> Pager {
        let mut pager = Pager::new();
        pager.set_size(width, height);
        pager.set_content(text, "");
        pager
    }

    fn numbered(count: usize) -> String {
        (0..count).map(|n| format!("line {n}\n")).collect()
    }

    #[test]
    fn output_is_made_safe_for_the_screen() {
        assert_eq!(plain_lines("\x1b[1;31mred\x1b[0m plain\n"), ["red plain"]);
        assert_eq!(plain_lines("\x1b]0;title\x07after\x1b]8;;http://x\x1b\\link"), ["afterlink"]);
        assert_eq!(plain_lines("a\tb\x08\x00c\r\n"), ["a    bc"]);
        assert_eq!(plain_lines(" 10%\r 50%\r100%\ndone"), ["100%", "done"]);
        assert_eq!(plain_lines(""), [""]);
        assert_eq!(plain_lines("one\n\ntwo\n"), ["one", "", "two"]);
        assert_eq!(plain_lines("\x1b(Bx\x1b=y\x1bMz"), ["xyz"]);
    }

    #[test]
    fn long_lines_wrap_by_width_on_the_screen() {
        let mut pager = pager("abcdefgh\n日本語日本語\n\nxy", 4, 10);
        let pieces: Vec<&str> = pager.shown().iter().map(|row| &pager.line(row.line)[row.start..row.end]).collect();
        assert_eq!(pieces, ["abcd", "efgh", "日本", "語日", "本語", "", "xy"]);
        pager.set_wrap(false);
        assert_eq!(pager.row_count(), 4);
        pager.set_wrap(true);
        pager.set_size(1, 10);
        assert_eq!(pager.row_count(), 8 + 6 + 1 + 2);
    }

    #[test]
    fn the_cursor_and_the_view_follow_each_other() {
        let mut pager = pager(&numbered(100), 20, 10);
        assert_eq!((pager.top(), pager.cursor()), (0, 0));
        pager.move_cursor(9);
        assert_eq!((pager.top(), pager.cursor()), (0, 9));
        pager.move_cursor(1);
        assert_eq!((pager.top(), pager.cursor()), (1, 10));
        pager.scroll(20);
        assert_eq!((pager.top(), pager.cursor()), (21, 21), "the cursor is carried along");
        pager.scroll(-5);
        assert_eq!((pager.top(), pager.cursor()), (16, 21));
        pager.goto_bottom();
        assert_eq!((pager.top(), pager.cursor()), (90, 99));
        assert!(pager.at_bottom());
        assert_eq!(pager.percent(), 100);
        pager.move_cursor(5);
        assert_eq!(pager.cursor(), 99);
        pager.goto_top();
        pager.move_cursor(-3);
        assert_eq!((pager.top(), pager.cursor()), (0, 0));
        pager.cursor_to(50);
        pager.align(Place::Top);
        assert_eq!(pager.top(), 50);
        pager.align(Place::Middle);
        assert_eq!(pager.top(), 45);
        pager.align(Place::Bottom);
        assert_eq!(pager.top(), 41);
        pager.cursor_to_place(Place::Top);
        assert_eq!(pager.cursor(), 41);
        pager.cursor_to_place(Place::Middle);
        assert_eq!(pager.cursor(), 45);
        pager.cursor_to_place(Place::Bottom);
        assert_eq!(pager.cursor(), 50);
    }

    #[test]
    fn paging_moves_both_and_ends_at_the_ends() {
        let mut pager = pager(&numbered(30), 20, 10);
        pager.page(5);
        assert_eq!((pager.top(), pager.cursor()), (5, 5));
        pager.page(10);
        assert_eq!((pager.top(), pager.cursor()), (15, 15));
        pager.page(10);
        assert_eq!((pager.top(), pager.cursor()), (20, 25));
        pager.page(10);
        assert_eq!((pager.top(), pager.cursor()), (20, 29));
        pager.page(-100);
        pager.page(-1);
        assert_eq!((pager.top(), pager.cursor()), (0, 0));
    }

    #[test]
    fn new_content_and_a_new_size_keep_the_place() {
        let mut pager = pager(&numbered(50), 20, 10);
        pager.cursor_to(30);
        pager.set_content(&numbered(60), "");
        assert_eq!((pager.top(), pager.cursor()), (21, 30));
        pager.set_content("short", "");
        assert_eq!((pager.top(), pager.cursor(), pager.line_count()), (0, 0, 1));
        let mut pager = self::pager(&"wide line that wraps around\n".repeat(20), 10, 5);
        pager.cursor_to(10);
        pager.align(Place::Top);
        pager.set_size(30, 5);
        assert_eq!(pager.shown()[0].line, 10, "the same line stays at the top");
        pager.set_size(5, 3);
        assert_eq!(pager.shown()[0].line, 10);
    }

    #[test]
    fn a_line_taller_than_the_screen_is_shown_from_its_start() {
        let mut pager = pager(&format!("a\n{}\nz", "x".repeat(100)), 10, 4);
        pager.move_cursor(1);
        assert_eq!((pager.top(), pager.cursor()), (1, 1));
        pager.move_cursor(1);
        assert_eq!(pager.cursor(), 2);
        assert!(pager.at_bottom());
    }

    #[test]
    fn search_is_smartcase_and_wraps_around() {
        let mut pager = pager("Error one\nfine\nerror two\nERROR three\n", 40, 10);
        assert_eq!(pager.search("error"), 3);
        assert_eq!(pager.search("Error"), 1);
        assert_eq!(pager.search("ERR"), 1);
        assert_eq!(pager.search("nothing"), 0);
        assert!(!pager.next_match(true));
        pager.search("error");
        pager.cursor_to(1);
        assert!(pager.next_match(true));
        assert_eq!(pager.cursor(), 2);
        pager.next_match(true);
        assert_eq!(pager.cursor(), 3);
        pager.next_match(true);
        assert_eq!(pager.cursor(), 0, "after the last comes the first");
        pager.next_match(false);
        assert_eq!(pager.cursor(), 3);
        let found: Vec<(usize, usize, bool)> =
            pager.matches_on(3).map(|(found, current)| (found.start, found.end, current)).collect();
        assert_eq!(found, [(0, 5, true)]);
        assert_eq!(pager.matches_on(1).count(), 0);
        // Offsets are bytes of the line, also behind wide characters.
        let mut pager = self::pager("ÄÖ über ÜBER", 40, 3);
        assert_eq!(pager.search("über"), 2);
        let spots: Vec<&str> = pager.matches_on(0).map(|(found, _)| &pager.line(0)[found.start..found.end]).collect();
        assert_eq!(spots, ["über", "ÜBER"]);
    }

    #[test]
    fn a_visual_selection_covers_whole_lines() {
        let mut pager = pager(&numbered(20), 20, 10);
        pager.cursor_to(5);
        assert_eq!(pager.selected_text(), "line 5");
        pager.start_selection();
        pager.move_cursor(-2);
        assert_eq!(pager.selection(), (3, 5));
        assert_eq!(pager.selected_text(), "line 3\nline 4\nline 5");
        pager.end_selection();
        assert_eq!(pager.selection(), (3, 3));
    }

    #[test]
    fn nothing_breaks_at_any_size() {
        let text = format!("{}\n\n日本語 🎉 mixed\n{}", "x".repeat(300), numbered(40));
        for width in 1..40 {
            for height in 1..12 {
                let mut pager = pager(&text, width, height);
                for step in [1isize, 7, -3, 100, -100, 5] {
                    pager.move_cursor(step);
                    pager.scroll(step);
                    pager.page(step);
                    pager.align(Place::Middle);
                    pager.cursor_to_place(Place::Bottom);
                    assert!(!pager.shown().is_empty() && pager.shown().len() <= height);
                    assert!(pager.shown().iter().any(|row| row.line == pager.cursor()), "{width}x{height}");
                }
            }
        }
    }
}
