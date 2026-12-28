//! Data and queries modelled on TPC-H, the usual benchmark for reporting queries. The data
//! is made here and only resembles the official kind, so these are not TPC-H results and
//! must not be compared with published ones.
//!
//! Money is DECIMAL and dates are DATE in DataArc. SQLite has neither: it gets REAL and
//! text, which is what people use there.

use crate::{Cell, Pair, Rng};
use dataarc_engine::types::{days_from_civil, fmt_date};
use std::time::Duration;
use Cell::*;

const TABLES: &str = "
CREATE TABLE region (r_regionkey INTEGER PRIMARY KEY, r_name VARCHAR(25));
CREATE TABLE nation (n_nationkey INTEGER PRIMARY KEY, n_name VARCHAR(25), n_regionkey INT);
CREATE TABLE supplier (s_suppkey INTEGER PRIMARY KEY, s_name VARCHAR(25), s_address VARCHAR(40), s_nationkey INT, s_phone VARCHAR(15), s_acctbal MONEY2, s_comment VARCHAR(101));
CREATE TABLE part (p_partkey INTEGER PRIMARY KEY, p_name VARCHAR(55), p_mfgr VARCHAR(25), p_brand VARCHAR(10), p_type VARCHAR(25), p_size INT, p_container VARCHAR(10), p_retailprice MONEY2);
CREATE TABLE partsupp (ps_partkey INT, ps_suppkey INT, ps_availqty INT, ps_supplycost MONEY2, PRIMARY KEY (ps_partkey, ps_suppkey));
CREATE TABLE customer (c_custkey INTEGER PRIMARY KEY, c_name VARCHAR(25), c_address VARCHAR(40), c_nationkey INT, c_phone VARCHAR(15), c_acctbal MONEY2, c_mktsegment VARCHAR(10), c_comment VARCHAR(117));
CREATE TABLE orders (o_orderkey INTEGER PRIMARY KEY, o_custkey INT, o_orderstatus VARCHAR(1), o_totalprice MONEY2, o_orderdate DAY, o_orderpriority VARCHAR(15), o_shippriority INT, o_comment VARCHAR(79));
CREATE TABLE lineitem (l_orderkey INT, l_linenumber INT, l_partkey INT, l_suppkey INT, l_quantity MONEY2, l_extendedprice MONEY2, l_discount MONEY2, l_tax MONEY2, l_returnflag VARCHAR(1), l_linestatus VARCHAR(1), l_shipdate DAY, l_commitdate DAY, l_receiptdate DAY, l_shipinstruct VARCHAR(25), l_shipmode VARCHAR(10), PRIMARY KEY (l_orderkey, l_linenumber))";

const INDEXES: &str = "
CREATE INDEX i_ps_supp ON partsupp (ps_suppkey);
CREATE INDEX i_c_nation ON customer (c_nationkey);
CREATE INDEX i_o_cust ON orders (o_custkey);
CREATE INDEX i_o_date ON orders (o_orderdate);
CREATE INDEX i_l_part ON lineitem (l_partkey, l_suppkey);
CREATE INDEX i_l_supp ON lineitem (l_suppkey);
CREATE INDEX i_l_ship ON lineitem (l_shipdate)";

const NATIONS: [(&str, i64); 25] = [("ALGERIA", 0), ("ARGENTINA", 1), ("BRAZIL", 1), ("CANADA", 1), ("EGYPT", 4), ("ETHIOPIA", 0), ("FRANCE", 3), ("GERMANY", 3),
    ("INDIA", 2), ("INDONESIA", 2), ("IRAN", 4), ("IRAQ", 4), ("JAPAN", 2), ("JORDAN", 4), ("KENYA", 0), ("MOROCCO", 0), ("MOZAMBIQUE", 0), ("PERU", 1), ("CHINA", 2),
    ("ROMANIA", 3), ("SAUDI ARABIA", 4), ("VIETNAM", 2), ("RUSSIA", 3), ("UNITED KINGDOM", 3), ("UNITED STATES", 1)];
const WORDS: [&str; 24] = ["almond", "blue", "green", "forest", "ivory", "lemon", "navy", "olive", "plum", "red", "salmon", "tan", "quick", "silent", "packages", "deposits",
    "final", "bold", "accounts", "ideas", "pending", "even", "theodolites", "furious"];

fn pick<'a>(r: &mut Rng, v: &[&'a str]) -> &'a str {
    v[r.range(0, v.len() as i64 - 1) as usize]
}
fn words(r: &mut Rng, n: i64) -> String {
    (0..n).map(|_| pick(r, &WORDS)).collect::<Vec<_>>().join(" ")
}
fn phone(r: &mut Rng, nation: i64) -> Cell {
    Cell::text(format!("{}-{}-{}-{}", nation + 10, r.range(100, 999), r.range(100, 999), r.range(1000, 9999)))
}
fn price(part: i64) -> i64 {
    90_000 + part / 10 % 20_001 + 100 * (part % 1000)
}
/// One of the four suppliers of a part.
fn supplier(part: i64, i: i64, supps: i64) -> i64 {
    (part + i * (supps / 4 + (part - 1) / supps)) % supps + 1
}
fn date(d: i64) -> Cell {
    Cell::text(fmt_date(d))
}

pub fn run(p: &mut Pair) {
    let orders = if p.args.rows > 0 { p.args.rows } else { 750_000 };
    let (custs, parts, supps) = (orders / 10, orders * 2 / 15, orders / 150);
    p.arc(&TABLES.replace("MONEY2", "DECIMAL(12,2)").replace("DAY", "DATE"));
    if let Some(l) = &p.lite {
        l.run(&TABLES.replace("MONEY2", "REAL").replace("DAY", "TEXT"));
    }
    let mut r = Rng(42);
    let mut sum = (Duration::ZERO, Duration::ZERO);
    let mut total = 0;
    let mut put = |p: &mut Pair, table: &str, count: i64, row: &mut dyn FnMut(i64, &mut Vec<Vec<Cell>>)| {
        let mut i = 0;
        let (x, y, n) = p.load(table, &mut |b| {
            while i < count && b.len() < 50_000 {
                i += 1;
                row(i, b);
            }
        });
        sum = (sum.0 + x, sum.1 + y);
        total += n;
    };
    put(p, "region", 5, &mut |i, b| b.push(vec![Int(i - 1), Cell::text(["AFRICA", "AMERICA", "ASIA", "EUROPE", "MIDDLE EAST"][i as usize - 1])]));
    put(p, "nation", 25, &mut |i, b| b.push(vec![Int(i - 1), Cell::text(NATIONS[i as usize - 1].0), Int(NATIONS[i as usize - 1].1)]));
    put(p, "supplier", supps, &mut |i, b| {
        let n = r.range(0, 24);
        let c = if i % 200 == 0 { "bold Customer ideas Complaints".into() } else { words(&mut r, 6) };
        b.push(vec![Int(i), Cell::text(format!("Supplier#{i:09}")), Cell::text(words(&mut r, 3)), Int(n), phone(&mut r, n), Cents(r.range(-99_999, 999_999)), Cell::text(c)])
    });
    put(p, "part", parts, &mut |i, b| {
        let m = r.range(1, 5);
        let ty = format!("{} {} {}", pick(&mut r, &["STANDARD", "SMALL", "MEDIUM", "LARGE", "ECONOMY", "PROMO"]), pick(&mut r, &["ANODIZED", "BURNISHED", "PLATED", "POLISHED", "BRUSHED"]),
            pick(&mut r, &["TIN", "NICKEL", "BRASS", "STEEL", "COPPER"]));
        let bx = format!("{} {}", pick(&mut r, &["SM", "LG", "MED", "JUMBO", "WRAP"]), pick(&mut r, &["CASE", "BOX", "BAG", "JAR", "PKG", "PACK", "CAN", "DRUM"]));
        b.push(vec![Int(i), Cell::text(words(&mut r, 5)), Cell::text(format!("Manufacturer#{m}")), Cell::text(format!("Brand#{m}{}", r.range(1, 5))), Cell::text(ty), Int(r.range(1, 50)), Cell::text(bx), Cents(price(i))])
    });
    put(p, "partsupp", parts, &mut |i, b| b.extend((0..4).map(|k| vec![Int(i), Int(supplier(i, k, supps)), Int(r.range(1, 9999)), Cents(r.range(100, 100_000))])));
    put(p, "customer", custs, &mut |i, b| {
        let n = r.range(0, 24);
        b.push(vec![Int(i), Cell::text(format!("Customer#{i:09}")), Cell::text(words(&mut r, 3)), Int(n), phone(&mut r, n), Cents(r.range(-99_999, 999_999)),
            Cell::text(pick(&mut r, &["AUTOMOBILE", "BUILDING", "FURNITURE", "MACHINERY", "HOUSEHOLD"])), Cell::text(words(&mut r, 8))])
    });
    // Orders and their lines come from the same seeds, one table after the other.
    let (first, last, now) = (days_from_civil(1992, 1, 1), days_from_civil(1998, 8, 2), days_from_civil(1995, 6, 17));
    let order = move |i: i64, orders: Option<&mut Vec<Vec<Cell>>>, lines: Option<&mut Vec<Vec<Cell>>>| {
        let mut r = Rng(i as u64 * 1_000_003);
        r.next();
        // A third of the customers never orders.
        let c = r.range(0, custs / 3 - 1) * 3 + r.range(1, 2);
        let day = r.range(first, last);
        let (mut sum, mut open, mut v) = (0, 0, Vec::new());
        let n = r.range(1, 7);
        for l in 1..=n {
            let part = r.range(1, parts);
            let supp = supplier(part, r.range(0, 3), supps);
            let (q, disc, tax) = (r.range(1, 50), r.range(0, 10), r.range(0, 8));
            let ext = q * price(part);
            sum += ext * (100 - disc) * (100 + tax) / 10_000;
            let ship = day + r.range(1, 121);
            let got = ship + r.range(1, 30);
            open += (ship > now) as i64;
            v.push(vec![Int(i), Int(l), Int(part), Int(supp), Cents(q * 100), Cents(ext), Cents(disc), Cents(tax), Cell::text(if got <= now { pick(&mut r, &["R", "A"]) } else { "N" }),
                Cell::text(if ship > now { "O" } else { "F" }), date(ship), date(day + r.range(30, 90)), date(got),
                Cell::text(pick(&mut r, &["DELIVER IN PERSON", "COLLECT COD", "NONE", "TAKE BACK RETURN"])), Cell::text(pick(&mut r, &["REG AIR", "AIR", "RAIL", "SHIP", "TRUCK", "MAIL", "FOB"]))]);
        }
        if let Some(b) = lines {
            b.append(&mut v);
        }
        if let Some(b) = orders {
            let note = if r.range(1, 80) == 1 { format!("{} special {} requests", words(&mut r, 2), words(&mut r, 1)) } else { words(&mut r, 6) };
            b.push(vec![Int(i), Int(c), Cell::text(if open == 0 { "F" } else if open == n { "O" } else { "P" }), Cents(sum), date(day),
                Cell::text(pick(&mut r, &["1-URGENT", "2-HIGH", "3-MEDIUM", "4-NOT SPECIFIED", "5-LOW"])), Int(0), Cell::text(note)]);
        }
    };
    put(p, "orders", orders, &mut |i, b| order(i, Some(b), None));
    put(p, "lineitem", orders, &mut |i, b| order(i, None, Some(b)));
    println!("V\tTPC-H rows {total}");
    p.loaded("Setup", "Load all eight tables", sum);
    p.once("Setup", "Create seven indexes", INDEXES, INDEXES);
    p.settle();
    p.sizes("tpch");
    p.arc("SELECT COUNT(*) FROM lineitem WHERE l_quantity < 0 OR l_shipmode = ''; SELECT COUNT(*) FROM orders WHERE o_comment = ''");
    for (i, q) in QUERIES.iter().enumerate() {
        let q = q.replace("{F}", &format!("{:.9}", 0.0001 / (orders as f64 / 1_500_000.0)));
        let lite = q.replace("DATE '", "'").replace("YEAR(o_orderdate)", "CAST(SUBSTR(o_orderdate, 1, 4) AS INT)").replace("YEAR(l_shipdate)", "CAST(SUBSTR(l_shipdate, 1, 4) AS INT)");
        p.query("TPC-H", &format!("Q{}", i + 1), &q, &lite);
    }
}

const QUERIES: [&str; 22] = [
    "SELECT l_returnflag, l_linestatus, SUM(l_quantity), SUM(l_extendedprice), SUM(l_extendedprice * (1 - l_discount)), SUM(l_extendedprice * (1 - l_discount) * (1 + l_tax)),
     AVG(l_quantity), AVG(l_extendedprice), AVG(l_discount), COUNT(*) FROM lineitem WHERE l_shipdate <= DATE '1998-09-02' GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus",
    "SELECT s_acctbal, s_name, n_name, p_partkey, p_mfgr, s_address, s_phone, s_comment FROM part, supplier, partsupp, nation, region
     WHERE p_partkey = ps_partkey AND s_suppkey = ps_suppkey AND p_size = 15 AND p_type LIKE '%BRASS' AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey AND r_name = 'EUROPE'
     AND ps_supplycost = (SELECT MIN(ps_supplycost) FROM partsupp, supplier, nation, region WHERE p_partkey = ps_partkey AND s_suppkey = ps_suppkey AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey AND r_name = 'EUROPE')
     ORDER BY s_acctbal DESC, n_name, s_name, p_partkey LIMIT 100",
    "SELECT l_orderkey, SUM(l_extendedprice * (1 - l_discount)) AS revenue, o_orderdate, o_shippriority FROM customer, orders, lineitem
     WHERE c_mktsegment = 'BUILDING' AND c_custkey = o_custkey AND l_orderkey = o_orderkey AND o_orderdate < DATE '1995-03-15' AND l_shipdate > DATE '1995-03-15'
     GROUP BY l_orderkey, o_orderdate, o_shippriority ORDER BY revenue DESC, o_orderdate, l_orderkey LIMIT 10",
    "SELECT o_orderpriority, COUNT(*) FROM orders WHERE o_orderdate >= DATE '1993-07-01' AND o_orderdate < DATE '1993-10-01'
     AND EXISTS (SELECT 1 FROM lineitem WHERE l_orderkey = o_orderkey AND l_commitdate < l_receiptdate) GROUP BY o_orderpriority ORDER BY o_orderpriority",
    "SELECT n_name, SUM(l_extendedprice * (1 - l_discount)) AS revenue FROM customer, orders, lineitem, supplier, nation, region
     WHERE c_custkey = o_custkey AND l_orderkey = o_orderkey AND l_suppkey = s_suppkey AND c_nationkey = s_nationkey AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey AND r_name = 'ASIA'
     AND o_orderdate >= DATE '1994-01-01' AND o_orderdate < DATE '1995-01-01' GROUP BY n_name ORDER BY revenue DESC",
    "SELECT SUM(l_extendedprice * l_discount) FROM lineitem WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1995-01-01' AND l_discount BETWEEN 0.05 AND 0.07 AND l_quantity < 24",
    "SELECT supp_nation, cust_nation, l_year, SUM(volume) FROM (SELECT n1.n_name AS supp_nation, n2.n_name AS cust_nation, YEAR(l_shipdate) AS l_year, l_extendedprice * (1 - l_discount) AS volume
     FROM supplier, lineitem, orders, customer, nation n1, nation n2 WHERE s_suppkey = l_suppkey AND o_orderkey = l_orderkey AND c_custkey = o_custkey AND s_nationkey = n1.n_nationkey AND c_nationkey = n2.n_nationkey
     AND ((n1.n_name = 'FRANCE' AND n2.n_name = 'GERMANY') OR (n1.n_name = 'GERMANY' AND n2.n_name = 'FRANCE')) AND l_shipdate BETWEEN DATE '1995-01-01' AND DATE '1996-12-31') shipping
     GROUP BY supp_nation, cust_nation, l_year ORDER BY supp_nation, cust_nation, l_year",
    "SELECT o_year, SUM(CASE WHEN nation = 'BRAZIL' THEN volume ELSE 0 END) / SUM(volume) FROM (SELECT YEAR(o_orderdate) AS o_year, l_extendedprice * (1 - l_discount) AS volume, n2.n_name AS nation
     FROM part, supplier, lineitem, orders, customer, nation n1, nation n2, region WHERE p_partkey = l_partkey AND s_suppkey = l_suppkey AND l_orderkey = o_orderkey AND o_custkey = c_custkey AND c_nationkey = n1.n_nationkey
     AND n1.n_regionkey = r_regionkey AND r_name = 'AMERICA' AND s_nationkey = n2.n_nationkey AND o_orderdate BETWEEN DATE '1995-01-01' AND DATE '1996-12-31' AND p_type = 'ECONOMY ANODIZED STEEL') all_nations
     GROUP BY o_year ORDER BY o_year",
    "SELECT nation, o_year, SUM(amount) FROM (SELECT n_name AS nation, YEAR(o_orderdate) AS o_year, l_extendedprice * (1 - l_discount) - ps_supplycost * l_quantity AS amount
     FROM part, supplier, lineitem, partsupp, orders, nation WHERE s_suppkey = l_suppkey AND ps_suppkey = l_suppkey AND ps_partkey = l_partkey AND p_partkey = l_partkey AND o_orderkey = l_orderkey AND s_nationkey = n_nationkey
     AND p_name LIKE '%green%') profit GROUP BY nation, o_year ORDER BY nation, o_year DESC",
    "SELECT c_custkey, c_name, SUM(l_extendedprice * (1 - l_discount)) AS revenue, c_acctbal, n_name, c_address, c_phone, c_comment FROM customer, orders, lineitem, nation
     WHERE c_custkey = o_custkey AND l_orderkey = o_orderkey AND o_orderdate >= DATE '1993-10-01' AND o_orderdate < DATE '1994-01-01' AND l_returnflag = 'R' AND c_nationkey = n_nationkey
     GROUP BY c_custkey, c_name, c_acctbal, c_phone, n_name, c_address, c_comment ORDER BY revenue DESC, c_custkey LIMIT 20",
    "SELECT ps_partkey, SUM(ps_supplycost * ps_availqty) AS value FROM partsupp, supplier, nation WHERE ps_suppkey = s_suppkey AND s_nationkey = n_nationkey AND n_name = 'GERMANY'
     GROUP BY ps_partkey HAVING SUM(ps_supplycost * ps_availqty) > (SELECT CAST(SUM(ps_supplycost * ps_availqty) AS FLOAT) * {F} FROM partsupp, supplier, nation WHERE ps_suppkey = s_suppkey AND s_nationkey = n_nationkey AND n_name = 'GERMANY')
     ORDER BY value DESC, ps_partkey",
    "SELECT l_shipmode, SUM(CASE WHEN o_orderpriority = '1-URGENT' OR o_orderpriority = '2-HIGH' THEN 1 ELSE 0 END), SUM(CASE WHEN o_orderpriority <> '1-URGENT' AND o_orderpriority <> '2-HIGH' THEN 1 ELSE 0 END)
     FROM orders, lineitem WHERE o_orderkey = l_orderkey AND l_shipmode IN ('MAIL', 'SHIP') AND l_commitdate < l_receiptdate AND l_shipdate < l_commitdate AND l_receiptdate >= DATE '1994-01-01' AND l_receiptdate < DATE '1995-01-01'
     GROUP BY l_shipmode ORDER BY l_shipmode",
    "SELECT c_count, COUNT(*) AS custdist FROM (SELECT c_custkey, COUNT(o_orderkey) AS c_count FROM customer LEFT JOIN orders ON c_custkey = o_custkey AND o_comment NOT LIKE '%special%requests%' GROUP BY c_custkey) c_orders
     GROUP BY c_count ORDER BY custdist DESC, c_count DESC",
    "SELECT 100.00 * SUM(CASE WHEN p_type LIKE 'PROMO%' THEN l_extendedprice * (1 - l_discount) ELSE 0 END) / SUM(l_extendedprice * (1 - l_discount)) FROM lineitem, part
     WHERE l_partkey = p_partkey AND l_shipdate >= DATE '1995-09-01' AND l_shipdate < DATE '1995-10-01'",
    "WITH revenue AS (SELECT l_suppkey AS supplier_no, SUM(l_extendedprice * (1 - l_discount)) AS total_revenue FROM lineitem WHERE l_shipdate >= DATE '1996-01-01' AND l_shipdate < DATE '1996-04-01' GROUP BY l_suppkey)
     SELECT s_suppkey, s_name, s_address, s_phone, total_revenue FROM supplier, revenue WHERE s_suppkey = supplier_no AND total_revenue = (SELECT MAX(total_revenue) FROM revenue) ORDER BY s_suppkey",
    "SELECT p_brand, p_type, p_size, COUNT(DISTINCT ps_suppkey) AS supplier_cnt FROM partsupp, part WHERE p_partkey = ps_partkey AND p_brand <> 'Brand#45' AND p_type NOT LIKE 'MEDIUM POLISHED%' AND p_size IN (49, 14, 23, 45, 19, 3, 36, 9)
     AND ps_suppkey NOT IN (SELECT s_suppkey FROM supplier WHERE s_comment LIKE '%Customer%Complaints%') GROUP BY p_brand, p_type, p_size ORDER BY supplier_cnt DESC, p_brand, p_type, p_size",
    "SELECT SUM(l_extendedprice) / 7.0 FROM lineitem, part WHERE p_partkey = l_partkey AND p_brand = 'Brand#23' AND p_container = 'MED BOX' AND l_quantity < (SELECT 0.2 * AVG(l_quantity) FROM lineitem WHERE l_partkey = p_partkey)",
    "SELECT c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice, SUM(l_quantity) FROM customer, orders, lineitem WHERE o_orderkey IN (SELECT l_orderkey FROM lineitem GROUP BY l_orderkey HAVING SUM(l_quantity) > 300)
     AND c_custkey = o_custkey AND o_orderkey = l_orderkey GROUP BY c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice ORDER BY o_totalprice DESC, o_orderdate, o_orderkey LIMIT 100",
    "SELECT SUM(l_extendedprice * (1 - l_discount)) FROM lineitem, part WHERE p_partkey = l_partkey AND l_shipmode IN ('AIR', 'REG AIR') AND l_shipinstruct = 'DELIVER IN PERSON'
     AND ((p_brand = 'Brand#12' AND p_container IN ('SM CASE', 'SM BOX', 'SM PACK', 'SM PKG') AND l_quantity BETWEEN 1 AND 11 AND p_size BETWEEN 1 AND 5)
     OR (p_brand = 'Brand#23' AND p_container IN ('MED BAG', 'MED BOX', 'MED PKG', 'MED PACK') AND l_quantity BETWEEN 10 AND 20 AND p_size BETWEEN 1 AND 10)
     OR (p_brand = 'Brand#34' AND p_container IN ('LG CASE', 'LG BOX', 'LG PACK', 'LG PKG') AND l_quantity BETWEEN 20 AND 30 AND p_size BETWEEN 1 AND 15))",
    "SELECT s_name, s_address FROM supplier, nation WHERE s_suppkey IN (SELECT ps_suppkey FROM partsupp WHERE ps_partkey IN (SELECT p_partkey FROM part WHERE p_name LIKE 'forest%')
     AND ps_availqty > (SELECT 0.5 * SUM(l_quantity) FROM lineitem WHERE l_partkey = ps_partkey AND l_suppkey = ps_suppkey AND l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1995-01-01'))
     AND s_nationkey = n_nationkey AND n_name = 'CANADA' ORDER BY s_name",
    "SELECT s_name, COUNT(*) AS numwait FROM supplier, lineitem l1, orders, nation WHERE s_suppkey = l1.l_suppkey AND o_orderkey = l1.l_orderkey AND o_orderstatus = 'F' AND l1.l_receiptdate > l1.l_commitdate
     AND EXISTS (SELECT 1 FROM lineitem l2 WHERE l2.l_orderkey = l1.l_orderkey AND l2.l_suppkey <> l1.l_suppkey)
     AND NOT EXISTS (SELECT 1 FROM lineitem l3 WHERE l3.l_orderkey = l1.l_orderkey AND l3.l_suppkey <> l1.l_suppkey AND l3.l_receiptdate > l3.l_commitdate)
     AND s_nationkey = n_nationkey AND n_name = 'SAUDI ARABIA' GROUP BY s_name ORDER BY numwait DESC, s_name LIMIT 100",
    "SELECT cntrycode, COUNT(*), SUM(c_acctbal) FROM (SELECT SUBSTRING(c_phone, 1, 2) AS cntrycode, c_acctbal FROM customer WHERE SUBSTRING(c_phone, 1, 2) IN ('13', '31', '23', '29', '30', '18', '17')
     AND c_acctbal > (SELECT AVG(c_acctbal) FROM customer WHERE c_acctbal > 0.00 AND SUBSTRING(c_phone, 1, 2) IN ('13', '31', '23', '29', '30', '18', '17'))
     AND NOT EXISTS (SELECT 1 FROM orders WHERE o_custkey = c_custkey)) custsale GROUP BY cntrycode ORDER BY cntrycode",
];
