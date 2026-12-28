//! One large table of sales, with customers and products around it.

use crate::{report, Cell, Pair, Rng};
use std::time::Instant;
use Cell::*;

pub fn run(p: &mut Pair) {
    let n = if p.args.rows > 0 { p.args.rows } else { 2_000_000 };
    let (custs, prods) = ((n / 20).max(10), 1000);
    p.both("CREATE TABLE cust (id INTEGER PRIMARY KEY, name VARCHAR(40), region VARCHAR(10), city INT)");
    p.both("CREATE TABLE prod (id INTEGER PRIMARY KEY, name VARCHAR(40), category VARCHAR(20), cost FLOAT)");
    p.both("CREATE TABLE sale (id INTEGER PRIMARY KEY, cust INT, prod INT, day INT, qty INT, price FLOAT, tag VARCHAR(20))");
    let mut r = Rng(1);
    let mut i = 0;
    let t = p.load("cust", &mut |b| {
        while i < custs && b.len() < 50_000 {
            i += 1;
            b.push(vec![Int(i), Cell::text(format!("customer {i}")), Cell::text(["north", "south", "east", "west"][r.range(0, 3) as usize]), Int(r.range(1, 500))]);
        }
    });
    if p.wanted("Load 100,000 rows") {
        p.loaded("Loading and changing", "Load 100,000 rows", (t.0, t.1));
    }
    let mut i = 0;
    p.load("prod", &mut |b| {
        while i < prods {
            i += 1;
            b.push(vec![Int(i), Cell::text(format!("product {i}")), Cell::text(format!("category {}", i % 25)), Num(r.range(1, 40_000) as f64 / 8.0)]);
        }
    });
    let mut i = 0;
    let t = p.load("sale", &mut |b| {
        while i < n && b.len() < 50_000 {
            i += 1;
            // Prices are multiples of 1/8, so sums are exact on both sides whatever the order.
            b.push(vec![Int(i), Int(r.range(1, custs)), Int(r.range(1, prods)), Int(i * 1000 / n), Int(r.range(1, 10)), Num(r.range(1, 20_000) as f64 / 8.0),
                Cell::text(format!("tag{}", r.range(0, 4999)))]);
        }
    });
    if p.wanted("Load 2 million rows") {
        p.loaded("Loading and changing", "Load 2 million rows", (t.0, t.1));
    }
    let w = "Loading and changing";
    p.once(w, "Create an index on numbers", "CREATE INDEX i_cust ON sale (cust)", "CREATE INDEX i_cust ON sale (cust)");
    if p.wanted("Create an index on text") {
        p.once(w, "Create an index on text", "CREATE INDEX i_tag ON sale (tag)", "CREATE INDEX i_tag ON sale (tag)");
        p.both("DROP INDEX i_tag");
    }
    p.settle();
    p.sizes("sales");
    p.arc("SELECT COUNT(*) FROM sale WHERE qty > 100 OR tag = ''");

    let (s, a, j, u, o, w, x) = ("Scans", "Grouping", "Joins", "Subqueries and sets", "Sorting", "Window functions", "Text");
    let list: &[(&str, &str, &str)] = &[
        (s, "Count all rows", "SELECT COUNT(*) FROM sale"),
        (s, "Count with a filter", "SELECT COUNT(*) FROM sale WHERE qty > 5 AND price < 1000"),
        (s, "Sum of a product", "SELECT SUM(qty * price) FROM sale"),
        (s, "Six aggregates", "SELECT COUNT(*), SUM(qty), AVG(price), MIN(price), MAX(price), MAX(day) FROM sale"),
        (s, "Conditional sums", "SELECT SUM(CASE WHEN qty > 5 THEN price ELSE 0 END), SUM(CASE WHEN day % 7 = 0 THEN 1 ELSE 0 END) FROM sale"),
        (s, "Read every row out", "SELECT * FROM sale"),
        (a, "Group by 10 groups", "SELECT qty, COUNT(*), SUM(price), MIN(price), MAX(price) FROM sale GROUP BY qty"),
        (a, "Group by two columns", "SELECT day % 7, qty, COUNT(*), AVG(price) FROM sale GROUP BY day % 7, qty"),
        (a, "Group by many groups", "SELECT COUNT(*), MAX(s) FROM (SELECT cust, SUM(price) AS s FROM sale GROUP BY cust) q"),
        (a, "Group by a text column", "SELECT tag, COUNT(*), SUM(price) FROM sale GROUP BY tag"),
        (a, "HAVING", "SELECT cust, COUNT(*) FROM sale GROUP BY cust HAVING COUNT(*) > 35"),
        (a, "Count distinct numbers", "SELECT COUNT(DISTINCT cust) FROM sale"),
        (a, "Count distinct texts", "SELECT COUNT(DISTINCT tag) FROM sale"),
        (j, "Join and group", "SELECT region, COUNT(*), SUM(price * qty) FROM sale JOIN cust ON cust.id = sale.cust GROUP BY region"),
        (j, "Join three tables", "SELECT region, category, SUM(qty * (price - cost)) FROM sale JOIN cust ON cust.id = sale.cust JOIN prod ON prod.id = sale.prod GROUP BY region, category"),
        (j, "Join with a narrow filter", "SELECT cust.name, SUM(price) FROM cust JOIN sale ON sale.cust = cust.id WHERE city = 77 GROUP BY cust.name"),
        (j, "Left join", "SELECT COUNT(*), COUNT(sale.id) FROM cust LEFT JOIN sale ON sale.cust = cust.id AND qty = 10 AND price > 2000"),
        (j, "Join the table to itself", "SELECT COUNT(*) FROM sale a JOIN sale b ON b.id = a.id + 1 WHERE b.price > a.price"),
        (u, "NOT EXISTS", "SELECT COUNT(*) FROM cust WHERE NOT EXISTS (SELECT 1 FROM sale WHERE sale.cust = cust.id AND qty > 9)"),
        (u, "IN with a subquery", "SELECT COUNT(*), SUM(price) FROM sale WHERE prod IN (SELECT id FROM prod WHERE category = 'category 7')"),
        (u, "Correlated subquery", "SELECT COUNT(*) FROM sale s WHERE price > 1.9 * (SELECT AVG(price) FROM sale x WHERE x.cust = s.cust)"),
        (u, "WITH used twice", "WITH t AS (SELECT prod, SUM(price) AS s FROM sale GROUP BY prod) SELECT COUNT(*) FROM t WHERE s > (SELECT AVG(s) FROM t)"),
        (u, "UNION", "SELECT COUNT(*) FROM (SELECT cust FROM sale WHERE qty = 1 UNION SELECT cust FROM sale WHERE qty = 2) q"),
        (u, "EXCEPT", "SELECT COUNT(*) FROM (SELECT cust FROM sale WHERE qty > 5 EXCEPT SELECT cust FROM sale WHERE qty < 2) q"),
        (o, "Sort and keep 100", "SELECT id, price FROM sale ORDER BY price DESC, id LIMIT 100"),
        (o, "Sort all rows", "SELECT id, price FROM sale ORDER BY price, id"),
        (o, "Sort all rows by text", "SELECT id, tag FROM sale ORDER BY tag, id"),
        (w, "Running total", "SELECT SUM(r), MAX(n) FROM (SELECT SUM(price) OVER (PARTITION BY cust ORDER BY id) AS r, ROW_NUMBER() OVER (PARTITION BY cust ORDER BY id) AS n FROM sale) q"),
        (w, "Top 3 per customer", "SELECT COUNT(*), SUM(price) FROM (SELECT price, RANK() OVER (PARTITION BY cust ORDER BY price DESC, id) AS k FROM sale) q WHERE k <= 3"),
        (w, "Difference to the row before", "SELECT SUM(d), MAX(d) FROM (SELECT price - LAG(price) OVER (PARTITION BY cust ORDER BY id) AS d FROM sale) q"),
        (w, "Moving average", "SELECT MAX(m) FROM (SELECT AVG(price) OVER (ORDER BY id ROWS BETWEEN 9 PRECEDING AND CURRENT ROW) AS m FROM sale) q"),
        (x, "LIKE '%99%'", "SELECT COUNT(*) FROM sale WHERE tag LIKE '%99%'"),
        (x, "LIKE 'tag12%'", "SELECT COUNT(*) FROM sale WHERE tag LIKE 'tag12%'"),
        (x, "Text functions", "SELECT SUM(LENGTH(UPPER(tag) || SUBSTR(tag, 2, 3))) FROM sale"),
    ];
    for (g, name, sql) in list {
        p.query(g, name, sql, sql);
    }
    small(p, n, custs);

    let w = "Loading and changing";
    let k = n / 10;
    p.both("CREATE TABLE s2 (id INTEGER PRIMARY KEY, cust INT REFERENCES cust (id))");
    let same = |p: &mut Pair, name: &str, sql: &str| {
        if p.wanted(name) {
            p.once(w, name, sql, sql);
            if name != "Copy the table" {
                let only = std::mem::take(&mut p.args.only);
                check(p);
                p.args.only = only;
            }
        }
    };
    same(p, "Insert a tenth, foreign key", &format!("INSERT INTO s2 SELECT id, cust FROM sale WHERE id <= {k}"));
    same(p, "Copy the table", "CREATE TABLE s3 (id INTEGER PRIMARY KEY, cust INT, prod INT, day INT, qty INT, price FLOAT, tag VARCHAR(20)); INSERT INTO s3 SELECT * FROM sale");
    same(p, "Update a tenth of the rows", "UPDATE sale SET price = price + 1 WHERE qty = 3");
    same(p, "Update an indexed column", "UPDATE sale SET cust = 1 + cust / 2 WHERE qty = 5");
    same(p, "Delete a tenth of the rows", "DELETE FROM sale WHERE qty = 4");
    same(p, "Add a column", "ALTER TABLE sale ADD COLUMN extra INT DEFAULT 7");
    same(p, "Drop a column", "ALTER TABLE sale DROP COLUMN day");
}

fn check(p: &mut Pair) {
    let mut a = Vec::new();
    crate::visit(&mut p.arc, "SELECT COUNT(*), SUM(price), SUM(cust) FROM sale", &mut |_, c| a.push(c));
    if let Some(l) = &p.lite {
        let mut b = Vec::new();
        l.visit("SELECT COUNT(*), SUM(price), SUM(cust) FROM sale", &mut |_, c| b.push(c));
        assert_eq!(a, b);
    }
}

/// Small lookups with a different key each time, in microseconds each once charted.
fn small(p: &mut Pair, n: i64, custs: i64) {
    let g = "Small lookups";
    let list: &[(&str, i64, i64, &str)] = &[
        ("One row by primary key", 20_000, n, "SELECT price, tag FROM sale WHERE id = ?"),
        ("20 rows by index", 5_000, custs, "SELECT COUNT(*), SUM(price) FROM sale WHERE cust = ?"),
        ("Join 20 rows to two tables", 3_000, custs, "SELECT cust.name, prod.name, qty, price FROM sale JOIN cust ON cust.id = sale.cust JOIN prod ON prod.id = sale.prod WHERE sale.cust = ? ORDER BY sale.id"),
        ("1,000 rows by key range", 2_000, n - 1000, "SELECT SUM(price) FROM sale WHERE id BETWEEN ?1 AND ?1 + 999"),
    ];
    for (name, times, top, sql) in list {
        if !p.wanted(name) || *top < 1 {
            continue;
        }
        let keys = |seed| {
            let mut r = Rng(seed);
            (0..*times).map(move |_| r.range(1, *top)).collect::<Vec<_>>()
        };
        for round in 0..3 {
            let (mut a, mut b) = (0, 0);
            let k = keys(round + 7);
            let t = Instant::now();
            for i in &k {
                let q = sql.replace("?1", "?").replace('?', &i.to_string());
                crate::visit(&mut p.arc, &q, &mut |i, c| {
                    a += (i == 0) as usize;
                    std::hint::black_box(c);
                });
            }
            report(g, name, "DataArc", &[t.elapsed() / *times as u32]);
            if let Some(l) = &p.lite {
                let s = l.prepare(sql);
                let t = Instant::now();
                for i in &k {
                    b += s.go(&[Int(*i)]);
                }
                report(g, name, "SQLite", &[t.elapsed() / *times as u32]);
                assert_eq!(a, b, "{name}");
            }
        }
    }
}
