//! Text editing without any drawing: content, caret, selection, undo, highlighting.

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Pos {
    pub line: usize,
    /// Byte offset within the line, always on a character boundary.
    pub col: usize,
}

struct Edit {
    at: Pos,
    removed: String,
    inserted: String,
    caret: Pos,
    anchor: Pos,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Class {
    Plain,
    Keyword,
    Function,
    Str,
    Number,
    Comment,
}

#[derive(Default)]
pub struct Editor {
    pub lines: Vec<String>,
    pub caret: Pos,
    pub anchor: Pos,
    /// First visible line and column.
    pub top: usize,
    pub left: usize,
    pub readonly: bool,
    /// Where the last error was reported.
    pub error: Option<Pos>,
    /// Unsaved changes by the user.
    pub dirty: bool,
    /// Column the caret wants to return to when moving through short lines.
    goal: Option<usize>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    /// Whether the next typed character may join the previous undo step.
    joining: bool,
    /// Comment or string state at the start of each line.
    states: Vec<u8>,
    widest: usize,
}

const NORMAL: u8 = 0;
const IN_STRING: u8 = 255;

pub const TAB: usize = 4;

pub fn char_width(c: char, at: usize) -> usize {
    match c as u32 {
        9 => TAB - at % TAB,
        0x300..=0x36F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0x1F300..=0x1FAFF | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}
/// Screen column of a byte offset.
pub fn column(s: &str, byte: usize) -> usize {
    s[..byte].chars().fold(0, |v, c| v + char_width(c, v))
}
/// Byte offset closest to a screen column.
fn byte_at(s: &str, col: usize) -> usize {
    let mut v = 0;
    for (i, c) in s.char_indices() {
        let w = char_width(c, v);
        if col < v + w.div_ceil(2) {
            return i;
        }
        v += w;
    }
    s.len()
}
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Editor {
    pub fn new(text: &str) -> Editor {
        let mut e = Editor::default();
        e.set_text(text);
        e
    }
    pub fn set_text(&mut self, text: &str) {
        let keep = self.readonly;
        *self = Editor { lines: split(text), readonly: keep, ..Default::default() };
        self.changed(0);
    }
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
    pub fn selection(&self) -> (Pos, Pos) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }
    pub fn has_selection(&self) -> bool {
        self.caret != self.anchor
    }
    pub fn range(&self, a: Pos, b: Pos) -> String {
        if a.line == b.line {
            return self.lines[a.line][a.col..b.col].to_string();
        }
        let mut s = self.lines[a.line][a.col..].to_string();
        for l in &self.lines[a.line + 1..b.line] {
            s.push('\n');
            s.push_str(l);
        }
        s.push('\n');
        s.push_str(&self.lines[b.line][..b.col]);
        s
    }
    pub fn selected(&self) -> String {
        let (a, b) = self.selection();
        self.range(a, b)
    }
    /// Longest line in screen columns.
    pub fn width(&self) -> usize {
        self.widest
    }
    /// Position `offset` bytes after `from`.
    pub fn advance(&self, from: Pos, offset: usize) -> Pos {
        let mut p = from;
        let mut left = offset;
        while left > self.lines[p.line].len() - p.col {
            if p.line + 1 == self.lines.len() {
                p.col = self.lines[p.line].len();
                return p;
            }
            left -= self.lines[p.line].len() - p.col + 1;
            p = Pos { line: p.line + 1, col: 0 };
        }
        p.col += left;
        while !self.lines[p.line].is_char_boundary(p.col) {
            p.col -= 1;
        }
        p
    }

    fn changed(&mut self, from: usize) {
        self.states.truncate(from + 1);
        if self.states.is_empty() {
            self.states.push(NORMAL);
        }
        let mut st = *self.states.last().unwrap();
        for i in self.states.len() - 1..self.lines.len() {
            st = scan(&self.lines[i], st, &mut |_, _, _| {});
            self.states.push(st);
        }
        self.widest = self.lines.iter().map(|l| if l.is_ascii() && !l.contains('\t') { l.len() } else { column(l, l.len()) }).max().unwrap_or(0);
    }

    /// Exchanges a range of text and returns the end of the new text.
    fn splice(&mut self, a: Pos, b: Pos, text: &str) -> Pos {
        let tail = self.lines[b.line][b.col..].to_string();
        let mut new = split(text);
        let end = Pos { line: a.line + new.len() - 1, col: if new.len() == 1 { a.col } else { 0 } + new.last().unwrap().len() };
        new[0].insert_str(0, &self.lines[a.line][..a.col]);
        new.last_mut().unwrap().push_str(&tail);
        self.lines.splice(a.line..=b.line, new);
        self.changed(a.line);
        end
    }
    fn replace(&mut self, a: Pos, b: Pos, text: &str) {
        if self.readonly {
            return;
        }
        let removed = self.range(a, b);
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let (caret, anchor) = (self.caret, self.anchor);
        let end = self.splice(a, b, &text);
        let single = removed.is_empty() && text.chars().count() == 1 && text != "\n";
        let join = match self.undo.last() {
            Some(u) => self.joining && single && u.removed.is_empty() && self.advance(u.at, u.inserted.len()) == a && !(text == " " && !u.inserted.ends_with(' ')),
            None => false,
        };
        if join {
            self.undo.last_mut().unwrap().inserted.push_str(&text);
        } else {
            self.undo.push(Edit { at: a, removed, inserted: text, caret, anchor });
            if self.undo.len() > 2000 {
                self.undo.remove(0);
            }
        }
        self.joining = single;
        self.redo.clear();
        self.caret = end;
        self.anchor = end;
        self.goal = None;
        self.error = None;
        self.dirty = true;
    }
    pub fn insert(&mut self, text: &str) {
        let (a, b) = self.selection();
        self.replace(a, b, text);
    }
    pub fn undo(&mut self) {
        if let Some(e) = self.undo.pop() {
            let end = self.advance(e.at, e.inserted.len());
            self.splice(e.at, end, &e.removed);
            (self.caret, self.anchor) = (e.caret, e.anchor);
            self.redo.push(e);
            self.after_history();
        }
    }
    pub fn redo(&mut self) {
        if let Some(e) = self.redo.pop() {
            let end = self.advance(e.at, e.removed.len());
            let to = self.splice(e.at, end, &e.inserted);
            (self.caret, self.anchor) = (to, to);
            self.undo.push(e);
            self.after_history();
        }
    }
    fn after_history(&mut self) {
        self.joining = false;
        self.goal = None;
        self.error = None;
        self.dirty = true;
    }

    pub fn set_caret(&mut self, p: Pos, select: bool) {
        self.caret = p;
        if !select {
            self.anchor = p;
        }
        self.goal = None;
        self.joining = false;
    }
    /// Position under a screen cell.
    pub fn at_cell(&self, line: usize, col: usize) -> Pos {
        let line = line.min(self.lines.len() - 1);
        Pos { line, col: byte_at(&self.lines[line], col) }
    }
    pub fn select_all(&mut self) {
        let line = self.lines.len() - 1;
        self.anchor = Pos::default();
        self.caret = Pos { line, col: self.lines[line].len() };
    }
    pub fn select_word(&mut self, p: Pos) {
        let l = &self.lines[p.line];
        let word = |c: Option<char>| c.is_some_and(is_word);
        let on = word(l[p.col..].chars().next()) || word(l[..p.col].chars().next_back());
        let (mut a, mut b) = (p.col, p.col);
        if on {
            a -= l[..a].chars().rev().take_while(|c| is_word(*c)).map(|c| c.len_utf8()).sum::<usize>();
            b += l[b..].chars().take_while(|c| is_word(*c)).map(|c| c.len_utf8()).sum::<usize>();
        } else if let Some(c) = l[b..].chars().next() {
            b += c.len_utf8();
        }
        self.anchor = Pos { col: a, ..p };
        self.caret = Pos { col: b, ..p };
        self.goal = None;
    }
    pub fn select_line(&mut self, line: usize) {
        self.anchor = Pos { line, col: 0 };
        self.caret = if line + 1 < self.lines.len() { Pos { line: line + 1, col: 0 } } else { Pos { line, col: self.lines[line].len() } };
        self.goal = None;
    }

    fn left_of(&self, p: Pos, word: bool) -> Pos {
        if p.col == 0 {
            return if p.line == 0 { p } else { Pos { line: p.line - 1, col: self.lines[p.line - 1].len() } };
        }
        let l = &self.lines[p.line][..p.col];
        if !word {
            return Pos { col: p.col - l.chars().next_back().unwrap().len_utf8(), ..p };
        }
        let t = l.trim_end();
        let Some(last) = t.chars().next_back() else { return Pos { col: 0, ..p } };
        let n: usize = t.chars().rev().take_while(|c| is_word(*c) == is_word(last) && !c.is_whitespace()).map(|c| c.len_utf8()).sum();
        Pos { col: t.len() - n, ..p }
    }
    fn right_of(&self, p: Pos, word: bool) -> Pos {
        let l = &self.lines[p.line][p.col..];
        let Some(first) = l.chars().next() else {
            return if p.line + 1 == self.lines.len() { p } else { Pos { line: p.line + 1, col: 0 } };
        };
        if !word {
            return Pos { col: p.col + first.len_utf8(), ..p };
        }
        let n: usize = l.chars().take_while(|c| is_word(*c) == is_word(first) && !c.is_whitespace()).map(|c| c.len_utf8()).sum();
        let rest = &l[n..];
        Pos { col: p.col + n + rest.len() - rest.trim_start().len(), ..p }
    }
    pub fn left(&mut self, select: bool, word: bool) {
        let p = if self.has_selection() && !select && !word { self.selection().0 } else { self.left_of(self.caret, word) };
        self.set_caret(p, select);
    }
    pub fn right(&mut self, select: bool, word: bool) {
        let p = if self.has_selection() && !select && !word { self.selection().1 } else { self.right_of(self.caret, word) };
        self.set_caret(p, select);
    }
    pub fn vertical(&mut self, by: isize, select: bool) {
        let goal = self.goal.unwrap_or_else(|| column(&self.lines[self.caret.line], self.caret.col));
        let line = self.caret.line as isize + by;
        let p = if line < 0 {
            Pos::default()
        } else if line as usize >= self.lines.len() {
            Pos { line: self.lines.len() - 1, col: self.lines.last().unwrap().len() }
        } else {
            self.at_cell(line as usize, goal)
        };
        self.set_caret(p, select);
        self.goal = Some(goal);
    }
    pub fn home(&mut self, select: bool, all: bool) {
        let l = &self.lines[self.caret.line];
        let indent = l.len() - l.trim_start().len();
        let col = if self.caret.col == indent { 0 } else { indent };
        self.set_caret(if all { Pos::default() } else { Pos { col, ..self.caret } }, select);
    }
    pub fn end(&mut self, select: bool, all: bool) {
        let line = if all { self.lines.len() - 1 } else { self.caret.line };
        self.set_caret(Pos { line, col: self.lines[line].len() }, select);
    }
    pub fn backspace(&mut self, word: bool) {
        if !self.has_selection() {
            let mut p = self.left_of(self.caret, word);
            // Inside the indentation, go back one tab stop.
            let before = &self.lines[self.caret.line][..self.caret.col];
            if !word && !before.is_empty() && before.bytes().all(|b| b == b' ') {
                p = Pos { col: (before.len() - 1) / TAB * TAB, ..self.caret };
            }
            self.anchor = p;
        }
        self.insert("");
    }
    pub fn delete(&mut self, word: bool) {
        if !self.has_selection() {
            self.anchor = self.right_of(self.caret, word);
        }
        self.insert("");
    }
    pub fn newline(&mut self) {
        let a = self.selection().0;
        let l = &self.lines[a.line][..a.col];
        let indent = l[..l.len() - l.trim_start().len()].to_string();
        self.insert(&format!("\n{indent}"));
    }

    /// Rewrites the selected lines, keeping them selected.
    fn each_line(&mut self, f: impl Fn(&str) -> String) {
        let (a, mut b) = self.selection();
        if b.line > a.line && b.col == 0 {
            b.line -= 1;
        }
        let new: Vec<String> = self.lines[a.line..=b.line].iter().map(|l| f(l)).collect();
        let (from, to) = (Pos { line: a.line, col: 0 }, Pos { line: b.line, col: self.lines[b.line].len() });
        let one = a.line == b.line && !self.has_selection();
        let shift = new[0].len() as isize - self.lines[a.line].len() as isize;
        self.replace(from, to, &new.join("\n"));
        if one {
            let col = (a.col as isize + shift).max(0) as usize;
            let p = self.advance(from, col.min(self.lines[a.line].len()));
            self.set_caret(p, false);
        } else {
            self.anchor = from;
        }
    }
    pub fn tab(&mut self, back: bool) {
        let (a, b) = self.selection();
        if back {
            self.each_line(|l| l[l.bytes().take(TAB).take_while(|b| *b == b' ').count()..].trim_start_matches('\t').to_string());
        } else if a.line != b.line {
            self.each_line(|l| if l.is_empty() { String::new() } else { " ".repeat(TAB) + l });
        } else {
            let at = column(&self.lines[a.line], a.col);
            self.insert(&" ".repeat(TAB - at % TAB));
        }
    }
    pub fn toggle_comment(&mut self) {
        let (a, b) = self.selection();
        let on = self.lines[a.line..=b.line].iter().all(|l| l.trim_start().starts_with("--") || l.trim().is_empty());
        self.each_line(|l| {
            let at = l.len() - l.trim_start().len();
            if on {
                let rest = l[at..].strip_prefix("--").unwrap_or(&l[at..]);
                format!("{}{}", &l[..at], rest.strip_prefix(' ').unwrap_or(rest))
            } else if l.trim().is_empty() {
                l.to_string()
            } else {
                format!("{}-- {}", &l[..at], &l[at..])
            }
        });
    }

    /// Keeps the caret inside a view of the given size.
    pub fn reveal(&mut self, rows: usize, cols: usize) {
        let (rows, cols) = (rows.max(1), cols.max(4));
        self.top = self.top.clamp((self.caret.line + 1).saturating_sub(rows), self.caret.line);
        let c = column(&self.lines[self.caret.line], self.caret.col);
        if c < self.left {
            self.left = c.saturating_sub(4);
        } else if c + 2 > self.left + cols {
            self.left = c + 6 - cols.min(c + 6);
        }
    }

    pub fn highlight(&self, line: usize, out: &mut dyn FnMut(usize, usize, Class)) {
        scan(&self.lines[line], self.states[line], out);
    }
}

fn split(s: &str) -> Vec<String> {
    s.replace("\r\n", "\n").split('\n').map(|l| l.replace('\r', "")).collect()
}

const KEYWORDS: &str = " ACTION ADD ALL ALTER AND AS ASC BEGIN BETWEEN BIGINT BIT BOOLEAN BY CASCADE CASE CAST CHECK CHECKPOINT COLUMN COMMIT COMMITTED CONSTRAINT CREATE CROSS CURRENT DATABASE DATE DATETIME DEC DECIMAL DEFAULT DELETE DESC DISTINCT DOUBLE DROP ELSE END EXCEPT EXISTS EXPLAIN FALSE FETCH FIRST FLOAT FOLLOWING FOR FOREIGN FROM FULL GO GROUP HAVING IDENTITY IF IN INDEX INNER INSERT INT INTEGER INTERSECT INTO IS ISOLATION JOIN KEY LEFT LEVEL LIKE LIMIT NEXT NO NOT NULL NUMERIC NVARCHAR OFFSET ON ONLY OR ORDER OUTER OVER PARTITION PRECEDING PRIMARY RANGE READ REAL REFERENCES RELEASE RENAME REPLACE RESTRICT RIGHT ROLLBACK ROW ROWS SAVE SAVEPOINT SELECT SET SMALLINT SNAPSHOT TABLE TEXT THEN TIMESTAMP TO TOP TRAN TRANSACTION TRUE TRUNCATE TYPE UNBOUNDED UNION UNIQUE UPDATE USE VACUUM VALUES VARCHAR VIEW WHEN WHERE WINDOW WITH WORK ";

/// Splits a line into coloured runs. Returns the state for the next line: zero, the depth
/// of nested comments, or "inside a string".
fn scan(l: &str, mut st: u8, out: &mut dyn FnMut(usize, usize, Class)) -> u8 {
    let b = l.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let from = i;
        if st == IN_STRING || st == NORMAL && b[i] == b'\'' {
            i += (st == NORMAL) as usize;
            st = IN_STRING;
            while i < b.len() {
                i += 1;
                if b[i - 1] == b'\'' {
                    if b.get(i) == Some(&b'\'') {
                        i += 1;
                    } else {
                        st = NORMAL;
                        break;
                    }
                }
            }
            out(from, i, Class::Str);
        } else if st != NORMAL || b[i..].starts_with(b"/*") {
            if st == NORMAL {
                st = 1;
                i += 2;
            }
            while i < b.len() && st != NORMAL {
                if b[i..].starts_with(b"*/") {
                    st -= 1;
                    i += 2;
                } else if b[i..].starts_with(b"/*") {
                    st = (st + 1).min(IN_STRING - 1);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out(from, i, Class::Comment);
        } else if b[i..].starts_with(b"--") {
            out(i, b.len(), Class::Comment);
            return NORMAL;
        } else if b[i] == b'[' || b[i] == b'"' {
            let close = if b[i] == b'[' { b']' } else { b'"' };
            i += 1;
            while i < b.len() && b[i] != close {
                i += 1;
            }
            i = (i + 1).min(b.len());
            out(from, i, Class::Plain);
        } else if b[i].is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                i += 1;
            }
            out(from, i, Class::Number);
        } else if b[i].is_ascii_alphabetic() || b[i] == b'_' || b[i] >= 128 {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 128) {
                i += 1;
            }
            let w = &l[from..i];
            let class = if w.is_ascii() && KEYWORDS.contains(&format!(" {} ", w.to_ascii_uppercase())) {
                Class::Keyword
            } else if l[i..].trim_start().starts_with('(') {
                Class::Function
            } else {
                Class::Plain
            };
            out(from, i, class);
        } else {
            i += 1;
            out(from, i, Class::Plain);
        }
    }
    st
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_and_undo() {
        let mut e = Editor::new("");
        "select 1".chars().for_each(|c| e.insert(&c.to_string()));
        e.newline();
        e.insert("from x");
        assert_eq!(e.text(), "select 1\nfrom x");
        e.undo();
        e.undo();
        assert_eq!(e.text(), "select 1");
        e.undo();
        assert_eq!(e.text(), "select");
        e.redo();
        e.redo();
        e.redo();
        assert_eq!(e.text(), "select 1\nfrom x");
    }

    #[test]
    fn random_edits_undo_completely() {
        let mut e = Editor::new("héllo wörld\n\n  日本 x\nlast");
        let start = e.text();
        let mut r = 12345u64;
        let mut n = |k: u64| {
            r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (r >> 33) % k
        };
        for _ in 0..1500 {
            match n(14) {
                0 => e.insert("ab\ncd"),
                1 => e.insert("é"),
                2 => e.backspace(n(2) == 0),
                3 => e.delete(n(2) == 0),
                4 => e.newline(),
                5 => e.left(n(2) == 0, n(2) == 0),
                6 => e.right(n(2) == 0, n(2) == 0),
                7 => e.vertical(n(7) as isize - 3, n(2) == 0),
                8 => e.home(n(2) == 0, n(9) == 0),
                9 => e.end(n(2) == 0, n(9) == 0),
                10 => e.tab(n(2) == 0),
                11 => e.toggle_comment(),
                12 => {
                    let p = e.at_cell(n(9) as usize, n(12) as usize);
                    e.select_word(p);
                }
                _ => e.insert("日"),
            }
            e.reveal(5, 10);
            assert_eq!(e.states.len(), e.lines.len() + 1);
        }
        while !e.undo.is_empty() {
            e.undo();
        }
        assert_eq!(e.text(), start);
    }

    #[test]
    fn comments_span_lines() {
        let e = Editor::new("a /* x\ny */ 'q\nr' b");
        let class = |l: usize| {
            let mut v = vec![];
            e.highlight(l, &mut |a, b, c| if c != Class::Plain { v.push((a, b, c)) });
            v
        };
        assert_eq!(class(0), [(2, 6, Class::Comment)]);
        assert_eq!(class(1), [(0, 4, Class::Comment), (5, 7, Class::Str)]);
        assert_eq!(class(2), [(0, 2, Class::Str)]);
    }
}
