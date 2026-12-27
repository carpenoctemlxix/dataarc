//! Hash, nested-loop and index joins.

use super::expr::*;
use super::{fetch, BoxOp, Cx, Op, BATCH};
use crate::plan::{Access, JoinSpec};
use crate::sql::ast::JoinKind;
use crate::storage::heap::Tid;
use crate::txn::check_cancel;
use crate::types::*;
use crate::util::*;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*};
use std::sync::Arc;

const END: u32 = u32::MAX;

/// Hashes the key columns of all rows. Values that compare equal hash equally.
pub fn hash_rows(keys: &[Arc<ColVec>], n: usize) -> Vec<u64> {
    let mut h = vec![0u64; n];
    let seed = Seed::get();
    for (k, c) in keys.iter().enumerate() {
        let before = if k > 0 && !c.nulls.is_empty() { h.clone() } else { vec![] };
        let mut put = |i: usize, x: u64| h[i] = if k == 0 { x } else { hash_combine(h[i], x) };
        match &c.data {
            Data::Int(v) => v.iter().enumerate().for_each(|(i, x)| put(i, seed.u64(*x as u64))),
            Data::Float(v) => v.iter().enumerate().for_each(|(i, x)| put(i, seed.u64((x + 0.0).to_bits()))),
            Data::Bool(v) => v.iter().enumerate().for_each(|(i, x)| put(i, seed.u64(*x as u64))),
            Data::Str(v) => (0..n).for_each(|i| put(i, seed.bytes(v.get(i)))),
        }
        if !c.nulls.is_empty() {
            // Whatever lies underneath a NULL must not influence the hash.
            for i in (0..n).filter(|&i| c.nulls[i]) {
                h[i] = if k == 0 { 1 } else { hash_combine(before[i], 1) };
            }
        }
    }
    h
}

/// Compares two values; NULL equals NULL.
#[inline(always)]
pub fn eq_at(a: &ColVec, i: usize, b: &ColVec, j: usize) -> bool {
    let (x, y) = (a.is_null(i), b.is_null(j));
    if x || y {
        return x && y;
    }
    match (&a.data, &b.data) {
        (Data::Int(a), Data::Int(b)) => a[i] == b[j],
        (Data::Float(a), Data::Float(b)) => a[i] == b[j],
        (Data::Bool(a), Data::Bool(b)) => a[i] == b[j],
        (Data::Str(a), Data::Str(b)) => a.get(i) == b.get(j),
        _ => false,
    }
}

/// The build side: rows in columns, chained by hash bucket.
pub struct JoinTable {
    rows: Batch,
    keys: Vec<Arc<ColVec>>,
    heads: Vec<AtomicU32>,
    next: Vec<AtomicU32>,
    hashes: Vec<u64>,
    /// For full joins: which rows have found a partner.
    matched: Vec<AtomicBool>,
}
impl JoinTable {
    pub fn build(types: &[DataType], batches: Vec<Batch>, keys: &[Ex], kind: JoinKind, cx: &Cx) -> Result<JoinTable> {
        let phys: Vec<Phys> = types.iter().map(|t| t.phys()).collect();
        let rows = Batch::concat(&phys, &batches);
        let n = rows.len;
        if n >= END as usize {
            return err!(Data, "the hash side of a join has too many rows");
        }
        let keys: Vec<Arc<ColVec>> = keys.iter().map(|k| k.eval_vec(&rows, Some(cx))).collect::<Result<_>>()?;
        let hashes = hash_rows(&keys, n);
        let size = (n * 2).next_power_of_two().max(16);
        let t = JoinTable {
            heads: (0..size).map(|_| AtomicU32::new(END)).collect(),
            next: (0..n).map(|_| AtomicU32::new(END)).collect(),
            matched: if kind == JoinKind::Full { (0..n).map(|_| AtomicBool::new(false)).collect() } else { vec![] },
            rows,
            keys,
            hashes,
        };
        let insert = |r: std::ops::Range<usize>| {
            // Backwards, so chains list rows in their original order.
            for i in r.rev() {
                if !t.keys.iter().any(|k| k.is_null(i)) {
                    let old = t.heads[t.hashes[i] as usize & (size - 1)].swap(i as u32, Relaxed);
                    t.next[i].store(old, Relaxed);
                }
            }
        };
        if n < 50_000 || cx.workers <= 1 {
            insert(0..n);
        } else {
            let at = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..cx.workers {
                    s.spawn(|| loop {
                        let i = at.fetch_add(16_384, Relaxed);
                        if i >= n {
                            break;
                        }
                        insert(i..(i + 16_384).min(n));
                    });
                }
            });
        }
        Ok(t)
    }
}

/// Picks rows, reusing the column as it is when every row is taken in order.
fn pick(c: &Arc<ColVec>, idx: &[u32], identity: bool) -> Arc<ColVec> {
    if identity { c.clone() } else { Arc::new(c.gather(idx)) }
}

/// Applies the residual conditions to candidate pairs and builds the output rows.
fn emit(j: &JoinSpec, l: &Batch, r: &Batch, mut li: Vec<u32>, mut ri: Vec<u32>, matched: Option<&mut [bool]>, cx: &Cx) -> Result<(Batch, Vec<u32>)> {
    let nl = l.cols.len();
    if !j.residual.is_empty() && !li.is_empty() {
        let mut need = Vec::new();
        j.residual.iter().for_each(|e| e.cols(&mut need));
        for cond in &j.residual {
            if li.is_empty() {
                break;
            }
            let empty = Arc::new(ColVec::new(Phys::Int));
            let cols = (0..nl + r.cols.len())
                .map(|c| {
                    if !need.contains(&(c as u32)) {
                        empty.clone()
                    } else if c < nl {
                        Arc::new(l.cols[c].gather(&li))
                    } else {
                        Arc::new(r.cols[c - nl].gather(&ri))
                    }
                })
                .collect();
            let v = cond.eval_vec(&Batch { cols, len: li.len(), ord: 0 }, Some(cx))?;
            let keep = true_rows(&v);
            if keep.len() < li.len() {
                li = keep.iter().map(|&k| li[k as usize]).collect();
                ri = keep.iter().map(|&k| ri[k as usize]).collect();
            }
        }
    }
    if let Some(m) = matched {
        li.iter().for_each(|&i| m[i as usize] = true);
    }
    let same = |idx: &[u32], n: usize| idx.len() == n && idx.iter().enumerate().all(|(i, x)| i as u32 == *x);
    let (il, ir) = (same(&li, l.len), same(&ri, r.len));
    let cols = j.out.iter().map(|&c| if c < nl { pick(&l.cols[c], &li, il) } else { pick(&r.cols[c - nl], &ri, ir) }).collect();
    Ok((Batch { cols, len: li.len(), ord: l.ord }, ri))
}

/// Left rows without a partner, padded with NULLs on the right.
fn unmatched(j: &JoinSpec, l: &Batch, right: &[Phys], matched: &[bool]) -> Batch {
    let idx: Vec<u32> = (0..l.len as u32).filter(|&i| !matched[i as usize]).collect();
    let nl = l.cols.len();
    let cols = j
        .out
        .iter()
        .map(|&c| if c < nl { Arc::new(l.cols[c].gather(&idx)) } else { Arc::new(ColVec::constant(&Value::Null, right[c - nl], idx.len())) })
        .collect();
    Batch { cols, len: idx.len(), ord: l.ord }
}

/// The left batch being joined, and how far it has come.
struct Current {
    b: Batch,
    keys: Vec<Arc<ColVec>>,
    hashes: Vec<u64>,
    row: usize,
    /// Next candidate for `row`; meaningful only once `started`.
    at: u32,
    started: bool,
    matched: Vec<bool>,
}

pub struct HashProbe<'a> {
    input: BoxOp<'a>,
    left: Vec<Phys>,
    right: Vec<Phys>,
    keys: &'a [Ex],
    t: &'a JoinTable,
    j: &'a JoinSpec,
    cx: &'a Cx<'a>,
    cur: Option<Current>,
    done: bool,
}
impl<'a> HashProbe<'a> {
    pub fn new(input: BoxOp<'a>, left: &[DataType], keys: &'a [Ex], t: &'a JoinTable, j: &'a JoinSpec, cx: &'a Cx<'a>) -> Self {
        HashProbe {
            input,
            left: left.iter().map(|t| t.phys()).collect(),
            right: t.rows.cols.iter().map(|c| c.phys()).collect(),
            keys,
            t,
            j,
            cx,
            cur: None,
            done: false,
        }
    }
}
impl Op for HashProbe<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        let t = self.t;
        let mask = t.heads.len() - 1;
        loop {
            check_cancel(self.cx.cancel)?;
            if self.done {
                return Ok(None);
            }
            if self.cur.is_none() {
                let Some(b) = self.input.next()? else {
                    self.done = true;
                    if self.j.kind != JoinKind::Full {
                        return Ok(None);
                    }
                    // Finally the right rows nobody asked for.
                    let idx: Vec<u32> = (0..t.rows.len as u32).filter(|&i| !t.matched[i as usize].load(Relaxed)).collect();
                    let nl = self.left.len();
                    let cols = self
                        .j
                        .out
                        .iter()
                        .map(|&c| {
                            if c < nl {
                                Arc::new(ColVec::constant(&Value::Null, self.left[c], idx.len()))
                            } else {
                                Arc::new(t.rows.cols[c - nl].gather(&idx))
                            }
                        })
                        .collect();
                    return Ok(Some(Batch { cols, len: idx.len(), ord: u64::MAX }));
                };
                let keys: Vec<Arc<ColVec>> = self.keys.iter().map(|k| k.eval_vec(&b, Some(self.cx))).collect::<Result<_>>()?;
                let hashes = hash_rows(&keys, b.len);
                let matched = if self.j.kind == JoinKind::Inner { vec![] } else { vec![false; b.len] };
                self.cur = Some(Current { b, keys, hashes, row: 0, at: END, started: false, matched });
            }
            let c = self.cur.as_mut().unwrap();
            let n = c.b.len;
            let (mut li, mut ri) = (Vec::with_capacity(n), Vec::with_capacity(n));
            let int = match (&c.keys[..], &t.keys[..]) {
                ([a], [b]) => match (&a.data, &b.data) {
                    (Data::Int(a), Data::Int(b)) => Some((a, b)),
                    _ => None,
                },
                _ => None,
            };
            let any_null = c.keys.iter().any(|k| !k.nulls.is_empty());
            while c.row < n && li.len() < BATCH * 4 {
                let i = c.row;
                if !c.started {
                    c.at = if any_null && c.keys.iter().any(|k| k.is_null(i)) { END } else { t.heads[c.hashes[i] as usize & mask].load(Relaxed) };
                    c.started = true;
                }
                while c.at != END && li.len() < BATCH * 4 {
                    let k = c.at as usize;
                    let hit = match int {
                        Some((a, b)) => a[i] == b[k],
                        None => t.hashes[k] == c.hashes[i] && c.keys.iter().zip(&t.keys).all(|(a, b)| eq_at(a, i, b, k)),
                    };
                    if hit {
                        li.push(i as u32);
                        ri.push(k as u32);
                    }
                    c.at = t.next[k].load(Relaxed);
                }
                if c.at == END {
                    c.row += 1;
                    c.started = false;
                }
            }
            let end = c.row >= n;
            let m = if c.matched.is_empty() { None } else { Some(&mut c.matched[..]) };
            let (mut out, ri) = emit(self.j, &c.b, &t.rows, li, ri, m, self.cx)?;
            if self.j.kind == JoinKind::Full {
                ri.iter().for_each(|&i| t.matched[i as usize].store(true, Relaxed));
            }
            if end {
                let c = self.cur.take().unwrap();
                if self.j.kind != JoinKind::Inner {
                    out = join_batches(out, unmatched(self.j, &c.b, &self.right, &c.matched));
                }
            }
            if out.len > 0 {
                return Ok(Some(out));
            }
        }
    }
}

fn join_batches(a: Batch, b: Batch) -> Batch {
    if b.len == 0 {
        return a;
    }
    if a.len == 0 {
        return b;
    }
    let phys: Vec<Phys> = a.cols.iter().map(|c| c.phys()).collect();
    Batch { ord: a.ord, ..Batch::concat(&phys, &[a, b]) }
}

pub struct LoopProbe<'a> {
    input: BoxOp<'a>,
    left: Vec<Phys>,
    right: Vec<Phys>,
    t: &'a Batch,
    j: &'a JoinSpec,
    cx: &'a Cx<'a>,
    /// Left batch, left row, right row, left rows with a partner.
    cur: Option<(Batch, usize, usize, Vec<bool>)>,
    hit: Vec<bool>,
    done: bool,
}
impl<'a> LoopProbe<'a> {
    pub fn new(input: BoxOp<'a>, left: &[DataType], right: &[DataType], t: &'a Batch, j: &'a JoinSpec, cx: &'a Cx<'a>) -> Self {
        LoopProbe {
            input,
            left: left.iter().map(|t| t.phys()).collect(),
            right: right.iter().map(|t| t.phys()).collect(),
            t,
            j,
            cx,
            cur: None,
            hit: vec![false; if j.kind == JoinKind::Full { t.len } else { 0 }],
            done: false,
        }
    }
}
impl Op for LoopProbe<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        loop {
            check_cancel(self.cx.cancel)?;
            if self.done {
                return Ok(None);
            }
            if self.cur.is_none() {
                let Some(b) = self.input.next()? else {
                    self.done = true;
                    if self.j.kind != JoinKind::Full {
                        return Ok(None);
                    }
                    // Mirror image of the padding for left rows.
                    let nl = self.left.len();
                    let nr = self.t.cols.len();
                    let out = self.j.out.iter().map(|&c| if c < nl { c + nr } else { c - nl }).collect();
                    let j = JoinSpec { out, ..self.j.clone() };
                    return Ok(Some(unmatched(&j, self.t, &self.left, &self.hit)));
                };
                let m = vec![false; b.len];
                self.cur = Some((b, 0, 0, m));
            }
            let (b, i, k, m) = self.cur.as_mut().unwrap();
            let nr = self.t.len;
            let (mut li, mut ri) = (Vec::new(), Vec::new());
            while *i < b.len && li.len() < BATCH * 4 {
                let take = (nr - *k).min(BATCH * 4 - li.len());
                li.resize(li.len() + take, *i as u32);
                ri.extend(*k as u32..(*k + take) as u32);
                *k += take;
                if *k == nr {
                    *i += 1;
                    *k = 0;
                }
            }
            let end = *i >= b.len;
            let (mut out, ri) = emit(self.j, b, self.t, li, ri, Some(m), self.cx)?;
            if self.j.kind == JoinKind::Full {
                ri.iter().for_each(|&i| self.hit[i as usize] = true);
            }
            if end {
                let (b, _, _, m) = self.cur.take().unwrap();
                if self.j.kind != JoinKind::Inner {
                    out = join_batches(out, unmatched(self.j, &b, &self.right, &m));
                }
            }
            if out.len > 0 {
                return Ok(Some(out));
            }
        }
    }
}

pub struct IndexProbe<'a> {
    input: BoxOp<'a>,
    a: &'a Access,
    index: usize,
    keys: &'a [Ex],
    j: &'a JoinSpec,
    cx: &'a Cx<'a>,
    cur: Option<(Batch, usize)>,
}
impl<'a> IndexProbe<'a> {
    pub fn new(input: BoxOp<'a>, a: &'a Access, index: usize, keys: &'a [Ex], j: &'a JoinSpec, cx: &'a Cx<'a>) -> Self {
        IndexProbe { input, a, index, keys, j, cx, cur: None }
    }
}
impl Op for IndexProbe<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        loop {
            check_cancel(self.cx.cancel)?;
            if self.cur.is_none() {
                match self.input.next()? {
                    Some(b) => self.cur = Some((b, 0)),
                    None => return Ok(None),
                }
            }
            // Short slices keep the output of one step bounded.
            let (b, at) = self.cur.as_mut().unwrap();
            let to = (*at + 1024).min(b.len);
            let l = b.slice(*at, to);
            *at = to;
            if to == b.len {
                self.cur = None;
            }
            let keys: Vec<Arc<ColVec>> = self.keys.iter().map(|k| k.eval_vec(&l, Some(self.cx))).collect::<Result<_>>()?;
            let tree = &self.a.table.indexes[self.index].tree;
            let (mut li, mut tids): (Vec<u32>, Vec<Tid>) = (Vec::new(), Vec::new());
            let mut k = Vec::new();
            for i in 0..l.len {
                if keys.iter().any(|c| c.is_null(i)) {
                    continue;
                }
                k.clear();
                keys.iter().for_each(|c| encode_key(&mut k, c, i));
                tids.extend(tree.lookup(&k)?);
                li.resize(tids.len(), i as u32);
            }
            let (r, kept) = fetch(self.a, &tids, self.cx)?;
            let li = kept.iter().map(|&k| li[k as usize]).collect();
            let ri = (0..r.len as u32).collect();
            let mut m = vec![false; l.len];
            let (mut out, _) = emit(self.j, &l, &r, li, ri, Some(&mut m), self.cx)?;
            if self.j.kind == JoinKind::Left {
                let right: Vec<Phys> = r.cols.iter().map(|c| c.phys()).collect();
                out = join_batches(out, unmatched(self.j, &l, &right, &m));
            }
            if out.len > 0 {
                return Ok(Some(out));
            }
        }
    }
}
