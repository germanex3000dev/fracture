use std::{
    env, fs,
    io::{self, Write},
    path::PathBuf,
};

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Attribute, Print, SetAttribute},
    terminal::{self, ClearType},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const INDENT: usize = 4;
const UNDO_LIMIT: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Insert,
    Command,
    Search,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Normal => "NORMAL",
            Mode::Insert => "INSERT",
            Mode::Command => "COMMAND",
            Mode::Search => "SEARCH",
        }
    }
}

/// Buffer contents plus cursor position, so undo restores both.
#[derive(Clone, PartialEq, Eq)]
struct Snapshot {
    lines: Vec<Vec<char>>,
    cx: usize,
    cy: usize,
}

fn default_message() -> String {
    format!("fracture v{VERSION} — press i to insert, : for commands")
}

// Search helpers are pure functions so they can be unit-tested without a TTY.
fn find_in_line(line: &[char], query: &[char], from: usize) -> Option<usize> {
    if query.is_empty() || from > line.len() {
        return None;
    }
    (from..=line.len().saturating_sub(query.len()))
        .find(|&col| line[col..col + query.len()] == *query)
}

fn find_last_in_line(line: &[char], query: &[char], upto: usize) -> Option<usize> {
    if query.is_empty() || upto < query.len() {
        return None;
    }
    (0..=upto - query.len())
        .rev()
        .find(|&col| line[col..col + query.len()] == *query)
}

/// Forward search from (row, col), wrapping around at the end of the buffer.
fn find_next(
    lines: &[Vec<char>],
    query: &[char],
    row: usize,
    col: usize,
) -> Option<(usize, usize)> {
    if query.is_empty() || row >= lines.len() {
        return None;
    }
    for r in row..lines.len() {
        let from = if r == row { col } else { 0 };
        if let Some(c) = find_in_line(&lines[r], query, from) {
            return Some((r, c));
        }
    }
    for r in 0..row {
        if let Some(c) = find_in_line(&lines[r], query, 0) {
            return Some((r, c));
        }
    }
    find_in_line(&lines[row], query, 0).map(|c| (row, c))
}

/// Backward search from (row, col) — the match must end before the cursor ---
/// wrapping around at the start of the buffer.
fn find_prev(
    lines: &[Vec<char>],
    query: &[char],
    row: usize,
    col: usize,
) -> Option<(usize, usize)> {
    if query.is_empty() || row >= lines.len() {
        return None;
    }
    if let Some(c) = find_last_in_line(&lines[row], query, col) {
        return Some((row, c));
    }
    for r in (0..row).rev() {
        if let Some(c) = find_last_in_line(&lines[r], query, lines[r].len()) {
            return Some((r, c));
        }
    }
    for r in (row + 1..lines.len()).rev() {
        if let Some(c) = find_last_in_line(&lines[r], query, lines[r].len()) {
            return Some((r, c));
        }
    }
    None
}

struct Terminal;

struct Editor {
    lines: Vec<Vec<char>>,
    cx: usize,
    cy: usize,

    row_off: usize,
    col_off: usize,

    width: usize,
    height: usize,
    path: Option<PathBuf>,
    dirty: bool,
    message: String,
    should_quit: bool,
    mode: Mode,
    command: String,

    // Undo history. `undo_group_open` folds a whole Insert-mode session (or a
    // Tab's four spaces) into a single undo step.
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    undo_group_open: bool,
    saved: Vec<Vec<char>>,

    // Search state. `last_query` backs `n` / `N` after a `/` search.
    search_query: String,
    last_query: String,
}

impl Terminal {
    fn init() -> io::Result<Self> {
        terminal::enable_raw_mode()?;

        if let Err(e) = execute!(io::stdout(), terminal::EnterAlternateScreen) {
            let _ = terminal::disable_raw_mode();
            return Err(e);
        }

        Ok(Terminal)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            terminal::LeaveAlternateScreen,
            cursor::Show
        );
        let _ = terminal::disable_raw_mode();
    }
}

impl Editor {
    fn open(path: Option<PathBuf>) -> io::Result<Self> {
        let mut lines: Vec<Vec<char>> = match &path {
            Some(p) if p.exists() => fs::read_to_string(p)?
                .lines()
                .map(|l| l.chars().collect())
                .collect(),
            _ => Vec::new(),
        };

        if lines.is_empty() {
            lines.push(Vec::new());
        }

        let (w, h) = terminal::size()?;
        let saved = lines.clone();

        Ok(Editor {
            lines,
            cx: 0,
            cy: 0,
            row_off: 0,
            col_off: 0,
            width: w as usize,
            height: h as usize,
            path,
            dirty: false,
            message: default_message(),
            should_quit: false,
            mode: Mode::Normal,
            command: String::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            undo_group_open: false,
            saved,
            search_query: String::new(),
            last_query: String::new(),
        })
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            lines: self.lines.clone(),
            cx: self.cx,
            cy: self.cy,
        }
    }

    fn restore(&mut self, snap: Snapshot) {
        self.lines = snap.lines;
        self.cx = snap.cx;
        self.cy = snap.cy;
        self.clamp_cx();
    }

    /// Record the state before an edit. While a group is open, further edits
    /// fold into the same undo step.
    fn checkpoint(&mut self) {
        if self.undo_group_open {
            return;
        }
        let snap = self.snapshot();
        if self.undo.last() == Some(&snap) {
            // No new snapshot needed, but a new edit still invalidates redo.
            self.redo.clear();
            self.undo_group_open = true;
            return;
        }
        self.undo.push(snap);
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.undo_group_open = true;
    }

    /// Dirty reflects the buffer vs. the last saved state, not "an edit happened",
    /// so undoing back to the saved state correctly clears the `[+]` flag.
    fn refresh_dirty(&mut self) {
        self.dirty = self.lines != self.saved;
    }

    fn undo(&mut self) {
        self.undo_group_open = false;
        let Some(prev) = self.undo.pop() else {
            self.message = "Nothing to undo".into();
            return;
        };
        self.redo.push(self.snapshot());
        self.restore(prev);
        self.refresh_dirty();
        self.message = "Undo".into();
    }

    fn redo(&mut self) {
        self.undo_group_open = false;
        let Some(next) = self.redo.pop() else {
            self.message = "Nothing to redo".into();
            return;
        };
        self.undo.push(self.snapshot());
        self.restore(next);
        self.refresh_dirty();
        self.message = "Redo".into();
    }

    fn insert_char(&mut self, c: char) {
        self.checkpoint();
        self.lines[self.cy].insert(self.cx, c);
        self.cx += 1;
        self.dirty = true;
    }

    fn insert_newline(&mut self) {
        self.checkpoint();
        // split the current line at the cursor; the right half becomes a new line
        let rest = self.lines[self.cy].split_off(self.cx);
        self.lines.insert(self.cy + 1, rest);
        self.cy += 1;
        self.cx = 0;
        self.dirty = true;
    }

    /// Insert an empty line below the cursor and drop into Insert mode on it.
    fn open_line_below(&mut self) {
        self.checkpoint();
        self.lines.insert(self.cy + 1, Vec::new());
        self.cy += 1;
        self.cx = 0;
        self.dirty = true;
        self.mode = Mode::Insert;
    }

    /// Insert an empty line above the cursor and drop into Insert mode on it.
    fn open_line_above(&mut self) {
        self.checkpoint();
        self.lines.insert(self.cy, Vec::new());
        self.cx = 0;
        self.dirty = true;
        self.mode = Mode::Insert;
    }

    fn backspace(&mut self) {
        self.checkpoint();
        if self.cx > 0 {
            // delete the char to the left
            self.cx -= 1;
            self.lines[self.cy].remove(self.cx);
            self.dirty = true;
        } else if self.cy > 0 {
            // at the start of a line: glue this line onto the end of the previous one
            let line = self.lines.remove(self.cy);
            self.cy -= 1;
            self.cx = self.lines[self.cy].len(); // cursor lands at the join point
            self.lines[self.cy].extend(line);
            self.dirty = true;
        }
    }

    fn delete(&mut self) {
        self.checkpoint();
        if self.cx < self.lines[self.cy].len() {
            self.lines[self.cy].remove(self.cx);
            self.dirty = true;
        } else if self.cy + 1 < self.lines.len() {
            // at the end of a line: pull the next line up
            let next = self.lines.remove(self.cy + 1);
            self.lines[self.cy].extend(next);
            self.dirty = true;
        }
    }

    /// Run a fresh `/query` search, starting after the current cursor.
    fn run_search(&mut self, raw: &str) {
        self.mode = Mode::Normal;
        let query: Vec<char> = raw.chars().collect();
        if query.is_empty() {
            self.message = default_message();
            return;
        }
        self.last_query = raw.to_string();
        self.report_match(find_next(&self.lines, &query, self.cy, self.cx + 1), raw);
    }

    /// `n` / `N`: repeat the last search forward or backward.
    fn repeat_search(&mut self, forward: bool) {
        if self.last_query.is_empty() {
            self.message = "No search pattern (press / first)".into();
            return;
        }
        let raw = self.last_query.clone();
        let query: Vec<char> = raw.chars().collect();
        let found = if forward {
            find_next(&self.lines, &query, self.cy, self.cx + 1)
        } else {
            find_prev(&self.lines, &query, self.cy, self.cx)
        };
        self.report_match(found, &raw);
    }

    fn report_match(&mut self, found: Option<(usize, usize)>, raw: &str) {
        match found {
            Some((row, col)) => {
                self.cy = row;
                self.cx = col;
                self.message = format!("Found \"{raw}\" at line {} col {}", row + 1, col + 1);
            }
            None => self.message = format!("Pattern not found: {raw}"),
        }
    }

    fn cancel_search(&mut self) {
        self.search_query.clear();
        self.mode = Mode::Normal;
        self.message = default_message();
    }

    fn clamp_cx(&mut self) {
        // after moving up/down, the new line might be shorter
        self.cx = self.cx.min(self.lines[self.cy].len());
    }

    fn move_left(&mut self) {
        if self.cx > 0 {
            self.cx -= 1;
        } else if self.cy > 0 {
            self.cy -= 1;
            self.cx = self.lines[self.cy].len(); // wrap to end of previous line
        }
    }

    fn move_right(&mut self) {
        if self.cx < self.lines[self.cy].len() {
            self.cx += 1;
        } else if self.cy + 1 < self.lines.len() {
            self.cy += 1;
            self.cx = 0; // wrap to start of next line
        }
    }

    fn move_up(&mut self) {
        if self.cy > 0 {
            self.cy -= 1;
            self.clamp_cx();
        }
    }

    fn move_down(&mut self) {
        if self.cy + 1 < self.lines.len() {
            self.cy += 1;
            self.clamp_cx();
        }
    }

    fn move_line_start(&mut self) {
        self.cx = 0;
    }

    fn move_line_end(&mut self) {
        self.cx = self.lines[self.cy].len();
    }

    fn page(&mut self, up: bool) {
        let step = self.text_rows();
        for _ in 0..step {
            if up { self.move_up() } else { self.move_down() }
        }
    }

    // rows available for text (we reserve 2: status bar + message line)
    fn text_rows(&self) -> usize {
        self.height.saturating_sub(2).max(1)
    }

    fn scroll(&mut self) {
        let rows = self.text_rows();
        let cols = self.width.max(1);

        if self.cy < self.row_off {
            self.row_off = self.cy; // cursor above window: scroll up
        }
        if self.cy >= self.row_off + rows {
            self.row_off = self.cy + 1 - rows; // cursor below: scroll down
        }
        if self.cx < self.col_off {
            self.col_off = self.cx;
        }
        if self.cx >= self.col_off + cols {
            self.col_off = self.cx + 1 - cols;
        }
    }

    fn draw(&mut self) -> io::Result<()> {
        self.scroll();
        let mut out = io::stdout();
        queue!(out, cursor::Hide, cursor::MoveTo(0, 0))?;

        // 1) text area
        for screen_row in 0..self.text_rows() {
            let file_row = screen_row + self.row_off;
            queue!(out, terminal::Clear(ClearType::CurrentLine))?;
            match self.lines.get(file_row) {
                Some(line) => {
                    let visible: String =
                        line.iter().skip(self.col_off).take(self.width).collect();
                    queue!(out, Print(visible))?;
                }
                None => queue!(out, Print("~"))?, // past end of file, vim style
            }
            queue!(out, Print("\r\n"))?;
        }

        // 2) status bar: mode, filename, modified flag, cursor position
        let name = self
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "[No Name]".into());
        let status = format!(
            " -- {} --  {}{}  |  line {}/{}  col {}",
            self.mode.label(),
            name,
            if self.dirty { " [+]" } else { "" },
            self.cy + 1,
            self.lines.len(),
            self.cx + 1,
        );
        let bar: String = format!("{:<w$}", status, w = self.width)
            .chars()
            .take(self.width)
            .collect();
        queue!(
            out,
            SetAttribute(Attribute::Reverse),
            Print(bar),
            SetAttribute(Attribute::Reset),
            Print("\r\n"),
        )?;

        // 3) message line — Command/Search modes turn it into a live prompt
        let line = match self.mode {
            Mode::Command => format!(":{}", self.command),
            Mode::Search => format!("/{}", self.search_query),
            _ => self.message.clone(),
        };
        let total = line.chars().count();
        let msg: String = if total > self.width {
            // too long to fit: drop the oldest characters so the tail stays visible
            line.chars()
                .skip(total - self.width)
                .take(self.width)
                .collect()
        } else {
            line
        };
        queue!(out, terminal::Clear(ClearType::CurrentLine), Print(msg))?;

        // 4) put the real cursor where our logical cursor is (file coords -> screen coords)
        if self.mode == Mode::Command || self.mode == Mode::Search {
            queue!(out, cursor::Hide)?; // no text cursor while typing a prompt
        } else {
            queue!(
                out,
                cursor::MoveTo(
                    (self.cx - self.col_off) as u16,
                    (self.cy - self.row_off) as u16
                ),
                cursor::Show
            )?;
        }
        out.flush()
    }

    /// Write the buffer to disk. Returns whether the file was actually written.
    fn save(&mut self) -> bool {
        let Some(path) = self.path.clone() else {
            self.message = "No filename! Run: fracture <file>".into();
            return false;
        };
        let text = self
            .lines
            .iter()
            .map(|l| l.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        match fs::write(&path, text + "\n") {
            Ok(_) => {
                self.saved = self.lines.clone();
                self.refresh_dirty();
                self.message = format!("Saved {}", path.display());
                true
            }
            Err(e) => {
                self.message = format!("Save failed: {e}");
                false
            }
        }
    }

    /// Quit the editor. Without `force` a dirty buffer blocks the quit.
    fn quit(&mut self, force: bool) {
        if self.dirty && !force {
            self.message = "No write since last change (use :q! to quit anyway)".into();
        } else {
            self.should_quit = true;
        }
    }

    /// Execute whatever was typed after the ':'.
    fn run_command(&mut self, raw: &str) {
        match raw.trim() {
            "" => {} // bare ':' just leaves command mode
            "w" => {
                self.save();
            }
            "q" => self.quit(false),
            "q!" => self.quit(true),
            // only quit when the write actually landed, otherwise keep the error
            "wq" | "x" => {
                if self.save() {
                    self.quit(false);
                }
            }
            "wqa" => {
                if self.save() {
                    self.quit(false);
                }
            }
            other => self.message = format!("Unknown command: :{other}"),
        }
    }

    /// Leave Command mode without running anything.
    fn cancel_command(&mut self) {
        self.command.clear();
        self.mode = Mode::Normal;
        self.message = default_message();
    }

    /// Keys that belong to the current undo group. An Insert-mode session
    /// stays one group until Esc (movement inside it does not split it);
    /// normal-mode edits and prompt keystrokes each get their own step.
    fn continues_undo_group(&self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match self.mode {
            Mode::Insert => key.code != KeyCode::Esc,
            Mode::Normal => matches!(
                key.code,
                KeyCode::Backspace
                    | KeyCode::Delete
                    | KeyCode::Char('i' | 'a' | 'A' | 'o' | 'O')
            ),
            Mode::Command | Mode::Search => false,
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        let continuing = self.continues_undo_group(key);
        if !continuing {
            self.undo_group_open = false;
        }

        match self.mode {
            Mode::Normal => self.normal_key(key),
            Mode::Insert => self.insert_key(key),
            Mode::Command => self.command_key(key),
            Mode::Search => self.search_key(key),
        }

        // A fresh normal-mode command ends the group; an Insert session stays
        // open so typing, Enter and Tab collapse into a single undo step.
        if self.mode != Mode::Insert {
            self.undo_group_open = false;
        }
        if continuing {
            self.refresh_dirty();
        }
    }

    /// Movement keys, shared by Normal and Insert mode.
    fn move_cursor(&mut self, code: KeyCode) {
        match code {
            KeyCode::Left => self.move_left(),
            KeyCode::Right => self.move_right(),
            KeyCode::Up => self.move_up(),
            KeyCode::Down => self.move_down(),
            KeyCode::Home => self.move_line_start(),
            KeyCode::End => self.move_line_end(),
            KeyCode::PageUp => self.page(true),
            KeyCode::PageDown => self.page(false),
            _ => {}
        }
    }

    fn normal_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('r') => self.redo(),
                KeyCode::Char('z') => self.undo(),
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('u') => self.undo(),
            KeyCode::Char('/') => {
                self.mode = Mode::Search;
                self.search_query.clear();
            }
            KeyCode::Char('n') => self.repeat_search(true),
            KeyCode::Char('N') => self.repeat_search(false),
            KeyCode::Char('i') => self.mode = Mode::Insert,
            KeyCode::Char('a') => {
                // insert *after* the cursor, but never wrap onto the next line
                if self.cx < self.lines[self.cy].len() {
                    self.cx += 1;
                }
                self.mode = Mode::Insert;
            }
            KeyCode::Char('A') => {
                self.move_line_end();
                self.mode = Mode::Insert;
            }
            KeyCode::Char('o') => self.open_line_below(),
            KeyCode::Char('O') => self.open_line_above(),
            KeyCode::Char(':') => {
                self.mode = Mode::Command;
                self.command.clear();
            }
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            code => self.move_cursor(code),
        }
    }

    fn insert_key(&mut self, key: KeyEvent) {
        // never let Ctrl-<key> slip in as a literal character
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }

        match key.code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Char(c) => self.insert_char(c),
            KeyCode::Enter => self.insert_newline(),
            KeyCode::Tab => (0..INDENT).for_each(|_| self.insert_char(' ')),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            code => self.move_cursor(code),
        }
    }

    fn command_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }

        match key.code {
            KeyCode::Esc => self.cancel_command(),
            KeyCode::Enter => {
                let command = std::mem::take(&mut self.command);
                self.mode = Mode::Normal;
                self.run_command(&command);
            }
            KeyCode::Backspace => {
                self.command.pop();
            }
            KeyCode::Char(c) => self.command.push(c),
            _ => {}
        }
    }

    fn search_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }

        match key.code {
            KeyCode::Esc => self.cancel_search(),
            KeyCode::Enter => {
                let query = std::mem::take(&mut self.search_query);
                self.run_search(&query);
            }
            KeyCode::Backspace => {
                self.search_query.pop();
            }
            KeyCode::Char(c) => self.search_query.push(c),
            _ => {}
        }
    }

    fn run(&mut self) -> io::Result<()> {
        while !self.should_quit {
            self.draw()?;
            match event::read()? {
                // Windows sends Press AND Release events; only handle Press
                Event::Key(k) if k.kind == KeyEventKind::Press => self.handle_key(k),
                Event::Resize(w, h) => {
                    self.width = w as usize;
                    self.height = h as usize;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn main() -> io::Result<()> {
    let path = env::args().nth(1).map(PathBuf::from);
    let mut editor = Editor::open(path)?;
    let _term = Terminal::init()?;
    editor.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor() -> Editor {
        let saved: Vec<Vec<char>> = vec!["abc".chars().collect()];
        Editor {
            lines: saved.clone(),
            cx: 0,
            cy: 0,
            row_off: 0,
            col_off: 0,
            width: 80,
            height: 24,
            path: None,
            dirty: false,
            message: default_message(),
            should_quit: false,
            mode: Mode::Normal,
            command: String::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            undo_group_open: false,
            saved,
            search_query: String::new(),
            last_query: String::new(),
        }
    }

    fn text(editor: &Editor) -> String {
        editor.lines.iter().map(|l| l.iter().collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn undo_redo_restore_buffer_and_cursor() {
        let mut e = editor();
        e.cx = e.lines[0].len();
        e.insert_char('x');
        e.insert_char('y');
        assert_eq!(text(&e), "abcxy");
        assert_eq!(e.cx, 5);

        e.undo();
        assert_eq!(text(&e), "abc");
        assert_eq!(e.cx, 3);

        e.redo();
        assert_eq!(text(&e), "abcxy");
        assert_eq!(e.cx, 5);
    }

    #[test]
    fn edit_after_undo_clears_redo() {
        let mut e = editor();
        e.cx = e.lines[0].len();
        e.insert_char('x');
        e.undo();
        assert_eq!(e.redo.len(), 1);
        e.insert_char('z');
        assert!(e.redo.is_empty());
        assert_eq!(text(&e), "abcz");
    }

    #[test]
    fn dirty_clears_when_undone_back_to_saved() {
        let mut e = editor();
        e.insert_char('x');
        e.refresh_dirty();
        assert!(e.dirty);
        e.undo();
        assert!(!e.dirty);
    }

    fn sample() -> Vec<Vec<char>> {
        ["abc", "xyzabc", "abc abc"]
            .iter()
            .map(|s| s.chars().collect())
            .collect()
    }

    #[test]
    fn forward_search_wraps_around() {
        let lines = sample();
        let q: Vec<char> = "abc".chars().collect();
        assert_eq!(find_next(&lines, &q, 0, 1), Some((1, 3)));
        assert_eq!(find_next(&lines, &q, 1, 4), Some((2, 0)));
        assert_eq!(find_next(&lines, &q, 2, 7), Some((0, 0)));
    }

    #[test]
    fn backward_search_wraps_around() {
        let lines = sample();
        let q: Vec<char> = "abc".chars().collect();
        assert_eq!(find_prev(&lines, &q, 2, 7), Some((2, 4)));
        assert_eq!(find_prev(&lines, &q, 1, 3), Some((0, 0)));
        assert_eq!(find_prev(&lines, &q, 0, 0), Some((2, 4)));
    }

    #[test]
    fn empty_or_missing_pattern_finds_nothing() {
        let lines = sample();
        assert_eq!(find_next(&lines, &[], 0, 0), None);
        assert_eq!(find_next(&lines, &['q'], 0, 0), None);
        assert_eq!(find_prev(&lines, &['q'], 2, 7), None);
    }
}
