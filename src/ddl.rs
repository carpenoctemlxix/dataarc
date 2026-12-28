//! Statements that define tables and views.

use crate::bind::{assignable, can_cast, Binder};
use crate::db::*;
use crate::exec::dml::{bind_checks, check_rows};
use crate::exec::expr::{cast, Ex};
use crate::exec::foreign::check_keys;
use crate::exec::Cx;
use crate::sql::ast::*;
use crate::sql::parser::{parse_expr, quote, rewrite_columns};
use crate::storage::heap::Tid;
use crate::txn::*;
use crate::types::*;
use crate::util::*;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::Arc;

/// Rows rewritten together.
const GROUP: usize = 65_536;

// ---------------------------------------------------------------- tables

/// Turns a column specification into a definition, with a default that can be stored.
fn column(txn: &mut Txn, s: &ColumnSpec, cx: &Cx) -> Result<ColumnDef> {
    if s.identity && !s.ty.is_int() {
        return err!(Bind, "identity column \"{}\" must be an integer", s.name);
    }
    let c = ColumnDef { name: s.name.clone(), ty: s.ty, not_null: s.not_null, identity: s.identity, default: s.default.clone() };
    default_values(txn, &c, 0, cx)?;
    Ok(c)
}
/// The default of a column, evaluated for `n` rows. A constant is converted even for none,
/// so that one that does not fit is found.
fn default_values(txn: &mut Txn, c: &ColumnDef, n: usize, cx: &Cx) -> Result<Arc<ColVec>> {
    let Some(d) = &c.default else { return Ok(Arc::new(ColVec::constant(&Value::Null, c.ty.phys(), n))) };
    let e = assignable(Binder::new(cx.db, txn, cx.cancel).constant(&parse_expr(d)?)?, c)?;
    if let Some(v) = e.as_const() {
        cast(&Arc::new(ColVec::constant(v, e.ty.phys(), 1)), e.ty, c.ty, true)?;
    }
    cast(&e.eval_vec(&Batch { cols: vec![], len: n, ord: 0 }, Some(cx))?, e.ty, c.ty, true)
}

/// Checks what holds for the columns as a whole.
fn check_columns(db: &Database, def: &TableDef) -> Result<()> {
    if def.cols.is_empty() || def.cols.len() > 1000 {
        return err!(Bind, "a table needs between 1 and 1000 columns");
    }
    for (i, c) in def.cols.iter().enumerate() {
        if def.cols[..i].iter().any(|d| d.name.eq_ignore_ascii_case(&c.name)) {
            return err!(Bind, "column \"{}\" is defined twice", c.name);
        }
    }
    if def.cols.iter().filter(|c| c.identity).count() > 1 {
        return err!(Bind, "a table can have only one identity column");
    }
    if def.layout().fixed_size() > db.store.pool.page_size / 2 {
        return err!(Bind, "the table has too many columns for its page size");
    }
    Ok(())
}

/// The given name if it is free, or else one made up from `base`.
fn constraint_name(def: &TableDef, given: &Option<String>, base: String) -> Result<String> {
    match given {
        Some(n) if def.has_constraint(n) => err!(Bind, "constraint \"{n}\" already exists on table \"{}\"", def.name),
        Some(n) => Ok(n.clone()),
        None => Ok((1..).map(|n| if n == 1 { base.clone() } else { format!("{base}_{n}") }).find(|n| !def.has_constraint(n)).unwrap()),
    }
}
fn add_check(txn: &mut Txn, def: &mut TableDef, s: &ConstraintSpec, text: &str, cx: &Cx) -> Result<Ex> {
    let base = s.col.as_ref().map_or(format!("ck_{}", def.name), |c| format!("ck_{}_{c}", def.name));
    let name = constraint_name(def, &s.name, base)?;
    let e = Binder::new(cx.db, txn, cx.cancel).check(def, text)?;
    def.checks.push(CheckDef { name, text: text.to_string() });
    Ok(e)
}

pub fn create_table(txn: &mut Txn, name: &str, specs: &[ColumnSpec], constraints: &[ConstraintSpec], cx: &Cx) -> Result<()> {
    let db = cx.db;
    db.claim_name(txn, name, cx.cancel)?;
    let cols = specs.iter().map(|s| column(txn, s, cx)).collect::<Result<_>>()?;
    let mut def = TableDef { name: name.to_string(), rel: 0, cols, indexes: vec![], checks: vec![], foreign: vec![] };
    check_columns(db, &def)?;
    let mut indexes: Vec<(Option<String>, Vec<usize>, bool, bool)> = Vec::new();
    for c in constraints {
        match &c.kind {
            ConstraintKind::Primary(cols) | ConstraintKind::Unique(cols) => {
                let (idx, primary) = (def.positions(cols)?, matches!(c.kind, ConstraintKind::Primary(_)));
                if primary {
                    idx.iter().for_each(|&i| def.cols[i].not_null = true);
                }
                indexes.push((c.name.clone(), idx, true, primary));
            }
            ConstraintKind::Check(text) => {
                add_check(txn, &mut def, c, text, cx)?;
            }
            ConstraintKind::Foreign { .. } => {}
        }
    }
    if indexes.iter().filter(|i| i.3).count() > 1 {
        return err!(Bind, "a table can have only one primary key");
    }
    indexes.sort_by_key(|i| !i.3);
    let mut t = db.create_table(txn, name, def.cols, def.checks, indexes, cx.cancel)?;
    for c in constraints {
        if let ConstraintKind::Foreign { .. } = c.kind {
            t = add_foreign(txn, &t, c, cx)?;
        }
    }
    Ok(())
}

/// Whether equal values of the two types are stored alike.
fn comparable(a: DataType, b: DataType) -> bool {
    (a.is_int() && b.is_int())
        || (a.is_text() && b.is_text())
        || (std::mem::discriminant(&a) == std::mem::discriminant(&b) && a.scale() == b.scale())
}

fn add_foreign(txn: &mut Txn, t: &Arc<Table>, s: &ConstraintSpec, cx: &Cx) -> Result<Arc<Table>> {
    let ConstraintKind::Foreign { cols, parent, parent_cols, on_delete, on_update } = &s.kind else { unreachable!() };
    let db = cx.db;
    let idx = t.def.positions(cols)?;
    // Nobody may delete from the other table until this key is there for all to see.
    let p = if parent.eq_ignore_ascii_case(&t.def.name) { t.clone() } else { db.table(txn, parent, LockMode::Exclusive, cx.cancel)? };
    let keys = if parent_cols.is_empty() {
        match p.def.indexes.iter().find(|i| i.primary) {
            Some(i) => i.cols.clone(),
            None => return err!(Bind, "table \"{}\" has no primary key to refer to", p.def.name),
        }
    } else {
        p.def.positions(parent_cols)?
    };
    let names: Vec<String> = keys.iter().map(|&c| p.def.cols[c].name.clone()).collect();
    if keys.len() != idx.len() {
        return err!(Bind, "the foreign key has {} columns, but refers to {}", idx.len(), keys.len());
    }
    if !p.def.indexes.iter().any(|i| i.unique && same_set(&i.cols, &keys)) {
        return err!(Bind, "a foreign key needs a primary key or unique constraint on \"{}\" ({})", p.def.name, names.join(", "));
    }
    for (&a, &b) in idx.iter().zip(&keys) {
        let (a, b) = (&t.def.cols[a], &p.def.cols[b]);
        if !comparable(a.ty, b.ty) {
            return err!(Bind, "column \"{}\" is {}, but \"{}\" of \"{}\" is {}", a.name, a.ty.name(), b.name, p.def.name, b.ty.name());
        }
        if a.not_null && [on_delete, on_update].contains(&&RefAction::SetNull) {
            return err!(Bind, "SET NULL is not possible: column \"{}\" does not allow NULL", a.name);
        }
    }
    let base = format!("fk_{}_{}", t.def.name, idx.iter().map(|&i| &t.def.cols[i].name[..]).collect::<Vec<_>>().join("_"));
    let f = ForeignDef {
        name: constraint_name(&t.def, &s.name, base)?,
        cols: idx,
        parent: p.def.name.clone(),
        parent_cols: names,
        on_delete: *on_delete,
        on_update: *on_update,
    };
    db.start_writing(txn);
    live_rows(txn, t, &f.cols, cx, |txn, b| {
        let cols: Vec<Arc<ColVec>> = f.cols.iter().map(|&c| b.cols[c].clone()).collect();
        check_keys(db, txn, t, &f, &cols, 0..b.len, cx.cancel)
    })?;
    let mut def = t.def.clone();
    def.foreign.push(f);
    db.replace(txn, t, def)
}

/// Passes on the current rows of a table that is locked exclusively. They come as full
/// rows, but only the columns asked for have values.
fn live_rows(txn: &mut Txn, t: &Table, cols: &[usize], cx: &Cx, mut f: impl FnMut(&mut Txn, Batch) -> Result<()>) -> Result<()> {
    // Not the snapshot of the transaction, which may be older than the lock.
    let now = cx.db.store.txns.snapshot(Some(txn.xid()));
    let n = t.heap.rel.npages();
    let mut at = 0;
    while at < n {
        check_cancel(cx.cancel)?;
        // Pages hold a few hundred rows at most, so this stays near the group size.
        let to = (at + (GROUP / 256) as u32).min(n);
        let (tids, vals): (Vec<Tid>, _) = t.heap.read_pages(at, to, cols, |a, b| now.snap.visible(a, b))?;
        at = to;
        if tids.is_empty() {
            continue;
        }
        let mut all: Vec<Arc<ColVec>> = t.def.cols.iter().map(|c| Arc::new(ColVec::new(c.ty.phys()))).collect();
        cols.iter().zip(vals).for_each(|(&c, v)| all[c] = Arc::new(v));
        f(txn, Batch { cols: all, len: tids.len(), ord: 0 })?;
    }
    Ok(())
}

/// Changes to a table that have not been carried out yet.
struct Draft {
    t: Arc<Table>,
    def: TableDef,
    /// Where the values of each column come from. None for a new one.
    from: Vec<Option<usize>>,
    /// Whether anything changed, and whether it takes new files.
    dirty: bool,
    rewrite: bool,
}
impl Draft {
    fn new(t: Arc<Table>) -> Draft {
        Draft { def: t.def.clone(), from: (0..t.def.cols.len()).map(Some).collect(), t, dirty: false, rewrite: false }
    }
    fn col(&self, name: &str) -> Result<usize> {
        Ok(self.def.positions(&[name.to_string()])?[0])
    }

    /// Carries the changes out.
    fn flush(&mut self, txn: &mut Txn, cx: &Cx) -> Result<()> {
        if self.rewrite {
            self.rewrite(txn, cx)?;
        } else if self.dirty {
            *self = Draft::new(cx.db.replace(txn, &self.t, self.def.clone())?);
        }
        Ok(())
    }

    /// Writes all rows in their new form into new files.
    fn rewrite(&mut self, txn: &mut Txn, cx: &Cx) -> Result<()> {
        let db = cx.db;
        let old = self.t.clone();
        let mut def = self.def.clone();
        check_columns(db, &def)?;
        db.start_writing(txn);
        def.rel = db.new_rel(txn)?.id;
        let heap = db.open_heap(&def, false)?;
        let checks = bind_checks(db, txn, &def, cx)?;
        let mut need: Vec<usize> = self.from.iter().flatten().copied().collect();
        need.sort_unstable();
        let mut count = 0;
        live_rows(txn, &old, &need, cx, |txn, b| {
            let mut cols = Vec::with_capacity(def.cols.len());
            for (c, from) in def.cols.iter().zip(&self.from) {
                cols.push(match from {
                    Some(i) => cast(&b.cols[*i], old.def.cols[*i].ty, c.ty, true).map_err(|e| Error { msg: format!("{} (column \"{}\")", e.msg, c.name), ..e })?,
                    None if c.identity => {
                        let v = ColVec { data: Data::Int((count + 1..=count + b.len as i64).collect()), nulls: vec![] };
                        cast(&Arc::new(v), DataType::BigInt, c.ty, true)?
                    }
                    None => default_values(txn, c, b.len, cx)?,
                });
            }
            count += b.len as i64;
            let b = Batch { cols, len: b.len, ord: 0 };
            check_rows(&def, &checks, &b, cx)?;
            for at in (0..b.len).step_by(4096) {
                let w = txn.writer.as_mut().unwrap();
                let rows = heap.encode(w, &b, at, (at + 4096).min(b.len))?;
                heap.insert(w, &rows)?;
            }
            Ok(())
        })?;
        for i in 0..def.indexes.len() {
            let rel = db.new_rel(txn)?;
            def.indexes[i].rel = rel.id;
            db.fill_index(&heap, &def, &def.indexes[i], &rel, txn.xid(), cx.cancel)?;
        }
        // An identity column goes on counting where it was. Zero means to look at the rows.
        let next = match def.cols.iter().zip(&self.from).find(|c| c.0.identity) {
            Some((_, None)) => count + 1,
            Some((_, Some(i))) if old.def.cols[*i].identity => old.shared.identity.load(Acquire),
            _ => 0,
        };
        let t = db.replace(txn, &old, def)?;
        t.shared.identity.store(next, Release);
        *self = Draft::new(t);
        Ok(())
    }

    /// Changes the foreign keys of other tables that refer to this one.
    fn update_children(&self, txn: &mut Txn, cx: &Cx, f: impl Fn(&mut ForeignDef)) -> Result<()> {
        let me = &self.t.def.name;
        for c in cx.db.children(txn, me, LockMode::Exclusive, cx.cancel)? {
            if !c.def.name.eq_ignore_ascii_case(me) {
                let mut def = c.def.clone();
                def.foreign.iter_mut().filter(|k| k.parent.eq_ignore_ascii_case(me)).for_each(&f);
                cx.db.replace(txn, &c, def)?;
            }
        }
        Ok(())
    }

    fn apply(&mut self, txn: &mut Txn, a: &AlterAction, cx: &Cx) -> Result<()> {
        let db = cx.db;
        match a {
            AlterAction::AddColumn(s) => {
                self.def.cols.push(column(txn, s, cx)?);
                self.from.push(None);
                self.rewrite = true;
                check_columns(db, &self.def)?;
            }
            AlterAction::DropColumn { name, if_exists } => {
                if *if_exists && self.def.col(name).is_none() {
                    return Ok(());
                }
                self.drop_column(txn, self.col(name)?, cx)?;
            }
            AlterAction::RenameColumn(from, to) => {
                let i = self.col(from)?;
                if self.def.col(to).is_some_and(|j| j != i) {
                    return err!(Bind, "column \"{to}\" already exists in table \"{}\"", self.def.name);
                }
                for c in &mut self.def.checks {
                    c.text = rewrite_columns(&c.text, |n| if n.eq_ignore_ascii_case(from) { to.clone() } else { n.to_string() })?;
                }
                let me = self.def.name.clone();
                let rename = |k: &mut ForeignDef| k.parent_cols.iter_mut().filter(|c| c.eq_ignore_ascii_case(from)).for_each(|c| *c = to.clone());
                self.def.foreign.iter_mut().filter(|k| k.parent.eq_ignore_ascii_case(&me)).for_each(rename);
                self.update_children(txn, cx, rename)?;
                self.def.cols[i].name = to.clone();
                self.dirty = true;
            }
            AlterAction::RenameTable(to) => {
                self.flush(txn, cx)?;
                let me = self.def.name.clone();
                if !to.eq_ignore_ascii_case(&me) {
                    db.claim_name(txn, to, cx.cancel)?;
                }
                // Conditions may name the table in front of a column.
                for c in &mut self.def.checks {
                    c.text = rewrite_columns(&c.text, |n| n.to_string())?;
                }
                self.def.foreign.iter_mut().filter(|k| k.parent.eq_ignore_ascii_case(&me)).for_each(|k| k.parent = to.clone());
                self.update_children(txn, cx, |k| k.parent = to.clone())?;
                self.def.name = to.clone();
                self.dirty = true;
                self.flush(txn, cx)?;
            }
            AlterAction::SetType { col, ty, not_null } => {
                let i = self.col(col)?;
                let was = self.def.cols[i].ty;
                if self.def.cols[i].identity && !ty.is_int() {
                    return err!(Bind, "identity column \"{col}\" must be an integer");
                }
                if !can_cast(was, *ty) {
                    return err!(Bind, "column \"{col}\" is {} and cannot become {}", was.name(), ty.name());
                }
                self.keys_allow(txn, i, *ty, cx)?;
                self.def.cols[i].ty = *ty;
                default_values(txn, &self.def.cols[i], 0, cx)?;
                // Longer text is stored as before. Everything else is converted.
                let wider = match (was, *ty) {
                    (DataType::Text(_), DataType::Text(None)) => true,
                    (DataType::Text(Some(a)), DataType::Text(Some(b))) => a <= b,
                    (a, b) => a == b,
                };
                self.dirty = true;
                self.rewrite |= !wider;
                if let Some(n) = not_null {
                    self.set_not_null(i, *n)?;
                }
            }
            AlterAction::SetNotNull(col, on) => self.set_not_null(self.col(col)?, *on)?,
            AlterAction::SetDefault(col, text) => {
                let i = self.col(col)?;
                self.def.cols[i].default = text.clone();
                default_values(txn, &self.def.cols[i], 0, cx)?;
                self.dirty = true;
            }
            AlterAction::AddConstraint(s) => match &s.kind {
                ConstraintKind::Primary(cols) | ConstraintKind::Unique(cols) => {
                    let (idx, primary) = (self.def.positions(cols)?, matches!(s.kind, ConstraintKind::Primary(_)));
                    if primary {
                        if self.def.indexes.iter().any(|i| i.primary) {
                            return err!(Bind, "table \"{}\" already has a primary key", self.def.name);
                        }
                        idx.iter().try_for_each(|&i| self.set_not_null(i, true))?;
                    }
                    self.flush(txn, cx)?;
                    *self = Draft::new(db.add_index(txn, &self.t, s.name.clone(), idx, true, primary, cx.cancel)?);
                }
                ConstraintKind::Check(text) => {
                    self.flush(txn, cx)?;
                    let e = add_check(txn, &mut self.def, s, text, cx)?;
                    let mut cols = Vec::new();
                    e.cols(&mut cols);
                    let mut cols: Vec<usize> = cols.into_iter().map(|c| c as usize).collect();
                    cols.sort_unstable();
                    cols.dedup();
                    // Only the new condition; what held before still does.
                    let mut one = self.def.clone();
                    one.cols.iter_mut().for_each(|c| c.not_null = false);
                    one.checks.drain(..one.checks.len() - 1);
                    db.start_writing(txn);
                    live_rows(txn, &self.t, &cols, cx, |_, b| {
                        let mut b = b;
                        for (c, v) in b.cols.iter_mut().enumerate().filter(|(c, _)| !cols.contains(c)) {
                            *v = Arc::new(ColVec::constant(&Value::Null, one.cols[c].ty.phys(), b.len));
                        }
                        check_rows(&one, std::slice::from_ref(&e), &b, cx)
                    })?;
                    self.dirty = true;
                }
                ConstraintKind::Foreign { .. } => {
                    self.flush(txn, cx)?;
                    *self = Draft::new(add_foreign(txn, &self.t, s, cx)?);
                }
            },
            AlterAction::DropConstraint { name, if_exists } => {
                let is = |n: &str| n.eq_ignore_ascii_case(name);
                if let Some(i) = self.def.checks.iter().position(|c| is(&c.name)) {
                    self.def.checks.remove(i);
                } else if let Some(i) = self.def.foreign.iter().position(|c| is(&c.name)) {
                    self.def.foreign.remove(i);
                } else if let Some(i) = self.def.indexes.iter().position(|c| c.unique && is(&c.name)) {
                    self.flush(txn, cx)?;
                    db.children(txn, &self.def.name, LockMode::Shared, cx.cancel)?;
                    db.index_unneeded(txn, &self.def, i)?;
                    self.def.indexes.remove(i);
                } else if *if_exists {
                    return Ok(());
                } else {
                    return err!(Bind, "table \"{}\" has no constraint \"{name}\"", self.def.name);
                }
                self.dirty = true;
            }
        }
        Ok(())
    }

    fn set_not_null(&mut self, i: usize, on: bool) -> Result<()> {
        let c = &mut self.def.cols[i];
        if c.not_null == on {
            return Ok(());
        }
        if !on && (c.identity || self.def.indexes.iter().any(|x| x.primary && x.cols.contains(&i))) {
            return err!(Bind, "column \"{}\" cannot allow NULL: it is an identity column or part of the primary key", c.name);
        }
        if on {
            let sets = |f: &&ForeignDef| f.cols.contains(&i) && [f.on_delete, f.on_update].contains(&RefAction::SetNull);
            if let Some(f) = self.def.foreign.iter().find(sets) {
                return err!(Bind, "column \"{}\" has to allow NULL: foreign key \"{}\" says SET NULL", c.name, f.name);
            }
        }
        c.not_null = on;
        self.dirty = true;
        // Rows that are already deleted may still hold a NULL, which a layout without
        // NULLs could not express. So the live ones move.
        self.rewrite |= on;
        Ok(())
    }

    /// Makes sure that foreign keys still work if a column changes its type.
    fn keys_allow(&self, txn: &mut Txn, i: usize, ty: DataType, cx: &Cx) -> Result<()> {
        let me = self.def.name.clone();
        let stop = |f: &ForeignDef| err!(Bind, "column \"{}\" is part of foreign key \"{}\"; drop that first", self.def.cols[i].name, f.name);
        for f in self.def.foreign.iter().filter(|f| f.cols.contains(&i)) {
            let at = f.cols.iter().position(|c| *c == i).unwrap();
            let parent = if f.parent.eq_ignore_ascii_case(&me) { self.t.clone() } else { cx.db.table(txn, &f.parent, LockMode::Shared, cx.cancel)? };
            let col = parent.def.positions(&f.parent_cols)?[at];
            if !comparable(ty, parent.def.cols[col].ty) {
                return stop(f);
            }
        }
        for c in cx.db.children(txn, &self.t.def.name, LockMode::Shared, cx.cancel)? {
            for f in c.def.foreign.iter().filter(|f| f.parent.eq_ignore_ascii_case(&me)) {
                if let Some(at) = f.parent_cols.iter().position(|c| c.eq_ignore_ascii_case(&self.def.cols[i].name)) {
                    if !comparable(ty, c.def.cols[f.cols[at]].ty) {
                        return stop(f);
                    }
                }
            }
        }
        Ok(())
    }

    fn drop_column(&mut self, txn: &mut Txn, i: usize, cx: &Cx) -> Result<()> {
        let def = &mut self.def;
        let name = def.cols[i].name.clone();
        let used = |what: &str, n: &str| err!(Bind, "column \"{name}\" is used by {what} \"{n}\"; drop that first");
        if let Some(x) = def.indexes.iter().find(|x| x.cols.contains(&i)) {
            return used("index", &x.name);
        }
        if let Some(x) = def.foreign.iter().find(|x| x.cols.contains(&i)) {
            return used("foreign key", &x.name);
        }
        for c in &def.checks {
            let seen = Cell::new(false);
            rewrite_columns(&c.text, |n| {
                seen.set(seen.get() || n.eq_ignore_ascii_case(&name));
                n.to_string()
            })?;
            if seen.get() {
                return used("CHECK constraint", &c.name);
            }
        }
        def.cols.remove(i);
        self.from.remove(i);
        let shift = |v: &mut Vec<usize>| v.iter_mut().filter(|c| **c > i).for_each(|c| *c -= 1);
        def.indexes.iter_mut().for_each(|x| shift(&mut x.cols));
        def.foreign.iter_mut().for_each(|x| shift(&mut x.cols));
        self.rewrite = true;
        let _ = txn;
        check_columns(cx.db, def)
    }
}

pub fn alter_table(txn: &mut Txn, name: &str, actions: &[AlterAction], cx: &Cx) -> Result<()> {
    let mut d = Draft::new(cx.db.table(txn, name, LockMode::Exclusive, cx.cancel)?);
    for a in actions {
        d.apply(txn, a, cx)?;
    }
    d.flush(txn, cx)
}

// ---------------------------------------------------------------- views

/// Returns false if IF NOT EXISTS left things as they were.
pub fn create_view(txn: &mut Txn, name: &str, cols: &[String], text: &str, mode: ViewMode, cx: &Cx) -> Result<bool> {
    let db = cx.db;
    db.lock(txn, &name.to_lowercase(), LockMode::Exclusive, cx.cancel)?;
    match (db.object(txn, name), mode) {
        (Some(Object::Table(_)), _) => return err!(Bind, "\"{name}\" already exists as a table"),
        (Some(_), ViewMode::New) => return err!(Bind, "view \"{name}\" already exists"),
        (Some(_), ViewMode::IfNotExists) => return Ok(false),
        (None, ViewMode::Replace) => return err!(Bind, "view \"{name}\" does not exist"),
        _ => {}
    }
    let found = Binder::new(db, txn, cx.cancel).describe(&View::draft(name, cols, text))?;
    for (i, c) in found.iter().enumerate() {
        if c.0.is_empty() || found[..i].iter().any(|d| d.0.eq_ignore_ascii_case(&c.0)) {
            return err!(Bind, "the columns of a view need distinct names, but \"{}\" comes up twice", c.0);
        }
    }
    db.put_view(txn, name, cols.to_vec(), text.to_string())?;
    Ok(true)
}

// ------------------------------------------------------------ describing what is there

/// The statement that creates a table like this one.
pub fn table_script(t: &Table) -> String {
    let d = &t.def;
    let list = |cols: &[usize]| cols.iter().map(|&c| quote(&d.cols[c].name)).collect::<Vec<_>>().join(", ");
    let mut lines: Vec<String> = d
        .cols
        .iter()
        .map(|c| {
            let id = if c.identity { " IDENTITY" } else { "" };
            let null = if c.not_null { "NOT NULL" } else { "NULL" };
            let def = c.default.as_ref().map_or(String::new(), |d| format!(" DEFAULT {d}"));
            format!("{} {}{id} {null}{def}", quote(&c.name), c.ty.name())
        })
        .collect();
    // Unique keys belong inside, because foreign keys of the same table may need them.
    for i in t.indexes.iter().filter(|i| i.def.unique) {
        let kind = if i.def.primary { "PRIMARY KEY" } else { "UNIQUE" };
        lines.push(format!("CONSTRAINT {} {kind} ({})", quote(&i.def.name), list(&i.def.cols)));
    }
    for c in &d.checks {
        lines.push(format!("CONSTRAINT {} CHECK ({})", quote(&c.name), c.text));
    }
    for f in &d.foreign {
        let to = f.parent_cols.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");
        let act = |on: &str, a| match a {
            RefAction::NoAction => String::new(),
            RefAction::Cascade => format!(" ON {on} CASCADE"),
            RefAction::SetNull => format!(" ON {on} SET NULL"),
            RefAction::SetDefault => format!(" ON {on} SET DEFAULT"),
        };
        lines.push(format!(
            "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({to}){}{}",
            quote(&f.name), list(&f.cols), quote(&f.parent), act("DELETE", f.on_delete), act("UPDATE", f.on_update)
        ));
    }
    let mut out = format!("CREATE TABLE {} (\n    {}\n);", quote(&d.name), lines.join(",\n    "));
    for i in t.indexes.iter().filter(|i| !i.def.unique) {
        out += &format!("\nCREATE INDEX {} ON {} ({});", quote(&i.def.name), quote(&d.name), list(&i.def.cols));
    }
    out
}

pub fn view_script(v: &View) -> String {
    let cols = v.cols.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");
    let cols = if cols.is_empty() { cols } else { format!(" ({cols})") };
    format!("CREATE VIEW {}{cols} AS\n{};", quote(&v.name), v.text)
}

/// The columns a view has right now. Never waits: if another transaction is changing
/// something the view needs, that is an error.
pub fn view_columns(db: &Database, v: &View) -> Result<Vec<(String, DataType)>> {
    let mut txn = db.begin(Isolation::ReadCommitted);
    let r = Binder::new(db, &mut txn, &AtomicBool::new(true)).describe(v);
    db.rollback(txn)?;
    r.map_err(|e| if e.kind == ErrKind::Canceled { Error { msg: "in use by another transaction".into(), ..e } } else { e })
}
