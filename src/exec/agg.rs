//! Hash aggregation. Every worker aggregates into its own table; the tables are merged
//! at the end, in parallel by hash partition when there are many groups.

use super::expr::Ex;
use super::join::{eq_at, hash_rows};
use super::{run as run_pipeline, Cx};
use crate::plan::{AggCall, AggFn, Plan};
use crate::types::*;
use crate::util::*;
use std::sync::Arc;

/// Sum with error compensation, so the result does not depend on how rows were split.
#[derive(Clone, Copy, Default)]
pub struct FSum {
    s: f64,
    c: f64,
}
impl FSum {
    #[inline(always)]
    pub fn add(&mut self, x: f64) {
        let t = self.s + x;
        self.c += if self.s.abs() >= x.abs() { (self.s - t) + x } else { (x - t) + self.s };
        self.s = t;
    }
    fn get(&self) -> f64 {
        self.s + self.c
    }
    pub fn join(mut self, o: FSum) -> FSum {
        self.add(o.s);
        self.add(o.c);
        self
    }
    /// SUM or AVG of `n` values.
    pub fn result(&self, avg: bool, n: i64) -> Result<Value> {
        let v = if avg { self.get() / n as f64 } else { self.get() };
        if n == 0 {
            Ok(Value::Null)
        } else if v.is_finite() {
            Ok(Value::Float(v))
        } else {
            err!(Data, "numeric overflow in {}", if avg { "AVG" } else { "SUM" })
        }
    }
}

/// SUM or AVG of `n` integers or decimals that add up to `s`.
pub fn sum_exact(avg: bool, from: DataType, to: DataType, s: i128, n: i64) -> Result<Value> {
    if n == 0 {
        return Ok(Value::Null);
    }
    if let DataType::Decimal(_, scale) = to {
        // The sum has at most 19 digits more than its parts, which leaves room to scale.
        let v = if avg { div_round(s * pow10(scale - from.scale()), n as i128) } else { s };
        if v.abs() >= pow10(MAX_DIGITS) {
            return err!(Data, "{} is out of range: decimals have at most {MAX_DIGITS} digits", if avg { "AVG" } else { "SUM" });
        }
        return Ok(Value::Int(v as i64));
    }
    if avg {
        return Ok(Value::Float(s as f64 / n as f64));
    }
    match i64::try_from(s) {
        Ok(s) => Ok(Value::Int(s)),
        Err(_) => err!(Data, "SUM is out of range for BIGINT"),
    }
}

/// Accumulators of one aggregate, one element per group.
enum Acc {
    Count(Vec<i64>),
    SumInt(Vec<(i128, i64)>),
    SumFloat(Vec<(FSum, i64)>),
    MinMaxInt(Vec<(i64, bool)>),
    MinMaxFloat(Vec<(f64, bool)>),
    MinMax(Vec<Option<Value>>),
    Distinct(Vec<FastSet<Vec<u8>>>),
}

fn new_acc(a: &AggCall) -> Acc {
    if a.distinct {
        return Acc::Distinct(vec![]);
    }
    match (a.f, a.arg.as_ref().map(|e| e.ty.phys())) {
        (AggFn::Count | AggFn::CountStar, _) => Acc::Count(vec![]),
        (AggFn::Sum | AggFn::Avg, Some(Phys::Float)) => Acc::SumFloat(vec![]),
        (AggFn::Sum | AggFn::Avg, _) => Acc::SumInt(vec![]),
        (_, Some(Phys::Int)) => Acc::MinMaxInt(vec![]),
        (_, Some(Phys::Float)) => Acc::MinMaxFloat(vec![]),
        _ => Acc::MinMax(vec![]),
    }
}

fn better(max: bool, new: &Value, old: &Value) -> bool {
    let o = super::expr::cmp_values(new, old);
    if max { o.is_gt() } else { o.is_lt() }
}

impl Acc {
    fn grow(&mut self, n: usize) {
        match self {
            Acc::Count(v) => v.resize(n, 0),
            Acc::SumInt(v) => v.resize(n, (0, 0)),
            Acc::SumFloat(v) => v.resize(n, Default::default()),
            Acc::MinMaxInt(v) => v.resize(n, (0, false)),
            Acc::MinMaxFloat(v) => v.resize(n, (0.0, false)),
            Acc::MinMax(v) => v.resize(n, None),
            Acc::Distinct(v) => v.resize_with(n, Default::default),
        }
    }

    /// Adds a batch. `g` holds each row's group; None puts all rows into group 0.
    fn update(&mut self, max: bool, g: Option<&[u32]>, arg: Option<&ColVec>, n: usize) {
        let group = |i: usize| g.map_or(0, |g| g[i] as usize);
        match (self, arg.map(|a| (&a.data, a))) {
            (Acc::Count(v), None) => match g {
                Some(g) => g.iter().for_each(|&g| v[g as usize] += 1),
                None => v[0] += n as i64,
            },
            (Acc::Count(v), Some((_, a))) => match g {
                None => v[0] += (n - a.nulls.iter().filter(|x| **x).count()) as i64,
                Some(_) => (0..n).for_each(|i| v[group(i)] += !a.is_null(i) as i64),
            },
            (Acc::SumInt(v), Some((Data::Int(x), a))) => {
                if g.is_none() && a.nulls.is_empty() {
                    // Halves summed apart cannot overflow and vectorize well.
                    let (mut hi, mut lo) = (0i64, 0i64);
                    for x in x {
                        hi += x >> 32;
                        lo += x & 0xffff_ffff;
                    }
                    v[0].0 += ((hi as i128) << 32) + lo as i128;
                    v[0].1 += n as i64;
                } else {
                    for i in (0..n).filter(|&i| !a.is_null(i)) {
                        let s = &mut v[group(i)];
                        s.0 += x[i] as i128;
                        s.1 += 1;
                    }
                }
            }
            (Acc::SumFloat(v), Some((Data::Float(x), a))) => {
                if g.is_none() && a.nulls.is_empty() {
                    let mut lanes = [FSum::default(); 8];
                    let mut it = x.chunks_exact(8);
                    for c in &mut it {
                        lanes.iter_mut().zip(c).for_each(|(l, x)| l.add(*x));
                    }
                    let s = &mut v[0];
                    it.remainder().iter().for_each(|x| s.0.add(*x));
                    for l in lanes {
                        s.0.add(l.s);
                        s.0.add(l.c);
                    }
                    s.1 += n as i64;
                } else {
                    for i in (0..n).filter(|&i| !a.is_null(i)) {
                        let s = &mut v[group(i)];
                        s.0.add(x[i]);
                        s.1 += 1;
                    }
                }
            }
            (Acc::MinMaxInt(v), Some((Data::Int(x), a))) => {
                if g.is_none() && a.nulls.is_empty() && n > 0 {
                    let m = if max { *x.iter().max().unwrap() } else { *x.iter().min().unwrap() };
                    let s = &mut v[0];
                    *s = (if !s.1 { m } else if max { s.0.max(m) } else { s.0.min(m) }, true);
                    return;
                }
                for i in (0..n).filter(|&i| !a.is_null(i)) {
                    let s = &mut v[group(i)];
                    if !s.1 || (if max { x[i] > s.0 } else { x[i] < s.0 }) {
                        *s = (x[i], true);
                    }
                }
            }
            (Acc::MinMaxFloat(v), Some((Data::Float(x), a))) => {
                for i in (0..n).filter(|&i| !a.is_null(i)) {
                    let s = &mut v[group(i)];
                    if !s.1 || (if max { x[i] > s.0 } else { x[i] < s.0 }) {
                        *s = (x[i], true);
                    }
                }
            }
            (Acc::MinMax(v), Some((d, a))) => {
                for i in (0..n).filter(|&i| !a.is_null(i)) {
                    let s = &mut v[group(i)];
                    // Compare in place first; most rows do not change the result.
                    if let (Data::Str(x), Some(Value::Str(old))) = (d, &*s) {
                        let o = x.get(i).cmp(old.as_bytes());
                        if if max { o.is_le() } else { o.is_ge() } {
                            continue;
                        }
                    }
                    let new = a.get(i);
                    if s.as_ref().is_none_or(|s| better(max, &new, s)) {
                        *s = Some(new);
                    }
                }
            }
            (Acc::Distinct(v), Some((_, a))) => {
                let mut k = Vec::new();
                for i in (0..n).filter(|&i| !a.is_null(i)) {
                    k.clear();
                    encode_key(&mut k, a, i);
                    let s = &mut v[group(i)];
                    if !s.contains(&k) {
                        s.insert(k.clone());
                    }
                }
            }
            _ => unreachable!(),
        }
    }

    /// Adds group `i` of another table to group `g`.
    fn merge(&mut self, max: bool, g: usize, o: &Acc, i: usize) {
        match (self, o) {
            (Acc::Count(a), Acc::Count(b)) => a[g] += b[i],
            (Acc::SumInt(a), Acc::SumInt(b)) => {
                a[g].0 += b[i].0;
                a[g].1 += b[i].1;
            }
            (Acc::SumFloat(a), Acc::SumFloat(b)) => {
                a[g].0.add(b[i].0.s);
                a[g].0.add(b[i].0.c);
                a[g].1 += b[i].1;
            }
            (Acc::MinMaxInt(a), Acc::MinMaxInt(b)) => {
                if b[i].1 && (!a[g].1 || (if max { b[i].0 > a[g].0 } else { b[i].0 < a[g].0 })) {
                    a[g] = b[i];
                }
            }
            (Acc::MinMaxFloat(a), Acc::MinMaxFloat(b)) => {
                if b[i].1 && (!a[g].1 || (if max { b[i].0 > a[g].0 } else { b[i].0 < a[g].0 })) {
                    a[g] = b[i];
                }
            }
            (Acc::MinMax(a), Acc::MinMax(b)) => {
                if let Some(n) = &b[i] {
                    if a[g].as_ref().is_none_or(|s| better(max, n, s)) {
                        a[g] = Some(n.clone());
                    }
                }
            }
            (Acc::Distinct(a), Acc::Distinct(b)) => a[g].extend(b[i].iter().cloned()),
            _ => unreachable!(),
        }
    }

    fn finish(self, a: &AggCall) -> Result<ColVec> {
        let mut out = ColVec::new(a.ty.phys());
        let from = a.arg.as_ref().map_or(DataType::BigInt, |e| e.ty);
        let sum_int = |s: i128, n: i64, out: &mut ColVec| -> Result<()> {
            out.push(&sum_exact(a.f == AggFn::Avg, from, a.ty, s, n)?);
            Ok(())
        };
        let sum_float = |s: FSum, n: i64, out: &mut ColVec| -> Result<()> {
            out.push(&s.result(a.f == AggFn::Avg, n)?);
            Ok(())
        };
        match self {
            Acc::Count(v) => out.data = Data::Int(v),
            Acc::SumInt(v) => v.into_iter().try_for_each(|(s, n)| sum_int(s, n, &mut out))?,
            Acc::SumFloat(v) => v.into_iter().try_for_each(|(s, n)| sum_float(s, n, &mut out))?,
            Acc::MinMaxInt(v) => v.into_iter().for_each(|(x, ok)| out.push(&if ok { Value::Int(x) } else { Value::Null })),
            Acc::MinMaxFloat(v) => v.into_iter().for_each(|(x, ok)| out.push(&if ok { Value::Float(x) } else { Value::Null })),
            Acc::MinMax(v) => v.into_iter().for_each(|x| out.push(&x.unwrap_or(Value::Null))),
            Acc::Distinct(v) => {
                for set in v {
                    let n = set.len() as i64;
                    if a.f == AggFn::Count {
                        out.push(&Value::Int(n));
                        continue;
                    }
                    // Undo the key encoding: marker byte, then the value in big-endian.
                    let bits = |k: &Vec<u8>| u64::from_be_bytes(k[1..9].try_into().unwrap());
                    if a.arg.as_ref().unwrap().ty.phys() == Phys::Int {
                        sum_int(set.iter().map(|k| (bits(k) ^ 1 << 63) as i64 as i128).sum(), n, &mut out)?;
                    } else {
                        let mut s = FSum::default();
                        set.iter().for_each(|k| {
                            let b = bits(k);
                            s.add(f64::from_bits(if b >> 63 != 0 { b & !(1 << 63) } else { !b }))
                        });
                        sum_float(s, n, &mut out)?;
                    }
                }
            }
        }
        Ok(out)
    }
}

const EMPTY: u32 = u32::MAX;

/// Open-addressing table from key columns to group numbers.
struct Table<'p> {
    slots: Vec<u32>,
    hashes: Vec<u64>,
    keys: Vec<ColVec>,
    accs: Vec<Acc>,
    aggs: &'p [AggCall],
}

impl<'p> Table<'p> {
    fn new(keys: &[Ex], aggs: &'p [AggCall]) -> Table<'p> {
        let mut t = Table {
            slots: vec![EMPTY; 256],
            hashes: vec![],
            keys: keys.iter().map(|k| ColVec::new(k.ty.phys())).collect(),
            accs: aggs.iter().map(new_acc).collect(),
            aggs,
        };
        if keys.is_empty() {
            t.accs.iter_mut().for_each(|a| a.grow(1));
        }
        t
    }

    /// Finds or creates the group for a row of `cols`.
    #[inline]
    fn group<C: std::borrow::Borrow<ColVec>>(&mut self, h: u64, cols: &[C], row: usize) -> u32 {
        let mask = self.slots.len() - 1;
        let mut i = h as usize & mask;
        loop {
            let g = self.slots[i];
            if g == EMPTY {
                let g = self.hashes.len() as u32;
                self.slots[i] = g;
                self.hashes.push(h);
                self.keys.iter_mut().zip(cols).for_each(|(k, c)| k.push_from(c.borrow(), row));
                if self.hashes.len() * 2 > self.slots.len() {
                    self.rehash();
                }
                return g;
            }
            if self.hashes[g as usize] == h && self.keys.iter().zip(cols).all(|(k, c)| eq_at(k, g as usize, c.borrow(), row)) {
                return g;
            }
            i = (i + 1) & mask;
        }
    }
    fn rehash(&mut self) {
        let n = self.slots.len() * 4;
        self.slots = vec![EMPTY; n];
        for (g, h) in self.hashes.iter().enumerate() {
            let mut i = *h as usize & (n - 1);
            while self.slots[i] != EMPTY {
                i = (i + 1) & (n - 1);
            }
            self.slots[i] = g as u32;
        }
    }

    fn add(&mut self, b: &Batch, keys: &[Ex], cx: &Cx) -> Result<()> {
        let mut groups = None;
        if !keys.is_empty() {
            let k: Vec<Arc<ColVec>> = keys.iter().map(|e| e.eval_vec(b, Some(cx))).collect::<Result<_>>()?;
            let h = hash_rows(&k, b.len);
            let g: Vec<u32> = (0..b.len).map(|i| self.group(h[i], &k, i)).collect();
            let n = self.hashes.len();
            if n >= EMPTY as usize {
                return err!(Data, "too many groups");
            }
            self.accs.iter_mut().for_each(|a| a.grow(n));
            groups = Some(g);
        }
        for (a, acc) in self.aggs.iter().zip(&mut self.accs) {
            let arg = a.arg.as_ref().map(|e| e.eval_vec(b, Some(cx))).transpose()?;
            acc.update(a.f == AggFn::Max, groups.as_deref(), arg.as_deref(), b.len);
        }
        Ok(())
    }

    /// Merges the groups of another table that satisfy `take`.
    fn absorb(&mut self, o: &Table, take: impl Fn(u64) -> bool) {
        if self.keys.is_empty() {
            for ((a, x), y) in self.aggs.iter().zip(&mut self.accs).zip(&o.accs) {
                x.merge(a.f == AggFn::Max, 0, y, 0);
            }
            return;
        }
        let pairs: Vec<(u32, u32)> =
            (0..o.hashes.len()).filter(|&i| take(o.hashes[i])).map(|i| (self.group(o.hashes[i], &o.keys, i), i as u32)).collect();
        let n = self.hashes.len();
        for ((a, x), y) in self.aggs.iter().zip(&mut self.accs).zip(&o.accs) {
            x.grow(n);
            pairs.iter().for_each(|&(g, i)| x.merge(a.f == AggFn::Max, g as usize, y, i as usize));
        }
    }

    fn finish(self) -> Result<Batch> {
        let len = if self.keys.is_empty() { 1 } else { self.hashes.len() };
        let mut cols: Vec<Arc<ColVec>> = self.keys.into_iter().map(Arc::new).collect();
        for (acc, a) in self.accs.into_iter().zip(self.aggs) {
            cols.push(Arc::new(acc.finish(a)?));
        }
        Ok(Batch { cols, len, ord: 0 })
    }
}

pub fn run(input: &Plan, keys: &[Ex], aggs: &[AggCall], cx: &Cx) -> Result<Vec<Batch>> {
    let mut parts = run_pipeline(input, cx, || Table::new(keys, aggs), |t, b| t.add(&b, keys, cx))?;
    let total: usize = parts.iter().map(|p| p.hashes.len()).sum();
    if parts.len() == 1 || total < 50_000 {
        let mut t = parts.swap_remove(0);
        parts.iter().for_each(|p| t.absorb(p, |_| true));
        return Ok(vec![t.finish()?]);
    }
    let n = cx.workers as u64;
    let parts = &parts;
    std::thread::scope(|s| {
        let h: Vec<_> = (0..n)
            .map(|k| {
                s.spawn(move || {
                    let mut t = Table::new(keys, aggs);
                    // The upper hash bits choose the partition, the lower ones the slot.
                    parts.iter().for_each(|p| t.absorb(p, |h| (h >> 40) % n == k));
                    t.finish()
                })
            })
            .collect();
        h.into_iter().map(|h| h.join().unwrap()).collect()
    })
}
