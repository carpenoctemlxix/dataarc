//! DataArc against SQLite, both inside this one process on the same data.
//!
//!     cargo run --release --example versus -- SUITE [--sqlite DLL] [--rows N] [--cache MB]
//!                                             [--only TEXT,TEXT] [--one-core] [--swap] [--dir DIR]
//!
//! SUITE is `queries` (one table of sales and two around it), `tpch` (data and the 22
//! queries modelled on TPC-H; --rows counts orders) or `clients` (many sessions with small
//! statements). Every answer is compared. Results go to standard output, tab separated;
//! `tests/oracle/charts.py` runs everything several times and draws the charts.
//!
//! Both engines keep files on disk with full durability and get the same cache. SQLite
//! uses WAL, helper threads for sorting, fresh statistics, and prepared statements for all
//! small work. DataArc has no prepared statements: it gets SQL text every time.

mod clients;
mod lite;
mod queries;
mod tpch;

use dataarc_engine::db::Options;
use dataarc_engine::engine::Engine;
use dataarc_engine::session::{Outcome, Session, STACK};
use dataarc_engine::types::{fmt_date, DataType, Value};
use lite::{Api, Lite};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    Int(i64),
    Num(f64),
    /// A decimal with two places, only for loading.
    Cents(i64),
    Text(Box<str>),
}
use Cell::*;

pub struct Args {
    pub rows: i64,
    pub cache: usize,
    pub only: Vec<String>,
    pub one_core: bool,
    /// SQLite goes first where the order could matter.
    pub swap: bool,
    pub dir: PathBuf,
    pub api: Api,
}

/// SQLite gives up on a query after this long.
const PATIENCE: Duration = Duration::from_secs(150);

pub struct Pair {
    pub args: Args,
    pub engine: Arc<Engine>,
    pub arc: Session,
    /// Missing in the runs on one core, which only time DataArc.
    pub lite: Option<Lite>,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> isize;
    fn SetProcessAffinityMask(p: isize, mask: usize) -> i32;
}

impl Pair {
    pub fn new(args: Args) -> Pair {
        let bytes = args.cache << 20;
        let engine = Engine::with_options(&args.dir.join("arc"), Options { pool_bytes: bytes, ..Default::default() }).unwrap();
        let mut arc = Session::new(engine.clone());
        arc.run("CREATE DATABASE b; USE b").unwrap();
        let lite = (!args.one_core).then(|| Lite::open(args.api, &args.dir.join("lite.db"), args.cache));
        if let Some(l) = &lite {
            println!("V\tSQLite {}", l.version());
        }
        Pair { args, engine, arc, lite }
    }
    pub fn arc(&mut self, sql: &str) {
        self.arc.run(sql).unwrap_or_else(|e| panic!("DataArc: {e}\n{sql}"));
    }
    /// Runs the same SQL on both without timing it.
    pub fn both(&mut self, sql: &str) {
        self.arc(sql);
        if let Some(l) = &self.lite {
            l.run(sql);
        }
    }
    pub fn wanted(&self, name: &str) -> bool {
        self.args.only.is_empty() || self.args.only.iter().any(|o| o == name)
    }

    /// Times a query on both and compares the answers. Quick ones repeat for a second.
    pub fn query(&mut self, group: &str, name: &str, sql: &str, lite_sql: &str) {
        if !self.wanted(name) {
            return;
        }
        let arc = &mut self.arc;
        let (x, a) = repeat(|out| {
            visit(arc, sql, &mut |i, c| out.add(i, c));
            true
        });
        report(group, name, "DataArc", &x);
        if let Some(l) = &mut self.lite {
            l.limit(Some(PATIENCE));
            let (y, b) = repeat(|out| l.visit(lite_sql, &mut |i, c| out.add(i, c)));
            l.limit(None);
            if y.is_empty() {
                println!("L\t{group}\t{name}\tSQLite\t{}", PATIENCE.as_secs());
                return;
            }
            report(group, name, "SQLite", &y);
            a.compare(b, name);
        }
    }
    /// Times something that changes the data, so it runs once.
    pub fn once(&mut self, group: &str, name: &str, sql: &str, lite_sql: &str) {
        for turn in 0..2 {
            self.quiet();
            let t = Instant::now();
            if (turn == 0) != self.args.swap {
                self.arc(sql);
                report(group, name, "DataArc", &[t.elapsed()]);
            } else if let Some(l) = &self.lite {
                l.run(lite_sql);
                report(group, name, "SQLite", &[t.elapsed()]);
            }
        }
    }
    /// Loads rows the way a program would: DataArc gets INSERTs with 1,000 rows each,
    /// SQLite a prepared INSERT. One transaction. `next` fills the buffer until it is empty.
    pub fn load(&mut self, table: &str, next: &mut dyn FnMut(&mut Vec<Vec<Cell>>)) -> (Duration, Duration, usize) {
        let (mut x, mut y, mut n, mut buf) = (Duration::ZERO, Duration::ZERO, 0, Vec::new());
        self.both("BEGIN");
        loop {
            buf.clear();
            next(&mut buf);
            if buf.is_empty() {
                break;
            }
            n += buf.len();
            let t = Instant::now();
            for part in buf.chunks(1000) {
                let mut sql = format!("INSERT INTO {table} VALUES ");
                for (i, r) in part.iter().enumerate() {
                    sql.push_str(if i > 0 { ",(" } else { "(" });
                    for (i, c) in r.iter().enumerate() {
                        if i > 0 {
                            sql.push(',');
                        }
                        c.sql(&mut sql);
                    }
                    sql.push(')');
                }
                self.arc.run(&sql).unwrap();
            }
            x += t.elapsed();
            if let Some(l) = &self.lite {
                let t = Instant::now();
                let p = l.prepare(&format!("INSERT INTO {table} VALUES ({})", vec!["?"; buf[0].len()].join(",")));
                for r in &buf {
                    p.go(r);
                }
                y += t.elapsed();
            }
        }
        let t = Instant::now();
        self.arc("COMMIT");
        x += t.elapsed();
        if let Some(l) = &self.lite {
            let t = Instant::now();
            l.run("COMMIT");
            y += t.elapsed();
        }
        (x, y, n)
    }
    pub fn loaded(&self, group: &str, name: &str, (x, y): (Duration, Duration)) {
        report(group, name, "DataArc", &[x]);
        if self.lite.is_some() {
            report(group, name, "SQLite", &[y]);
        }
    }
    /// Lets both finish their work on the disk, so neither slows the other's next test.
    pub fn quiet(&mut self) {
        self.arc("CHECKPOINT");
        if let Some(l) = &self.lite {
            l.run("PRAGMA wal_checkpoint(TRUNCATE)");
        }
    }
    /// Statistics for both planners, and everything in the data files.
    pub fn settle(&mut self) {
        self.arc("CHECKPOINT");
        if let Some(l) = &self.lite {
            l.run("ANALYZE; PRAGMA wal_checkpoint(TRUNCATE)");
        }
    }
    pub fn sizes(&self, name: &str) {
        fn walk(p: &Path, n: &mut u64) {
            for e in std::fs::read_dir(p).unwrap().flatten() {
                if e.path().is_dir() {
                    walk(&e.path(), n);
                } else if e.path().extension().is_some_and(|x| x == "rel") {
                    *n += e.metadata().unwrap().len();
                }
            }
        }
        let mut n = 0;
        walk(&self.args.dir.join("arc"), &mut n);
        println!("S\t{name}\tDataArc\t{n}");
        if self.lite.is_some() {
            println!("S\t{name}\tSQLite\t{}", std::fs::metadata(self.args.dir.join("lite.db")).unwrap().len());
        }
    }
}

pub fn report(group: &str, name: &str, engine: &str, t: &[Duration]) {
    let v: Vec<String> = t.iter().map(|t| format!("{:.5}", t.as_secs_f64() * 1e3)).collect();
    println!("T\t{group}\t{name}\t{engine}\t{}", v.join(" "));
}

/// What a query returned: all rows if there are few, sums over the columns if there are many.
#[derive(Default)]
struct Answer {
    rows: Vec<Vec<Cell>>,
    cells: usize,
    ints: i64,
    nums: f64,
    text: usize,
}
impl Answer {
    fn add(&mut self, i: usize, c: Cell) {
        self.cells += 1;
        match &c {
            Int(x) => self.nums += *x as f64,
            Num(x) => self.nums += x,
            Text(t) => {
                self.text += t.len();
                self.ints = self.ints.wrapping_add(t.bytes().map(|b| b as i64).sum());
            }
            _ => self.ints += 1,
        }
        if self.cells <= 100_000 {
            if i == 0 {
                self.rows.push(Vec::new());
            }
            self.rows.last_mut().unwrap().push(c);
        }
    }
    fn compare(mut self, mut o: Answer, name: &str) {
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-5 + 1e-6 * a.abs().max(b.abs());
        assert!(self.cells == o.cells && self.text == o.text && self.ints == o.ints && close(self.nums, o.nums),
            "{name}: answers differ: {}/{} {}/{} {:?} {:?}", self.cells, o.cells, self.nums, o.nums, self.rows.first(), o.rows.first());
        if self.cells > 100_000 {
            return;
        }
        let num = |c: &Cell| match c {
            Int(x) => Some(*x as f64),
            Num(x) => Some(*x),
            _ => None,
        };
        // Equal rows may come in any order; round floats so both sides sort alike.
        let key = |r: &Vec<Cell>| r.iter().map(|c| num(c).map_or(format!("{c:?}"), |x| format!("{x:.3e}"))).collect::<Vec<_>>();
        self.rows.sort_by_cached_key(key);
        o.rows.sort_by_cached_key(key);
        for (a, b) in self.rows.iter().zip(&o.rows) {
            for (p, q) in a.iter().zip(b) {
                let same = match (num(p), num(q)) {
                    (Some(p), Some(q)) => close(p, q),
                    _ => p == q,
                };
                assert!(same, "{name}: answers differ:\n{a:?}\n{b:?}");
            }
        }
    }
}

/// Runs until a second has passed, at most 15 times. Empty if the first run was cut off.
fn repeat(mut f: impl FnMut(&mut Answer) -> bool) -> (Vec<Duration>, Answer) {
    let (begun, mut times, mut first) = (Instant::now(), Vec::new(), None);
    while times.len() < 15 && (times.is_empty() || begun.elapsed().as_secs_f64() < 1.0) {
        let mut out = Answer::default();
        let t = Instant::now();
        if !f(&mut out) {
            break;
        }
        times.push(t.elapsed());
        first.get_or_insert(out);
    }
    (times, first.unwrap_or_default())
}

/// Runs SQL on DataArc and hands every cell to `each`.
pub fn visit(s: &mut Session, sql: &str, each: &mut dyn FnMut(usize, Cell)) {
    let r = s.execute(sql, &mut |r| {
        if let Outcome::Rows(q) = r.outcome {
            for b in &q.batches {
                for i in 0..b.len {
                    for (k, (c, (_, ty))) in b.cols.iter().zip(&q.columns).enumerate() {
                        each(k, match (c.get(i), ty) {
                            (Value::Null, _) => Null,
                            (Value::Int(x), DataType::Decimal(_, s)) => Num(x as f64 / 10f64.powi(*s as i32)),
                            (Value::Int(x), DataType::Date) => Text(fmt_date(x).into()),
                            (Value::Int(x), _) => Int(x),
                            (Value::Bool(x), _) => Int(x as i64),
                            (Value::Float(x), _) => Num(x),
                            (Value::Str(x), _) => Text((*x).into()),
                        });
                    }
                }
            }
        }
    });
    r.unwrap_or_else(|e| panic!("DataArc: {e}\n{sql}"));
}

impl Cell {
    pub fn text(s: impl AsRef<str>) -> Cell {
        Text(s.as_ref().into())
    }
    fn sql(&self, out: &mut String) {
        use std::fmt::Write;
        let _ = match self {
            Null => write!(out, "NULL"),
            Int(x) => write!(out, "{x}"),
            Num(x) => write!(out, "{x:e}"),
            Cents(x) => write!(out, "{}{}.{:02}", if *x < 0 { "-" } else { "" }, x.abs() / 100, x.abs() % 100),
            Text(t) => write!(out, "'{}'", t.replace('\'', "''")),
        };
    }
}

/// Small repeatable random numbers.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let x = self.0 ^ (self.0 >> 32);
        x.wrapping_mul(0x9E3779B97F4A7C15) >> 20
    }
    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo + 1) as u64) as i64
    }
}

fn main() {
    let mut it = std::env::args().skip(1);
    let suite = it.next().unwrap_or_default();
    let (mut dll, mut rows, mut cache, mut only, mut one_core, mut swap, mut dir) = ("sqlite3.dll".to_string(), 0, 512, vec![], false, false, std::env::temp_dir());
    while let Some(k) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| panic!("{k} needs a value"));
        match &k[..] {
            "--sqlite" => dll = val(),
            "--rows" => rows = val().parse().unwrap(),
            "--cache" => cache = val().parse().unwrap(),
            "--only" => only = val().split(',').map(Into::into).collect(),
            "--one-core" => one_core = true,
            "--swap" => swap = true,
            "--dir" => dir = val().into(),
            _ => panic!("unknown option {k}"),
        }
    }
    if one_core {
        assert!(unsafe { SetProcessAffinityMask(GetCurrentProcess(), 1 << 2) } != 0);
    }
    let dir = dir.join(format!("dataarc-versus-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = Args { rows, cache, only, one_core, swap, dir: dir.clone(), api: Api::load(&dll) };
    let run = move || {
        let mut p = Pair::new(a);
        match &suite[..] {
            "queries" => queries::run(&mut p),
            "tpch" => tpch::run(&mut p),
            "clients" => clients::run(&mut p),
            _ => panic!("which suite? queries, tpch or clients"),
        }
        let Pair { engine, arc, lite, .. } = p;
        drop((arc, lite));
        engine.close();
    };
    let ok = std::thread::Builder::new().stack_size(STACK).spawn(run).unwrap().join().is_ok();
    let _ = std::fs::remove_dir_all(&dir);
    std::process::exit(!ok as i32);
}
