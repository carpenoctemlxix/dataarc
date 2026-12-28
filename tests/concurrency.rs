//! Several sessions at once: isolation, races, deadlocks, vacuum.
mod common;
use common::*;
use dataarc_engine::session::STACK;
use dataarc_engine::util::ErrKind;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::Barrier;
use std::time::{Duration, Instant};

fn threads(n: usize, f: impl Fn(usize) + Sync) {
    std::thread::scope(|s| {
        let h: Vec<_> = (0..n).map(|i| { let f = &f; std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, move || f(i)).unwrap() }).collect();
        h.into_iter().for_each(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
    });
}

/// Tells the other threads to stop, even when the owner panics.
struct StopAtEnd<'a>(&'a AtomicBool);
impl Drop for StopAtEnd<'_> {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

#[test]
fn no_dirty_or_changing_reads() {
    with_db(small(), |e, a| {
        a.run("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10)").unwrap();
        let (mut b, mut c) = (open(e), open(e));
        b.run("BEGIN ISOLATION LEVEL READ COMMITTED").unwrap();
        c.run("BEGIN ISOLATION LEVEL SNAPSHOT").unwrap();
        assert_eq!(one(&mut c, "SELECT v FROM t"), "10");
        a.run("BEGIN; UPDATE t SET v = 20; INSERT INTO t VALUES (2, 5)").unwrap();
        // Uncommitted changes are visible to their owner only.
        assert_eq!(one(a, "SELECT SUM(v) FROM t"), "25");
        assert_eq!(one(&mut b, "SELECT SUM(v) FROM t"), "10");
        a.run("COMMIT").unwrap();
        // Read committed sees them now, a snapshot never does.
        assert_eq!(one(&mut b, "SELECT SUM(v) FROM t"), "25");
        assert_eq!(one(&mut c, "SELECT SUM(v) FROM t"), "10");
        assert_eq!(one(&mut c, "SELECT COUNT(*) FROM t WHERE id = 2"), "0");
        // First updater wins; the late one is told.
        fails_with(&mut c, "UPDATE t SET v = v + 1", ErrKind::Conflict);
        assert!(!c.in_transaction());
        b.run("UPDATE t SET v = v + 1; COMMIT").unwrap();
        assert_eq!(one(a, "SELECT SUM(v) FROM t"), "27");
    });
}

#[test]
fn no_lost_updates() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0), (2, 0)").unwrap();
        threads(8, |i| {
            let mut s = open(e);
            for _ in 0..250 {
                s.run(&format!("UPDATE t SET v = v + 1 WHERE id = {}", i % 2 + 1)).unwrap();
            }
        });
        assert_eq!(one(s, "SELECT v FROM t ORDER BY id"), "1000 1000");
        // Snapshot isolation: retry after a conflict.
        let conflicts = AtomicUsize::new(0);
        threads(6, |_| {
            let mut s = open(e);
            s.run("SET TRANSACTION ISOLATION LEVEL SNAPSHOT").unwrap();
            for _ in 0..100 {
                loop {
                    let r = s.run("BEGIN; SELECT v FROM t WHERE id = 1; UPDATE t SET v = v + 1 WHERE id = 1; COMMIT");
                    match r {
                        Ok(_) => break,
                        Err(e) => {
                            assert!(matches!(e.kind, ErrKind::Conflict), "{e}");
                            assert!(!s.in_transaction());
                            conflicts.fetch_add(1, Relaxed);
                        }
                    }
                }
            }
        });
        assert_eq!(one(s, "SELECT v FROM t WHERE id = 1"), "1600");
        assert!(conflicts.load(Relaxed) > 0, "the test should provoke conflicts");
    });
}

#[test]
fn transfers_keep_the_total() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE acc (id INT PRIMARY KEY, bal INT NOT NULL); CREATE INDEX ib ON acc (bal);
               INSERT INTO acc SELECT n, 1000 FROM generate_series(1, 100) AS g(n)").unwrap();
        let (stop, deadlocks, done, reads) = (AtomicBool::new(false), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
        let end = Instant::now() + Duration::from_secs(5);
        threads(9, |i| {
            let mut s = open(e);
            let mut r = Rng(i as u64 * 7 + 1);
            match i {
                0..=5 => {
                    let _stop = StopAtEnd(&stop);
                    while Instant::now() < end {
                        let (a, b, n) = (r.below(100) + 1, r.below(100) + 1, r.below(50));
                        let end = if r.below(5) == 0 { "ROLLBACK" } else { "COMMIT" };
                        let q = format!("BEGIN; UPDATE acc SET bal = bal - {n} WHERE id = {a}; UPDATE acc SET bal = bal + {n} WHERE id = {b}; {end}");
                        match s.run(&q) {
                            Ok(_) => drop(done.fetch_add(1, Relaxed)),
                            Err(e) => {
                                assert_eq!(e.kind, ErrKind::Deadlock, "{e}");
                                deadlocks.fetch_add(1, Relaxed);
                            }
                        }
                    }
                }
                6 | 7 => {
                    // One statement must see one consistent state, by table and by index.
                    while !stop.load(Relaxed) {
                        assert_eq!(one(&mut s, "SELECT SUM(bal), COUNT(*) FROM acc"), "100000|100");
                        assert_eq!(one(&mut s, "SELECT SUM(bal), COUNT(*) FROM acc WHERE bal > -100000"), "100000|100");
                        let q = "BEGIN ISOLATION LEVEL SNAPSHOT; SELECT SUM(bal) FROM acc WHERE id <= 50; SELECT SUM(bal) FROM acc WHERE id > 50; COMMIT";
                        let v = rows(&mut s, q);
                        assert_eq!(v[0].parse::<i64>().unwrap() + v[1].parse::<i64>().unwrap(), 100_000);
                        reads.fetch_add(1, Relaxed);
                    }
                }
                _ => {
                    while !stop.load(Relaxed) {
                        s.run("VACUUM acc; CHECKPOINT").unwrap();
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        });
        println!("{} transfers, {} deadlocks, {} reads", done.load(Relaxed), deadlocks.load(Relaxed), reads.load(Relaxed));
        assert!(done.load(Relaxed) > 100 && reads.load(Relaxed) > 10);
        assert_eq!(one(s, "SELECT SUM(bal), COUNT(*) FROM acc"), "100000|100");
    });
}

#[test]
fn unique_race_has_one_winner() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, who INT)").unwrap();
        let wins = AtomicUsize::new(0);
        let start = Barrier::new(6);
        threads(6, |i| {
            let mut s = open(e);
            for k in 0..200 {
                start.wait();
                // Half of the winners roll back, so losers must wait to find out.
                let end = if (i + k) % 2 == 0 { "COMMIT" } else { "ROLLBACK" };
                match s.run(&format!("BEGIN; INSERT INTO t VALUES ({k}, {i}); {end}")) {
                    Ok(_) => drop(wins.fetch_add((end == "COMMIT") as usize, Relaxed)),
                    Err(e) => {
                        assert_eq!(e.kind, ErrKind::Constraint, "{e}");
                        s.run("ROLLBACK").unwrap();
                    }
                }
            }
        });
        let n = wins.load(Relaxed).to_string();
        assert_eq!(one(s, "SELECT COUNT(*) FROM t"), n);
        assert_eq!(one(s, "SELECT COUNT(DISTINCT id) FROM t"), n);
        // Every key had at least one committing thread.
        assert_eq!(n, "200");
    });
}

#[test]
fn deadlock_is_broken() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0), (2, 0), (3, 0)").unwrap();
        let (gate, dead) = (Barrier::new(3), AtomicUsize::new(0));
        let begun = Instant::now();
        threads(3, |i| {
            let mut s = open(e);
            s.run(&format!("BEGIN; UPDATE t SET v = v + 1 WHERE id = {}", i + 1)).unwrap();
            gate.wait();
            match s.run(&format!("UPDATE t SET v = v + 1 WHERE id = {}; COMMIT", (i + 1) % 3 + 1)) {
                Ok(_) => {}
                Err(e) => {
                    assert_eq!(e.kind, ErrKind::Deadlock);
                    assert!(!s.in_transaction());
                    dead.fetch_add(1, Relaxed);
                }
            }
        });
        assert_eq!(dead.load(Relaxed), 1, "exactly one victim");
        assert!(begun.elapsed() < Duration::from_secs(10));
        assert_eq!(one(s, "SELECT SUM(v) FROM t"), "4");
    });
}

#[test]
fn waiting_can_be_canceled() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1); BEGIN; DELETE FROM t").unwrap();
        let mut b = open(e);
        let cancel = b.cancel.clone();
        std::thread::scope(|x| {
            x.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                cancel.store(true, SeqCst);
            });
            fails_with(&mut b, "DELETE FROM t", ErrKind::Canceled);
            x.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                cancel.store(true, SeqCst);
            });
            fails_with(&mut b, "SELECT COUNT(*) FROM generate_series(1, 100000000000)", ErrKind::Canceled);
        });
        assert!(!b.in_transaction());
        s.run("ROLLBACK").unwrap();
    });
}

#[test]
fn ddl_against_dml() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE t (id INT IDENTITY PRIMARY KEY, a INT)").unwrap();
        let (stop, added) = (AtomicBool::new(false), AtomicUsize::new(0));
        threads(5, |i| {
            let mut s = open(e);
            if i == 0 {
                let _stop = StopAtEnd(&stop);
                for k in 0..40 {
                    s.run(&format!("CREATE INDEX i{k} ON t (a); CREATE TABLE x{k} (a INT); DROP INDEX i{k}; DROP TABLE x{k}")).unwrap();
                }
            } else {
                while !stop.load(Relaxed) {
                    s.run("INSERT INTO t (a) VALUES (1), (2), (3); DELETE FROM t WHERE a = 2; SELECT COUNT(*) FROM t WHERE a = 1").unwrap();
                    added.fetch_add(2, Relaxed);
                }
            }
        });
        let n = added.load(Relaxed);
        assert!(n > 0);
        assert_eq!(one(s, "SELECT COUNT(*) FROM t"), n.to_string());
        // Deadlock between readers upgrading to DDL cannot hang either.
        s.run("CREATE INDEX last ON t (a)").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*) FROM t WHERE a = 3"), (n / 2).to_string());
    });
}

/// Random work on a shared table from many sessions, with a pool far smaller than the data.
/// Each session owns a slice of the keys and knows what it should find there.
#[test]
fn many_writers_small_pool() {
    let mut o = small();
    o.pool_bytes = 1 << 20;
    with_db(o, |e, s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, owner INT, v INT, pad TEXT); CREATE INDEX iv ON t (owner, v)").unwrap();
        threads(6, |i| {
            let mut s = open(e);
            let mut r = Rng(i as u64 + 99);
            let mut model = std::collections::BTreeMap::new();
            let end = Instant::now() + Duration::from_secs(6);
            while Instant::now() < end {
                let mut next = model.clone();
                s.run("BEGIN").unwrap();
                for _ in 0..r.below(8) + 1 {
                    let id = r.below(2000) as usize * 6 + i;
                    let v = r.below(1000) as i64;
                    let pad = "p".repeat(r.below(700) as usize);
                    if next.contains_key(&id) {
                        if r.below(3) == 0 {
                            assert_eq!(one(&mut s, &format!("DELETE FROM t WHERE id = {id}")), "#1");
                            next.remove(&id);
                        } else {
                            assert_eq!(one(&mut s, &format!("UPDATE t SET v = {v}, pad = '{pad}' WHERE id = {id}")), "#1");
                            next.insert(id, v);
                        }
                    } else {
                        s.run(&format!("INSERT INTO t VALUES ({id}, {i}, {v}, '{pad}')")).unwrap();
                        next.insert(id, v);
                    }
                }
                if r.below(4) == 0 {
                    s.run("ROLLBACK").unwrap();
                } else {
                    s.run("COMMIT").unwrap();
                    model = next;
                }
                if r.below(20) == 0 {
                    let sum: i64 = model.values().sum();
                    let want = format!("{}|{}", model.len(), if model.is_empty() { "NULL".into() } else { sum.to_string() });
                    assert_eq!(one(&mut s, &format!("SELECT COUNT(*), SUM(v) FROM t WHERE owner = {i}")), want);
                }
            }
            let want: Vec<String> = model.iter().map(|(k, v)| format!("{k}|{v}")).collect();
            assert_eq!(rows(&mut s, &format!("SELECT id, v FROM t WHERE owner = {i} ORDER BY id")), want);
        });
        s.run("VACUUM; CHECKPOINT").unwrap();
    });
}

/// Sessions add references while others remove what they refer to. Whatever the order, no
/// reference may be left without its row.
#[test]
fn foreign_keys_hold_under_races() {
    for (action, index) in [("NO ACTION", true), ("CASCADE", true), ("CASCADE", false), ("SET NULL", false)] {
        with_db(small(), |e, s| {
            s.run("CREATE TABLE p (id INT PRIMARY KEY, v INT); INSERT INTO p SELECT value, 0 FROM generate_series(0, 19)").unwrap();
            s.run(&format!("CREATE TABLE c (id INT IDENTITY PRIMARY KEY, pid INT REFERENCES p ON DELETE {action} ON UPDATE CASCADE, v INT)")).unwrap();
            if index {
                s.run("CREATE INDEX cp ON c (pid)").unwrap();
            }
            let (added, removed) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let end = Instant::now() + Duration::from_millis(1500);
            threads(6, |i| {
                let mut s = open(e);
                let mut r = Rng(i as u64 * 77 + 5);
                if i % 3 == 2 {
                    s.run("SET TRANSACTION ISOLATION LEVEL SNAPSHOT").unwrap();
                }
                while Instant::now() < end {
                    let (a, b) = (r.below(20), r.below(20));
                    let (sql, count) = match r.below(8) {
                        0..=2 => (format!("INSERT INTO c (pid, v) VALUES ({a}, 1), ({b}, 2)"), &added),
                        3 => (format!("UPDATE c SET pid = {a} WHERE pid = {b}"), &added),
                        4 => (format!("UPDATE c SET v = v + 1 WHERE pid = {b}; UPDATE p SET v = v + 1 WHERE id = {a}"), &added),
                        5 => (format!("DELETE FROM p WHERE id = {a}"), &removed),
                        6 => (format!("DELETE FROM c WHERE pid = {a}; DELETE FROM p WHERE id = {a}"), &removed),
                        _ => (format!("INSERT INTO p VALUES ({a}, 0)"), &added),
                    };
                    let whole = r.below(2) == 0;
                    let run = |s: &mut dataarc_engine::session::Session, sql: &str| match s.run(sql) {
                        Ok(_) => true,
                        Err(e) => {
                            assert!(matches!(e.kind, ErrKind::Constraint | ErrKind::Deadlock | ErrKind::Conflict), "{sql}: {e}");
                            false
                        }
                    };
                    if whole {
                        s.run("BEGIN").unwrap();
                    }
                    if run(&mut s, &sql) {
                        count.fetch_add(1, Relaxed);
                    }
                    // A deadlock or conflict has already ended the transaction.
                    if whole && s.in_transaction() {
                        s.run(if r.below(4) == 0 { "ROLLBACK" } else { "COMMIT" }).unwrap();
                    }
                }
            });
            assert!(added.load(Relaxed) > 20 && removed.load(Relaxed) > 5, "{added:?} {removed:?}");
            assert_eq!(one(s, "SELECT COUNT(*) FROM c LEFT JOIN p ON p.id = c.pid WHERE p.id IS NULL AND c.pid IS NOT NULL"), "0", "{action}");
        });
    }
}

#[test]
fn alter_against_dml() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE t (id INT IDENTITY PRIMARY KEY, a INT); INSERT INTO t (a) SELECT 1 FROM generate_series(1, 500)").unwrap();
        s.run("CREATE VIEW w AS SELECT id, a FROM t WHERE a = 1").unwrap();
        let (stop, added) = (AtomicBool::new(false), AtomicUsize::new(500));
        threads(5, |i| {
            let mut s = open(e);
            if i == 0 {
                let _stop = StopAtEnd(&stop);
                for k in 0..40 {
                    s.run(&format!("ALTER TABLE t ADD x{k} INT NOT NULL DEFAULT {k}")).unwrap();
                    assert_eq!(one(&mut s, &format!("SELECT COUNT(*) FROM t WHERE x{k} <> {k}")), "0");
                    s.run(&format!("ALTER TABLE t DROP COLUMN x{k}; ALTER TABLE t RENAME COLUMN a TO b; BEGIN; ALTER TABLE t ADD z INT; ROLLBACK; ALTER TABLE t RENAME COLUMN b TO a")).unwrap();
                }
                return;
            }
            if i > 2 {
                s.run("SET TRANSACTION ISOLATION LEVEL SNAPSHOT").unwrap();
            }
            let mut last = 0;
            while !stop.load(Relaxed) {
                // Between the renames the column has another name for a moment.
                match s.run("INSERT INTO t (a) VALUES (1), (1)") {
                    Ok(_) => { added.fetch_add(2, Relaxed); }
                    Err(e) => assert!(e.kind == ErrKind::Bind, "{e}"),
                }
                match s.query("SELECT COUNT(*) FROM w") {
                    Ok(v) => {
                        let dataarc_engine::types::Value::Int(n) = v[0][0] else { panic!() };
                        assert!(n >= last && n >= 500, "rows went missing: {n} after {last}");
                        last = n;
                    }
                    Err(e) => assert!(e.kind == ErrKind::Bind, "{e}"),
                }
            }
        });
        assert_eq!(one(s, "SELECT COUNT(*), COUNT(DISTINCT id) FROM t"), format!("{0}|{0}", added.load(Relaxed)));
    });
}
