//! Enforcement of foreign keys.
//!
//! Whoever writes a reference first stores the row and then looks for the key it refers
//! to. Whoever removes a key first marks the row deleted and then looks for references.
//! Both look at the latest state of rows, not at a snapshot, and wait for transactions
//! that have not ended. So of two transactions that would break a key together, at least
//! one sees what the other did, and no locks on whole tables are needed.

use super::dml::{remove, store};
use super::expr::cast;
use super::join::eq_at;
use super::Cx;
use crate::bind::{assignable, Binder};
use crate::db::{same_set, Database, ForeignDef, Isolation, Table, Txn};
use crate::sql::ast::RefAction;
use crate::sql::parser;
use crate::storage::btree::{Cursor, KeyState};
use crate::storage::heap::Tid;
use crate::txn::{check_cancel, LockMode};
use crate::types::*;
use crate::util::*;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Rows a statement wrote into a table with foreign keys.
pub struct Written {
    pub t: Arc<Table>,
    pub tids: Vec<Tid>,
    pub rows: Batch,
    /// Earlier versions of the same rows, if this was an update.
    pub old: Option<Vec<Tid>>,
}
/// Rows that were deleted, or replaced by the new versions given.
pub struct Gone {
    pub t: Arc<Table>,
    pub tids: Vec<Tid>,
    pub new: Option<(Vec<Tid>, Batch)>,
}
/// Key values by their encoding: the row they come from.
type Keys = FastMap<Vec<u8>, u32>;

/// Updates that set off one another end at the latest after this many rounds.
const MAX_ROUNDS: usize = 10_000;

enum Found {
    Yes,
    No,
    /// Depends on this transaction.
    Wait(u64),
}

/// Encodes the key in row `i`. False if part of it is NULL, so that it refers to nothing.
fn key_of(cols: &[impl std::ops::Deref<Target = ColVec>], i: usize, out: &mut Vec<u8>) -> bool {
    out.clear();
    cols.iter().for_each(|c| encode_key(out, c, i));
    !cols.iter().any(|c| c.is_null(i))
}

fn show(names: &[&str], cols: &[impl std::ops::Deref<Target = ColVec>], types: &[DataType], i: usize) -> String {
    let v: Vec<String> = cols.iter().zip(types).map(|(c, t)| c.get(i).display(*t)).collect();
    format!("({}) = ({})", names.join(", "), v.join(", "))
}

/// Looks up keys in the unique index of the table referred to.
struct Lookup<'a> {
    parent: &'a Table,
    index: usize,
    /// For each index column, its place in the foreign key.
    place: Vec<usize>,
    own: u64,
}
impl Lookup<'_> {
    fn new<'a>(parent: &'a Table, fk: &ForeignDef, own: u64) -> Result<Lookup<'a>> {
        let cols = parent.def.positions(&fk.parent_cols)?;
        match parent.indexes.iter().position(|i| i.def.unique && same_set(&i.def.cols, &cols)) {
            Some(index) => {
                let place = parent.indexes[index].def.cols.iter().map(|c| cols.iter().position(|x| x == c).unwrap()).collect();
                Ok(Lookup { parent, index, place, own })
            }
            None => err!(Corrupt, "foreign key \"{}\" has lost its unique index", fk.name),
        }
    }
    fn find(&self, cols: &[impl std::ops::Deref<Target = ColVec>], i: usize, k: &mut Vec<u8>) -> Result<Found> {
        k.clear();
        self.place.iter().for_each(|&p| encode_key(k, &cols[p], i));
        let ix = &self.parent.indexes[self.index];
        let mut found = Found::No;
        for t in ix.tree.lookup(k)? {
            match self.parent.key_state(&ix.def.cols, t, k, self.own)? {
                KeyState::Taken => return Ok(Found::Yes),
                KeyState::Pending(x) => found = Found::Wait(x),
                KeyState::Free => {}
            }
        }
        Ok(found)
    }
    fn wait(&self, db: &Database, txn: &Txn, cols: &[impl std::ops::Deref<Target = ColVec>], i: usize, cancel: &AtomicBool) -> Result<bool> {
        loop {
            match self.find(cols, i, &mut Vec::new())? {
                Found::Yes => return Ok(true),
                Found::No => return Ok(false),
                Found::Wait(x) => db.store.txns.wait_for(txn.owner, x, cancel)?,
            }
        }
    }
}

/// Makes sure that every key in the given columns exists in the table referred to.
/// `rows` names the rows to look at.
pub fn check_keys(db: &Database, txn: &mut Txn, child: &Table, fk: &ForeignDef, cols: &[Arc<ColVec>], rows: impl Iterator<Item = usize>, cancel: &AtomicBool) -> Result<()> {
    let mut keys = Keys::default();
    let mut k = Vec::new();
    for i in rows {
        if key_of(cols, i, &mut k) && !keys.contains_key(&k) {
            keys.insert(k.clone(), i as u32);
        }
    }
    if keys.is_empty() {
        return Ok(());
    }
    let parent = db.table(txn, &fk.parent, LockMode::Shared, cancel)?;
    let look = Lookup::new(&parent, fk, txn.xid())?;
    let mut keys: Vec<(Vec<u8>, u32)> = keys.into_iter().collect();
    keys.sort_unstable();
    // Most keys are simply there. Threads weed those out.
    let open = |part: &[(Vec<u8>, u32)]| -> Result<Vec<u32>> {
        let (mut left, mut k) = (Vec::new(), Vec::new());
        for (n, key) in part.iter().enumerate() {
            if n % 1024 == 0 {
                check_cancel(cancel)?;
            }
            if !matches!(look.find(cols, key.1 as usize, &mut k)?, Found::Yes) {
                left.push(key.1);
            }
        }
        Ok(left)
    };
    let left: Vec<u32> = if keys.len() < 4096 {
        open(&keys)?
    } else {
        let size = keys.len().div_ceil(crate::par::threads());
        let parts: Vec<Result<Vec<u32>>> = std::thread::scope(|s| {
            let h: Vec<_> = keys.chunks(size).map(|c| s.spawn(|| open(c))).collect();
            h.into_iter().map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
        });
        parts.into_iter().collect::<Result<Vec<_>>>()?.concat()
    };
    for i in left {
        if !look.wait(db, txn, cols, i as usize, cancel)? {
            let names: Vec<&str> = fk.parent_cols.iter().map(|c| &c[..]).collect();
            let types: Vec<DataType> = fk.cols.iter().map(|&c| child.def.cols[c].ty).collect();
            return err!(
                Constraint,
                "foreign key \"{}\" of table \"{}\": table \"{}\" has no row with {}",
                fk.name,
                child.def.name,
                fk.parent,
                show(&names, cols, &types, i as usize)
            );
        }
    }
    Ok(())
}

/// Live rows of `child` that refer to one of the keys, with the row of the key. Sorted.
fn find_children(db: &Database, txn: &Txn, child: &Table, fk: &ForeignDef, keys: &Keys, old: &[ColVec], cancel: &AtomicBool) -> Result<Vec<(Tid, u32)>> {
    let own = txn.xid();
    let k = fk.cols.len();
    // An index helps if it starts with the columns of the key.
    let index = child.indexes.iter().find(|i| i.def.cols.len() >= k && same_set(&i.def.cols[..k], &fk.cols));
    let index = index.filter(|_| (keys.len() as f64) * 20.0 < child.est_rows());
    loop {
        let mut near: Vec<(Tid, u32)> = Vec::new();
        if let Some(ix) = index {
            let place: Vec<usize> = ix.def.cols[..k].iter().map(|c| fk.cols.iter().position(|x| x == c).unwrap()).collect();
            let mut tids = Vec::new();
            for &row in keys.values() {
                check_cancel(cancel)?;
                let mut lo = Vec::new();
                place.iter().for_each(|&p| encode_key(&mut lo, &old[p], row as usize));
                let hi = successor(&lo);
                let mut c = Cursor::new(lo, hi, false);
                tids.clear();
                while c.next(&ix.tree, &mut tids)? {
                    check_cancel(cancel)?;
                }
                near.extend(tids.iter().map(|t| (*t, row)));
            }
        } else {
            let parts = child.heap.scan(&fk.cols, cancel, true, |_, x| x == 0 || x != own, Vec::new, |v, tids, cols| {
                let cols: Vec<&ColVec> = cols.iter().collect();
                let mut k = Vec::new();
                for (i, t) in tids.iter().enumerate() {
                    if key_of(&cols, i, &mut k) {
                        v.extend(keys.get(&k).map(|r| (*t, *r)));
                    }
                }
                Ok(())
            })?;
            near = parts.concat();
        }
        near.sort_unstable();
        near.dedup();
        let (mut hits, mut wait) = (Vec::new(), None);
        let mut key = Vec::new();
        for (t, row) in near {
            key_of(&old.iter().collect::<Vec<_>>(), row as usize, &mut key);
            match child.key_state(&fk.cols, t, &key, own)? {
                KeyState::Taken => hits.push((t, row)),
                KeyState::Pending(x) => wait = Some(x),
                KeyState::Free => {}
            }
        }
        match wait {
            None => return Ok(hits),
            // It may have moved a row to where this search has already been, so start over.
            Some(x) => db.store.txns.wait_for(txn.owner, x, cancel)?,
        }
    }
}

/// Settles everything the rows written and removed by a statement mean for foreign keys.
pub fn settle(db: &Database, txn: &mut Txn, mut written: Vec<Written>, gone: Option<Gone>, cx: &Cx) -> Result<()> {
    struct Orphans {
        parent: String,
        child: Arc<Table>,
        fk: ForeignDef,
        keys: Keys,
        old: Vec<ColVec>,
    }
    let mut orphans: Vec<Orphans> = Vec::new();
    let mut gone: VecDeque<Gone> = gone.into_iter().collect();
    let (mut rounds, mut acted) = (0, false);
    while let Some(g) = gone.pop_front() {
        let parent = g.t.def.name.clone();
        for child in db.children(txn, &parent, LockMode::Shared, cx.cancel)? {
            for fk in child.def.foreign.iter().filter(|f| f.parent.eq_ignore_ascii_case(&parent)) {
                check_cancel(cx.cancel)?;
                let pcols = g.t.def.positions(&fk.parent_cols)?;
                let old = g.t.heap.read_versions(&g.tids, &pcols)?;
                let refs: Vec<&ColVec> = old.iter().collect();
                let mut keys = Keys::default();
                let mut k = Vec::new();
                for i in 0..g.tids.len() {
                    let same = g.new.as_ref().is_some_and(|(_, b)| pcols.iter().zip(&old).all(|(&c, o)| eq_at(o, i, &b.cols[c], i)));
                    if !same && key_of(&refs, i, &mut k) {
                        keys.insert(k.clone(), i as u32);
                    }
                }
                if keys.is_empty() {
                    continue;
                }
                let action = if g.new.is_some() { fk.on_update } else { fk.on_delete };
                if action == RefAction::NoAction {
                    // Other changes of this statement may still make up for it.
                    orphans.push(Orphans { parent: parent.clone(), child: child.clone(), fk: fk.clone(), keys, old });
                    continue;
                }
                let mut hits = find_children(db, txn, &child, fk, &keys, &old, cx.cancel)?;
                if let (Some((tids, b)), true) = (&g.new, child.def.name == parent) {
                    // Where the statement itself has set the reference, that is final.
                    let before = g.t.heap.read_versions(&g.tids, &fk.cols)?;
                    let set = |i: usize| fk.cols.iter().zip(&before).any(|(&c, o)| !eq_at(o, i, &b.cols[c], i));
                    let skip: FastSet<Tid> = tids.iter().enumerate().filter(|(i, _)| set(*i)).map(|x| *x.1).collect();
                    hits.retain(|h| !skip.contains(&h.0));
                }
                if hits.is_empty() {
                    continue;
                }
                acted = true;
                rounds += g.new.is_some() as usize;
                if rounds > MAX_ROUNDS {
                    return err!(Constraint, "foreign key \"{}\" of table \"{}\" sets off an endless chain of updates", fk.name, child.def.name);
                }
                let tids: Vec<Tid> = hits.iter().map(|h| h.0).collect();
                if txn.isolation == Isolation::Snapshot && !child.heap.all_visible(&tids, cx.snap)? {
                    return err!(Conflict, "a row that refers to a changed key was added after this transaction started");
                }
                let new = match action {
                    RefAction::Cascade if g.new.is_none() => None,
                    _ => {
                        let all: Vec<usize> = (0..child.def.cols.len()).collect();
                        let mut cols: Vec<Arc<ColVec>> = child.heap.read_versions(&tids, &all)?.into_iter().map(Arc::new).collect();
                        let from: Vec<u32> = hits.iter().map(|h| h.1).collect();
                        for (&c, &p) in fk.cols.iter().zip(&pcols) {
                            let d = &child.def.cols[c];
                            cols[c] = match (action, &d.default) {
                                (RefAction::Cascade, _) => cast(&Arc::new(g.new.as_ref().unwrap().1.cols[p].gather(&from)), g.t.def.cols[p].ty, d.ty, true)?,
                                (RefAction::SetDefault, Some(text)) => {
                                    let e = assignable(Binder::new(db, txn, cx.cancel).constant(&parser::parse_expr(text)?)?, d)?;
                                    cast(&e.eval_vec(&Batch { cols: vec![], len: tids.len(), ord: 0 }, Some(cx))?, e.ty, d.ty, true)?
                                }
                                _ => Arc::new(ColVec::constant(&Value::Null, d.ty.phys(), tids.len())),
                            };
                        }
                        Some(Batch { cols, len: tids.len(), ord: 0 })
                    }
                };
                remove(db, txn, &child, &tids, cx)?;
                let new = match new {
                    None => None,
                    Some(b) => {
                        let at = store(db, txn, &child, &b, cx)?;
                        // A default has to exist even if it is the value that was there before.
                        let old = (action != RefAction::SetDefault).then(|| tids.clone());
                        written.push(Written { t: child.clone(), tids: at.clone(), rows: b.clone(), old });
                        Some((at, b))
                    }
                };
                gone.push_back(Gone { t: child.clone(), tids, new });
            }
        }
    }
    for o in orphans {
        let hits = find_children(db, txn, &o.child, &o.fk, &o.keys, &o.old, cx.cancel)?;
        let mut rows: Vec<u32> = hits.into_iter().map(|h| h.1).collect();
        rows.sort_unstable();
        rows.dedup();
        if rows.is_empty() {
            continue;
        }
        let parent = db.table(txn, &o.parent, LockMode::Shared, cx.cancel)?;
        let look = Lookup::new(&parent, &o.fk, txn.xid())?;
        let old: Vec<&ColVec> = o.old.iter().collect();
        for r in rows {
            // The key is still fine if another row has it by now.
            if !look.wait(db, txn, &old, r as usize, cx.cancel)? {
                let names: Vec<&str> = o.fk.parent_cols.iter().map(|c| &c[..]).collect();
                let types: Vec<DataType> = parent.def.positions(&o.fk.parent_cols)?.iter().map(|&c| parent.def.cols[c].ty).collect();
                return err!(
                    Constraint,
                    "foreign key \"{}\": table \"{}\" still refers to the row of \"{}\" with {}",
                    o.fk.name,
                    o.child.def.name,
                    o.parent,
                    show(&names, &old, &types, r as usize)
                );
            }
        }
    }
    for w in &written {
        for fk in &w.t.def.foreign {
            let cols: Vec<Arc<ColVec>> = fk.cols.iter().map(|&c| w.rows.cols[c].clone()).collect();
            let old = w.old.as_ref().map(|o| w.t.heap.read_versions(o, &fk.cols)).transpose()?;
            let mut rows = Vec::new();
            for i in 0..w.tids.len() {
                if old.as_ref().is_some_and(|o| o.iter().zip(&cols).all(|(a, b)| eq_at(a, i, b, i))) {
                    continue;
                }
                // Actions of other keys may have replaced the row since.
                if !acted || w.t.heap.is_live(w.tids[i], txn.xid())? {
                    rows.push(i);
                }
            }
            check_keys(db, txn, &w.t, fk, &cols, rows.into_iter(), cx.cancel)?;
        }
    }
    Ok(())
}
