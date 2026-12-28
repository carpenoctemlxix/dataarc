//! CHECK, views, ALTER TABLE, DECIMAL, foreign keys and window functions.

mod common;
use common::*;
use dataarc_engine::session::Session;
use dataarc_engine::util::ErrKind::{self, *};

fn sql(f: impl FnOnce(&mut Session) + Send) {
    with_db(small(), |_, s| f(s));
}
/// The error has the given kind and mentions the given text.
fn refused(s: &mut Session, sql: &str, kind: ErrKind, says: &str) {
    let e = fails(s, sql);
    assert!(e.kind == kind && e.msg.contains(says), "{sql}: {:?} {e}", e.kind);
}

// ---------------------------------------------------------------- CHECK

#[test]
fn check_constraints() {
    sql(|s| {
        s.run("CREATE TABLE t (a INT CHECK (a > 0), b INT, CONSTRAINT ordered CHECK (a < b AND t.b < 100), s VARCHAR(5) CHECK (s IN ('x','y')))").unwrap();
        s.run("INSERT INTO t VALUES (1, 2, 'x'), (NULL, NULL, NULL), (5, NULL, 'y')").unwrap();
        refused(s, "INSERT INTO t VALUES (0, 2, 'x')", Constraint, "ck_t_a");
        refused(s, "INSERT INTO t VALUES (7, 8, 'x'), (3, 2, 'x')", Constraint, "ordered");
        refused(s, "UPDATE t SET b = 100 WHERE a = 1", Constraint, "ordered");
        refused(s, "INSERT INTO t SELECT a, b, 'z' FROM t", Constraint, "ck_t_s");
        assert_eq!(one(s, "SELECT COUNT(*) FROM t"), "3");
        assert_eq!(one(s, "UPDATE t SET b = 50 WHERE a = 1; SELECT b FROM t WHERE a = 1"), "#1 50");
        for bad in [
            "CREATE TABLE u (a INT CHECK (b > 0))",
            "CREATE TABLE u (a INT CHECK (a > (SELECT 1)))",
            "CREATE TABLE u (a INT CHECK (SUM(a) > 1))",
            "CREATE TABLE u (a INT CHECK (ROW_NUMBER() OVER () > 1))",
            "CREATE TABLE u (d TIMESTAMP CHECK (d < NOW()))",
            "CREATE TABLE u (a INT CHECK (a + 1))",
            "CREATE TABLE u (a INT, CONSTRAINT c CHECK (a > 1), CONSTRAINT C CHECK (a > 2))",
        ] {
            fails_with(s, bad, Bind);
        }
        // A column may still be called like the keyword.
        s.run("CREATE TABLE v ([check] INT, view INT, over INT); INSERT INTO v VALUES (1, 2, 3)").unwrap();
        assert_eq!(one(s, "SELECT [check], view, over FROM v"), "1|2|3");
    });
}

// ---------------------------------------------------------------- views

#[test]
fn views() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, g INT, v INT)").unwrap();
        s.run("INSERT INTO t SELECT value, value % 10, value * 2 FROM generate_series(1, 5000)").unwrap();
        s.run("CREATE VIEW big AS SELECT id, v FROM t WHERE v > 100;").unwrap();
        s.run("CREATE VIEW sums (grp, total, n) AS SELECT g, SUM(v), COUNT(*) FROM t GROUP BY g").unwrap();
        s.run("CREATE VIEW both_ AS WITH x AS (SELECT * FROM big WHERE id < 60) SELECT x.id, sums.total FROM x JOIN sums ON sums.grp = x.id % 10").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*), MIN(id) FROM big"), "4950|51");
        assert_eq!(one(s, "SELECT total, n FROM sums WHERE grp = 3"), "2498000|500".replace("2498000", &one(s, "SELECT SUM(v) FROM t WHERE g = 3")));
        assert_eq!(one(s, "SELECT COUNT(*) FROM both_ b WHERE b.total > 0"), "9");
        // A condition on the view reaches the index of the table.
        let plan = rows(s, "EXPLAIN SELECT v FROM big WHERE id = 77").join("\n");
        assert!(plan.contains("Index") && plan.contains("pk_t"), "{plan}");
        assert_eq!(one(s, "SELECT v FROM big WHERE id = 77"), "154");
        // Names around the view do not reach into it.
        assert_eq!(one(s, "WITH t AS (SELECT 1 AS id, 1 AS v) SELECT COUNT(*) FROM big"), "4950");
        refused(s, "INSERT INTO big VALUES (1, 2)", Bind, "is a view");
        refused(s, "DELETE FROM big", Bind, "is a view");
        refused(s, "DROP TABLE big", Bind, "is a view");
        refused(s, "DROP VIEW t", Bind, "is a table");
        refused(s, "CREATE TABLE big (a INT)", Bind, "already exists as a view");
        refused(s, "CREATE VIEW t AS SELECT 1 AS a", Bind, "already exists as a table");
        refused(s, "CREATE VIEW big AS SELECT 1 AS a", Bind, "already exists");
        refused(s, "CREATE VIEW dup AS SELECT id, id FROM t", Bind, "distinct names");
        refused(s, "CREATE VIEW w (a, b) AS SELECT id FROM t", Bind, "names 2 columns");
        refused(s, "CREATE VIEW w AS SELECT nope FROM t", Bind, "nope");
        s.run("CREATE VIEW IF NOT EXISTS big AS SELECT 1 AS a; DROP VIEW IF EXISTS nothing").unwrap();
        s.run("CREATE OR REPLACE VIEW big AS SELECT id, v, g FROM t WHERE v > 9000").unwrap();
        assert_eq!(one(s, "SELECT COUNT(g) FROM big"), "500");
        s.run("ALTER VIEW big AS SELECT id, v FROM t WHERE v > 9998").unwrap();
        assert_eq!(one(s, "SELECT * FROM big"), "5000|10000");
        refused(s, "CREATE OR REPLACE VIEW big AS SELECT id FROM both_", Bind, "refers to itself");
        // Schema changes take part in transactions.
        s.run("BEGIN; DROP VIEW both_; CREATE VIEW both_ AS SELECT 1 AS one").unwrap();
        assert_eq!(one(s, "SELECT * FROM both_; ROLLBACK; SELECT COUNT(*) FROM both_"), "1 0");
        // A view whose table went away says so.
        s.run("DROP TABLE t").unwrap();
        refused(s, "SELECT * FROM sums", Bind, "view \"sums\"");
        s.run("DROP VIEW sums, big, both_").unwrap();
    });
}

#[test]
fn views_do_not_multiply_without_end() {
    sql(|s| {
        s.run("CREATE VIEW v0 AS SELECT 1 AS a").unwrap();
        // Each doubles the last one: 2^40 tables if nobody stopped it.
        let mut failed = false;
        for i in 1..40 {
            let r = s.run(&format!("CREATE VIEW v{i} AS SELECT x.a FROM v{} x JOIN v{} y ON x.a = y.a", i - 1, i - 1));
            if let Err(e) = r {
                assert!(e.kind == Bind, "{e}");
                failed = true;
                break;
            }
        }
        assert!(failed);
    });
}

#[test]
fn definitions_survive_a_restart() {
    let dir = Dir::new();
    let work = || {
        for round in 0..2 {
            let e = dataarc_engine::engine::Engine::with_options(&dir.0, small()).unwrap();
            let mut s = Session::new(e.clone());
            if round == 0 {
                s.run("CREATE DATABASE t; USE t").unwrap();
                s.run("CREATE TABLE p (a INT, b DECIMAL(10,2), PRIMARY KEY (b, a))").unwrap();
                s.run("CREATE TABLE c (x INT, y NUMERIC(8,2) DEFAULT 1.5, CONSTRAINT k FOREIGN KEY (x, y) REFERENCES p (a, b) ON DELETE CASCADE ON UPDATE SET NULL, CHECK (x <> 13))").unwrap();
                s.run("CREATE VIEW w (n, m) AS SELECT x, y FROM c WHERE y > 0").unwrap();
                s.run("ALTER TABLE p ADD note VARCHAR(20) DEFAULT 'it''s'").unwrap();
                s.run("INSERT INTO p (a, b) VALUES (1, 1.50), (2, 2.25); INSERT INTO c VALUES (1, 1.5), (2, 2.25)").unwrap();
            } else {
                s.run("USE t").unwrap();
                assert_eq!(rows(&mut s, "SELECT * FROM w ORDER BY n"), ["1|1.50", "2|2.25"]);
                refused(&mut s, "INSERT INTO c VALUES (13, NULL)", Constraint, "ck_c");
                refused(&mut s, "INSERT INTO c VALUES (7, 1)", Constraint, "\"k\"");
                assert_eq!(one(&mut s, "DELETE FROM p WHERE a = 1; UPDATE p SET a = 3; SELECT * FROM c; SELECT note FROM p"), "#1 #1 NULL|NULL it's");
            }
            check(&s);
            drop(s);
            e.close();
        }
    };
    std::thread::scope(|s| std::thread::Builder::new().stack_size(64 << 20).spawn_scoped(s, work).unwrap().join().unwrap());
}

// ---------------------------------------------------------------- ALTER TABLE

#[test]
fn alter_columns() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, a INT NOT NULL, s VARCHAR(10), INDEX_ INT)").unwrap();
        s.run("CREATE INDEX ia ON t (a)").unwrap();
        s.run("INSERT INTO t SELECT value, value % 7, CONCAT('s', value), value FROM generate_series(1, 3000)").unwrap();
        s.run("ALTER TABLE t ADD COLUMN d DECIMAL(6,2) NOT NULL DEFAULT 2.5, e INT").unwrap();
        assert_eq!(one(s, "SELECT * FROM t WHERE id = 9"), "9|2|s9|9|2.50|NULL");
        s.run("ALTER TABLE t DROP COLUMN index_, DROP COLUMN IF EXISTS nope").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*), SUM(d), COUNT(e) FROM t WHERE a = 3"), "429|1072.50|0");
        assert_eq!(one(s, "INSERT INTO t (id, a) VALUES (0, 3); SELECT * FROM t WHERE id = 0"), "#1 0|3|NULL|2.50|NULL");
        refused(s, "ALTER TABLE t ADD f INT NOT NULL", Constraint, "\"f\"");
        refused(s, "ALTER TABLE t DROP COLUMN a", Bind, "index \"ia\"");
        refused(s, "ALTER TABLE t DROP COLUMN id", Bind, "pk_t");
        refused(s, "ALTER TABLE t ADD a INT", Bind, "defined twice");
        refused(s, "ALTER TABLE t DROP COLUMN nope", Bind, "nope");
        // Types and NULLs.
        s.run("ALTER TABLE t ALTER COLUMN a BIGINT; ALTER TABLE t ALTER COLUMN s TYPE TEXT").unwrap();
        assert_eq!(one(s, "UPDATE t SET a = 5000000000 WHERE id = 9; SELECT id FROM t WHERE a = 5000000000"), "#1 9");
        refused(s, "ALTER TABLE t ALTER COLUMN a INT", Data, "\"a\"");
        refused(s, "ALTER TABLE t ALTER COLUMN s VARCHAR(3)", Data, "\"s\"");
        refused(s, "ALTER TABLE t ALTER COLUMN s SET NOT NULL", Constraint, "\"s\"");
        s.run("UPDATE t SET s = 'none' WHERE s IS NULL; ALTER TABLE t ALTER COLUMN s SET NOT NULL").unwrap();
        refused(s, "INSERT INTO t (id, a) VALUES (-1, 3)", Constraint, "\"s\"");
        s.run("ALTER TABLE t ALTER COLUMN s DROP NOT NULL, ALTER COLUMN s SET DEFAULT UPPER('dflt'), ALTER COLUMN d DROP DEFAULT, ALTER COLUMN d DROP NOT NULL").unwrap();
        assert_eq!(one(s, "INSERT INTO t (id, a) VALUES (-1, 3); SELECT s, d FROM t WHERE id = -1"), "#1 DFLT|NULL");
        assert_eq!(one(s, "SELECT COUNT(*) FROM t WHERE d IS NULL"), "1");
        // Text that spells numbers.
        s.run("CREATE TABLE n (v TEXT); INSERT INTO n VALUES ('1.25'), (' 7 '), (NULL); ALTER TABLE n ALTER COLUMN v DECIMAL(5,1)").unwrap();
        assert_eq!(rows(s, "SELECT v FROM n ORDER BY v"), ["NULL", "1.3", "7.0"]);
        refused(s, "ALTER TABLE n ALTER COLUMN v DATE", Bind, "cannot become");
        // Names.
        s.run("ALTER TABLE t RENAME COLUMN a TO [new name]; ALTER TABLE t RENAME TO u").unwrap();
        refused(s, "SELECT * FROM t", Bind, "\"t\"");
        assert_eq!(one(s, "SELECT MAX([new name]) FROM u; CREATE TABLE t (id INT PRIMARY KEY); SELECT COUNT(*) FROM t"), "5000000000 0");
        refused(s, "ALTER TABLE u RENAME TO t", Bind, "already exists");
        refused(s, "ALTER TABLE u RENAME COLUMN s TO D", Bind, "already exists");
    });
}

#[test]
fn alter_constraints() {
    sql(|s| {
        s.run("CREATE TABLE t (a INT, b INT, c INT CHECK (t.c > 0 OR b = 1)); INSERT INTO t VALUES (1, 1, 1), (2, 1, 5), (2, 2, 9)").unwrap();
        refused(s, "ALTER TABLE t ADD PRIMARY KEY (a)", Constraint, "duplicate key (2)");
        s.run("ALTER TABLE t ADD CONSTRAINT mine PRIMARY KEY (a, b)").unwrap();
        refused(s, "INSERT INTO t VALUES (2, 2, 1)", Constraint, "mine");
        refused(s, "INSERT INTO t VALUES (NULL, 2, 1)", Constraint, "NULL");
        refused(s, "ALTER TABLE t ADD PRIMARY KEY (c)", Bind, "already has");
        refused(s, "ALTER TABLE t ADD CHECK (c < 9)", Constraint, "ck_t");
        s.run("ALTER TABLE t ADD CHECK (c < 10), ADD UNIQUE (c), ADD d INT CHECK (d > 1) DEFAULT 2").unwrap();
        refused(s, "INSERT INTO t VALUES (3, 3, 10, 2)", Constraint, "ck_t");
        refused(s, "INSERT INTO t VALUES (3, 3, 9, 2)", Constraint, "uq_t_c");
        refused(s, "INSERT INTO t VALUES (3, 3, 8, 1)", Constraint, "ck_t_d");
        refused(s, "ALTER TABLE t DROP COLUMN d", Bind, "ck_t_d");
        // Conditions follow their columns to new names.
        s.run("ALTER TABLE t RENAME COLUMN c TO cc; ALTER TABLE t RENAME TO tt").unwrap();
        refused(s, "INSERT INTO tt VALUES (3, 3, -1, 2)", Constraint, "ck_t_c");
        s.run("ALTER TABLE tt DROP CONSTRAINT ck_t_c, DROP CONSTRAINT mine, DROP CONSTRAINT IF EXISTS nope, DROP CONSTRAINT uq_t_c").unwrap();
        assert_eq!(one(s, "INSERT INTO tt VALUES (2, 2, -1, 2), (2, 2, -1, 2); SELECT COUNT(*) FROM tt"), "#2 5");
        refused(s, "ALTER TABLE tt DROP CONSTRAINT nope", Bind, "nope");
        refused(s, "ALTER TABLE tt ALTER COLUMN cc VARCHAR(5)", Bind, "");
        // Identity columns can come later and go on counting through changes.
        s.run("ALTER TABLE tt ADD id INT IDENTITY PRIMARY KEY; DELETE FROM tt WHERE id = 5; ALTER TABLE tt ADD z INT; INSERT INTO tt (a, b) VALUES (0, 0)").unwrap();
        assert_eq!(one(s, "SELECT MAX(id), COUNT(DISTINCT id), COUNT(*) FROM tt"), "6|5|5");
    });
}

#[test]
fn alter_rolls_back_and_keeps_snapshots_honest() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t SELECT value, value FROM generate_series(1, 2000)").unwrap();
        s.run("BEGIN; UPDATE t SET v = 0 WHERE id <= 10; ALTER TABLE t ADD x INT DEFAULT 7; DELETE FROM t WHERE id > 1000").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*), SUM(x), MIN(v) FROM t"), "1000|7000|0");
        s.run("SAVEPOINT p; ALTER TABLE t DROP COLUMN v; ALTER TABLE t RENAME TO q").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*) FROM q; ROLLBACK TO p; SELECT SUM(v) > 0 FROM t"), "1000 TRUE".replace("TRUE", &one(s, "SELECT 1 = 1")));
        s.run("ROLLBACK").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*), SUM(v) FROM t"), "2000|2001000");
        // Changes made after the start of a snapshot must not be lost by an ALTER in it.
        let mut b = open(e);
        b.run("SET TRANSACTION ISOLATION LEVEL SNAPSHOT; CREATE TABLE other (a INT); BEGIN; SELECT COUNT(*) FROM other").unwrap();
        s.run("INSERT INTO t VALUES (5000, 1)").unwrap();
        b.run("ALTER TABLE t ADD y INT; COMMIT").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*) FROM t"), "2001");
        // And an old snapshot must not find the altered table empty.
        b.run("BEGIN; SELECT COUNT(*) FROM other").unwrap();
        s.run("ALTER TABLE t DROP COLUMN y").unwrap();
        refused(&mut b, "SELECT COUNT(*) FROM t", Conflict, "after this transaction started");
        assert_eq!(one(&mut b, "SELECT COUNT(*) FROM t"), "2001");
    });
}

// ---------------------------------------------------------------- DECIMAL

#[test]
fn decimal_arithmetic() {
    sql(|s| {
        assert_eq!(one(s, "SELECT 0.1 + 0.2, 0.1 + 0.2 = 0.3, 1.10 * 3, -2.50, 10.00 - 0.01"), format!("0.3|{}|3.30|-2.50|9.99", one(s, "SELECT 1 = 1")));
        assert_eq!(one(s, "SELECT 1.0 / 3, 2 / 3.0, -1 / 3.00, 7.5 % 2, 1 / 8.0"), "0.333333|0.666667|-0.333333|1.5|0.125000");
        assert_eq!(one(s, "SELECT ROUND(2.345, 2), ROUND(-2.5), ROUND(1234.5, -2), FLOOR(-1.5), CEILING(-1.5), ABS(-1.50), SIGN(-0.01)"), "2.35|-3|1200|-2|-1|1.50|-1");
        assert_eq!(one(s, "SELECT CAST(1.005 AS DECIMAL(5,2)), CAST('  -7.125' AS DECIMAL(5,2)), CAST(2.5 AS INT), CAST(0.1 AS FLOAT) + 0.2e0"), "1.01|-7.13|3|0.30000000000000004");
        assert_eq!(one(s, "SELECT CAST(1e3 AS DECIMAL(6,1)), CAST(12.5 AS VARCHAR(10)), 1.50 = 1.5, 1.5 > 1, 2 > 1.99"), format!("1000.0|12.5|{0}|{0}|{0}", one(s, "SELECT 1 = 1")));
        assert_eq!(one(s, "SELECT SQRT(6.25), POWER(1.5, 2), CASE WHEN 1 = 1 THEN 1 ELSE 2.50 END, COALESCE(NULL, 1.5, 2)"), "2.5|2.25|1.00|1.5");
    });
}

#[test]
fn decimal_limits() {
    sql(|s| {
        refused(s, "SELECT CAST(100 AS DECIMAL(2,0))", Data, "DECIMAL(2,0)");
        refused(s, "SELECT CAST(999.995 AS DECIMAL(5,2))", Data, "out of range");
        refused(s, "SELECT 999999999999999999 + CAST(1 AS DECIMAL(18,0))", Data, "overflow");
        refused(s, "SELECT CAST(99999999999 AS DECIMAL(18,0)) * CAST(99999999999 AS DECIMAL(18,0))", Data, "overflow");
        refused(s, "SELECT 1.5 / 0", Data, "division by zero");
        refused(s, "SELECT 1.5 % 0.0", Data, "division by zero");
        refused(s, "SELECT CAST('1,5' AS DECIMAL(5,2))", Data, "");
        fails_with(s, "CREATE TABLE t (a DECIMAL(19,2))", Syntax);
        fails_with(s, "CREATE TABLE t (a DECIMAL(5,6))", Syntax);
        s.run("CREATE TABLE t (a DECIMAL(18,2)); INSERT INTO t VALUES (9999999999999999.99), (0.01)").unwrap();
        refused(s, "SELECT SUM(a) FROM t", Data, "SUM");
        refused(s, "INSERT INTO t VALUES (10000000000000000)", Data, "\"a\"");
        assert_eq!(rows(s, "SELECT a FROM t ORDER BY a"), ["0.01", "9999999999999999.99"]);
    });
}

#[test]
fn decimal_columns() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, p DECIMAL(10,2), q DECIMAL(10,4), f FLOAT); CREATE INDEX ip ON t (p)").unwrap();
        s.run("INSERT INTO t SELECT value, value / 100.0, value / 10000.0, value / 100.0 FROM generate_series(1, 20000)").unwrap();
        assert_eq!(one(s, "SELECT SUM(p), AVG(p), MIN(p), MAX(p), SUM(q), COUNT(DISTINCT p) FROM t"), "2000100.00|100.005000|0.01|200.00|20001.0000|20000");
        let plan = rows(s, "EXPLAIN SELECT id FROM t WHERE p = 12.5").join("\n");
        assert!(plan.contains("ip"), "{plan}");
        for (c, n) in [
            ("p = 12.5", 1),
            ("p = 12.505", 0),
            ("p <> 12.505", 20000),
            ("p < 12.505", 1250),
            ("p > 12.505", 18750),
            ("p >= 199.995", 1),
            ("p = '12.50'", 1),
            ("p < 1", 99),
            ("p IN (1, 2.5, 2.505, '3.10')", 3),
            ("p NOT IN (1, 2.505)", 19999),
            ("p BETWEEN 1 AND 1.1", 11),
            ("p = q", 0),
            ("p = q * 100", 20000),
            ("p > 1e2", 10000),
            ("id = 5.0", 1),
            ("id = 5.5", 0),
            ("id < 5.5", 5),
            ("p IN (SELECT q FROM t)", 200),
            ("q IN (SELECT p FROM t)", 200),
            ("p = 1000000000000000", 0),
            ("p < 1000000000000000", 20000),
        ] {
            assert_eq!(one(s, &format!("SELECT COUNT(*) FROM t WHERE {c}")), n.to_string(), "{c}");
        }
        assert_eq!(one(s, "SELECT COUNT(*) FROM t a JOIN t b ON a.p = b.q"), "200");
        assert_eq!(one(s, "SELECT COUNT(*) FROM t a JOIN t b ON a.id = b.p"), "200");
        assert_eq!(one(s, "SELECT p, COUNT(*) FROM t GROUP BY p ORDER BY p DESC LIMIT 1"), "200.00|1");
        assert_eq!(one(s, "SELECT COUNT(*) FROM (SELECT p FROM t UNION SELECT q FROM t) x"), "39800");
        assert_eq!(one(s, "UPDATE t SET p = p * 1.075 WHERE id = 1000; SELECT p FROM t WHERE id = 1000"), "#1 10.75");
        // Types too wide to share one representation still compare exactly.
        s.run("CREATE TABLE w (a DECIMAL(18,0), b DECIMAL(18,17)); INSERT INTO w VALUES (3, 3), (3, 3.00000000000000001), (999999999999999999, 9)").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*) FROM w WHERE a = b; SELECT COUNT(*) FROM w x JOIN w y ON x.a = y.b"), "1 2");
        // Where one representation is needed, a value that does not fit is an error, not a guess.
        refused(s, "SELECT COUNT(*) FROM w WHERE a IN (SELECT b FROM w)", Data, "out of range");
    });
}

// ---------------------------------------------------------------- foreign keys

#[test]
fn foreign_key_checks() {
    sql(|s| {
        s.run("CREATE TABLE p (id INT PRIMARY KEY, code VARCHAR(5) UNIQUE, x INT)").unwrap();
        s.run("CREATE TABLE c (id INT, pid BIGINT REFERENCES p, code VARCHAR(9) CONSTRAINT by_code REFERENCES p (code))").unwrap();
        s.run("INSERT INTO p VALUES (1, 'a', 0), (2, 'b', 0), (3, NULL, 0); INSERT INTO c VALUES (1, 1, 'a'), (2, NULL, NULL), (3, 2, NULL)").unwrap();
        refused(s, "INSERT INTO c VALUES (4, 9, NULL)", Constraint, "fk_c_pid");
        refused(s, "INSERT INTO c VALUES (4, 1, 'z')", Constraint, "by_code");
        refused(s, "UPDATE c SET pid = 7 WHERE id = 1", Constraint, "(id) = (7)");
        refused(s, "DELETE FROM p WHERE id = 1", Constraint, "still refers");
        refused(s, "UPDATE p SET id = 10 WHERE id = 2", Constraint, "still refers");
        assert_eq!(one(s, "UPDATE p SET x = 1; DELETE FROM p WHERE id = 3; UPDATE c SET id = 9 WHERE id = 1"), "#3 #1 #1");
        // Keys that swap places are still all there at the end of the statement.
        assert_eq!(one(s, "UPDATE p SET id = 3 - id; SELECT COUNT(*) FROM c JOIN p ON p.id = c.pid"), "#2 2");
        assert_eq!(one(s, "SELECT COUNT(*) FROM p; SELECT COUNT(*) FROM c"), "2 3");
        refused(s, "DROP TABLE p", Constraint, "refers to it");
        refused(s, "TRUNCATE TABLE p", Constraint, "refers to it");
        refused(s, "ALTER TABLE p DROP CONSTRAINT uq_p_code", Constraint, "by_code");
        refused(s, "DROP INDEX uq_p_code ON p", Constraint, "by_code");
        refused(s, "ALTER TABLE p ALTER COLUMN id VARCHAR(5)", Bind, "fk_c_pid");
        s.run("ALTER TABLE p ALTER COLUMN id BIGINT").unwrap();
        s.run("ALTER TABLE p RENAME COLUMN id TO pk; ALTER TABLE p RENAME TO parent").unwrap();
        refused(s, "INSERT INTO c VALUES (4, 9, NULL)", Constraint, "\"parent\" has no row with (pk) = (9)");
        s.run("ALTER TABLE c DROP CONSTRAINT by_code; DROP INDEX uq_p_code ON parent").unwrap();
        for (bad, says) in [
            ("CREATE TABLE d (a INT REFERENCES nope)", "nope"),
            ("CREATE TABLE d (a INT REFERENCES parent (x))", "unique"),
            ("CREATE TABLE d (a TEXT REFERENCES parent)", "TEXT"),
            ("CREATE TABLE d (a INT, b INT, FOREIGN KEY (a, b) REFERENCES parent)", "2 columns"),
            ("CREATE TABLE d (a INT REFERENCES c (id))", "unique"),
            ("CREATE TABLE d (a INT NOT NULL REFERENCES parent ON DELETE SET NULL)", "SET NULL"),
        ] {
            refused(s, bad, Bind, says);
        }
        // Existing rows are checked when the key is added.
        s.run("CREATE TABLE d (a INT); INSERT INTO d VALUES (1), (5)").unwrap();
        refused(s, "ALTER TABLE d ADD FOREIGN KEY (a) REFERENCES parent", Constraint, "(5)");
        s.run("DELETE FROM d WHERE a = 5; ALTER TABLE d ADD FOREIGN KEY (a) REFERENCES parent").unwrap();
        refused(s, "DELETE FROM parent WHERE pk = 1", Constraint, "still refers");
        s.run("DROP TABLE parent, c, d").unwrap();
    });
}

#[test]
fn foreign_key_actions() {
    sql(|s| {
        s.run("CREATE TABLE a (id INT PRIMARY KEY)").unwrap();
        s.run("CREATE TABLE b (id INT PRIMARY KEY, a INT REFERENCES a ON DELETE CASCADE ON UPDATE CASCADE)").unwrap();
        s.run("CREATE TABLE c (id INT, b INT REFERENCES b ON DELETE SET NULL, a INT DEFAULT 0 REFERENCES a ON DELETE SET DEFAULT ON UPDATE CASCADE)").unwrap();
        for index in ["", "CREATE INDEX b_a ON b (a, id); CREATE INDEX c_b ON c (b); CREATE INDEX c_a ON c (a)"] {
            s.run(index).unwrap();
            s.run("DELETE FROM c; DELETE FROM b; DELETE FROM a").unwrap();
            s.run("INSERT INTO a SELECT value FROM generate_series(0, 299); INSERT INTO b SELECT value, value % 300 FROM generate_series(0, 2999)").unwrap();
            s.run("INSERT INTO c SELECT value, value % 3000, value % 300 FROM generate_series(0, 5999)").unwrap();
            assert_eq!(one(s, "DELETE FROM a WHERE id = 7; SELECT COUNT(*) FROM b; SELECT COUNT(*) FROM c WHERE b IS NULL; SELECT COUNT(*) FROM c WHERE a = 0"), "#1 2990 20 40");
            assert_eq!(one(s, "UPDATE a SET id = id + 1000 WHERE id BETWEEN 100 AND 199; SELECT COUNT(*) FROM b WHERE a >= 1000; SELECT COUNT(*) FROM c WHERE a >= 1000"), "#100 1000 2000");
            // The default no longer exists, so nothing may refer to it.
            refused(s, "DELETE FROM a WHERE id = 0", Constraint, "\"a\" has no row with (id) = (0)");
            refused(s, "DELETE FROM a", Constraint, "fk_c_a");
            assert_eq!(one(s, "SELECT COUNT(*) FROM a; SELECT COUNT(*) FROM b"), "299 2990");
            assert_eq!(one(s, "SELECT COUNT(*) FROM b LEFT JOIN a ON a.id = b.a WHERE a.id IS NULL"), "0");
        }
    });
}

#[test]
fn foreign_keys_to_the_same_table() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT PRIMARY KEY, up INT, FOREIGN KEY (up) REFERENCES t (id) ON DELETE CASCADE ON UPDATE CASCADE)").unwrap();
        // References to rows of the same statement, in any order.
        s.run("INSERT INTO t VALUES (3, 2), (2, 1), (1, NULL), (4, 4)").unwrap();
        s.run("INSERT INTO t SELECT value, CASE WHEN value > 100 THEN value - 1 END FROM generate_series(100, 900)").unwrap();
        refused(s, "INSERT INTO t VALUES (1000, 1001)", Constraint, "(1001)");
        assert_eq!(one(s, "UPDATE t SET id = 11 WHERE id = 1; SELECT up FROM t WHERE id = 2"), "#1 11");
        assert_eq!(one(s, "DELETE FROM t WHERE id = 4; DELETE FROM t WHERE id = 11; SELECT COUNT(*) FROM t"), "#1 #1 801");
        // A chain of 700 rows goes one by one.
        assert_eq!(one(s, "DELETE FROM t WHERE id = 200; SELECT COUNT(*), MAX(id) FROM t"), "#1 100|199");
        // Both columns move together: what the statement sets itself is final.
        assert_eq!(one(s, "UPDATE t SET id = id + 1, up = up + 1; SELECT COUNT(*) FROM t WHERE up = id - 1"), "#100 99");
        s.run("TRUNCATE TABLE t; DROP TABLE t").unwrap();
        // NO ACTION only looks at the end of the statement.
        s.run("CREATE TABLE n (id INT PRIMARY KEY, up INT REFERENCES n); INSERT INTO n VALUES (1, 2), (2, 1), (3, 1)").unwrap();
        refused(s, "DELETE FROM n WHERE id < 3", Constraint, "still refers");
        assert_eq!(one(s, "DELETE FROM n"), "#3");
    });
}

// ---------------------------------------------------------------- window functions

#[test]
fn window_functions() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT, g VARCHAR(3), v INT)").unwrap();
        s.run("INSERT INTO t VALUES (1,'a',10),(2,'a',20),(3,'a',20),(4,'b',5),(5,'b',NULL),(6,'a',30)").unwrap();
        assert_eq!(
            rows(s, "SELECT id, ROW_NUMBER() OVER w, RANK() OVER w, DENSE_RANK() OVER w, SUM(v) OVER w, COUNT(*) OVER (PARTITION BY g) FROM t WINDOW w AS (PARTITION BY g ORDER BY v) ORDER BY id"),
            ["1|1|1|1|10|4", "2|2|2|2|50|4", "3|3|2|2|50|4", "4|2|2|2|5|2", "5|1|1|1|NULL|2", "6|4|4|3|80|4"]
        );
        assert_eq!(
            rows(s, "SELECT id, LAG(v) OVER (ORDER BY id), LEAD(v, 2, -1) OVER (ORDER BY id), FIRST_VALUE(v) OVER (ORDER BY id DESC), LAST_VALUE(id) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), NTILE(4) OVER (ORDER BY id) FROM t ORDER BY 1"),
            ["1|NULL|20|30|2|1", "2|10|5|30|3|1", "3|20|NULL|30|4|2", "4|20|30|30|5|2", "5|5|-1|30|6|3", "6|NULL|-1|30|6|4"]
        );
        assert_eq!(
            rows(s, "SELECT id, SUM(v) OVER (ORDER BY id ROWS 1 PRECEDING), MAX(v) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), AVG(v / 2.0) OVER (PARTITION BY g), PERCENT_RANK() OVER (ORDER BY g), CUME_DIST() OVER (ORDER BY g) FROM t ORDER BY id"),
            ["1|10|20|10.000000|0|0.6666666666666666", "2|30|20|10.000000|0|0.6666666666666666", "3|40|5|10.000000|0|0.6666666666666666", "4|25|30|2.500000|0.8|1", "5|5|30|2.500000|0.8|1", "6|30|NULL|10.000000|0|0.6666666666666666"]
        );
        // Over groups, inside expressions, in ORDER BY, and below DISTINCT and LIMIT.
        assert_eq!(rows(s, "SELECT g, SUM(v), RANK() OVER (ORDER BY SUM(v) DESC), SUM(SUM(v)) OVER () FROM t GROUP BY g ORDER BY 3"), ["a|80|1|85", "b|5|2|85"]);
        assert_eq!(rows(s, "SELECT id FROM t ORDER BY ROW_NUMBER() OVER (ORDER BY v DESC, id) LIMIT 2"), ["6", "2"]);
        assert_eq!(rows(s, "SELECT DISTINCT COUNT(*) OVER (PARTITION BY g) FROM t ORDER BY 1"), ["2", "4"]);
        assert_eq!(rows(s, "SELECT TOP 2 id, 100 * v / SUM(v) OVER () AS share FROM t ORDER BY id"), ["1|11", "2|23"]);
        // The first per group, which is what subqueries around them are for.
        assert_eq!(rows(s, "SELECT g, id FROM (SELECT g, id, ROW_NUMBER() OVER (PARTITION BY g ORDER BY v DESC, id) AS n FROM t) x WHERE n = 1 ORDER BY g"), ["a|6", "b|4"]);
        // A condition from outside must not change what a window sees.
        assert_eq!(rows(s, "SELECT * FROM (SELECT id, COUNT(*) OVER () AS n FROM t) x WHERE id = 3"), ["3|6"]);
        assert_eq!(one(s, "SELECT COUNT(*) FROM t WHERE id IN (SELECT ROW_NUMBER() OVER (ORDER BY id DESC) FROM t WHERE g = 'b')"), "2");
        assert_eq!(rows(s, "SELECT id, (SELECT MAX(n) FROM (SELECT ROW_NUMBER() OVER () AS n FROM t u) z) FROM t WHERE id = 1"), ["1|6"]);
        assert_eq!(one(s, "SELECT COUNT(*) FROM t WHERE EXISTS (SELECT ROW_NUMBER() OVER () FROM t u WHERE u.id = t.id + 1)"), "5");
        for (bad, says) in [
            ("SELECT id FROM t WHERE ROW_NUMBER() OVER () = 1", "not allowed here"),
            ("SELECT g FROM t GROUP BY g HAVING RANK() OVER () = 1", "not allowed here"),
            ("SELECT RANK() OVER (ORDER BY id) FROM t GROUP BY RANK() OVER (ORDER BY id)", ""),
            ("SELECT SUM(RANK() OVER ()) FROM t", "not allowed here"),
            ("SELECT SUM(SUM(v) OVER ()) OVER () FROM t", "not allowed here"),
            ("SELECT ROW_NUMBER() FROM t", "OVER"),
            ("SELECT UPPER(g) OVER () FROM t", "not a window function"),
            ("SELECT SUM(v) OVER nope FROM t", "nope"),
            ("SELECT COUNT(DISTINCT v) OVER () FROM t", "DISTINCT"),
            ("SELECT id, SUM(v) OVER (PARTITION BY g) FROM t GROUP BY id", "GROUP BY"),
        ] {
            refused(s, bad, Bind, says);
        }
        fails_with(s, "SELECT NTILE(0) OVER () FROM t", Data);
        fails_with(s, "SELECT SUM(v) OVER (ROWS BETWEEN 1 FOLLOWING AND 1 PRECEDING) FROM t", Syntax);
        assert_eq!(one(s, "SELECT SUM(v) OVER () FROM t WHERE id > 100"), "");
    });
}

#[test]
fn windows_over_many_rows() {
    sql(|s| {
        s.run("CREATE TABLE t (id INT, g INT, v INT); INSERT INTO t SELECT value, value % 1000, value * 7919 % 10007 FROM generate_series(1, 200000)").unwrap();
        assert_eq!(one(s, "SELECT COUNT(*), SUM(n) FROM (SELECT ROW_NUMBER() OVER (PARTITION BY g ORDER BY v, id) AS n FROM t) x"), "200000|20100000");
        // A running total ends in the total, a window of three adds up to three neighbours.
        assert_eq!(one(s, "SELECT MAX(r) = (SELECT SUM(v) FROM t) FROM (SELECT SUM(v) OVER (ORDER BY id) AS r FROM t) x"), one(s, "SELECT 1 = 1"));
        let q = "SELECT COUNT(*) FROM (SELECT v, LAG(v) OVER (ORDER BY id) AS a, LEAD(v) OVER (ORDER BY id) AS b, SUM(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS s FROM t) x WHERE s <> v + COALESCE(a, 0) + COALESCE(b, 0)";
        assert_eq!(one(s, q), "0");
    });
}

// ---------------------------------------------------------------- scripts

#[test]
fn scripts_recreate_what_they_describe() {
    with_db(small(), |e, s| {
        s.run("CREATE TABLE p (a INT, b DECIMAL(9,3), PRIMARY KEY (b, a), UNIQUE (a))").unwrap();
        s.run("CREATE TABLE [odd name] (id BIGINT IDENTITY PRIMARY KEY, \"x]y\" VARCHAR(7) NOT NULL DEFAULT 'it''s' CHECK (\"x]y\" <> 'a,b'), up BIGINT REFERENCES [odd name] ON DELETE SET NULL, a INT, b DECIMAL(9,3), FOREIGN KEY (b, a) REFERENCES p ON UPDATE CASCADE ON DELETE SET DEFAULT)").unwrap();
        s.run("CREATE INDEX i ON [odd name] (a, up); CREATE VIEW v (one, [two 2]) AS SELECT a, b + 1 FROM p WHERE a > 1; CREATE VIEW w AS SELECT * FROM v").unwrap();
        let scripts = |s: &Session| {
            let db = s.database().unwrap();
            let mut t: Vec<_> = db.tables().iter().map(|t| dataarc_engine::ddl::table_script(t)).collect();
            t.sort_by_key(|x| x.contains("FOREIGN"));
            t.extend(db.views().iter().map(|v| dataarc_engine::ddl::view_script(v)));
            t
        };
        let first = scripts(s);
        let mut b = Session::new(e.clone());
        b.run("CREATE DATABASE copy; USE copy").unwrap();
        b.run(&first.join("\n")).unwrap();
        assert_eq!(first, scripts(&b));
        let views = |s: &Session| {
            let db = s.database().unwrap();
            db.views().iter().map(|v| dataarc_engine::ddl::view_columns(db, v).map(|c| format!("{c:?}")).map_err(|e| e.msg)).collect::<Vec<_>>()
        };
        assert_eq!(views(&b)[1].as_ref().unwrap(), "[(\"one\", Int), (\"two 2\", Decimal(18, 3))]");
        // Looking at a view never waits for a transaction that is changing its table.
        s.run("BEGIN; ALTER TABLE p ADD c INT").unwrap();
        assert_eq!(views(s)[0].as_ref().unwrap_err(), "in use by another transaction");
        s.run("ROLLBACK").unwrap();
        assert!(views(s)[0].is_ok());
    });
}
