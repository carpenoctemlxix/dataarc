//! The result grid. Only visible cells are ever formatted, so size does not matter.

use super::draw::*;
use super::win::*;
use super::work::group;
use dataarc_engine::session::ResultSet;
use dataarc_engine::types::{DataType, Value};

pub struct Grid {
    pub set: ResultSet,
    /// Row number at which each batch ends.
    ends: Vec<usize>,
    /// Column widths in pixels.
    pub widths: Vec<i32>,
    pub row_head: i32,
    pub top: usize,
    pub left: i32,
    /// Selected cell and the other corner of the selected block.
    pub cur: Option<(usize, usize)>,
    pub other: (usize, usize),
}

/// Longest text shown in a cell. Copying always takes the full value.
const SHOWN: usize = 300;

fn numeric(t: DataType) -> bool {
    t.is_int() || t == DataType::Float
}

impl Grid {
    pub fn new(set: ResultSet, a: &Assets) -> Grid {
        let mut n = 0;
        let ends = set.batches.iter().map(|b| { n += b.len; n }).collect();
        let mut g = Grid { ends, widths: vec![], row_head: a.measure(&group(set.rows), Font::Small) + a.s(16), top: 0, left: 0, cur: None, other: (0, 0), set };
        g.widths = (0..g.set.columns.len()).map(|c| g.fit(c, a, 0..200, a.s(320))).collect();
        if g.set.rows > 0 {
            g.cur = Some((0, 0));
        }
        g
    }
    /// Width that shows the header and the given rows of a column.
    pub fn fit(&self, c: usize, a: &Assets, rows: std::ops::Range<usize>, most: i32) -> i32 {
        let head = a.measure(&self.set.columns[c].0, Font::Bold);
        let cells = (rows.start..rows.end.min(self.set.rows)).map(|r| a.measure(&self.show(r, c).0, Font::Ui)).max().unwrap_or(0);
        (head.max(cells) + a.s(18)).clamp(a.s(44), most)
    }

    fn value(&self, row: usize, col: usize) -> Value {
        let b = self.ends.partition_point(|e| *e <= row);
        let from = if b == 0 { 0 } else { self.ends[b - 1] };
        self.set.batches[b].cols[col].get(row - from)
    }
    /// Text of a cell as shown, and whether it is NULL.
    fn show(&self, row: usize, col: usize) -> (String, bool) {
        let v = self.value(row, col);
        let mut s = match &v {
            Value::Str(s) => s.chars().take(SHOWN + 1).collect(),
            v => v.display(self.set.columns[col].1),
        };
        if s.chars().count() > SHOWN {
            s = s.chars().take(SHOWN).collect::<String>() + "…";
        }
        if s.contains(|c: char| c.is_control()) {
            s = s.replace("\r\n", " ").replace(|c: char| c.is_control(), " ");
        }
        (s, v.is_null())
    }

    pub fn head_height(a: &Assets) -> i32 {
        a.s(26)
    }
    pub fn row_height(a: &Assets) -> i32 {
        a.s(22)
    }
    pub fn visible_rows(&self, body: Rect, a: &Assets) -> usize {
        ((body.h() - Grid::head_height(a)) / Grid::row_height(a)).max(1) as usize
    }
    pub fn total_width(&self) -> i32 {
        self.widths.iter().sum::<i32>()
    }
    fn col_x(&self, c: usize, body: Rect) -> i32 {
        body.l + self.row_head - self.left + self.widths[..c].iter().sum::<i32>()
    }

    /// Selected block as rows and columns, both inclusive.
    pub fn block(&self) -> Option<(usize, usize, usize, usize)> {
        let (r, c) = self.cur?;
        let (r2, c2) = self.other;
        Some((r.min(r2), c.min(c2), r.max(r2), c.max(c2)))
    }
    pub fn select(&mut self, r: usize, c: usize, extend: bool) {
        if self.set.rows == 0 || self.widths.is_empty() {
            return;
        }
        let p = (r.min(self.set.rows - 1), c.min(self.widths.len() - 1));
        if extend && self.cur.is_some() {
            self.other = p;
        } else {
            self.cur = Some(p);
            self.other = p;
        }
    }
    pub fn select_all(&mut self) {
        self.select(0, 0, false);
        self.select(usize::MAX, usize::MAX, true);
    }
    /// Moves the active corner.
    pub fn step(&mut self, dr: isize, dc: isize, extend: bool) {
        let (r, c) = if extend { self.other } else { self.cur.map_or((0, 0), |_| self.other) };
        self.select(r.saturating_add_signed(dr), c.saturating_add_signed(dc), extend);
    }
    /// Scrolls so that the active corner is visible.
    pub fn reveal(&mut self, body: Rect, a: &Assets) {
        if self.cur.is_none() {
            return;
        }
        let (r, c) = self.other;
        let n = self.visible_rows(body, a);
        self.top = self.top.clamp((r + 1).saturating_sub(n), r);
        let x: i32 = self.widths[..c].iter().sum();
        let room = body.w() - self.row_head;
        if x < self.left {
            self.left = x;
        } else if x + self.widths[c] > self.left + room {
            self.left = (x + self.widths[c] - room).min(x);
        }
    }

    pub fn row_at(&self, y: i32, body: Rect, a: &Assets) -> usize {
        let k = (y - body.t - Grid::head_height(a)).div_euclid(Grid::row_height(a));
        self.top.saturating_add_signed(k as isize)
    }
    pub fn col_at(&self, x: i32, body: Rect) -> usize {
        let mut at = self.col_x(0, body);
        for (c, w) in self.widths.iter().enumerate() {
            at += w;
            if x < at {
                return c;
            }
        }
        self.widths.len().saturating_sub(1)
    }
    pub fn past_last_col(&self, x: i32, body: Rect) -> bool {
        x >= self.col_x(self.widths.len(), body)
    }
    /// Column whose right border is under the mouse, in the header.
    pub fn border_at(&self, x: i32, y: i32, body: Rect, a: &Assets) -> Option<usize> {
        if y < body.t || y >= body.t + Grid::head_height(a) || x < body.l + self.row_head {
            return None;
        }
        (0..self.widths.len()).rev().find(|&c| (self.col_x(c + 1, body) - x).abs() <= a.s(4))
    }

    /// The selection as tab separated text. `None` if it is unreasonably large.
    pub fn copy(&self, headers: bool) -> Option<String> {
        let (r0, c0, r1, c1) = self.block()?;
        if (r1 - r0 + 1) * (c1 - c0 + 1) > 20_000_000 {
            return None;
        }
        let one = (r0, c0) == (r1, c1) && !headers;
        // Tabs, line breaks and quotes inside values are quoted the way spreadsheets expect.
        let clean = |s: String| if !one && s.contains(['\t', '\n', '\r', '"']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s };
        let mut out = String::new();
        let mut line = |cells: &mut dyn Iterator<Item = String>| {
            let v: Vec<String> = cells.collect();
            if !out.is_empty() {
                out.push_str("\r\n");
            }
            out.push_str(&v.join("\t"));
        };
        if headers {
            line(&mut (c0..=c1).map(|c| clean(self.set.columns[c].0.clone())));
        }
        for r in r0..=r1 {
            line(&mut (c0..=c1).map(|c| clean(self.value(r, c).display(self.set.columns[c].1))));
        }
        Some(out)
    }

    pub fn paint(&self, a: &mut Assets, t: &Theme, body: Rect, focus: bool) {
        let (hh, rh) = (Grid::head_height(a), Grid::row_height(a));
        let pad = a.s(8);
        a.fill(body, t.back);
        let head = Rect { b: body.t + hh, ..body };
        let first = body.l + self.row_head;
        let rows = self.top..self.set.rows.min(self.top + ((body.h() - hh) / rh).max(0) as usize + 1);
        let end = (body.t + hh + rows.len() as i32 * rh).min(body.b);
        let block = self.block();
        // The visible columns, cut at the row header.
        for c in 0..self.widths.len() {
            let x = self.col_x(c, body);
            let col = Rect::new(x, body.t, x + self.widths[c], body.b);
            if col.r <= first || col.l >= body.r {
                continue;
            }
            let ty = self.set.columns[c].1;
            for (k, r) in rows.clone().enumerate() {
                let y = body.t + hh + k as i32 * rh;
                let cell = Rect::new(col.l, y, col.r, y + rh);
                if block.is_some_and(|(r0, c0, r1, c1)| r >= r0 && r <= r1 && c >= c0 && c <= c1) {
                    a.fill(cell, if focus { t.select } else { t.select_idle });
                }
                let (s, null) = self.show(r, c);
                let (font, color) = if null { (Font::Italic, t.dim) } else { (Font::Ui, t.text) };
                a.text(cell.inset(pad, 0), &s, font, color, if numeric(ty) { Align::Right } else { Align::Left });
                a.fill(Rect { t: cell.b - 1, ..cell }, t.line);
            }
            a.fill(Rect::new(col.r - 1, body.t + hh, col.r, end), t.line);
            a.fill(Rect { b: head.b, ..col }, t.chrome);
            a.text(Rect { b: head.b, ..col }.inset(pad, 0), &self.set.columns[c].0, Font::Bold, t.text, if numeric(ty) { Align::Right } else { Align::Left });
            a.fill(Rect::new(col.r - 1, body.t, col.r, head.b), t.border);
        }
        let used = self.col_x(self.widths.len(), body).max(first);
        a.fill(Rect { l: used, ..head }, t.chrome);
        a.fill(Rect::new(body.l, body.t, first, end), t.chrome);
        for (k, r) in rows.enumerate() {
            let y = body.t + hh + k as i32 * rh;
            a.text(Rect::new(body.l, y, first - pad, y + rh), &group(r + 1), Font::Small, t.dim, Align::Right);
        }
        a.fill(Rect::new(first - 1, body.t, first, end), t.border);
        a.fill(Rect { t: head.b - 1, ..head }, t.border);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dataarc_engine::types::{Batch, ColVec, Phys};
    use std::sync::Arc;

    #[test]
    fn copies_blocks_across_batches() {
        let batch = |rows: &[(i64, Option<&str>)]| {
            let (mut a, mut b) = (ColVec::new(Phys::Int), ColVec::new(Phys::Str));
            for (i, s) in rows {
                a.push(&Value::Int(*i));
                b.push(&s.map_or(Value::Null, |s| Value::Str(s.into())));
            }
            Batch { cols: vec![Arc::new(a), Arc::new(b)], len: rows.len(), ord: 0 }
        };
        let columns = vec![("id".to_string(), DataType::Int), ("text".to_string(), DataType::Text(None))];
        let batches = vec![batch(&[(1, Some("a")), (2, None)]), batch(&[]), batch(&[(3, Some("x\ty \"q\""))])];
        let mut g = Grid { set: ResultSet { columns, batches, rows: 3 }, ends: vec![2, 2, 3], widths: vec![50, 50], row_head: 20, top: 0, left: 0, cur: None, other: (0, 0) };
        assert_eq!(g.copy(false), None);
        g.select(1, 0, false);
        g.select(99, 99, true);
        assert_eq!(g.copy(false).unwrap(), "2\tNULL\r\n3\t\"x\ty \"\"q\"\"\"");
        g.select_all();
        assert_eq!(g.copy(true).unwrap(), "id\ttext\r\n1\ta\r\n2\tNULL\r\n3\t\"x\ty \"\"q\"\"\"");
        // A single cell is copied exactly as it is.
        g.select(2, 1, false);
        assert_eq!(g.copy(false).unwrap(), "x\ty \"q\"");
        g.step(isize::MIN / 4, -1, false);
        assert_eq!(g.cur, Some((0, 0)));
    }
}
