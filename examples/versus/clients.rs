//! Many clients with small statements, each with its own session or connection.
//! Every commit is on the disk before the client goes on.

use crate::lite::Lite;
use crate::{Cell, Pair, Rng};
use dataarc_engine::session::{Session, STACK};
use std::time::{Duration, Instant};
use Cell::*;

const TIME: Duration = Duration::from_secs(2);

type Work<'a> = Box<dyn FnMut(&mut Rng) + 'a>;

pub fn run(p: &mut Pair) {
    let n = if p.args.rows > 0 { p.args.rows } else { 1_000_000 };
    p.arc("CREATE TABLE acct (id INTEGER PRIMARY KEY, bal BIGINT, name VARCHAR(40)); CREATE TABLE log (id BIGINT IDENTITY PRIMARY KEY, acct INT, amount INT)");
    if let Some(l) = &p.lite {
        l.run("CREATE TABLE acct (id INTEGER PRIMARY KEY, bal INT, name VARCHAR(40)); CREATE TABLE log (id INTEGER PRIMARY KEY, acct INT, amount INT)");
    }
    let mut i = 0;
    p.load("acct", &mut |b| {
        while i < n && b.len() < 50_000 {
            i += 1;
            b.push(vec![Int(i), Int(1000), Cell::text(format!("account holder {i}"))]);
        }
    });
    p.settle();
    let (api, cache, file, engine) = (p.args.api, p.args.cache, p.args.dir.join("lite.db"), p.engine.clone());

    let mut sums = (n * 1000, n * 1000);
    for work in ["read", "insert", "update", "transfer", "mixed"] {
        if !p.wanted(work) {
            continue;
        }
        for clients in [1, 2, 4, 8, 16, 32] {
            // Writers in SQLite take turns, which its transactions ask for at the start.
            let arc = |go: &mut dyn FnMut(Work)| {
                let mut s = Session::new(engine.clone());
                s.use_database("b").unwrap();
                let mut run = move |sql: &str| crate::visit(&mut s, sql, &mut |_, c| drop(std::hint::black_box(c)));
                go(match work {
                    "read" => Box::new(move |r| run(&format!("SELECT bal, name FROM acct WHERE id = {}", r.range(1, n)))),
                    "insert" => Box::new(move |r| run(&format!("INSERT INTO log (acct, amount) VALUES ({}, 1)", r.range(1, n)))),
                    "update" => Box::new(move |r| run(&format!("UPDATE acct SET bal = bal + 1 WHERE id = {}", r.range(1, n)))),
                    "mixed" => Box::new(move |r| {
                        let k = r.range(1, n);
                        if r.range(1, 10) == 1 {
                            run(&format!("UPDATE acct SET bal = bal + 1 WHERE id = {k}"))
                        } else {
                            run(&format!("SELECT bal, name FROM acct WHERE id = {k}"))
                        }
                    }),
                    _ => Box::new(move |r| {
                        let (a, b) = two(r, n);
                        run("BEGIN");
                        run(&format!("UPDATE acct SET bal = bal - 1 WHERE id = {a}"));
                        run(&format!("UPDATE acct SET bal = bal + 1 WHERE id = {b}"));
                        run(&format!("INSERT INTO log (acct, amount) VALUES ({a}, -1)"));
                        run("COMMIT");
                    }),
                });
            };
            let lite = |go: &mut dyn FnMut(Work)| {
                let l = Lite::open(api, &file, cache);
                // Every connection has a cache of its own; fill it.
                l.run("SELECT SUM(bal) FROM acct");
                let get = l.prepare("SELECT bal, name FROM acct WHERE id = ?");
                let put = l.prepare("INSERT INTO log (acct, amount) VALUES (?, ?)");
                let add = l.prepare("UPDATE acct SET bal = bal + ? WHERE id = ?");
                let (begin, commit) = (l.prepare("BEGIN IMMEDIATE"), l.prepare("COMMIT"));
                go(match work {
                    "read" => Box::new(|r| assert_eq!(get.go(&[Int(r.range(1, n))]), 1)),
                    "insert" => Box::new(|r| assert_eq!(put.go(&[Int(r.range(1, n)), Int(1)]), 0)),
                    "update" => Box::new(|r| assert_eq!(add.go(&[Int(1), Int(r.range(1, n))]), 0)),
                    "mixed" => Box::new(|r| {
                        let k = r.range(1, n);
                        if r.range(1, 10) == 1 { add.go(&[Int(1), Int(k)]) } else { get.go(&[Int(k)]) };
                    }),
                    _ => Box::new(|r| {
                        let (a, b) = two(r, n);
                        begin.go(&[]);
                        add.go(&[Int(-1), Int(a)]);
                        add.go(&[Int(1), Int(b)]);
                        put.go(&[Int(a), Int(-1)]);
                        commit.go(&[]);
                    }),
                });
            };
            let before = logged(p);
            let (mut a, mut b) = (0, 0);
            for turn in 0..2 {
                p.quiet();
                if (turn == 0) != p.args.swap {
                    a = measure(work, "DataArc", clients, &arc);
                } else {
                    b = measure(work, "SQLite", clients, &lite);
                }
            }
            let after = logged(p);
            if work == "update" {
                sums = (sums.0 + a as i64, sums.1 + b as i64);
            }
            if work != "mixed" {
                let mut v = Vec::new();
                crate::visit(&mut p.arc, "SELECT SUM(bal) FROM acct", &mut |_, c| v.push(c));
                p.lite.as_ref().unwrap().visit("SELECT SUM(bal) FROM acct", &mut |_, c| v.push(c));
                assert_eq!(v, [Int(sums.0), Int(sums.1)], "money appeared or went missing");
            }
            if work == "insert" || work == "transfer" {
                assert_eq!((after.0 - before.0, after.1 - before.1), (a as i64, b as i64), "commits were lost");
            }
        }
    }
}

/// Two accounts, the lower first, so transfers cannot deadlock.
fn two(r: &mut Rng, n: i64) -> (i64, i64) {
    let a = r.range(1, n - 1);
    (a, r.range(a + 1, n))
}

fn logged(p: &mut Pair) -> (i64, i64) {
    let mut v = Vec::new();
    crate::visit(&mut p.arc, "SELECT COUNT(*) FROM log", &mut |_, c| v.push(c));
    p.lite.as_ref().unwrap().visit("SELECT COUNT(*) FROM log", &mut |_, c| v.push(c));
    match v[..] {
        [Int(a), Int(b)] => (a, b),
        _ => unreachable!(),
    }
}

/// Runs the clients side by side and prints operations per second and response times.
fn measure(work: &str, engine: &str, clients: u64, client: &(dyn Fn(&mut dyn FnMut(Work)) + Sync)) -> usize {
    let ready = std::sync::Barrier::new(clients as usize);
    let (ready, mut all) = (&ready, Vec::new());
    let mut within = 0;
    std::thread::scope(|s| {
        let h: Vec<_> = (0..clients)
            .map(|t| {
                let f = move || {
                    let (mut v, mut within) = (Vec::with_capacity(1 << 20), 0);
                    client(&mut |mut op| {
                        let mut r = Rng(t * 7919 + clients);
                        for _ in 0..20 {
                            // Warm caches do not count, but their changes do.
                            op(&mut r);
                            v.push(u64::MAX);
                        }
                        ready.wait();
                        let begun = Instant::now();
                        let mut last = begun;
                        while last - begun < TIME {
                            op(&mut r);
                            let now = Instant::now();
                            v.push((now - last).as_nanos() as u64);
                            // A client that had to wait past the end does not stretch the time of the others.
                            within += (now - begun <= TIME) as usize;
                            last = now;
                        }
                    });
                    (v, within)
                };
                std::thread::Builder::new().stack_size(STACK).spawn_scoped(s, f).unwrap()
            })
            .collect();
        for h in h {
            let (v, n) = h.join().unwrap();
            all.extend(v);
            within += n;
        }
    });
    let done = all.len();
    all.retain(|t| *t != u64::MAX);
    all.sort_unstable();
    let at = |q: f64| all[((all.len() - 1) as f64 * q) as usize] as f64 / 1e3;
    println!("C\t{work}\t{clients}\t{engine}\t{:.1}\t{:.1}\t{:.1}\t{:.1}", within as f64 / TIME.as_secs_f64(), at(0.5), at(0.99), at(1.0));
    done
}
