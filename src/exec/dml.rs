//! INSERT, UPDATE and DELETE.
//!
//! All of them first compute the complete set of affected rows and only then change
//! anything, so a statement never sees its own changes.

use super::expr::{cast, cast_exact, Ex};
use super::foreign::{settle, Gone, Written};
use super::{collect, Cx};
use crate::bind::Binder;
use crate::db::{Database, Table, TableDef, Txn};
use crate::plan::Plan;
use crate::storage::heap::{DeleteStop, Tid};
use crate::txn::check_cancel;
use crate::types::*;
use crate::util::*;
use std::sync::atomic::Ordering::*;
use std::sync::Arc;

/// Rows encoded and logged together.
const CHUNK: usize = 4096;
/// Rows whose index entries are sorted and inserted together.
const GROUP: usize = 65_536;

pub enum Source {
    /// Bound expressions per row, in the order of the target columns.
    Rows(Vec<Vec<Ex>>),
    Plan(Plan),
}

/// Enforces NOT NULL and CHECK on complete rows. `checks` are the bound conditions.
pub fn check_rows(def: &TableDef, checks: &[Ex], b: &Batch, cx: &Cx) -> Result<()> {
    for (d, c) in def.cols.iter().zip(&b.cols) {
        if d.not_null && (0..b.len).any(|i| c.is_null(i)) {
            return err!(Constraint, "column \"{}\" of table \"{}\" does not allow NULL", d.name, def.name);
        }
    }
    for (d, e) in def.checks.iter().zip(checks) {
        let v = e.eval_vec(b, Some(cx))?;
        // A condition that comes out as NULL counts as met.
        if (0..b.len).any(|i| v.get(i) == Value::Bool(false)) {
            return err!(Constraint, "a row violates CHECK constraint \"{}\" of table \"{}\": {}", d.name, def.name, d.text);
        }
    }
    Ok(())
}
pub fn bind_checks(db: &Database, txn: &mut Txn, def: &TableDef, cx: &Cx) -> Result<Vec<Ex>> {
    def.checks.iter().map(|c| Binder::new(db, txn, cx.cancel).check(def, &c.text)).collect()
}

/// Stores complete rows and returns where they went.
pub fn store(db: &Database, txn: &mut Txn, t: &Table, b: &Batch, cx: &Cx) -> Result<Vec<Tid>> {
    let checks = match t.checks.get() {
        Some(c) => c,
        None => {
            let c = bind_checks(db, txn, &t.def, cx)?;
            t.checks.get_or_init(|| c)
        }
    };
    check_rows(&t.def, checks, b, cx)?;
    let mut all = Vec::with_capacity(b.len);
    let mut at = 0;
    while at < b.len {
        let part = b.slice(at, (at + GROUP).min(b.len));
        let mut tids = Vec::with_capacity(part.len);
        for from in (0..part.len).step_by(CHUNK) {
            check_cancel(cx.cancel)?;
            let w = txn.writer.as_mut().unwrap();
            let tuples = t.heap.encode(w, &part, from, (from + CHUNK).min(part.len))?;
            tids.extend(t.heap.insert(w, &tuples)?);
        }
        t.index_rows(db, txn, &part.cols, &tids, cx.cancel)?;
        all.append(&mut tids);
        at += part.len;
    }
    Ok(all)
}

/// Next free identity value, found once per table and session of the process.
fn identity_start(t: &Table, col: usize, cx: &Cx) -> Result<()> {
    let id = &t.shared.identity;
    if id.load(Acquire) != 0 {
        return Ok(());
    }
    // Take the maximum over all versions, so values are not reused after a restart.
    let mut max = 0;
    let mut offs = Vec::new();
    for p in 0..t.heap.rel.npages() {
        check_cancel(cx.cancel)?;
        t.heap.with_page(p, |p| {
            offs.clear();
            offs.extend((0..crate::storage::page::nslots(p)).filter_map(|s| crate::storage::heap::tuple_at(p, s)).map(|o| o as u32));
            let mut v = ColVec::new(Phys::Int);
            t.heap.decode(p, &offs, col, &mut v)?;
            max = v.ints().iter().copied().fold(max, i64::max);
            Ok(())
        })?;
    }
    let _ = id.compare_exchange(0, max.saturating_add(1), AcqRel, Relaxed);
    Ok(())
}

pub fn insert(db: &Database, txn: &mut Txn, t: &Arc<Table>, targets: &[usize], defaults: &[Option<Ex>], src: &Source, cx: &Cx) -> Result<usize> {
    let mut total = 0;
    let mut written = Vec::new();
    // Completes the given columns to full rows and stores them.
    let mut put = |txn: &mut Txn, given: Vec<Arc<ColVec>>, n: usize| -> Result<()> {
        let mut cols: Vec<Option<Arc<ColVec>>> = vec![None; t.def.cols.len()];
        for (&c, v) in targets.iter().zip(given) {
            cols[c] = Some(v);
        }
        let blank = Batch { cols: vec![], len: n, ord: 0 };
        let mut full = Vec::with_capacity(cols.len());
        for (c, v) in cols.into_iter().enumerate() {
            let d = &t.def.cols[c];
            if d.identity {
                identity_start(t, c, cx)?;
            }
            full.push(match (v, &defaults[c]) {
                (Some(v), _) => {
                    if d.identity {
                        let m = (0..n).filter(|&i| !v.is_null(i)).map(|i| v.ints()[i]).max().unwrap_or(0);
                        t.shared.identity.fetch_max(m.saturating_add(1), AcqRel);
                    }
                    v
                }
                (None, _) if d.identity => {
                    let Ok(first) = t.shared.identity.try_update(AcqRel, Acquire, |v| v.checked_add(n as i64)) else {
                        return err!(Data, "identity column \"{}\" has run out of values", d.name);
                    };
                    let v = ColVec { data: Data::Int((first..first + n as i64).collect()), nulls: vec![] };
                    cast(&Arc::new(v), DataType::BigInt, d.ty, true)?
                }
                (None, Some(e)) => cast(&e.eval_vec(&blank, Some(cx))?, e.ty, d.ty, true)?,
                (None, None) => Arc::new(ColVec::constant(&Value::Null, d.ty.phys(), n)),
            });
        }
        total += n;
        let rows = Batch { cols: full, len: n, ord: 0 };
        let tids = store(db, txn, t, &rows, cx)?;
        if !t.def.foreign.is_empty() {
            written.push(Written { t: t.clone(), tids, rows, old: None });
        }
        Ok(())
    };
    match src {
        Source::Rows(rows) => {
            let mut given = Vec::with_capacity(targets.len());
            for (k, &c) in targets.iter().enumerate() {
                let ty = t.def.cols[c].ty;
                // Values of the right kind are collected first and checked as a column.
                let wide = match ty {
                    DataType::Text(_) => DataType::Text(None),
                    t if t.is_int() => DataType::BigInt,
                    t => t,
                };
                let mut v = ColVec::new(ty.phys());
                for r in rows {
                    let e = &r[k];
                    let x = match e.as_const() {
                        Some(x) => x.clone(),
                        None => e.eval_const(Some(cx))?,
                    };
                    let direct = x.is_null() || (e.ty.is_int() && wide == DataType::BigInt) || (e.ty.is_text() && ty.is_text()) || e.ty == ty;
                    let exact = match (&x, ty) {
                        (Value::Int(i), DataType::Decimal(..)) if e.ty.is_exact() => cast_exact(*i, e.ty, ty),
                        _ => None,
                    };
                    if let Some(x) = exact {
                        v.push(&x);
                    } else if direct {
                        v.push(&x);
                    } else {
                        let one = Arc::new(ColVec::constant(&x, e.ty.phys(), 1));
                        v.push_from(&*cast(&one, e.ty, ty, true).map_err(|e| in_column(e, &t.def.cols[c].name))?, 0);
                    }
                }
                given.push(cast(&Arc::new(v), wide, ty, true).map_err(|e| in_column(e, &t.def.cols[c].name))?);
            }
            put(txn, given, rows.len())?;
        }
        Source::Plan(p) => {
            let phys: Vec<Phys> = p.types.iter().map(|t| t.phys()).collect();
            let batches = collect(p, cx)?;
            // Gather small batches into groups; index maintenance likes sorted bulk.
            let (mut from, mut n) = (0, 0);
            for i in 0..batches.len() {
                n += batches[i].len;
                if n < GROUP && i + 1 < batches.len() {
                    continue;
                }
                let b = Batch::concat(&phys, &batches[from..=i]);
                from = i + 1;
                n = 0;
                if b.len == 0 {
                    continue;
                }
                let given = targets
                    .iter()
                    .zip(&b.cols)
                    .zip(&p.types)
                    .map(|((&c, v), &from)| cast(v, from, t.def.cols[c].ty, true).map_err(|e| in_column(e, &t.def.cols[c].name)))
                    .collect::<Result<_>>()?;
                put(txn, given, b.len)?;
            }
        }
    }
    settle(db, txn, written, None, cx)?;
    Ok(total)
}

fn in_column(e: Error, name: &str) -> Error {
    Error { msg: format!("{} (column \"{name}\")", e.msg), ..e }
}

/// Marks rows deleted, waiting for transactions that hold them.
pub fn remove(db: &Database, txn: &mut Txn, t: &Table, tids: &[Tid], cx: &Cx) -> Result<()> {
    let mut at = 0;
    while at < tids.len() {
        check_cancel(cx.cancel)?;
        let to = (at + GROUP).min(tids.len());
        match t.heap.delete(txn.writer.as_mut().unwrap(), &tids[at..to])? {
            None => at = to,
            Some((k, DeleteStop::Blocked(x))) => {
                at += k;
                db.store.txns.wait_for(txn.owner, x, cx.cancel)?;
            }
            Some((_, DeleteStop::Conflict)) => {
                return err!(Conflict, "a row was changed by another transaction after this one started");
            }
        }
    }
    Ok(())
}

/// Collects the rows to change, sorted by position, each at most once.
fn targets(p: &Plan, cx: &Cx) -> Result<(Vec<Tid>, Batch)> {
    let phys: Vec<Phys> = p.types.iter().map(|t| t.phys()).collect();
    let b = Batch::concat(&phys, &collect(p, cx)?);
    let mut order: Vec<(i64, u32)> = b.cols[0].ints().iter().enumerate().map(|(i, t)| (*t, i as u32)).collect();
    if !order.is_sorted_by(|a, b| a.0 < b.0) {
        order.sort_unstable();
        // A joined UPDATE can match a row several times; the first match counts.
        order.dedup_by_key(|x| x.0);
        let idx: Vec<u32> = order.iter().map(|x| x.1).collect();
        return Ok((order.iter().map(|x| x.0 as Tid).collect(), b.gather(&idx)));
    }
    Ok((order.iter().map(|x| x.0 as Tid).collect(), b))
}

pub fn delete(db: &Database, txn: &mut Txn, t: &Arc<Table>, p: &Plan, cx: &Cx) -> Result<usize> {
    let (tids, _) = targets(p, cx)?;
    remove(db, txn, t, &tids, cx)?;
    let n = tids.len();
    if n > 0 && !db.referencing(txn, &t.def.name).is_empty() {
        settle(db, txn, vec![], Some(Gone { t: t.clone(), tids, new: None }), cx)?;
    }
    Ok(n)
}

pub fn update(db: &Database, txn: &mut Txn, t: &Arc<Table>, p: &Plan, cx: &Cx) -> Result<usize> {
    let (tids, b) = targets(p, cx)?;
    let mut cols = Vec::with_capacity(t.def.cols.len());
    for (i, d) in t.def.cols.iter().enumerate() {
        cols.push(cast(&b.cols[i + 1], p.types[i + 1], d.ty, true).map_err(|e| in_column(e, &d.name))?);
    }
    // All old versions go before any new one comes, so shifting unique keys works.
    remove(db, txn, t, &tids, cx)?;
    let rows = Batch { cols, len: b.len, ord: 0 };
    let new = store(db, txn, t, &rows, cx)?;
    let n = tids.len();
    let mut written = Vec::new();
    if n > 0 && !t.def.foreign.is_empty() {
        written.push(Written { t: t.clone(), tids: new.clone(), rows: rows.clone(), old: Some(tids.clone()) });
    }
    let referenced = n > 0 && !db.referencing(txn, &t.def.name).is_empty();
    let gone = referenced.then(|| Gone { t: t.clone(), tids, new: Some((new, rows)) });
    settle(db, txn, written, gone, cx)?;
    Ok(n)
}
