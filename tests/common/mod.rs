#![allow(dead_code)]
use dataarc_engine::db::Options;
use dataarc_engine::engine::Engine;
use dataarc_engine::session::{Outcome, Session, STACK};
use dataarc_engine::util::{ErrKind, Error};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::Arc;

/// A data directory that disappears with the test.
pub struct Dir(pub PathBuf);
impl Dir {
    pub fn new() -> Dir {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!("dataarc-test-{}-{}", std::process::id(), N.fetch_add(1, Relaxed)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn small() -> Options {
    Options { page_size: 4096, pool_bytes: 2 << 20, checkpoint_bytes: 4 << 20 }
}

/// Runs `f` with a session on a fresh database called `t`.
pub fn with_db(options: Options, f: impl FnOnce(&Arc<Engine>, &mut Session) + Send) {
    let dir = Dir::new();
    let run = || {
        let e = Engine::with_options(&dir.0, options).unwrap();
        let mut s = Session::new(e.clone());
        s.run("CREATE DATABASE t; USE t").unwrap();
        f(&e, &mut s);
        if !s.in_transaction() {
            check(&s);
        }
        drop(s);
        e.close();
    };
    std::thread::scope(|s| {
        std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, run).unwrap().join().unwrap_or_else(|p| std::panic::resume_unwind(p));
    });
}

/// Verifies the physical structure of every table and index.
pub fn check(s: &Session) {
    let db = s.database().unwrap();
    for t in db.tables() {
        db.check_table(&t).unwrap_or_else(|e| panic!("table {}: {e}", t.def.name));
    }
}

pub fn open(e: &Arc<Engine>) -> Session {
    let mut s = Session::new(e.clone());
    s.use_database("t").unwrap();
    s
}

/// All rows as text, columns joined by `|`, rows by a space-free newline.
pub fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    for r in s.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
        match r.outcome {
            Outcome::Rows(q) => {
                for b in &q.batches {
                    for i in 0..b.len {
                        let v: Vec<String> = b.cols.iter().zip(&q.columns).map(|(c, t)| c.get(i).display(t.1)).collect();
                        out.push(v.join("|"));
                    }
                }
            }
            Outcome::Changed(_, n) => out.push(format!("#{n}")),
            Outcome::Done(_) => {}
        }
    }
    out
}
pub fn one(s: &mut Session, sql: &str) -> String {
    rows(s, sql).join(" ")
}
pub fn fails(s: &mut Session, sql: &str) -> Error {
    match s.run(sql) {
        Err(e) => e,
        Ok(_) => panic!("{sql}: should fail"),
    }
}
pub fn fails_with(s: &mut Session, sql: &str, kind: ErrKind) {
    let e = fails(s, sql);
    assert_eq!(e.kind, kind, "{sql}: {e}");
}

/// Small deterministic generator for tests.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
