//! SQL behaviour: types, constraints, statements, errors.
mod common;
use common::*;
use dataarc_engine::db::Options;
use dataarc_engine::util::ErrKind::*;

fn sql(f: impl FnOnce(&mut dataarc_engine::session::Session) + Send) {
    with_db(small(), |_, s| f(s))
}

#[test]
fn types_and_literals() {
    sql(|s| {
        s.run("CREATE TABLE t (a SMALLINT, b INT, c BIGINT, d FLOAT, e VARCHAR(5), f TEXT, g BOOLEAN, h DATE, i TIMESTAMP)").unwrap();
        s.run("INSERT INTO t VALUES (1, -2, 9223372036854775807, 1.5, 'héllo', 'it''s', TRUE, '2024-02-29', '2024-02-29 13:14:15.25')").unwrap();
        assert_eq!(one(s, "SELECT * FROM t"), "1|-2|9223372036854775807|1.5|héllo|it's|true|2024-02-29|2024-02-29 13:14:15.25");
        fails_with(s, "INSERT INTO t (a) VALUES (40000)", Data);
        fails_with(s, "INSERT INTO t (b) VALUES (3000000000)", Data);
        fails_with(s, "INSERT INTO t (e) VALUES ('toolong')", Data);
        fails_with(s, "INSERT INTO t (h) VALUES ('2023-02-29')", Data);
        fails_with(s, "INSERT INTO t (b) VALUES ('x')", Data);
        s.run("INSERT INTO t (b, d, h) VALUES ('17', '2.5', '2024-01-01')").unwrap();
        assert_eq!(one(s, "SELECT b, d, h + 1, e FROM t WHERE b = 17"), "17|2.5|2024-01-02|NULL");
        assert_eq!(one(s, "SELECT h - '2024-01-01' FROM t WHERE b = -2"), "59");
        assert_eq!(one(s, "SELECT CAST('2024-03-01' AS DATE) - 1, CAST(2.5 AS INT), CAST(TRUE AS INT), CAST(12 AS TEXT) || 'x'"), "2024-02-29|3|1|12x");
    });
}

#[test]
fn arithmetic_errors_are_caught() {
    sql(|s| {
        assert_eq!(one(s, "SELECT 7 / 2, -7 / 2, 7 % 3, 7 / 2.0, 1 + 2 * 3"), "3|-3|1|3.500000|7");
        fails_with(s, "SELECT 1 / 0", Data);
        fails_with(s, "SELECT 9223372036854775807 + 1", Data);
        fails_with(s, "SELECT -9223372036854775807 - 2", Data);
        fails_with(s, "SELECT 9223372036854775807 * 2", Data);
        s.run("CREATE TABLE t (a BIGINT); INSERT INTO t VALUES (9223372036854775807), (1)").unwrap();
        fails_with(s, "SELECT SUM(a) FROM t", Data);
        // Guarded divisions must not fail.
        s.run("DELETE FROM t; INSERT INTO t VALUES (0), (2)").unwrap();
        assert_eq!(one(s, "SELECT CASE WHEN a = 0 THEN -1 ELSE 10 / a END FROM t ORDER BY a"), "-1 5");
        assert_eq!(one(s, "SELECT a FROM t WHERE a <> 0 AND 10 / a = 5"), "2");
    });
}

#[test]
fn null_logic() {
    sql(|s| {
        assert_eq!(one(s, "SELECT NULL = NULL, NULL IS NULL, 1 IN (2, NULL), 1 NOT IN (2, NULL), 1 IN (1, NULL)"), "NULL|true|NULL|NULL|true");
        assert_eq!(one(s, "SELECT TRUE OR NULL, FALSE AND NULL, NOT NULL, TRUE AND NULL"), "true|false|NULL|NULL");
        s.run("CREATE TABLE t (a INT, b INT); INSERT INTO t VALUES (1, NULL), (NULL, 1), (2, 2)").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*), COUNT(a), SUM(b), AVG(a), MIN(b), MAX(a) FROM t"), "3|2|3|1.5|1|2");
        assert_eq!(one(s, "SELECT COUNT(*), SUM(a) FROM t WHERE a > 100"), "0|NULL");
        assert_eq!(one(s, "SELECT a FROM t ORDER BY a"), "NULL 1 2");
        assert_eq!(one(s, "SELECT x.a FROM t x JOIN t y ON x.a = y.b"), "1 2".split(' ').collect::<Vec<_>>().join(" "));
    });
}

#[test]
fn constraints() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, email TEXT UNIQUE, n INT NOT NULL DEFAULT 7, UNIQUE (n, email))").unwrap();
        s.run("INSERT INTO t (id, email) VALUES (1, 'a'), (2, NULL), (3, NULL)").unwrap();
        fails_with(s, "INSERT INTO t (id) VALUES (1)", Constraint);
        fails_with(s, "INSERT INTO t (id, email) VALUES (9, 'a')", Constraint);
        fails_with(s, "INSERT INTO t (id, n) VALUES (9, NULL)", Constraint);
        fails_with(s, "INSERT INTO t (id) VALUES (NULL)", Constraint);
        // A failing statement leaves nothing behind, not even its good rows.
        fails_with(s, "INSERT INTO t (id) VALUES (10), (11), (1)", Constraint);
        fails_with(s, "UPDATE t SET id = 5", Constraint);
        assert_eq!(one(s, "SELECT id, email, n FROM t ORDER BY id"), "1|a|7 2|NULL|7 3|NULL|7");
        // Duplicates that exist only halfway through the statement are fine.
        assert_eq!(one(s, "UPDATE t SET id = id + 1"), "#3");
        assert_eq!(one(s, "UPDATE t SET id = 6 - id"), "#3");
        assert_eq!(one(s, "SELECT id FROM t ORDER BY id"), "2 3 4");
        s.run("DELETE FROM t WHERE id = 4; INSERT INTO t VALUES (4, 'a', 1)").unwrap();
        fails_with(s, "CREATE UNIQUE INDEX u ON t (n)", Constraint);
    });
}

#[test]
fn identity_and_defaults() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT IDENTITY(1,1) PRIMARY KEY, a INT DEFAULT 2 + 3, b TIMESTAMP DEFAULT NOW())").unwrap();
        s.run("INSERT INTO t (a) VALUES (1), (2); INSERT INTO t DEFAULT VALUES; INSERT INTO t (id) VALUES (100); INSERT INTO t (a) VALUES (9)").unwrap();
        assert_eq!(one(s, "SELECT id, a FROM t WHERE b IS NOT NULL ORDER BY id"), "1|1 2|2 3|5 100|5 101|9");
    });
}

#[test]
fn queries() {
    sql(|s| {
        s.run("CREATE TABLE d (id INT PRIMARY KEY, name TEXT); CREATE TABLE e (id INT PRIMARY KEY, d INT, name TEXT, pay FLOAT, boss INT);
               INSERT INTO d VALUES (1, 'Eng'), (2, 'Ops'), (3, 'Empty');
               INSERT INTO e VALUES (1, 1, 'Ann', 100, NULL), (2, 1, 'Bob', 80, 1), (3, 2, 'Cy', 70, 1), (4, NULL, 'Di', 60, 2)").unwrap();
        assert_eq!(one(s, "SELECT e.name, d.name FROM e LEFT JOIN d ON d.id = e.d ORDER BY e.id"), "Ann|Eng Bob|Eng Cy|Ops Di|NULL");
        assert_eq!(one(s, "SELECT d.name, COUNT(e.id) AS n FROM d LEFT JOIN e ON e.d = d.id GROUP BY d.name ORDER BY n DESC, 1"), "Eng|2 Ops|1 Empty|0");
        assert_eq!(one(s, "SELECT d.name, SUM(pay) FROM e, d WHERE e.d = d.id GROUP BY d.name HAVING SUM(pay) > 100"), "Eng|180");
        assert_eq!(one(s, "SELECT a.name, b.name FROM e a JOIN e b ON a.boss = b.id ORDER BY a.id"), "Bob|Ann Cy|Ann Di|Bob");
        assert_eq!(one(s, "SELECT name FROM d WHERE NOT EXISTS (SELECT 1 FROM e WHERE e.d = d.id)"), "Empty");
        assert_eq!(one(s, "SELECT name FROM e WHERE pay > (SELECT AVG(pay) FROM e x WHERE x.d = e.d)"), "Ann");
        assert_eq!(one(s, "WITH top2 AS (SELECT * FROM e ORDER BY pay DESC LIMIT 2) SELECT MIN(pay) FROM top2"), "80");
        assert_eq!(one(s, "SELECT TOP 2 name FROM e ORDER BY pay"), "Di Cy");
        assert_eq!(one(s, "SELECT name FROM e ORDER BY id LIMIT 2 OFFSET 1"), "Bob Cy");
        assert_eq!(one(s, "SELECT DISTINCT d FROM e ORDER BY d DESC"), "2 1 NULL");
        assert_eq!(one(s, "SELECT 1 UNION SELECT 1 UNION ALL SELECT 2 ORDER BY 1"), "1 2");
        assert_eq!(one(s, "SELECT [name] FROM dbo.[e] WHERE name LIKE '_o%'"), "Bob");
        assert_eq!(one(s, "SELECT * FROM (VALUES (1, 'a'), (2, 'b')) AS v(x, y) WHERE x = 2"), "2|b");
        assert_eq!(one(s, "UPDATE e SET pay = pay * 2 FROM d WHERE e.d = d.id AND d.name = 'Ops'"), "#1");
        assert_eq!(one(s, "SELECT pay FROM e WHERE id = 3"), "140");
        fails_with(s, "SELECT (SELECT id FROM e)", Data);
        fails_with(s, "SELECT name, COUNT(*) FROM e", Bind);
        fails_with(s, "SELECT id FROM e JOIN d ON e.d = d.id", Bind);
    });
}

#[test]
fn errors_point_at_the_problem() {
    sql(|s| {
        s.run("CREATE TABLE t (a INT)").unwrap();
        let q = "SELECT a,\n  nope FROM t";
        assert_eq!(fails(s, q).pos, q.find("nope"));
        let q = "SELECT a FORM t";
        assert_eq!(fails(s, q).kind, Syntax);
        fails_with(s, "SELECT * FROM missing", Bind);
        fails_with(s, "SELECT 'abc", Syntax);
        fails_with(s, "CREATE TABLE t (a INT)", Bind);
        fails_with(s, "COMMIT", Other);
        // Statements before the failing one have run.
        fails(s, "INSERT INTO t VALUES (1); INSERT INTO t VALUES (1, 2)");
        assert_eq!(one(s, "SELECT COUNT(*) FROM t"), "1");
    });
}

#[test]
fn deep_nesting_does_not_crash() {
    sql(|s| {
        let n = 200_000;
        let q = format!("SELECT {}1{}", "(".repeat(n), ")".repeat(n));
        fails_with(s, &q, Syntax);
        let q = format!("SELECT 1{}", " + 1".repeat(5_000));
        let _ = s.run(&q);
        assert_eq!(one(s, "SELECT 1"), "1");
    });
}

#[test]
fn transactions_and_savepoints() {
    sql(|s| {
        s.run("CREATE TABLE t (a INT PRIMARY KEY)").unwrap();
        s.run("BEGIN; INSERT INTO t VALUES (1); SAVEPOINT x; INSERT INTO t VALUES (2); ROLLBACK TO x; INSERT INTO t VALUES (3); COMMIT").unwrap();
        assert_eq!(one(s, "SELECT a FROM t ORDER BY a"), "1 3");
        s.run("BEGIN TRANSACTION; DELETE FROM t; INSERT INTO t VALUES (1), (4)").unwrap();
        // An error undoes only its own statement.
        fails_with(s, "INSERT INTO t VALUES (5), (4)", Constraint);
        assert!(s.in_transaction());
        assert_eq!(one(s, "SELECT a FROM t ORDER BY a"), "1 4");
        s.run("ROLLBACK").unwrap();
        assert_eq!(one(s, "SELECT a FROM t ORDER BY a"), "1 3");
    });
}

#[test]
fn ddl_is_transactional() {
    sql(|s| {
        s.run("CREATE TABLE keep (a INT); INSERT INTO keep VALUES (1), (2)").unwrap();
        s.run("BEGIN; CREATE TABLE gone (a INT); INSERT INTO gone VALUES (1); DROP TABLE keep; ROLLBACK").unwrap();
        fails_with(s, "SELECT * FROM gone", Bind);
        assert_eq!(one(s, "SELECT COUNT(*) FROM keep"), "2");
        s.run("BEGIN; CREATE INDEX i ON keep (a); INSERT INTO keep VALUES (3); ROLLBACK").unwrap();
        fails_with(s, "DROP INDEX i", Bind);
        s.run("BEGIN; TRUNCATE TABLE keep; INSERT INTO keep VALUES (9); ROLLBACK").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*) FROM keep"), "2");
        s.run("BEGIN; DROP TABLE keep; CREATE TABLE keep (b TEXT); INSERT INTO keep VALUES ('new'); COMMIT").unwrap();
        assert_eq!(one(s, "SELECT * FROM keep"), "new");
    });
}

#[test]
fn long_values() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, x TEXT, y TEXT)").unwrap();
        let mut want = vec![];
        for i in 0..60usize {
            let (x, y) = ("x".repeat(i * 997), "é".repeat(i * 301));
            s.run(&format!("INSERT INTO t VALUES ({i}, '{x}', '{y}')")).unwrap();
            want.push(format!("{x}|{y}"));
        }
        assert!(rows(s, "SELECT x, y FROM t ORDER BY id") == want);
        assert_eq!(one(s, "SELECT SUM(LENGTH(x)), SUM(LENGTH(y)) FROM t"), format!("{}|{}", 1770 * 997, 1770 * 301));
        s.run("UPDATE t SET x = y || x WHERE id % 2 = 0; DELETE FROM t WHERE id % 3 = 0; VACUUM t").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*) FROM t WHERE x = y || REPEAT('x', id * 997) AND id % 2 = 0"), "20");
        // Too long for an index key: a clear error, not damage.
        fails(s, "CREATE INDEX ix ON t (id, y)");
    });
}

#[test]
fn every_page_size() {
    for page_size in [4096, 8192, 16384, 32768] {
        with_db(Options { page_size, ..small() }, |_, s| {
            s.run("CREATE TABLE t (id INT PRIMARY KEY, a INT, b TEXT); CREATE INDEX ia ON t (a, b);
                   INSERT INTO t SELECT n, n * 7919 % 1000, 'v' || n FROM generate_series(1, 20000) AS g(n)").unwrap();
            assert_eq!(one(s, "SELECT COUNT(*), SUM(a) FROM t"), "20000|9990000");
            assert_eq!(one(s, "SELECT COUNT(*) FROM t WHERE a = 5"), "20");
            s.run("DELETE FROM t WHERE a < 500; UPDATE t SET a = a - 500").unwrap();
            assert_eq!(one(s, "SELECT COUNT(*), MIN(a), MAX(a) FROM t WHERE a >= 0"), "10000|0|499");
        });
    }
}

#[test]
fn data_survives_reopening() {
    let dir = Dir::new();
    for round in 0..4 {
        let e = dataarc_engine::engine::Engine::with_options(&dir.0, small()).unwrap();
        let mut s = dataarc_engine::session::Session::new(e.clone());
        if round == 0 {
            s.run("CREATE DATABASE a; CREATE DATABASE t WITH PAGE_SIZE = 16384; USE t; CREATE TABLE t (id INT IDENTITY PRIMARY KEY, r INT); CREATE INDEX ir ON t (r)").unwrap();
        }
        s.run("USE t").unwrap();
        assert_eq!(one(&mut s, "SELECT COUNT(*) FROM t"), (round * 5000).to_string());
        s.run(&format!("INSERT INTO t (r) SELECT {round} FROM generate_series(1, 5000)")).unwrap();
        assert_eq!(one(&mut s, "SELECT COUNT(DISTINCT id), MAX(id) FROM t"), format!("{0}|{0}", (round + 1) * 5000));
        // A transaction left open is gone afterwards.
        s.run("BEGIN; DELETE FROM t").unwrap();
        drop(s);
        assert_eq!(e.databases().unwrap(), ["a", "t"]);
        e.close();
    }
}

#[test]
fn space_is_reused() {
    with_db(small(), |_, s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, a INT); INSERT INTO t SELECT n, 0 FROM generate_series(1, 2000) AS g(n)").unwrap();
        let size = |s: &dataarc_engine::session::Session| {
            let t = s.database().unwrap().tables().into_iter().next().unwrap();
            t.heap.rel.npages() + t.indexes[0].tree.rel.npages()
        };
        s.run("UPDATE t SET a = a + 1; VACUUM; UPDATE t SET a = a + 1; VACUUM; UPDATE t SET a = a + 1; VACUUM").unwrap();
        let before = size(s);
        for _ in 0..30 {
            s.run("UPDATE t SET a = a + 1; VACUUM t").unwrap();
        }
        assert!(size(s) <= before + before / 4, "{before} pages grew to {}", size(s));
        assert_eq!(one(s, "SELECT COUNT(*), MIN(a), MAX(a) FROM t"), "2000|33|33");
    });
}
