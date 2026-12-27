//! Throughput of small statements: `cargo run --release --example speed [DIR]`.
//! Every statement is SQL text that is parsed, planned and run; every commit is durable.

use dataarc_engine::engine::Engine;
use dataarc_engine::session::{Session, STACK};
use std::time::{Duration, Instant};

fn main() {
    let dir = std::env::args_os().nth(1).map_or_else(std::env::temp_dir, Into::into).join(format!("dataarc-speed-{}", std::process::id()));
    let e = Engine::open(&dir).unwrap();
    let mut s = Session::new(e.clone());
    s.run("CREATE DATABASE t; USE t; CREATE TABLE a (id INT PRIMARY KEY, v INT, s TEXT); CREATE TABLE b (id BIGINT IDENTITY PRIMARY KEY, v INT);
           INSERT INTO a SELECT n, 0, 'row ' || n FROM generate_series(1, 1000000) AS g(n); CHECKPOINT")
        .unwrap();
    let rate = |what: &str, threads: usize, f: &(dyn Fn(&mut Session, u64) + Sync)| {
        let begun = Instant::now();
        let n: u64 = std::thread::scope(|x| {
            let h: Vec<_> = (0..threads as u64)
                .map(|t| {
                    let e = e.clone();
                    let run = move || {
                        let mut s = Session::new(e);
                        s.use_database("t").unwrap();
                        let (mut n, mut r) = (0u64, t + 1);
                        while begun.elapsed() < Duration::from_secs(3) {
                            r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                            f(&mut s, (r >> 33) % 1_000_000 + 1);
                            n += 1;
                        }
                        n
                    };
                    std::thread::Builder::new().stack_size(STACK).spawn_scoped(x, run).unwrap()
                })
                .collect();
            h.into_iter().map(|h| h.join().unwrap()).sum()
        });
        println!("{what:36}{threads:3} threads {:10.0} per second", n as f64 / begun.elapsed().as_secs_f64());
    };
    for t in [1, 6] {
        rate("SELECT one row by primary key", t, &|s, k| assert_eq!(s.query(&format!("SELECT v, s FROM a WHERE id = {k}")).unwrap().len(), 1));
    }
    for t in [1, 6, 32] {
        rate("INSERT one row and commit", t, &|s, k| drop(s.run(&format!("INSERT INTO b (v) VALUES ({k})")).unwrap()));
    }
    for t in [1, 6, 32] {
        rate("UPDATE one row and commit", t, &|s, k| drop(s.run(&format!("UPDATE a SET v = v + 1 WHERE id = {k}")).unwrap()));
    }
    drop(s);
    e.close();
    let _ = std::fs::remove_dir_all(&dir);
}
