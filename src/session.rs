//! A client session: runs SQL text and keeps the transaction between statements.

use crate::bind::{assignable, Binder};
use crate::db::*;
use crate::engine::Engine;
use crate::exec::dml::{self, Source};
use crate::exec::expr::Ex;
use crate::exec::{collect, Cx, SubCache};
use crate::plan::Plan;
use crate::sql::ast::*;
use crate::sql::parser;
use crate::txn::*;
use crate::types::*;
use crate::util::*;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct ResultSet {
    pub columns: Vec<(String, DataType)>,
    pub batches: Vec<Batch>,
    pub rows: usize,
}
pub enum Outcome {
    Rows(ResultSet),
    /// A statement that changed rows, and how many.
    Changed(&'static str, usize),
    Done(String),
}
pub struct StatementResult {
    pub outcome: Outcome,
    pub elapsed: Duration,
}

pub struct Session {
    engine: Arc<Engine>,
    db: Option<Arc<Database>>,
    txn: Option<Txn>,
    isolation: Isolation,
    pub cancel: Cancel,
}

/// Stack for threads that run SQL. Deeply nested queries recurse.
pub const STACK: usize = 64 << 20;

/// Local time in microseconds since the epoch.
fn local_now() -> i64 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetLocalTime(t: *mut [u16; 8]);
        }
        let mut t = [0u16; 8];
        unsafe { GetLocalTime(&mut t) };
        let [y, mo, _, d, h, mi, s, ms] = t.map(|x| x as i64);
        days_from_civil(y, mo, d) * DAY_US + ((h * 60 + mi) * 60 + s) * 1_000_000 + ms * 1000
    }
    #[cfg(not(windows))]
    {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64)
    }
}

impl Session {
    pub fn new(engine: Arc<Engine>) -> Session {
        Session { engine, db: None, txn: None, isolation: Isolation::ReadCommitted, cancel: Default::default() }
    }

    pub fn database(&self) -> Option<&Arc<Database>> {
        self.db.as_ref()
    }
    pub fn in_transaction(&self) -> bool {
        self.txn.is_some()
    }

    fn leave_db(&mut self) {
        if let Some(d) = self.db.take() {
            d.sessions.fetch_sub(1, AcqRel);
        }
    }

    pub fn use_database(&mut self, name: &str) -> Result<()> {
        if self.txn.is_some() {
            return err!(Other, "finish the open transaction before switching databases");
        }
        let d = self.engine.attach(name)?;
        self.leave_db();
        self.db = Some(d);
        Ok(())
    }

    /// Runs all statements in the text and reports each result. Stops at the first error.
    pub fn execute(&mut self, sql: &str, report: &mut dyn FnMut(StatementResult)) -> Result<()> {
        self.cancel.store(false, Release);
        for p in parser::parse(sql)? {
            let start = Instant::now();
            let outcome = self.statement(&p.stmt).map_err(|mut e| {
                // Errors without a position point at their statement.
                if e.kind != ErrKind::Canceled {
                    e.pos.get_or_insert(p.start);
                }
                e
            })?;
            report(StatementResult { outcome, elapsed: start.elapsed() });
        }
        Ok(())
    }

    /// Runs the text and returns all results.
    pub fn run(&mut self, sql: &str) -> Result<Vec<StatementResult>> {
        let mut v = Vec::new();
        self.execute(sql, &mut |r| v.push(r))?;
        Ok(v)
    }

    /// Runs one query and returns its rows as values.
    pub fn query(&mut self, sql: &str) -> Result<Vec<Vec<Value>>> {
        let mut out = Vec::new();
        for r in self.run(sql)? {
            if let Outcome::Rows(s) = r.outcome {
                for b in &s.batches {
                    out.extend((0..b.len).map(|i| b.cols.iter().map(|c| c.get(i)).collect()));
                }
            }
        }
        Ok(out)
    }

    fn need_db(&self) -> Result<Arc<Database>> {
        match &self.db {
            Some(d) => Ok(d.clone()),
            None => err!(Bind, "no database selected; run USE <name> first"),
        }
    }
    fn outside_txn(&self, what: &str) -> Result<()> {
        if self.txn.is_some() { err!(Other, "{what} cannot run inside a transaction") } else { Ok(()) }
    }

    fn statement(&mut self, s: &Stmt) -> Result<Outcome> {
        let done = |s: &str| Ok(Outcome::Done(s.to_string()));
        match s {
            Stmt::Use(name) => {
                self.use_database(name)?;
                Ok(Outcome::Done(format!("Using database {}", self.db.as_ref().unwrap().name)))
            }
            Stmt::CreateDatabase { name, if_not_exists, page_size } => {
                self.outside_txn("CREATE DATABASE")?;
                if *if_not_exists && self.engine.databases()?.iter().any(|d| d.eq_ignore_ascii_case(name)) {
                    return Ok(Outcome::Done(format!("Database {name} already exists")));
                }
                self.engine.create_database(name, *page_size)?;
                Ok(Outcome::Done(format!("Database {name} created")))
            }
            Stmt::DropDatabase { name, if_exists } => {
                self.outside_txn("DROP DATABASE")?;
                if *if_exists && !self.engine.databases()?.iter().any(|d| d.eq_ignore_ascii_case(name)) {
                    return Ok(Outcome::Done(format!("Database {name} does not exist")));
                }
                if self.db.as_ref().is_some_and(|d| d.name.eq_ignore_ascii_case(name)) {
                    self.leave_db();
                }
                self.engine.drop_database(name)?;
                Ok(Outcome::Done(format!("Database {name} dropped")))
            }
            Stmt::Begin(iso) => {
                let db = self.need_db()?;
                self.outside_txn("BEGIN")?;
                self.txn = Some(db.begin(iso.unwrap_or(self.isolation)));
                done("Transaction started")
            }
            Stmt::Commit => match self.txn.take() {
                Some(t) => {
                    self.need_db()?.commit(t)?;
                    done("Transaction committed")
                }
                None => err!(Other, "there is no open transaction to commit"),
            },
            Stmt::Rollback(None) => match self.txn.take() {
                Some(t) => {
                    self.need_db()?.rollback(t)?;
                    done("Transaction rolled back")
                }
                None => err!(Other, "there is no open transaction to roll back"),
            },
            Stmt::Rollback(Some(name)) | Stmt::Savepoint(name) | Stmt::Release(name) => {
                let db = self.need_db()?;
                let Some(t) = &mut self.txn else { return err!(Other, "savepoints need an open transaction") };
                match s {
                    Stmt::Savepoint(_) => db.savepoint(t, name),
                    Stmt::Release(_) => db.release_savepoint(t, name)?,
                    _ => db.rollback_to_savepoint(t, name)?,
                }
                done("OK")
            }
            Stmt::SetIsolation(i) => {
                self.isolation = *i;
                match &mut self.txn {
                    Some(t) if t.snap.is_some() => return err!(Other, "the isolation level must be set before the transaction's first query"),
                    Some(t) => t.isolation = *i,
                    None => {}
                }
                done("Isolation level set")
            }
            Stmt::Vacuum(table) => {
                self.outside_txn("VACUUM")?;
                let db = self.need_db()?;
                let names = match table {
                    Some(t) => vec![t.clone()],
                    None => db.tables().iter().map(|t| t.def.name.clone()).collect(),
                };
                let mut n = 0;
                for t in names {
                    n += db.vacuum(&t, &self.cancel)?;
                }
                Ok(Outcome::Done(format!("Vacuum removed {n} old row versions")))
            }
            Stmt::Checkpoint => {
                self.need_db()?.checkpoint()?;
                done("Checkpoint complete")
            }
            _ => self.in_txn(s),
        }
    }

    /// Runs a statement in the open transaction, or in one of its own.
    fn in_txn(&mut self, s: &Stmt) -> Result<Outcome> {
        const SAVE: &str = "\0statement";
        let db = self.need_db()?;
        db.store.wal.trusted()?;
        let explicit = self.txn.is_some();
        let mut txn = self.txn.take().unwrap_or_else(|| db.begin(self.isolation));
        let mut retries = 0;
        let result = loop {
            db.savepoint(&mut txn, SAVE);
            // A bug must not take the process down. The statement fails and is undone.
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_statement(&db, &mut txn, s, &self.cancel)))
                .unwrap_or_else(|p| {
                    let m = p.downcast_ref::<String>().map(|s| &s[..]).or(p.downcast_ref::<&str>().copied()).unwrap_or("unknown");
                    err!(Other, "internal error: {m}")
                });
            match r {
                Ok(o) => {
                    // It can only be missing, and then there is nothing to release.
                    let _ = db.release_savepoint(&mut txn, SAVE);
                    break Ok(o);
                }
                // The log has stopped, after a failed write or a panic in the middle of a
                // change. Nothing can be undone any more; a reopen settles it.
                Err(e) if txn.writer.is_some() && db.store.wal.stopped().is_err() => {
                    db.abandon(txn);
                    return Err(match e.kind {
                        ErrKind::Io => e,
                        _ => Error { msg: format!("{}; the database has stopped writing, reopen it to recover", e.msg), ..e },
                    });
                }
                // A statement on its own can simply start over as a new transaction. Ending the
                // old one matters: others may wait for it, although its changes are undone.
                Err(e) if !explicit && (e.kind == ErrKind::Conflict || (e.kind == ErrKind::Deadlock && retries < 20)) => {
                    retries += (e.kind == ErrKind::Deadlock) as u32;
                    db.rollback(txn)?;
                    txn = db.begin(self.isolation);
                }
                Err(e) => {
                    let fatal = e.kind == ErrKind::Deadlock || (e.kind == ErrKind::Conflict && txn.isolation == Isolation::Snapshot);
                    if fatal || !explicit {
                        db.rollback(txn)?;
                        return Err(match e.kind {
                            ErrKind::Conflict => Error { msg: format!("{}; the transaction was rolled back", e.msg), ..e },
                            _ => e,
                        });
                    }
                    let undone = db.rollback_to_savepoint(&mut txn, SAVE).and_then(|_| db.release_savepoint(&mut txn, SAVE));
                    if let Err(u) = undone {
                        // The statement's changes are still there, so the transaction cannot go on.
                        db.abandon(txn);
                        return Err(u);
                    }
                    // Read committed: start the statement over and see the latest data.
                    if e.kind == ErrKind::Conflict {
                        continue;
                    }
                    break Err(e);
                }
            }
        };
        if explicit {
            self.txn = Some(txn);
        } else {
            db.commit(txn)?;
        }
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let (Some(t), Some(d)) = (self.txn.take(), &self.db) {
            let _ = d.rollback(t);
        }
        self.leave_db();
    }
}

fn run_statement(db: &Arc<Database>, txn: &mut Txn, s: &Stmt, cancel: &AtomicBool) -> Result<Outcome> {
    let subs = SubCache::default();
    let now = local_now();
    // Planning takes the table locks, so the snapshot has to come after it.
    macro_rules! context {
        ($snap:ident) => {
            Cx { db, snap: &$snap, cancel, params: vec![], subs: &subs, now, workers: crate::par::threads() }
        };
    }
    match s {
        Stmt::Query(q) => {
            let b = Binder::new(db, txn, cancel).query(q)?;
            db.statement_snapshot(txn);
            let snap = txn.snap.as_ref().unwrap().snap.clone();
            let batches = collect(&b.plan, &context!(snap))?;
            Ok(Outcome::Rows(ResultSet {
                columns: b.names.into_iter().zip(b.plan.types.iter().copied()).collect(),
                rows: batches.iter().map(|b| b.len).sum(),
                batches,
            }))
        }
        Stmt::Explain(inner) => {
            let mut lines = Vec::new();
            plan_of(db, txn, inner, cancel)?.explain(0, &mut lines);
            let mut c = ColVec::new(Phys::Str);
            lines.iter().for_each(|l| c.push(&Value::Str(l[..].into())));
            let b = Batch { cols: vec![Arc::new(c)], len: lines.len(), ord: 0 };
            Ok(Outcome::Rows(ResultSet { columns: vec![("plan".into(), DataType::Text(None))], rows: b.len, batches: vec![b] }))
        }
        Stmt::Insert { table, cols, source } => {
            let t = db.table(txn, table, LockMode::Shared, cancel)?;
            let mut targets = Vec::new();
            for c in cols {
                match t.def.col(c) {
                    Some(i) if targets.contains(&i) => return err!(Bind, "column \"{c}\" is listed twice"),
                    Some(i) => targets.push(i),
                    None => return err!(Bind, "column \"{c}\" does not exist in table \"{}\"", t.def.name),
                }
            }
            let mut b = Binder::new(db, txn, cancel);
            let mut defaults = Vec::new();
            for c in &t.def.cols {
                defaults.push(match &c.default {
                    Some(d) => Some(b.constant(&parser::parse_expr(d)?)?),
                    None => None,
                });
            }
            let mut fit = |width: usize| -> Result<()> {
                if cols.is_empty() {
                    // Without a column list, identity columns may be left out.
                    let all: Vec<usize> = (0..t.def.cols.len()).collect();
                    let plain: Vec<usize> = all.iter().copied().filter(|&i| !t.def.cols[i].identity).collect();
                    targets = if width == plain.len() { plain } else { all };
                }
                if targets.len() != width {
                    return err!(Bind, "INSERT has {} target columns but {width} values", targets.len());
                }
                Ok(())
            };
            let src = match source {
                None => {
                    targets.clear();
                    Source::Rows(vec![vec![]])
                }
                Some(Query { ctes, body: Body::Values(rows), order_by, limit: None, offset: None }) if ctes.is_empty() && order_by.is_empty() => {
                    fit(rows[0].len())?;
                    let mut out = Vec::with_capacity(rows.len());
                    for r in rows {
                        if r.len() != targets.len() {
                            return err!(Bind, "INSERT has {} target columns but {} values", targets.len(), r.len());
                        }
                        let row: Result<Vec<Ex>> = r.iter().zip(&targets).map(|(e, &c)| assignable(b.constant(e)?, &t.def.cols[c])).collect();
                        out.push(row?);
                    }
                    Source::Rows(out)
                }
                Some(q) => {
                    let p = b.query(q)?.plan;
                    fit(p.types.len())?;
                    for (&ty, &c) in p.types.iter().zip(&targets) {
                        assignable(Ex::new(crate::exec::expr::Kind::Col(0), ty), &t.def.cols[c])?;
                    }
                    Source::Plan(p)
                }
            };
            db.start_writing(txn);
            db.statement_snapshot(txn);
            let snap = txn.snap.as_ref().unwrap().snap.clone();
            let n = dml::insert(db, txn, &t, &targets, &defaults, &src, &context!(snap))?;
            Ok(Outcome::Changed("inserted", n))
        }
        Stmt::Update { table, .. } | Stmt::Delete { table, .. } => {
            let p = plan_of(db, txn, s, cancel)?;
            let t = db.table(txn, table, LockMode::Shared, cancel)?;
            db.start_writing(txn);
            db.statement_snapshot(txn);
            let snap = txn.snap.as_ref().unwrap().snap.clone();
            let cx = context!(snap);
            if matches!(s, Stmt::Update { .. }) {
                return Ok(Outcome::Changed("updated", dml::update(db, txn, &t, &p, &cx)?));
            }
            Ok(Outcome::Changed("deleted", dml::delete(db, txn, &t, &p, &cx)?))
        }
        Stmt::CreateTable { name, if_not_exists, cols, keys } => {
            if *if_not_exists && db.find_table(txn, name).is_some() {
                return Ok(Outcome::Done(format!("Table {name} already exists")));
            }
            create_table(db, txn, name, cols, keys, cancel)?;
            Ok(Outcome::Done(format!("Table {name} created")))
        }
        Stmt::DropTable { names, if_exists } => {
            for n in names {
                if !*if_exists || db.find_table(txn, n).is_some() {
                    db.drop_table(txn, n, cancel)?;
                }
            }
            Ok(Outcome::Done(format!("Table {} dropped", names.join(", "))))
        }
        Stmt::Truncate(name) => {
            db.truncate(txn, name, cancel)?;
            Ok(Outcome::Done(format!("Table {name} truncated")))
        }
        Stmt::CreateIndex { name, table, cols, unique, if_not_exists } => {
            if *if_not_exists && db.table_of_index(txn, name).is_some() {
                return Ok(Outcome::Done(format!("Index {name} already exists")));
            }
            db.create_index(txn, name, table, cols, *unique, cancel)?;
            Ok(Outcome::Done(format!("Index {name} created")))
        }
        Stmt::DropIndex { name, table, if_exists } => {
            let Some(owner) = db.table_of_index(txn, name) else {
                if *if_exists {
                    return Ok(Outcome::Done(format!("Index {name} does not exist")));
                }
                return err!(Bind, "index \"{name}\" does not exist");
            };
            db.drop_index(txn, name, table.as_ref().unwrap_or(&owner), cancel)?;
            Ok(Outcome::Done(format!("Index {name} dropped")))
        }
        _ => unreachable!("handled by the session"),
    }
}

fn plan_of(db: &Arc<Database>, txn: &mut Txn, s: &Stmt, cancel: &AtomicBool) -> Result<Plan> {
    match s {
        Stmt::Query(q) => Ok(Binder::new(db, txn, cancel).query(q)?.plan),
        Stmt::Insert { source: Some(q), .. } => Ok(Binder::new(db, txn, cancel).query(q)?.plan),
        Stmt::Update { table, alias, sets, from, filter } => {
            let t = db.table(txn, table, LockMode::Shared, cancel)?;
            Binder::new(db, txn, cancel).target(&t, alias.as_deref(), Some(sets), from.as_ref(), filter.as_ref())
        }
        Stmt::Delete { table, alias, filter } => {
            let t = db.table(txn, table, LockMode::Shared, cancel)?;
            Binder::new(db, txn, cancel).target(&t, alias.as_deref(), None, None, filter.as_ref())
        }
        _ => err!(Bind, "EXPLAIN works on SELECT, INSERT ... SELECT, UPDATE and DELETE"),
    }
}

fn create_table(db: &Arc<Database>, txn: &mut Txn, name: &str, specs: &[ColumnSpec], keys: &[KeySpec], cancel: &AtomicBool) -> Result<()> {
    let mut cols: Vec<ColumnDef> = Vec::new();
    for s in specs {
        if cols.iter().any(|c| c.name.eq_ignore_ascii_case(&s.name)) {
            return err!(Bind, "column \"{}\" is defined twice", s.name);
        }
        if s.identity && !s.ty.is_int() {
            return err!(Bind, "identity column \"{}\" must be an integer", s.name);
        }
        let c = ColumnDef { name: s.name.clone(), ty: s.ty, not_null: s.not_null, identity: s.identity, default: s.default.clone() };
        if let Some(d) = &c.default {
            let e = assignable(Binder::new(db, txn, cancel).constant(&parser::parse_expr(d)?)?, &c)?;
            if let Some(v) = e.as_const() {
                crate::exec::expr::cast(&Arc::new(ColVec::constant(v, e.ty.phys(), 1)), e.ty, c.ty, true)?;
            }
        }
        cols.push(c);
    }
    if specs.iter().filter(|c| c.identity).count() > 1 {
        return err!(Bind, "a table can have only one identity column");
    }
    if cols.is_empty() || cols.len() > 1000 {
        return err!(Bind, "a table needs between 1 and 1000 columns");
    }
    let fixed = crate::storage::heap::RowLayout::new(&cols.iter().map(|c| (c.ty, true)).collect::<Vec<_>>()).fixed_size();
    if fixed > db.store.pool.page_size / 2 {
        return err!(Bind, "the table has too many columns for its page size");
    }
    let mut indexes: Vec<(Option<String>, Vec<usize>, bool, bool)> = Vec::new();
    for (i, s) in specs.iter().enumerate() {
        if s.primary {
            indexes.push((None, vec![i], true, true));
        }
        if s.unique {
            indexes.push((None, vec![i], true, false));
        }
    }
    for k in keys {
        let mut v = Vec::new();
        for c in &k.cols {
            let Some(i) = cols.iter().position(|d| d.name.eq_ignore_ascii_case(c)) else {
                return err!(Bind, "key column \"{c}\" does not exist");
            };
            if v.contains(&i) {
                return err!(Bind, "key column \"{c}\" is listed twice");
            }
            v.push(i);
            if k.primary {
                cols[i].not_null = true;
            }
        }
        indexes.push((k.name.clone(), v, true, k.primary));
    }
    if indexes.iter().filter(|i| i.3).count() > 1 {
        return err!(Bind, "a table can have only one primary key");
    }
    indexes.sort_by_key(|i| !i.3);
    db.create_table(txn, name, cols, indexes, cancel)?;
    Ok(())
}
