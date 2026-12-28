//! Background threads. The window never waits for the engine.

use super::win::{PostMessageW, H};
use super::draw::Icon;
use dataarc_engine::ddl;
use dataarc_engine::engine::Engine;
use dataarc_engine::util::ErrKind;
use dataarc_engine::session::{Outcome, ResultSet, Session, StatementResult, STACK};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering::Release};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const WM_REPLY: u32 = 0x8001;

pub struct ColumnInfo {
    pub name: String,
    pub detail: String,
    pub key: bool,
}
/// An index or constraint.
pub struct IndexInfo {
    pub icon: Icon,
    pub name: String,
    pub detail: String,
}
/// A table or view.
pub struct TableInfo {
    pub name: String,
    pub view: bool,
    /// Why the columns are not known.
    pub error: Option<String>,
    pub cols: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
    pub script: String,
}

pub struct Finished {
    pub sets: Vec<ResultSet>,
    pub messages: String,
    /// Offset of the error in the executed text, if it has a place there.
    pub error: Option<(String, Option<usize>)>,
    pub db: Option<String>,
    pub in_txn: bool,
    pub elapsed: Duration,
    /// Statements other than queries and row changes ran, so the tree may be outdated.
    pub schema: bool,
    /// Only the database was switched; there is no new result.
    pub switched: bool,
    pub canceled: bool,
}

pub enum Reply {
    /// Names of all databases, and the tables of those that were asked for.
    Tree(Result<Vec<String>, String>, Vec<(String, Result<Vec<TableInfo>, String>)>),
    Finished(u64, Finished),
}

#[derive(Clone)]
pub struct Notify {
    pub hwnd: H,
    pub tx: Sender<Reply>,
}
impl Notify {
    fn send(&self, r: Reply) {
        if self.tx.send(r).is_ok() {
            unsafe { PostMessageW(self.hwnd, WM_REPLY, 0, 0) };
        }
    }
}

fn spawn(f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new().stack_size(STACK).spawn(f).expect("cannot start a thread")
}

/// Reads the object tree. Opening a database can take a moment, because it may recover.
pub fn explorer(engine: Arc<Engine>, to: Notify) -> Sender<BTreeSet<String>> {
    let (tx, rx) = channel::<BTreeSet<String>>();
    spawn(move || {
        while let Ok(mut open) = rx.recv() {
            while let Ok(newer) = rx.try_recv() {
                open = newer;
            }
            let names = engine.databases().map_err(|e| e.msg);
            let known = |d: &String| names.as_ref().is_ok_and(|n| n.contains(d));
            let tables = open.into_iter().filter(known).map(|d| { let t = tables(&engine, &d); (d, t) }).collect();
            to.send(Reply::Tree(names, tables));
        }
    });
    tx
}

fn tables(engine: &Engine, db: &str) -> Result<Vec<TableInfo>, String> {
    let db = engine.database(db).map_err(|e| e.msg)?;
    let mut out = Vec::new();
    for t in db.tables() {
        let d = &t.def;
        let list = |cols: &[usize]| cols.iter().map(|&c| &d.cols[c].name[..]).collect::<Vec<_>>().join(", ");
        let primary = t.indexes.iter().find(|i| i.def.primary);
        let cols = d.cols.iter().enumerate().map(|(i, c)| ColumnInfo {
            name: c.name.clone(),
            detail: format!("{}, {}", c.ty.name(), if c.not_null { "not null" } else { "null" }),
            key: primary.is_some_and(|p| p.def.cols.contains(&i)),
        });
        let mut indexes = Vec::new();
        for i in &t.indexes {
            let kind = if i.def.primary { "primary key" } else if i.def.unique { "unique" } else { "index" };
            indexes.push(IndexInfo { icon: Icon::Index, name: i.def.name.clone(), detail: format!("{kind} on {}", list(&i.def.cols)) });
        }
        for f in &d.foreign {
            indexes.push(IndexInfo { icon: Icon::Link, name: f.name.clone(), detail: format!("{} to {} ({})", list(&f.cols), f.parent, f.parent_cols.join(", ")) });
        }
        for c in &d.checks {
            let one_line = c.text.split_whitespace().collect::<Vec<_>>().join(" ");
            indexes.push(IndexInfo { icon: Icon::Check, name: c.name.clone(), detail: format!("check {one_line}") });
        }
        out.push(TableInfo { name: d.name.clone(), view: false, error: None, cols: cols.collect(), indexes, script: ddl::table_script(&t) });
    }
    for v in db.views() {
        let (cols, error) = match ddl::view_columns(&db, &v) {
            Ok(c) => (c, None),
            Err(e) => (vec![], Some(e.msg)),
        };
        let cols = cols.into_iter().map(|(name, ty)| ColumnInfo { name, detail: ty.name(), key: false }).collect();
        out.push(TableInfo { name: v.name.clone(), view: true, error, cols, indexes: vec![], script: ddl::view_script(&v) });
    }
    Ok(out)
}

pub enum Job {
    Run(String),
    Use(String),
    /// Switches to a database, then runs.
    RunIn(String, String),
}

/// One query tab's connection to the engine.
pub struct Worker {
    tx: Option<Sender<Job>>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    pub fn new(id: u64, engine: Arc<Engine>, to: Notify) -> Worker {
        let (tx, rx) = channel();
        let s = Session::new(engine);
        let cancel = s.cancel.clone();
        Worker { tx: Some(tx), cancel, thread: Some(spawn(move || serve(id, s, rx, to))) }
    }
    pub fn send(&self, j: Job) {
        let _ = self.tx.as_ref().unwrap().send(j);
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Release);
    }
    /// Ends the session. Its open transaction rolls back.
    pub fn stop(&mut self) {
        self.tx = None;
        self.cancel();
    }
    pub fn join(&mut self) {
        self.stop();
        while let Some(t) = &self.thread {
            if t.is_finished() {
                break;
            }
            // A statement starting right now resets the flag, so keep asking.
            self.cancel();
            std::thread::sleep(Duration::from_millis(1));
        }
        self.thread = None;
    }
}

fn serve(id: u64, mut s: Session, rx: Receiver<Job>, to: Notify) {
    while let Ok(j) = rx.recv() {
        let begun = Instant::now();
        let (mut sets, mut messages, mut schema) = (Vec::new(), String::new(), false);
        let ready = match &j {
            Job::Use(d) | Job::RunIn(d, _) => s.use_database(d),
            Job::Run(_) => Ok(()),
        };
        let r = match &j {
            Job::Run(sql) | Job::RunIn(_, sql) if ready.is_ok() => s.execute(sql, &mut |r: StatementResult| {
                let ms = r.elapsed.as_secs_f64() * 1e3;
                let plural = |n: usize| if n == 1 { "" } else { "s" };
                messages += &match r.outcome {
                    Outcome::Rows(q) => {
                        let n = q.rows;
                        sets.push(q);
                        format!("{} row{} returned ({ms:.1} ms)\n", group(n), plural(n))
                    }
                    Outcome::Changed(what, n) => format!("{} row{} {what} ({ms:.1} ms)\n", group(n), plural(n)),
                    Outcome::Done(m) => {
                        schema = true;
                        format!("{m} ({ms:.1} ms)\n")
                    }
                };
            }),
            _ => ready,
        };
        let elapsed = begun.elapsed();
        let canceled = r.as_ref().is_err_and(|e| e.kind == ErrKind::Canceled);
        let error = r.err().map(|e| (e.msg, e.pos));
        let db = s.database().map(|d| d.name.clone());
        to.send(Reply::Finished(id, Finished { sets, messages, error, db, in_txn: s.in_transaction(), elapsed, schema, switched: matches!(j, Job::Use(_)), canceled }));
    }
}

/// 1234567 as 1,234,567.
pub fn group(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}
