//! Window functions.
//!
//! All rows are sorted by partition and order. Every function then walks over the
//! partitions and adds one column. Rows leave in sorted order.

use super::agg::{sum_exact, FSum};
use super::expr::Ex;
use super::join::eq_at;
use super::{collect, sort, Cx};
use crate::par;
use crate::plan::{AggFn, Plan, WinCall, WinFn};
use crate::sql::ast::{Edge, Frame};
use crate::txn::check_cancel;
use crate::types::*;
use crate::util::*;
use std::ops::Range;
use std::sync::Arc;

pub fn run(input: &Plan, partition: &[Ex], order: &[(Ex, bool)], calls: &[WinCall], cx: &Cx) -> Result<Vec<Batch>> {
    let phys: Vec<Phys> = input.types.iter().map(|t| t.phys()).collect();
    let mut rows = Batch::concat(&phys, &collect(input, cx)?);
    let n = rows.len;
    let keys: Vec<(Ex, bool)> = partition.iter().map(|e| (e.clone(), false)).chain(order.iter().cloned()).collect();
    if !keys.is_empty() {
        let idx = sort::order(&rows, &keys, cx)?;
        rows = gather(&rows, &idx);
    }
    // Where a partition, or a group of rows that are equal in the order, starts.
    let starts = |keys: &mut dyn Iterator<Item = &Ex>| -> Result<Vec<bool>> {
        let mut v = vec![false; n];
        v.iter_mut().take(1).for_each(|f| *f = true);
        for e in keys {
            let c = e.eval_vec(&rows, Some(cx))?;
            (1..n).for_each(|i| v[i] |= !eq_at(&c, i - 1, &c, i));
        }
        Ok(v)
    };
    let part = starts(&mut partition.iter())?;
    let mut peer = starts(&mut order.iter().map(|o| &o.0))?;
    peer.iter_mut().zip(&part).for_each(|(a, b)| *a |= b);
    let mut parts: Vec<Range<usize>> = Vec::new();
    for i in (0..n).filter(|&i| part[i]) {
        if let Some(p) = parts.last_mut() {
            p.end = i;
        }
        parts.push(i..n);
    }
    let mut out = rows.cols.clone();
    for c in calls {
        check_cancel(cx.cancel)?;
        let args = c.args.iter().map(|e| e.eval_vec(&rows, Some(cx))).collect::<Result<Vec<_>>>()?;
        out.push(Arc::new(call(c, &args, &parts, &peer, cx)?));
    }
    let all = Batch { cols: out, len: n, ord: 0 };
    // Pieces, so that a LIMIT above has less to copy.
    const PIECE: usize = 65_536;
    if n <= PIECE {
        return Ok(vec![all]);
    }
    Ok((0..n).step_by(PIECE).map(|i| Batch { ord: i as u64, ..all.slice(i, (i + PIECE).min(n)) }).collect())
}

/// Picks rows, one thread per group of columns if there are many.
fn gather(b: &Batch, idx: &[u32]) -> Batch {
    if idx.len() < 32_768 || b.cols.len() < 2 {
        return b.gather(idx);
    }
    let size = b.cols.len().div_ceil(par::threads());
    let cols = std::thread::scope(|s| {
        let h: Vec<_> = b.cols.chunks(size).map(|c| s.spawn(|| c.iter().map(|c| Arc::new(c.gather(idx))).collect::<Vec<_>>())).collect();
        h.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    Batch { cols, len: idx.len(), ord: 0 }
}

/// Rows that are equal in the order, for every row of a partition.
fn peers(p: &Range<usize>, peer: &[bool]) -> Vec<Range<usize>> {
    let mut v: Vec<Range<usize>> = Vec::new();
    for i in p.clone() {
        if peer[i] {
            if let Some(l) = v.last_mut() {
                l.end = i;
            }
            v.push(i..p.end);
        }
    }
    v
}

/// The frame of every row of a partition, as positions.
fn frames<'a>(f: Frame, p: &'a Range<usize>, peer: &'a [bool]) -> impl Iterator<Item = Range<usize>> + 'a {
    let groups = if f.rows { vec![] } else { peers(p, peer) };
    let mut g = 0;
    p.clone().map(move |i| {
        let me = if f.rows {
            i..i + 1
        } else {
            while groups[g].end <= i {
                g += 1;
            }
            groups[g].clone()
        };
        let back = |n: u64| (i as u64).saturating_sub(n) as usize;
        let ahead = |n: u64| (i as u64).saturating_add(n).min(p.end as u64) as usize;
        let lo = match f.lo {
            Edge::Start => p.start,
            Edge::Preceding(n) => back(n).max(p.start),
            Edge::Current => me.start,
            Edge::Following(n) => ahead(n),
            Edge::End => p.end,
        };
        let hi = match f.hi {
            Edge::Start => p.start,
            // One past the row that many rows back, which may lie before the partition.
            Edge::Preceding(n) => ((i as u64 + 1).saturating_sub(n) as usize).max(p.start),
            Edge::Current => me.end,
            Edge::Following(n) => ahead(n.saturating_add(1)),
            Edge::End => p.end,
        };
        lo..hi.max(lo)
    })
}

fn call(c: &WinCall, args: &[Arc<ColVec>], parts: &[Range<usize>], peer: &[bool], cx: &Cx) -> Result<ColVec> {
    let mut out = ColVec::new(c.ty.phys());
    for p in parts {
        check_cancel(cx.cancel)?;
        let n = p.len();
        match c.f {
            WinFn::RowNumber => (1..=n).for_each(|i| out.push(&Value::Int(i as i64))),
            WinFn::Rank | WinFn::DenseRank | WinFn::PercentRank | WinFn::CumeDist => {
                for (k, g) in peers(p, peer).into_iter().enumerate() {
                    let before = g.start - p.start;
                    let v = match c.f {
                        WinFn::Rank => Value::Int(before as i64 + 1),
                        WinFn::DenseRank => Value::Int(k as i64 + 1),
                        WinFn::PercentRank => Value::Float(if n > 1 { before as f64 / (n - 1) as f64 } else { 0.0 }),
                        _ => Value::Float((g.end - p.start) as f64 / n as f64),
                    };
                    g.for_each(|_| out.push(&v));
                }
            }
            WinFn::Ntile => match args[0].get(p.start) {
                Value::Int(k) if k > 0 => {
                    // The first `more` buckets get one row more than the others.
                    let k = (k as u64).min(usize::MAX as u64) as usize;
                    let (size, more) = (n / k, n % k);
                    for i in 0..n {
                        let b = if i < more * (size + 1) { i / (size + 1) } else { more + (i - more * (size + 1)) / size.max(1) };
                        out.push(&Value::Int(b as i64 + 1));
                    }
                }
                Value::Int(_) => return err!(Data, "NTILE needs a positive number of groups"),
                _ => (0..n).for_each(|_| out.push_null()),
            },
            WinFn::Lag | WinFn::Lead => {
                for i in p.clone() {
                    let by = match args.get(1).map(|a| a.get(i)) {
                        None => 1,
                        Some(Value::Int(k)) => k as i128,
                        _ => {
                            out.push_null();
                            continue;
                        }
                    };
                    let at = i as i128 + if c.f == WinFn::Lag { -by } else { by };
                    if at >= p.start as i128 && at < p.end as i128 {
                        out.push_from(&args[0], at as usize);
                    } else if let Some(d) = args.get(2) {
                        out.push_from(d, i);
                    } else {
                        out.push_null();
                    }
                }
            }
            WinFn::First | WinFn::Last | WinFn::Nth => {
                for (i, f) in p.clone().zip(frames(c.frame, p, peer)) {
                    let at = match c.f {
                        WinFn::First => Some(f.start),
                        WinFn::Last => f.end.checked_sub(1),
                        _ => match args[1].get(i) {
                            Value::Int(k) if k > 0 => f.start.checked_add(k as usize - 1),
                            Value::Int(_) => return err!(Data, "NTH_VALUE counts rows from 1"),
                            _ => None,
                        },
                    };
                    match at.filter(|a| f.contains(a)) {
                        Some(a) => out.push_from(&args[0], a),
                        None => out.push_null(),
                    }
                }
            }
            WinFn::Agg(f) => aggregate(f, c, args.first().map(|a| &**a), p, frames(c.frame, p, peer), &mut out)?,
        }
    }
    Ok(out)
}

/// What is known about a run of rows.
#[derive(Clone, Copy, Default)]
struct Part {
    n: i64,
    int: i128,
    float: FSum,
    /// Row of the smallest or largest value.
    at: usize,
}

/// Aggregates over frames whose two ends only move forward.
///
/// A frame is covered by two pieces that meet at `mid`: `front` sums up what came in at
/// the end, and `back` holds the sum from each row up to `mid`. When the start of the
/// frame passes `mid`, a new `back` is built from the rows left. Every row takes part in
/// that once, and nothing is ever subtracted, so sums of floats stay as good as fresh.
fn aggregate(f: AggFn, c: &WinCall, arg: Option<&ColVec>, p: &Range<usize>, frames: impl Iterator<Item = Range<usize>>, out: &mut ColVec) -> Result<()> {
    let extreme = matches!(f, AggFn::Min | AggFn::Max);
    let less = |a: usize, b: usize| match arg.map(|c| &c.data) {
        Some(Data::Int(v)) => v[a] < v[b],
        Some(Data::Float(v)) => v[a] < v[b],
        Some(Data::Bool(v)) => v[a] < v[b],
        Some(Data::Str(v)) => v.get(a) < v.get(b),
        None => false,
    };
    let row = |i: usize| -> Part {
        let mut r = Part { n: 1, at: i, ..Default::default() };
        match arg {
            Some(c) if c.is_null(i) => return Part::default(),
            Some(ColVec { data: Data::Int(v), .. }) => r.int = v[i] as i128,
            Some(ColVec { data: Data::Float(v), .. }) if !extreme => r.float.add(v[i]),
            _ => {}
        }
        r
    };
    let join = |a: Part, b: Part| -> Part {
        if a.n == 0 || b.n == 0 {
            return if a.n == 0 { b } else { a };
        }
        let at = if extreme && less(b.at, a.at) == (f == AggFn::Min) && (f == AggFn::Min || less(a.at, b.at)) { b.at } else { a.at };
        Part { n: a.n + b.n, int: a.int + b.int, float: a.float.join(b.float), at }
    };
    let from = c.args.first().map_or(DataType::BigInt, |e| e.ty);
    let (mut back, mut base, mut mid, mut front, mut end) = (Vec::<Part>::new(), p.start, p.start, Part::default(), p.start);
    for r in frames {
        let mut s = Part::default();
        if !r.is_empty() {
            while end < r.end {
                front = join(front, row(end));
                end += 1;
            }
            if r.start > mid {
                back.clear();
                let mut sum = Part::default();
                for i in (r.start..end).rev() {
                    sum = join(row(i), sum);
                    back.push(sum);
                }
                back.reverse();
                (base, mid, front) = (r.start, end, Part::default());
            }
            s = if r.start < mid { join(back[r.start - base], front) } else { front };
        }
        match f {
            AggFn::Count | AggFn::CountStar => out.push(&Value::Int(s.n)),
            AggFn::Min | AggFn::Max if s.n == 0 => out.push_null(),
            AggFn::Min | AggFn::Max => out.push_from(arg.unwrap(), s.at),
            _ if from == DataType::Float => out.push(&s.float.result(f == AggFn::Avg, s.n)?),
            _ => out.push(&sum_exact(f == AggFn::Avg, from, c.ty, s.int, s.n)?),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compares sliding aggregates with recomputing every frame from scratch.
    #[test]
    fn frames_match_recomputation() {
        let vals: Vec<i64> = (0..200i64).map(|i| (i * 7919) % 101 - 50).collect();
        let mut col = ColVec::new(Phys::Int);
        for (i, v) in vals.iter().enumerate() {
            if i % 7 == 3 { col.push_null() } else { col.push(&Value::Int(*v)) }
        }
        let peer: Vec<bool> = (0..200).map(|i| i % 3 == 0 || i == 50).collect();
        let arg = Ex::new(super::super::expr::Kind::Col(0), DataType::BigInt);
        let edges = [Edge::Start, Edge::Preceding(5), Edge::Preceding(1), Edge::Current, Edge::Following(2), Edge::Following(300), Edge::End];
        for rows in [true, false] {
            for (a, &lo) in edges.iter().enumerate() {
                for &hi in &edges[a..] {
                    if lo == Edge::End || hi == Edge::Start || (!rows && [lo, hi].iter().any(|e| matches!(e, Edge::Preceding(_) | Edge::Following(_)))) {
                        continue;
                    }
                    let frame = Frame { rows, lo, hi };
                    for f in [AggFn::Sum, AggFn::Min, AggFn::Max, AggFn::Count] {
                        let c = WinCall { f: WinFn::Agg(f), args: vec![arg.clone()], frame, ty: DataType::BigInt };
                        for p in [0..50, 50..200] {
                            let mut out = ColVec::new(Phys::Int);
                            aggregate(f, &c, Some(&col), &p, frames(frame, &p, &peer), &mut out).unwrap();
                            for (k, r) in frames(frame, &p, &peer).enumerate() {
                                let v: Vec<i64> = r.filter(|&i| !col.is_null(i)).map(|i| vals[i]).collect();
                                let want = match f {
                                    AggFn::Sum if !v.is_empty() => Some(v.iter().sum()),
                                    AggFn::Min => v.iter().min().copied(),
                                    AggFn::Max => v.iter().max().copied(),
                                    AggFn::Count => Some(v.len() as i64),
                                    _ => None,
                                };
                                assert_eq!(out.get(k), want.map_or(Value::Null, Value::Int), "{f:?} {frame:?} row {k}");
                            }
                        }
                    }
                }
            }
        }
    }
}
