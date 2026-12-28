//! Query execution.
//!
//! Operators pull batches of column vectors from their inputs. A pipeline that starts
//! with a table scan can be instantiated once per worker: all instances share a counter
//! that hands out page ranges, and the hash tables they probe. Aggregation, sorting and
//! result collection combine what the workers produce.

pub mod agg;
pub mod dml;
pub mod expr;
pub mod foreign;
pub mod join;
pub mod sort;
pub mod window;

use crate::db::Database;
use crate::plan::*;
use crate::storage::btree::Cursor;
use crate::storage::heap::{self, Heap, Tid};
use crate::txn::{check_cancel, Snapshot};
use crate::types::*;
use crate::util::*;
use expr::*;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};

/// Rows per batch, roughly.
pub const BATCH: usize = 4096;
/// Pages handed to a worker at a time.
const MORSEL: u32 = 32;
/// Tables smaller than this are scanned by one thread.
const PARALLEL_PAGES: u32 = 128;

/// Everything a running statement needs.
#[derive(Clone)]
pub struct Cx<'a> {
    pub db: &'a Database,
    pub snap: &'a Snapshot,
    pub cancel: &'a AtomicBool,
    pub params: Vec<Value>,
    pub subs: &'a SubCache,
    /// Statement time, in microseconds since the epoch.
    pub now: i64,
    pub workers: usize,
}

pub trait Op: Send {
    fn next(&mut self) -> Result<Option<Batch>>;
}
type BoxOp<'a> = Box<dyn Op + 'a>;

/// State shared by all instances of a pipeline, keyed by plan node address.
#[derive(Default)]
struct Shared {
    map: FastMap<usize, Node1>,
}
enum Node1 {
    Pages(AtomicU32, u32),
    Series(AtomicI64, i64, i64, i64),
    Join(join::JoinTable),
    Rows(Batch),
}
fn addr(p: &Plan) -> usize {
    p as *const Plan as usize
}
impl Shared {
    fn get(&self, p: &Plan) -> &Node1 {
        &self.map[&addr(p)]
    }
}

fn series_args(a: &[Ex], cx: &Cx) -> Result<Option<(i64, i64, i64)>> {
    let mut v = [0, 0, 1];
    for (i, e) in a.iter().enumerate() {
        match e.eval_const(Some(cx))? {
            Value::Int(x) => v[i] = x,
            _ => return Ok(None),
        }
    }
    if v[2] == 0 {
        return err!(Data, "generate_series step must not be zero");
    }
    // Number of values, computed wide to survive extreme bounds.
    let n = (v[1] as i128 - v[0] as i128) / v[2] as i128;
    let n = if (v[1] >= v[0]) == (v[2] > 0) || v[0] == v[1] { n + 1 } else { 0 };
    Ok(Some((v[0], v[2], n.min(i64::MAX as i128) as i64)))
}

/// Whether several workers can share this pipeline, and whether that is worthwhile.
fn parallel(p: &Plan) -> bool {
    match &p.node {
        Node::Scan(a) => a.table.heap.rel.npages() >= PARALLEL_PAGES,
        Node::Series(_) => p.rows > 100_000.0,
        Node::Filter(i, _) => parallel(i),
        Node::Project(i, _) => parallel(i),
        Node::HashJoin { l, j, .. } | Node::LoopJoin { l, j, .. } => j.kind != crate::sql::ast::JoinKind::Full && parallel(l),
        Node::IndexJoin { l, .. } => parallel(l),
        _ => false,
    }
}

/// Runs everything that has to be complete before the pipeline starts.
fn prepare(p: &Plan, cx: &Cx, sh: &mut Shared) -> Result<()> {
    for s in p.subqueries() {
        if s.params.is_empty() {
            once(s, cx)?;
        }
    }
    match &p.node {
        Node::Scan(a) => {
            sh.map.insert(addr(p), Node1::Pages(AtomicU32::new(0), a.table.heap.rel.npages()));
        }
        Node::Series(a) => {
            let (from, step, n) = series_args(a, cx)?.unwrap_or((0, 1, 0));
            sh.map.insert(addr(p), Node1::Series(AtomicI64::new(0), from, step, n));
        }
        Node::Filter(i, _) | Node::Project(i, _) | Node::Limit { input: i, .. } => prepare(i, cx, sh)?,
        Node::HashJoin { l, r, rk, j, .. } => {
            let rows = collect(r, cx)?;
            let t = join::JoinTable::build(&r.types, rows, rk, j.kind, cx)?;
            sh.map.insert(addr(p), Node1::Join(t));
            prepare(l, cx, sh)?;
        }
        Node::LoopJoin { l, r, .. } => {
            let rows = collect(r, cx)?;
            let phys: Vec<Phys> = r.types.iter().map(|t| t.phys()).collect();
            sh.map.insert(addr(p), Node1::Rows(Batch::concat(&phys, &rows)));
            prepare(l, cx, sh)?;
        }
        Node::IndexJoin { l, .. } => prepare(l, cx, sh)?,
        _ => {}
    }
    Ok(())
}

fn build<'a>(p: &'a Plan, cx: &'a Cx<'a>, sh: &'a Shared) -> Result<BoxOp<'a>> {
    Ok(match &p.node {
        Node::Scan(a) => {
            let Node1::Pages(next, n) = sh.get(p) else { unreachable!() };
            Box::new(Scan { a, next, n: *n, cx, offs: vec![], slots: vec![] })
        }
        Node::Series(_) => {
            let Node1::Series(next, from, step, n) = sh.get(p) else { unreachable!() };
            Box::new(Series { next, from: *from, step: *step, n: *n })
        }
        Node::Index { a, index, bounds, ordered, desc } => Box::new(IndexScan::open(a, *index, bounds, *ordered, *desc, cx)?),
        Node::Values(rows) => Box::new(Once(Some(values(rows, &p.types, cx)?))),
        Node::Count(t) => Box::new(Once(Some(count(t, cx)?))),
        Node::Filter(i, c) => Box::new(Filter { input: build(i, cx, sh)?, c, cx }),
        Node::Project(i, e) => Box::new(Project { input: build(i, cx, sh)?, e, cx }),
        Node::HashJoin { l, lk, j, .. } => {
            let Node1::Join(t) = sh.get(p) else { unreachable!() };
            Box::new(join::HashProbe::new(build(l, cx, sh)?, &l.types, lk, t, j, cx))
        }
        Node::LoopJoin { l, r, j } => {
            let Node1::Rows(t) = sh.get(p) else { unreachable!() };
            Box::new(join::LoopProbe::new(build(l, cx, sh)?, &l.types, &r.types, t, j, cx))
        }
        Node::IndexJoin { l, a, index, keys, j } => Box::new(join::IndexProbe::new(build(l, cx, sh)?, a, *index, keys, j, cx)),
        Node::Limit { input, limit, offset } => Box::new(Limit {
            input: build(input, cx, sh)?,
            skip: limit_value(offset, cx)?.unwrap_or(0),
            left: limit_value(limit, cx)?.unwrap_or(usize::MAX),
        }),
        Node::Agg { .. } | Node::Window { .. } | Node::Sort { .. } | Node::SetOp { .. } => Box::new(Lazy { p, cx, out: None }),
        Node::Union(v) => Box::new(Union { parts: v.iter(), cur: vec![].into_iter(), cx }),
    })
}

pub fn limit_value(e: &Option<Ex>, cx: &Cx) -> Result<Option<usize>> {
    match e.as_ref().map(|e| e.eval_const(Some(cx))).transpose()? {
        Some(Value::Int(i)) if i >= 0 => Ok(Some(i as usize)),
        Some(Value::Int(_)) => err!(Data, "LIMIT and OFFSET must not be negative"),
        _ => Ok(None),
    }
}

/// Runs a pipeline, in parallel where possible. Each worker folds its batches into a
/// state of its own; the states are returned.
pub fn run<L: Send>(p: &Plan, cx: &Cx, init: impl Fn() -> L + Sync, each: impl Fn(&mut L, Batch) -> Result<()> + Sync) -> Result<Vec<L>> {
    let mut sh = Shared::default();
    prepare(p, cx, &mut sh)?;
    let one = || -> Result<L> {
        let mut st = init();
        let mut op = build(p, cx, &sh)?;
        while let Some(b) = op.next()? {
            check_cancel(cx.cancel)?;
            if b.len > 0 {
                each(&mut st, b)?;
            }
        }
        Ok(st)
    };
    if cx.workers <= 1 || !parallel(p) {
        return Ok(vec![one()?]);
    }
    std::thread::scope(|s| {
        // Work is handed out in morsels, so any number of workers finishes it.
        let h: Vec<_> = (0..cx.workers).map_while(|_| std::thread::Builder::new().stack_size(16 << 20).spawn_scoped(s, one).ok()).collect();
        if h.is_empty() {
            return Ok(vec![one()?]);
        }
        h.into_iter().map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    })
}

/// Runs a plan to completion. Rows come back in the order of the driving scan.
pub fn collect(p: &Plan, cx: &Cx) -> Result<Vec<Batch>> {
    match &p.node {
        Node::Agg { input, keys, aggs } => return agg::run(input, keys, aggs, cx),
        Node::Window { input, partition, order, calls } => return window::run(input, partition, order, calls, cx),
        Node::Sort { input, keys, limit, offset } => return sort::run(input, keys, limit, offset, cx),
        Node::SetOp { op, all, l, r } => return set_op(*op, *all, l, r, cx),
        // Projecting a materialized result keeps its order, so there is nothing to merge.
        _ => {}
    }
    let mut v: Vec<Batch> = run(p, cx, Vec::new, |v: &mut Vec<Batch>, b| {
        v.push(b);
        Ok(())
    })?
    .into_iter()
    .flatten()
    .collect();
    if parallel(p) {
        v.sort_by_key(|b| b.ord);
    }
    Ok(v)
}

// ---------------------------------------------------------------- operators

struct Once(Option<Batch>);
impl Op for Once {
    fn next(&mut self) -> Result<Option<Batch>> {
        Ok(self.0.take())
    }
}

/// Computes a blocking operator when first asked.
struct Lazy<'a> {
    p: &'a Plan,
    cx: &'a Cx<'a>,
    out: Option<std::vec::IntoIter<Batch>>,
}
impl Op for Lazy<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        if self.out.is_none() {
            self.out = Some(collect(self.p, self.cx)?.into_iter());
        }
        Ok(self.out.as_mut().unwrap().next())
    }
}

struct Union<'a> {
    parts: std::slice::Iter<'a, Plan>,
    cur: std::vec::IntoIter<Batch>,
    cx: &'a Cx<'a>,
}
impl Op for Union<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        loop {
            if let Some(b) = self.cur.next() {
                return Ok(Some(b));
            }
            match self.parts.next() {
                Some(p) => self.cur = collect(p, self.cx)?.into_iter(),
                None => return Ok(None),
            }
        }
    }
}

struct Series<'a> {
    next: &'a AtomicI64,
    from: i64,
    step: i64,
    n: i64,
}
impl Op for Series<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        if self.next.load(Relaxed) >= self.n {
            return Ok(None);
        }
        let i = self.next.fetch_add(BATCH as i64, Relaxed);
        if i >= self.n {
            return Ok(None);
        }
        let v: Vec<i64> = (i..(i.saturating_add(BATCH as i64)).min(self.n)).map(|k| self.from.wrapping_add(k.wrapping_mul(self.step))).collect();
        Ok(Some(Batch { len: v.len(), cols: vec![Arc::new(ColVec { data: Data::Int(v), nulls: vec![] })], ord: i as u64 }))
    }
}

struct Filter<'a> {
    input: BoxOp<'a>,
    c: &'a [Ex],
    cx: &'a Cx<'a>,
}
impl Op for Filter<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        while let Some(b) = self.input.next()? {
            let b = filter(self.c, b, self.cx)?;
            if b.len > 0 {
                return Ok(Some(b));
            }
            check_cancel(self.cx.cancel)?;
        }
        Ok(None)
    }
}

struct Project<'a> {
    input: BoxOp<'a>,
    e: &'a [Ex],
    cx: &'a Cx<'a>,
}
impl Op for Project<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        let Some(b) = self.input.next()? else { return Ok(None) };
        let cols = self.e.iter().map(|e| e.eval_vec(&b, Some(self.cx))).collect::<Result<_>>()?;
        Ok(Some(Batch { cols, len: b.len, ord: b.ord }))
    }
}

struct Limit<'a> {
    input: BoxOp<'a>,
    skip: usize,
    left: usize,
}
impl Op for Limit<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        while self.left > 0 {
            let Some(b) = self.input.next()? else { return Ok(None) };
            if self.skip >= b.len {
                self.skip -= b.len;
                continue;
            }
            let from = std::mem::take(&mut self.skip);
            let to = b.len.min(from.saturating_add(self.left));
            self.left -= to - from;
            return Ok(Some(b.slice(from, to)));
        }
        Ok(None)
    }
}

fn values(rows: &[Vec<Ex>], types: &[DataType], cx: &Cx) -> Result<Batch> {
    let mut cols: Vec<ColVec> = types.iter().map(|t| ColVec::new(t.phys())).collect();
    for r in rows {
        for (c, e) in cols.iter_mut().zip(r) {
            match e.as_const() {
                Some(v) => c.push(v),
                None => c.push(&e.eval_const(Some(cx))?),
            }
        }
    }
    Ok(Batch { cols: cols.into_iter().map(Arc::new).collect(), len: rows.len(), ord: 0 })
}

fn count(t: &crate::db::Table, cx: &Cx) -> Result<Batch> {
    let n = t.heap.rel.npages();
    let next = AtomicU32::new(0);
    let work = || -> Result<i64> {
        let (mut c, mut tmp) = (0, Vec::new());
        loop {
            let from = next.fetch_add(256, Relaxed);
            if from >= n {
                return Ok(c);
            }
            check_cancel(cx.cancel)?;
            for p in from..(from + 256).min(n) {
                c += t.heap.count_page(p, cx.snap, &mut tmp)? as i64;
            }
        }
    };
    let total = if n < 2048 || cx.workers <= 1 {
        work()?
    } else {
        std::thread::scope(|s| {
            let h: Vec<_> = (0..cx.workers).map(|_| s.spawn(work)).collect();
            h.into_iter().map(|h| h.join().unwrap()).sum::<Result<i64>>()
        })?
    };
    Ok(Batch { cols: vec![Arc::new(ColVec { data: Data::Int(vec![total]), nulls: vec![] })], len: 1, ord: 0 })
}

/// Empty output columns for an access; the TID column comes out as an integer.
fn access_cols(a: &Access) -> (Vec<ColVec>, Option<usize>) {
    let n = a.table.def.cols.len();
    let v = a.cols.iter().map(|&c| ColVec::new(if c == n { Phys::Int } else { a.table.def.cols[c].ty.phys() })).collect();
    (v, a.cols.iter().position(|&c| c == n))
}

struct Scan<'a> {
    a: &'a Access,
    next: &'a AtomicU32,
    n: u32,
    cx: &'a Cx<'a>,
    offs: Vec<u32>,
    slots: Vec<u16>,
}
impl Op for Scan<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        let h = &self.a.table.heap;
        loop {
            check_cancel(self.cx.cancel)?;
            if self.next.load(Relaxed) >= self.n {
                return Ok(None);
            }
            let from = self.next.fetch_add(MORSEL, Relaxed);
            if from >= self.n {
                return Ok(None);
            }
            let (mut out, tid) = access_cols(self.a);
            let mut len = 0;
            for pno in from..(from + MORSEL).min(self.n) {
                let (offs, slots) = (&mut self.offs, &mut self.slots);
                h.with_page(pno, |p| {
                    Heap::visible(p, self.cx.snap, offs, tid.map(|_| &mut *slots));
                    for pr in &self.a.preds {
                        if offs.is_empty() {
                            return Ok(());
                        }
                        h.filter(p, pr, offs, tid.map(|_| &mut *slots))?;
                    }
                    len += offs.len();
                    for (i, &c) in self.a.cols.iter().enumerate() {
                        if Some(i) == tid {
                            let Data::Int(v) = &mut out[i].data else { unreachable!() };
                            v.extend(slots.iter().map(|&s| heap::tid(pno, s as usize) as i64));
                        } else {
                            if pno == from {
                                // The first page predicts the size of the rest.
                                reserve(&mut out[i], offs.len() * MORSEL as usize);
                            }
                            h.decode(p, offs, c, &mut out[i])?;
                        }
                    }
                    Ok(())
                })?;
            }
            if len == 0 {
                continue;
            }
            let b = Batch { cols: out.into_iter().map(Arc::new).collect(), len, ord: from as u64 };
            let b = if self.a.filter.is_empty() { b } else { filter(&self.a.filter, b, self.cx)? };
            if b.len > 0 {
                return Ok(Some(b));
            }
        }
    }
}
fn reserve(c: &mut ColVec, n: usize) {
    match &mut c.data {
        Data::Int(v) => v.reserve(n),
        Data::Float(v) => v.reserve(n),
        Data::Bool(v) => v.reserve(n),
        Data::Str(v) => v.off.reserve(n),
    }
}

/// Fetches rows by TID and applies the access filters. Also returns, for each row, its
/// position in `tids`.
fn fetch(a: &Access, tids: &[Tid], cx: &Cx) -> Result<(Batch, Vec<u32>)> {
    let (mut out, tid) = access_cols(a);
    let mut kept = Vec::with_capacity(tids.len());
    match tid {
        None => a.table.heap.fetch(tids, cx.snap, &a.preds, &a.cols, &mut out, &mut kept)?,
        Some(t) => {
            // The TID column sorts last, because its id follows those of all others.
            a.table.heap.fetch(tids, cx.snap, &a.preds, &a.cols[..t], &mut out[..t], &mut kept)?;
            let Data::Int(v) = &mut out[t].data else { unreachable!() };
            v.extend(kept.iter().map(|&k| tids[k as usize] as i64));
        }
    }
    let mut b = Batch { cols: out.into_iter().map(Arc::new).collect(), len: kept.len(), ord: 0 };
    for f in &a.filter {
        if b.len == 0 {
            break;
        }
        let v = f.eval_vec(&b, Some(cx))?;
        let idx = true_rows(&v);
        if idx.len() < b.len {
            b = b.gather(&idx);
            kept = idx.iter().map(|&i| kept[i as usize]).collect();
        }
    }
    Ok((b, kept))
}

struct IndexScan<'a> {
    a: &'a Access,
    index: usize,
    cursors: std::vec::IntoIter<Cursor>,
    cur: Option<Cursor>,
    ordered: bool,
    want: usize,
    tids: Vec<Tid>,
    at: usize,
    cx: &'a Cx<'a>,
}
impl<'a> IndexScan<'a> {
    fn open(a: &'a Access, index: usize, b: &Bounds, ordered: bool, desc: bool, cx: &'a Cx<'a>) -> Result<IndexScan<'a>> {
        let mut cursors = Vec::new();
        let mut prefix = Vec::new();
        let mut possible = true;
        for e in &b.eq {
            let v = e.eval_const(Some(cx))?;
            possible &= !v.is_null();
            encode_key_value(&mut prefix, &v);
        }
        let mut bound = |e: &Option<(Ex, bool)>| -> Result<Option<(Vec<u8>, bool)>> {
            let Some((e, inc)) = e else { return Ok(None) };
            let v = e.eval_const(Some(cx))?;
            possible &= !v.is_null();
            let mut k = prefix.clone();
            encode_key_value(&mut k, &v);
            Ok(Some((k, *inc)))
        };
        let (lo, hi) = (bound(&b.lo)?, bound(&b.hi)?);
        if let Some(set) = &b.points {
            for v in &set.vals {
                let mut k = Vec::new();
                encode_key_value(&mut k, v);
                let hi = successor(&k);
                cursors.push(Cursor::new(k, hi, false));
            }
        } else if possible {
            let end = hi.is_some();
            let lo = match lo {
                Some((k, true)) => Some(k),
                Some((k, false)) => successor(&k),
                None if end => {
                    // An upper bound alone must not let NULLs in; they sort first.
                    let mut k = prefix.clone();
                    k.push(1);
                    Some(k)
                }
                None => Some(prefix.clone()),
            };
            let hi = match hi {
                Some((k, false)) => Some(k),
                Some((k, true)) => successor(&k),
                None => successor(&prefix),
            };
            if let Some(lo) = lo {
                cursors.push(Cursor::new(lo, hi, desc));
            }
        }
        let mut cursors = cursors.into_iter();
        let cur = cursors.next();
        Ok(IndexScan { a, index, cursors, cur, ordered, want: 64, tids: vec![], at: 0, cx })
    }
}
impl Op for IndexScan<'_> {
    fn next(&mut self) -> Result<Option<Batch>> {
        let tree = &self.a.table.indexes[self.index].tree;
        loop {
            check_cancel(self.cx.cancel)?;
            while self.tids.len() - self.at < self.want {
                let Some(c) = &mut self.cur else { break };
                if self.at > 0 {
                    self.tids.drain(..self.at);
                    self.at = 0;
                }
                if !c.next(tree, &mut self.tids)? {
                    self.cur = self.cursors.next();
                }
            }
            if self.at == self.tids.len() {
                return Ok(None);
            }
            let end = if self.ordered { self.tids.len().min(self.at + self.want) } else { self.tids.len() };
            let run = &mut self.tids[self.at..end];
            if !self.ordered {
                // Visit each page once.
                run.sort_unstable();
            }
            let (b, _) = fetch(self.a, run, self.cx)?;
            self.at = end;
            // Start small in case a limit stops us soon.
            self.want = (self.want * 4).min(BATCH);
            if b.len > 0 {
                return Ok(Some(b));
            }
        }
    }
}

// ---------------------------------------------------------------- set operations

fn row_key(b: &Batch, i: usize, out: &mut Vec<u8>) {
    out.clear();
    b.cols.iter().for_each(|c| encode_key(out, c, i));
}

fn set_op(op: crate::sql::ast::SetOp, all: bool, l: &Plan, r: &Plan, cx: &Cx) -> Result<Vec<Batch>> {
    let intersect = op == crate::sql::ast::SetOp::Intersect;
    let mut right: FastMap<Vec<u8>, usize> = Default::default();
    let mut k = Vec::new();
    for b in collect(r, cx)? {
        for i in 0..b.len {
            row_key(&b, i, &mut k);
            *right.entry(k.clone()).or_insert(0) += 1;
        }
    }
    let mut seen: FastSet<Vec<u8>> = Default::default();
    let mut out = Vec::new();
    for b in collect(l, cx)? {
        let mut idx = Vec::new();
        for i in 0..b.len {
            row_key(&b, i, &mut k);
            let keep = if all {
                // Each row on the right pairs up with one on the left.
                match right.get_mut(&k) {
                    Some(n) if *n > 0 => {
                        *n -= 1;
                        intersect
                    }
                    _ => !intersect,
                }
            } else {
                right.contains_key(&k) == intersect && seen.insert(k.clone())
            };
            if keep {
                idx.push(i as u32);
            }
        }
        out.push(b.gather(&idx));
    }
    Ok(out)
}

// ---------------------------------------------------------------- subqueries

enum SubResult {
    Value(Value),
    Exists(bool),
    Set { ints: FastSet<i64>, keys: FastSet<Vec<u8>>, has_null: bool },
    Map(FastMap<Vec<u8>, Value>),
}
type SubCell = Arc<OnceLock<Result<Arc<SubResult>>>>;

/// Subquery results of one statement, by subquery and parameter values.
#[derive(Default)]
pub struct SubCache {
    done: Mutex<FastMap<(usize, bool, Vec<u8>), SubCell>>,
    /// Outer rows seen per subquery, for deciding when the lookup form pays off.
    rows: Mutex<FastMap<usize, f64>>,
}

fn run_sub(s: &SubQ, cx: &Cx) -> Result<SubResult> {
    let rows = collect(&s.plan, cx)?;
    let n: usize = rows.iter().map(|b| b.len).sum();
    let phys: Vec<Phys> = s.plan.types.iter().map(|t| t.phys()).collect();
    Ok(match &s.kind {
        SubKind::Scalar => {
            if n > 1 {
                return err!(Data, "a subquery used as a value returned {n} rows");
            }
            SubResult::Value(rows.iter().find(|b| b.len > 0).map_or(Value::Null, |b| b.cols[0].get(0)))
        }
        SubKind::Exists => SubResult::Exists(n > 0),
        SubKind::In | SubKind::ExistsKey => {
            let (mut ints, mut keys, mut has_null) = (FastSet::default(), FastSet::default(), false);
            let int = phys == [Phys::Int];
            let mut k = Vec::new();
            for b in &rows {
                for i in 0..b.len {
                    if b.cols.iter().any(|c| c.is_null(i)) {
                        has_null = true;
                    } else if int {
                        ints.insert(b.cols[0].ints()[i]);
                    } else {
                        row_key(b, i, &mut k);
                        if !keys.contains(&k) {
                            keys.insert(k.clone());
                        }
                    }
                }
            }
            SubResult::Set { ints, keys, has_null }
        }
        SubKind::ScalarKey(_) => {
            let mut m = FastMap::default();
            for b in &rows {
                let (v, ks) = b.cols.split_last().unwrap();
                for i in 0..b.len {
                    if !ks.iter().any(|c| c.is_null(i)) {
                        let mut k = Vec::new();
                        ks.iter().for_each(|c| encode_key(&mut k, c, i));
                        m.insert(k, v.get(i));
                    }
                }
            }
            SubResult::Map(m)
        }
    })
}

fn cached(s: &SubQ, key: Vec<u8>, cx: &Cx, params: Option<Vec<Value>>) -> Result<Arc<SubResult>> {
    let keyed = matches!(s.kind, SubKind::ExistsKey | SubKind::ScalarKey(_));
    let cell = {
        let mut m = cx.subs.done.lock().unwrap();
        if m.len() > 200_000 {
            m.retain(|k, _| k.2.is_empty());
        }
        m.entry((s.id, keyed, key)).or_default().clone()
    };
    cell.get_or_init(|| {
        let r = match params {
            Some(p) => run_sub(s, &Cx { params: p, workers: 1, ..cx.clone() }),
            None => run_sub(s, cx),
        };
        r.map(Arc::new)
    })
    .clone()
}
fn once(s: &SubQ, cx: &Cx) -> Result<Arc<SubResult>> {
    cached(s, vec![], cx, None)
}

/// Evaluates a subquery expression for every row of a batch.
fn subquery(s: &SubQ, b: &Batch, cx: &Cx) -> Result<Val> {
    if let Some(k) = &s.keyed {
        let rows = {
            let mut m = cx.subs.rows.lock().unwrap();
            let r = m.entry(s.id).or_insert(0.0);
            *r += b.len as f64;
            *r
        };
        if rows * (s.plan.cost + 5.0) > k.plan.cost {
            return subquery(k, b, cx);
        }
    }
    let n = b.len;
    let keys: Vec<Arc<ColVec>> = s.keys.iter().map(|e| e.eval_vec(b, Some(cx))).collect::<Result<_>>()?;
    let mut buf = Vec::new();
    // The answer for row i, given the result set that applies to it.
    let mut answer = |r: &SubResult, i: usize| -> Value {
        match r {
            SubResult::Value(v) => v.clone(),
            SubResult::Exists(e) => Value::Bool(*e),
            SubResult::Set { ints, keys: set, has_null } => {
                let exists = s.kind == SubKind::ExistsKey;
                if ints.is_empty() && set.is_empty() && (exists || !has_null) {
                    return Value::Bool(false);
                }
                if keys.iter().any(|k| k.is_null(i)) {
                    return if exists { Value::Bool(false) } else { Value::Null };
                }
                let hit = match (&keys[0].data, keys.len()) {
                    (Data::Int(v), 1) => ints.contains(&v[i]),
                    _ => {
                        buf.clear();
                        keys.iter().for_each(|k| encode_key(&mut buf, k, i));
                        set.contains(&buf)
                    }
                };
                if hit || exists || !has_null { Value::Bool(hit) } else { Value::Null }
            }
            SubResult::Map(m) => {
                let SubKind::ScalarKey(missing) = &s.kind else { unreachable!() };
                if keys.iter().any(|k| k.is_null(i)) {
                    return missing.clone();
                }
                buf.clear();
                keys.iter().for_each(|k| encode_key(&mut buf, k, i));
                m.get(&buf).unwrap_or(missing).clone()
            }
        }
    };
    let phys = match s.kind {
        SubKind::Scalar | SubKind::ScalarKey(_) => s.plan.types.last().unwrap().phys(),
        _ => Phys::Bool,
    };
    let mut out = ColVec::new(phys);
    if s.params.is_empty() {
        let r = once(s, cx)?;
        if keys.is_empty() {
            return Ok(Val::Const(answer(&r, 0)));
        }
        (0..n).for_each(|i| out.push(&answer(&r, i)));
        return Ok(Val::Vec(Arc::new(out)));
    }
    let params: Vec<Arc<ColVec>> = s.params.iter().map(|e| e.eval_vec(b, Some(cx))).collect::<Result<_>>()?;
    for i in 0..n {
        check_cancel(cx.cancel)?;
        let mut k = Vec::new();
        params.iter().for_each(|p| encode_key(&mut k, p, i));
        let r = cached(s, k, cx, Some(params.iter().map(|p| p.get(i)).collect()))?;
        out.push(&answer(&r, i));
    }
    Ok(Val::Vec(Arc::new(out)))
}

