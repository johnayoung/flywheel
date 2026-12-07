use alacritty_terminal::grid::{Dimensions, Grid};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct HistoryWatch {
    pub(crate) epoch: u64,
    scrolls: u64,
}

impl HistoryWatch {
    pub(crate) fn scrolled(&mut self, rows: usize) {
        self.scrolls = self.scrolls.saturating_add(rows as u64);
    }

    pub(crate) fn scrolls(&self) -> u64 {
        self.scrolls
    }
}

#[derive(Debug, Default)]
pub(crate) struct HistoryText {
    pub(crate) lines: Lines,
    line_rows: std::collections::VecDeque<usize>,
    pub(crate) open: Vec<String>,
    rows: std::collections::VecDeque<u64>,
    anchor: usize,
    watch: HistoryWatch,
    size: (usize, usize),
    pub(crate) read: usize,
}

impl HistoryText {
    fn clear(&mut self) {
        self.lines = Lines::default();
        self.line_rows.clear();
        self.open.clear();
        self.rows.clear();
    }

    fn push_row(&mut self, grid: &Grid<Cell>, line: Line) {
        let (text, wraps) = (row_text(grid, line), wrapped(grid, line));
        self.rows.push_back(fingerprint(&text, wraps));
        self.open.push(text);
        if !wraps {
            let joined = self.open.concat();
            self.lines.push(joined.trim_end());
            self.line_rows.push_back(self.open.len());
            self.open.clear();
        }
        self.read += 1;
    }

    fn drop_rows(&mut self, grid: &Grid<Cell>, mut n: usize) {
        self.rows.drain(..n.min(self.rows.len()));
        let mut whole = 0;
        while let Some(&first) = self.line_rows.get(whole)
            && first <= n
        {
            n -= first;
            whole += 1;
        }
        self.lines.drop_front(whole);
        self.line_rows.drain(..whole);
        if n > 0 {
            if self.line_rows.is_empty() {
                self.open.drain(..n.min(self.open.len()));
                return;
            }
            let first = self.line_rows[0];
            let left = first - n;
            let top = grid.topmost_line();
            let text: String = (0..left as i32).map(|i| row_text(grid, top + i)).collect();
            self.lines.replace_front(text.trim_end());
            self.line_rows[0] = left;
            self.read += left;
        }
    }
}

pub(crate) fn fingerprint(text: &str, wraps: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    wraps.hash(&mut hasher);
    hasher.finish()
}
pub(crate) fn row_address(grid: &Grid<Cell>, line: Line) -> usize {
    std::ptr::from_ref(&grid[line][Column(0)]) as usize
}

pub(crate) fn update_history_text(
    cache: &mut HistoryText,
    grid: &Grid<Cell>,
    watch: HistoryWatch,
    limit: usize,
) {
    let history = grid.history_size();
    let size = (grid.columns(), grid.screen_lines());
    let shift = (cache.watch.epoch == watch.epoch && cache.size == size)
        .then(|| history_shift(cache, grid, watch.scrolls - cache.watch.scrolls, limit))
        .flatten();
    cache.read = 0;
    let scrolled = match shift {
        Some(scrolled) => {
            let dropped = cache.rows.len() + scrolled - history;
            cache.drop_rows(grid, dropped);
            scrolled
        }
        None => {
            cache.clear();
            history
        }
    };
    for back in (1..=scrolled).rev() {
        cache.push_row(grid, Line(-(back as i32)));
    }
    cache.anchor = if history > 0 {
        row_address(grid, Line(-1))
    } else {
        0
    };
    cache.watch = watch;
    cache.size = size;
}

fn history_shift(
    cache: &HistoryText,
    grid: &Grid<Cell>,
    bound: u64,
    limit: usize,
) -> Option<usize> {
    let history = grid.history_size();
    if cache.rows.is_empty() {
        return Some(history);
    }
    if bound >= limit as u64 || history == 0 {
        return None;
    }
    let bound = usize::try_from(bound).unwrap_or(usize::MAX);
    let scrolled = (0..=bound.min(history - 1))
        .find(|&s| row_address(grid, Line(-1 - s as i32)) == cache.anchor)?;
    let dropped = (cache.rows.len() + scrolled).checked_sub(history)?;
    let reads_as = |line: Line, expected: Option<&u64>| {
        expected.is_some_and(|&e| fingerprint(&row_text(grid, line), wrapped(grid, line)) == e)
    };
    if !reads_as(Line(-1 - scrolled as i32), cache.rows.back()) {
        return None;
    }
    if dropped < cache.rows.len() && !reads_as(grid.topmost_line(), cache.rows.get(dropped)) {
        return None;
    }
    Some(scrolled)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lines {
    pub text: String,
    pub starts: Vec<usize>,
}

impl Lines {
    pub fn len(&self) -> usize {
        self.starts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.starts.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<&str> {
        let start = *self.starts.get(i)?;
        let end = self
            .starts
            .get(i + 1)
            .map_or(self.text.len(), |next| next - 1);
        Some(&self.text[start..end])
    }

    pub fn last(&self) -> Option<&str> {
        self.len().checked_sub(1).and_then(|i| self.get(i))
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        (0..self.len()).filter_map(|i| self.get(i))
    }

    pub fn push(&mut self, line: &str) {
        if !self.starts.is_empty() {
            self.text.push('\n');
        }
        self.starts.push(self.text.len());
        self.text.push_str(line);
    }

    pub fn pop(&mut self) {
        let Some(start) = self.starts.pop() else {
            return;
        };
        self.text.truncate(start.saturating_sub(1));
        if self.starts.is_empty() {
            self.text.clear();
        }
    }

    pub fn drop_front(&mut self, n: usize) {
        if n >= self.starts.len() {
            self.text.clear();
            self.starts.clear();
            return;
        }
        let cut = self.starts[n];
        self.text.drain(..cut);
        self.starts.drain(..n);
        for start in &mut self.starts {
            *start -= cut;
        }
    }

    fn replace_front(&mut self, line: &str) {
        let Some(old) = self.get(0).map(str::len) else {
            self.push(line);
            return;
        };
        self.text.replace_range(..old, line);
        let delta = line.len() as isize - old as isize;
        for start in self.starts.iter_mut().skip(1) {
            *start = start.saturating_add_signed(delta);
        }
    }
}

impl std::ops::Index<usize> for Lines {
    type Output = str;

    fn index(&self, i: usize) -> &str {
        self.get(i).expect("line index in range")
    }
}

impl<S: AsRef<str>> FromIterator<S> for Lines {
    fn from_iter<I: IntoIterator<Item = S>>(lines: I) -> Self {
        let mut out = Self::default();
        for line in lines {
            out.push(line.as_ref());
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchText {
    pub primary: Lines,
    pub alternate: Option<Vec<String>>,
}

pub(crate) fn sanitize(title: &str) -> String {
    title
        .chars()
        .filter(|c| !c.is_control())
        .take(4096)
        .collect()
}

pub(crate) fn wrapped(grid: &Grid<Cell>, line: Line) -> bool {
    grid[line][grid.last_column()]
        .flags
        .contains(Flags::WRAPLINE)
}

pub(crate) fn row_text(grid: &Grid<Cell>, line: Line) -> String {
    row_text_without(grid, line, Flags::empty())
}

pub(crate) fn row_text_undimmed(grid: &Grid<Cell>, line: Line) -> String {
    row_text_without(grid, line, Flags::DIM | Flags::HIDDEN)
}

fn row_text_without(grid: &Grid<Cell>, line: Line, blank: Flags) -> String {
    let row = &grid[line];
    let mut text = String::with_capacity(grid.columns());
    for col in 0..grid.columns() {
        let cell = &row[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        if cell.flags.intersects(blank) {
            text.push(' ');
            continue;
        }
        text.push(printable(cell.c));
        if let Some(zerowidth) = cell.zerowidth() {
            text.extend(zerowidth);
        }
    }
    text
}

pub(crate) fn recent_lines(grid: &Grid<Cell>, count: usize) -> Vec<String> {
    let top = grid.topmost_line();
    let mut out: Vec<String> = Vec::new();
    let mut pieces: Vec<String> = Vec::new();
    let mut line = grid.bottommost_line();
    while line >= top && out.len() < count {
        pieces.push(row_text(grid, line));
        let starts_logical = line == top || !wrapped(grid, line - 1);
        if starts_logical {
            let joined: String = pieces.drain(..).rev().collect();
            let joined = joined.trim_end().to_owned();
            if !(out.is_empty() && joined.is_empty()) {
                out.push(joined);
            }
        }
        line -= 1;
    }
    out.reverse();
    out
}

pub(crate) fn printable(c: char) -> char {
    if c == '\t' || c.is_control() { ' ' } else { c }
}
