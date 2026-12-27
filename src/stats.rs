//! Table statistics from page samples, refreshed when a table has changed enough.

use crate::db::Table;
use crate::exec::expr::cmp_values;
use crate::sql::ast::BinOp;
use crate::storage::heap;
use crate::storage::page;
use crate::types::*;
use crate::util::*;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

pub struct ColStats {
    pub ndv: f64,
    pub null_frac: f64,
    /// Values at evenly spaced ranks, for range estimates.
    hist: Vec<Value>,
    /// Values far more frequent than average, with their share of all rows.
    common: Vec<(Value, f64)>,
}
pub struct Stats {
    pub rows: f64,
    pub cols: Vec<ColStats>,
    pages: u32,
    mods: u64,
}

const SAMPLE_PAGES: u32 = 96;

impl Stats {
    pub fn get(t: &Table) -> Result<Arc<Stats>> {
        let (pages, mods) = (t.heap.rel.npages(), t.heap.mods.load(Relaxed));
        if let Some(s) = &*t.shared.stats.lock().unwrap() {
            let grown = pages as f64 > s.pages as f64 * 1.2 + 4.0;
            // Another session may have stored newer statistics than the count read above.
            if !grown && (mods.saturating_sub(s.mods) as f64) < s.rows * 0.2 + 500.0 {
                return Ok(s.clone());
            }
        }
        let s = Arc::new(Stats::collect(t, pages, mods)?);
        *t.shared.stats.lock().unwrap() = Some(s.clone());
        Ok(s)
    }

    fn collect(t: &Table, pages: u32, mods: u64) -> Result<Stats> {
        let n = t.def.cols.len();
        let mut cols: Vec<ColVec> = t.def.cols.iter().map(|c| ColVec::new(c.ty.phys())).collect();
        let take = pages.min(SAMPLE_PAGES);
        let (mut offs, mut dead) = (Vec::new(), 0);
        for i in 0..take {
            let pno = (i as u64 * pages as u64 / take as u64) as u32;
            t.heap.with_page(pno, |p| {
                offs.clear();
                if page::kind(p) == page::K_HEAP {
                    for s in 0..page::nslots(p) {
                        match heap::tuple_at(p, s) {
                            Some(o) if r64(p, o + 8) == 0 => offs.push(o as u32),
                            Some(_) => dead += 1,
                            None => {}
                        }
                    }
                }
                for (c, v) in cols.iter_mut().enumerate() {
                    // Long text tells the optimizer nothing and is costly to collect.
                    if t.def.cols[c].ty == DataType::Text(None) && offs.iter().any(|&o| page::flags(p) & heap::F_OVERFLOW != 0 && o > 0) {
                        offs.iter().for_each(|_| v.push_null());
                    } else {
                        t.heap.decode(p, &offs, c, v)?;
                    }
                }
                Ok(())
            })?;
        }
        let sampled = if n > 0 { cols[0].len() } else { 0 };
        let scale = pages as f64 / take.max(1) as f64;
        let rows = sampled as f64 * scale;
        // After a restart the count of dead rows is unknown. The sample gives an estimate.
        if t.heap.dead.load(Relaxed) == 0 && dead as f64 * scale > 500.0 + rows * 0.1 {
            t.heap.dead.store((dead as f64 * scale) as u64, Relaxed);
        }
        Ok(Stats { rows, cols: cols.iter().map(|c| column(c, rows)).collect(), pages, mods })
    }
}

fn column(c: &ColVec, rows: f64) -> ColStats {
    let n = c.len();
    let mut idx: Vec<u32> = (0..n as u32).filter(|&i| !c.is_null(i as usize)).collect();
    match &c.data {
        Data::Int(v) => idx.sort_unstable_by_key(|&i| v[i as usize]),
        Data::Float(v) => idx.sort_unstable_by(|&a, &b| v[a as usize].total_cmp(&v[b as usize])),
        Data::Bool(v) => idx.sort_unstable_by_key(|&i| v[i as usize]),
        Data::Str(v) => idx.sort_unstable_by(|&a, &b| v.get(a as usize).cmp(v.get(b as usize))),
    }
    let k = idx.len();
    if k == 0 {
        return ColStats { ndv: 1.0, null_frac: if n > 0 { 1.0 } else { 0.0 }, hist: vec![], common: vec![] };
    }
    let same = |a: u32, b: u32| {
        let (a, b) = (a as usize, b as usize);
        match &c.data {
            Data::Int(v) => v[a] == v[b],
            Data::Float(v) => v[a] == v[b],
            Data::Bool(v) => v[a] == v[b],
            Data::Str(v) => v.get(a) == v.get(b),
        }
    };
    let (mut distinct, mut once) = (0.0, 0.0);
    let mut runs: Vec<(usize, u32)> = Vec::new();
    for r in idx.chunk_by(|a, b| same(*a, *b)) {
        distinct += 1.0;
        if r.len() == 1 {
            once += 1.0;
        }
        runs.push((r.len(), r[0]));
    }
    // Haas-Stokes estimate of the distinct count of the whole table.
    let (kf, total) = (k as f64, rows * k as f64 / n as f64);
    let ndv = (kf * distinct / (kf - once + once * kf / total.max(1.0))).clamp(distinct, total.max(distinct));
    let avg = kf / distinct;
    runs.retain(|r| r.0 as f64 > avg * 1.5 && r.0 > 2);
    runs.sort_unstable_by(|a, b| b.cmp(a));
    runs.truncate(20);
    ColStats {
        ndv,
        null_frac: 1.0 - kf / n as f64,
        hist: (0..=100.min(k - 1)).map(|i| c.get(idx[i * (k - 1) / 100.min(k - 1).max(1)] as usize)).collect(),
        common: runs.iter().map(|r| (c.get(r.1 as usize), r.0 as f64 / n as f64)).collect(),
    }
}

impl ColStats {
    /// Estimated share of rows satisfying `column op v`.
    pub fn selectivity(&self, op: BinOp, v: &Value) -> f64 {
        let nn = 1.0 - self.null_frac;
        let eq = || match self.common.iter().find(|c| c.0 == *v) {
            Some(c) => c.1,
            None => {
                let rest = nn - self.common.iter().map(|c| c.1).sum::<f64>();
                rest.max(0.0) / (self.ndv - self.common.len() as f64).max(1.0)
            }
        };
        let below = || {
            let n = self.hist.len();
            if n < 2 {
                return nn / 3.0;
            }
            let i = self.hist.partition_point(|h| cmp_values(h, v).is_lt());
            if i == 0 || i == n {
                return if i == 0 { 0.0 } else { nn };
            }
            let num = |v: &Value| match v {
                Value::Int(i) => Some(*i as f64),
                Value::Float(f) => Some(*f),
                _ => None,
            };
            let part = match (num(&self.hist[i - 1]), num(&self.hist[i]), num(v)) {
                (Some(a), Some(b), Some(x)) if b > a => (x - a) / (b - a),
                _ => 0.5,
            };
            nn * (i as f64 - 1.0 + part) / (n as f64 - 1.0)
        };
        match op {
            BinOp::Eq => eq(),
            BinOp::Ne => (nn - eq()).max(0.0),
            BinOp::Lt | BinOp::Le => below(),
            _ => (nn - below()).max(0.0),
        }
        .clamp(1e-9, 1.0)
    }
}
