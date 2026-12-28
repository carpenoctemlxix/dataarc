//! Durability: kills a working process and simulates power loss, then checks that every
//! acknowledged transaction is there, no partial one is, and all structures are intact.
mod common;
use common::*;
use dataarc_engine::db::Options;
use dataarc_engine::engine::Engine;
use dataarc_engine::session::{Session, STACK};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const WRITERS: usize = 4;

fn on_big_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, f).unwrap().join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
}

const SCHEMA: &str = "CREATE DATABASE t; USE t;
    CREATE TABLE log (w INT, n INT, PRIMARY KEY (w, n));
    CREATE TABLE item (id INT PRIMARY KEY, w INT, n INT, pad TEXT);
    CREATE INDEX i_wn ON item (w, n);
    CREATE TABLE tip (w INT PRIMARY KEY, n INT, items INT);
    INSERT INTO tip VALUES (0, 0, 0), (1, 0, 0), (2, 0, 0), (3, 0, 0)";

/// One transaction of writer `w`. All tables agree on its number `n` or it is torn.
fn step(s: &mut Session, w: usize, n: u64, r: &mut Rng) {
    let k = r.below(12) + 1;
    let base = w as u64 * 10_000_000 + n * 20;
    s.run(&format!("BEGIN; INSERT INTO log VALUES ({w}, {n})")).unwrap();
    for i in 0..k {
        // Sizes vary up to values stored out of line.
        let pad = "z".repeat(if r.below(20) == 0 { 9000 } else { r.below(300) as usize });
        s.run(&format!("INSERT INTO item VALUES ({}, {w}, {n}, '{pad}')", base + i)).unwrap();
    }
    // Also remove one older batch and change another, so all kinds of records occur.
    let old = n.saturating_sub(r.below(30) + 1);
    s.run(&format!("DELETE FROM item WHERE w = {w} AND n = {old}")).unwrap();
    s.run(&format!("UPDATE item SET pad = pad || 'y' WHERE w = {w} AND n = {}", n.saturating_sub(31))).unwrap();
    if r.below(5) == 0 {
        // Work that is rolled back must leave no trace.
        s.run(&format!("SAVEPOINT p; DELETE FROM item WHERE w = {w}; UPDATE tip SET n = -1 WHERE w = {w}; ROLLBACK TO p")).unwrap();
    }
    s.run(&format!("UPDATE tip SET n = {n}, items = (SELECT COUNT(*) FROM item WHERE w = {w}) WHERE w = {w}")).unwrap();
}

/// The child: works until killed and prints each commit after it is acknowledged.
/// Does nothing when run as a normal test.
#[test]
fn child_worker() {
    let Some(dir) = std::env::var_os("DATAARC_CRASH_DIR") else { return };
    let checkpoint_bytes = std::env::var("DATAARC_CRASH_CHECKPOINT").unwrap().parse().unwrap();
    let e = Engine::with_options(Path::new(&dir), Options { checkpoint_bytes, pool_bytes: 512 << 10, ..small() }).unwrap();
    if std::env::var_os("DATAARC_CRASH_ALTER").is_some() {
        return on_big_stack(|| alter_forever(&mut open(&e)));
    }
    std::thread::scope(|x| {
        for w in 0..WRITERS {
            let e = e.clone();
            std::thread::Builder::new()
                .stack_size(STACK)
                .spawn_scoped(x, move || {
                    let mut s = open(&e);
                    let mut n: u64 = one(&mut s, &format!("SELECT n FROM tip WHERE w = {w}")).parse().unwrap();
                    let mut r = Rng(n * 31 + w as u64 + 1);
                    loop {
                        n += 1;
                        step(&mut s, w, n, &mut r);
                        if r.below(10) == 0 {
                            s.run("ROLLBACK").unwrap();
                            n -= 1;
                            continue;
                        }
                        s.run("COMMIT").unwrap();
                        let mut o = std::io::stdout().lock();
                        writeln!(o, "ack {w} {n}").unwrap();
                        o.flush().unwrap();
                    }
                })
                .unwrap();
        }
    });
}

/// Runs the child for a while, kills it and returns the last acknowledged commit per writer.
fn run_and_kill(dir: &Path, ms: u64, checkpoint: u64) -> BTreeMap<usize, u64> {
    kill_after(Command::new(std::env::current_exe().unwrap()), dir, ms, checkpoint)
}
fn kill_after(mut c: Command, dir: &Path, ms: u64, checkpoint: u64) -> BTreeMap<usize, u64> {
    let mut c = c
        .args(["--exact", "child_worker", "--nocapture"])
        .env("DATAARC_CRASH_DIR", dir)
        .env("DATAARC_CRASH_CHECKPOINT", checkpoint.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = c.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut acked = BTreeMap::new();
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            // The kill can cut the last line short; that commit then counts as not acknowledged.
            if let [.., "ack", w, n] = line.split(' ').collect::<Vec<_>>()[..] {
                if let (Ok(w), Ok(n)) = (w.parse(), n.parse()) {
                    acked.insert(w, n);
                }
            }
        }
        acked
    });
    std::thread::sleep(Duration::from_millis(ms));
    assert!(c.try_wait().unwrap().is_none(), "the child stopped by itself");
    c.kill().unwrap();
    c.wait().unwrap();
    reader.join().unwrap()
}

/// Opens the database, which recovers it, and checks everything.
/// Returns the last transaction found per writer.
fn verify(dir: &Path, acked: &BTreeMap<usize, u64>) -> Vec<u64> {
    on_big_stack(|| {
        let e = Engine::with_options(dir, small()).unwrap();
        let mut s = open(&e);
        check(&s);
        let mut tips = vec![];
        for w in 0..WRITERS {
            let v = one(&mut s, &format!("SELECT n, items FROM tip WHERE w = {w}"));
            let (n, items) = v.split_once('|').unwrap();
            let n: u64 = n.parse().unwrap();
            let least = acked.get(&w).copied().unwrap_or(0);
            assert!(n >= least, "writer {w}: commit {least} was acknowledged but the database ends at {n}");
            let want = if n == 0 { "0|NULL".into() } else { format!("{n}|{n}") };
            assert_eq!(one(&mut s, &format!("SELECT COUNT(*), MAX(n) FROM log WHERE w = {w}")), want, "writer {w}");
            assert_eq!(one(&mut s, &format!("SELECT COUNT(*) FROM item WHERE w = {w}")), items, "writer {w}");
            // Reads every value, including those stored out of line.
            one(&mut s, &format!("SELECT SUM(LENGTH(pad)) FROM item WHERE w = {w}"));
            tips.push(n);
        }
        drop(s);
        e.close();
        tips
    })
}

fn create(dir: &Path) {
    on_big_stack(|| {
        let e = Engine::with_options(dir, small()).unwrap();
        let mut s = Session::new(e.clone());
        s.run(SCHEMA).unwrap();
        s.run("CHECKPOINT").unwrap();
        drop(s);
        e.close();
    });
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for f in std::fs::read_dir(from).unwrap().flatten() {
        if f.path().is_dir() {
            copy_dir(&f.path(), &to.join(f.file_name()));
        } else if f.file_name() != "lock" {
            std::fs::copy(f.path(), to.join(f.file_name())).unwrap();
        }
    }
}

#[test]
fn killed_processes_lose_nothing() {
    let dir = Dir::new();
    create(&dir.0);
    let mut r = Rng(4242);
    let mut total = 0;
    for round in 0..10 {
        // Small checkpoints make kills land in the middle of them as well.
        let acked = run_and_kill(&dir.0, 300 + r.below(900), [1 << 20, 300 << 10, 1 << 40][round % 3]);
        total = verify(&dir.0, &acked).iter().sum::<u64>();
    }
    println!("{total} transactions over 10 kills");
    assert!(total > 100);
}

fn files(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir.join("t")).unwrap().flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == ext)).collect();
    v.sort();
    v
}

/// Power loss: page writes since the last checkpoint may have reached the disk or not, or
/// only in part. The log up to the last acknowledged commit is there.
#[test]
fn torn_and_missing_pages_are_repaired() {
    let mut r = Rng(777);
    for round in 0..4 {
        let (live, before) = (Dir::new(), Dir::new());
        create(&live.0);
        // Some history first, and then the state right after a checkpoint.
        run_and_kill(&live.0, 300, 1 << 40);
        verify(&live.0, &BTreeMap::new());
        copy_dir(&live.0, &before.0);
        let acked = run_and_kill(&live.0, 1500, 1 << 40);
        let (mut torn, mut lost) = (0, 0);
        for f in files(&live.0, "rel") {
            let new = std::fs::read(&f).unwrap();
            let mut old = std::fs::read(before.0.join("t").join(f.file_name().unwrap())).unwrap_or_default();
            old.resize(new.len(), 0);
            let mut out = new.clone();
            for at in (0..new.len()).step_by(4096) {
                let page = at..(at + 4096).min(new.len());
                if new[page.clone()] == old[page.clone()] {
                    continue;
                }
                match r.below(3) {
                    0 => {}
                    1 => {
                        out[page.clone()].copy_from_slice(&old[page]);
                        lost += 1;
                    }
                    _ => {
                        // Sectors arrive independently.
                        for sec in page.step_by(512) {
                            if r.below(2) == 0 {
                                out[sec..sec + 512].copy_from_slice(&old[sec..sec + 512]);
                            }
                        }
                        torn += 1;
                    }
                }
            }
            std::fs::write(&f, out).unwrap();
        }
        println!("round {round}: {torn} torn and {lost} lost pages, acknowledged {acked:?}");
        assert!(torn > 0 && lost > 0);
        verify(&live.0, &acked);
    }
}

/// The log can end anywhere. Whatever is left must give a consistent database.
#[test]
fn log_cut_anywhere() {
    let (live, before) = (Dir::new(), Dir::new());
    create(&live.0);
    run_and_kill(&live.0, 200, 1 << 40);
    verify(&live.0, &BTreeMap::new());
    copy_dir(&live.0, &before.0);
    run_and_kill(&live.0, 500, 1 << 40);
    let old = before.0.join("t");
    let mut r = Rng(31337);
    let mut seen = std::collections::BTreeSet::new();
    let wal = files(&live.0, "wal");
    // The log is preallocated, so find where its content ends.
    let data: Vec<Vec<u8>> = wal.iter().map(|f| std::fs::read(f).unwrap()).collect();
    let kept: Vec<Vec<u8>> = wal.iter().map(|f| std::fs::read(old.join(f.file_name().unwrap())).unwrap_or_default()).collect();
    let k = (0..data.len()).rev().find(|&i| data[i] != kept[i]).unwrap();
    let from = data[k].iter().zip(&kept[k]).position(|(a, b)| a != b).unwrap_or(kept[k].len());
    let to = data[k].iter().rposition(|b| *b != 0).unwrap() + 1;
    for i in 0..25 {
        let trial = Dir::new();
        copy_dir(&before.0, &trial.0);
        let cut = if i == 0 { to } else { from + r.below((to - from) as u64) as usize };
        for (j, f) in wal.iter().enumerate().take(k + 1) {
            let mut d = data[j].clone();
            if j == k {
                d[cut..].fill(0);
                // Sometimes the end is garbage instead of zeros.
                if i % 3 == 1 {
                    let end = (cut + 5000).min(d.len());
                    d[cut..end].iter_mut().for_each(|b| *b = r.next() as u8);
                }
            }
            std::fs::write(trial.0.join("t").join(f.file_name().unwrap()), d).unwrap();
        }
        seen.insert(verify(&trial.0, &BTreeMap::new()));
    }
    println!("{} different states recovered", seen.len());
    assert!(seen.len() > 10);
}

/// Recovery itself can be interrupted.
#[test]
fn crash_during_recovery() {
    let dir = Dir::new();
    create(&dir.0);
    let acked = run_and_kill(&dir.0, 800, 1 << 40);
    for ms in [1, 3, 5, 10, 20, 40, 80, 160] {
        let mut c = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_worker"])
            .env("DATAARC_CRASH_DIR", &dir.0)
            .env("DATAARC_CRASH_CHECKPOINT", (1u64 << 40).to_string())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(ms));
        c.kill().unwrap();
        c.wait().unwrap();
    }
    verify(&dir.0, &acked);
}

/// Rewrites a table over and over. After change `n`, the only extra column is `x<n>`, and
/// every row holds `n` in it.
fn alter_forever(s: &mut Session) {
    let mut n: u64 = one(s, "SELECT n FROM tip WHERE w = 0").parse().unwrap();
    loop {
        n += 1;
        s.run(&format!("BEGIN; ALTER TABLE wide ADD x{n} INT NOT NULL DEFAULT {n}, DROP COLUMN x{}; UPDATE tip SET n = {n} WHERE w = 0; COMMIT", n - 1)).unwrap();
        println!("ack 0 {n}");
        s.run("BEGIN; ALTER TABLE wide RENAME TO gone; ALTER TABLE gone ADD y INT; ROLLBACK").unwrap();
    }
}

#[test]
fn killed_while_altering() {
    let dir = Dir::new();
    create(&dir.0);
    on_big_stack(|| {
        let e = Engine::with_options(&dir.0, small()).unwrap();
        let mut s = open(&e);
        s.run("CREATE TABLE wide (id INT PRIMARY KEY, pad TEXT, x0 INT, k INT REFERENCES tip (w)); CREATE INDEX wk ON wide (k, id)").unwrap();
        s.run("INSERT INTO wide SELECT value, REPEAT('q', value % 300), 0, value % 4 FROM generate_series(1, 3000)").unwrap();
        s.run("CREATE VIEW v AS SELECT id, k FROM wide WHERE k = 1").unwrap();
        drop(s);
        e.close();
    });
    for round in 0..5u64 {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.env("DATAARC_CRASH_ALTER", "1");
        let acked = kill_after(c, &dir.0, 700 + round * 130, if round % 2 == 0 { 1 << 20 } else { 64 << 20 });
        on_big_stack(|| {
            let e = Engine::with_options(&dir.0, small()).unwrap();
            let mut s = open(&e);
            check(&s);
            let n: u64 = one(&mut s, "SELECT n FROM tip WHERE w = 0").parse().unwrap();
            assert!(n >= acked.get(&0).copied().unwrap_or(0));
            assert_eq!(one(&mut s, &format!("SELECT COUNT(*), MIN(x{n}), MAX(x{n}), SUM(LENGTH(pad)) FROM wide")), format!("3000|{n}|{n}|448500"));
            assert_eq!(one(&mut s, "SELECT COUNT(*) FROM v"), "750");
            assert_eq!(s.database().unwrap().tables().iter().find(|t| t.def.name == "wide").unwrap().def.cols.len(), 4);
            fails(&mut s, "DELETE FROM tip WHERE w = 1");
            // Files of rewrites that did not make it are gone.
            let files = files(&dir.0, "rel").len();
            assert_eq!(files, 1 + 2 + 2 + 1 + 2 + 3, "leftover files");
            drop(s);
            e.close();
        });
    }
}
