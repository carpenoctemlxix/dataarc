"""Times the same SQL on DataArc and on SQLite, and checks that the answers agree.

Both use files on the same disk, a 512 MB cache and full durability. Each query runs
several times and the best time counts, so this measures work in memory, not the disk.

    python tests/oracle/bench.py [--rows 2000000] [--exe PATH] [--dir PATH]
"""
import argparse, os, shutil, sqlite3, sys, tempfile, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from fuzz import Arc, ROOT, key, norm_arc, norm_lite

ap = argparse.ArgumentParser()
ap.add_argument("--rows", type=int, default=2_000_000)
ap.add_argument("--exe", default=os.path.join(ROOT, "target", "release", "dataarc-cli.exe"))
ap.add_argument("--dir")
a = ap.parse_args()
N, C = a.rows, a.rows // 20
data = tempfile.mkdtemp(prefix="dataarc-bench-", dir=a.dir)
arc = Arc(a.exe, os.path.join(data, "arc"))
lite = sqlite3.connect(os.path.join(data, "lite.db"), isolation_level=None)
for p in ("journal_mode=WAL", "synchronous=FULL", "cache_size=-524288", "temp_store=MEMORY", "threads=6", "case_sensitive_like=ON"):
    lite.execute("PRAGMA " + p)

print(f"{N:,} sales, {C:,} customers\n\n{'':44}{'DataArc':>10}{'SQLite':>11}{'':>10}")


def show(what, x, y):
    r = y / x
    print(f"{what:44}{x * 1e3:7.1f} ms{y * 1e3:8.1f} ms{r:8.1f} x")


def times(f, n):
    best = 1e9
    for _ in range(n):
        t = time.perf_counter()
        out = f()
        best = min(best, time.perf_counter() - t)
        if best > 2:
            break  # Slow enough that repeating it would not change the picture.
    return best, out


def run_arc(sql):
    rows, err, _ = arc.run(sql)
    if err:
        raise SystemExit(f"{sql}\n{err}")
    return rows


def both(what, sql, lite_sql=None, n=1, check=False):
    x, r1 = times(lambda: run_arc(sql), n)
    y, r2 = times(lambda: lite.execute(lite_sql or sql).fetchall(), n)
    show(what, x, y)
    if check:
        r1 = sorted([tuple(norm_arc(v, None) for v in r) for r in r1], key=key)
        r2 = sorted([tuple(norm_lite(v) for v in r) for r in r2], key=key)
        r2 = [tuple(norm_lite(v) if not isinstance(v, str) else norm_arc(v, None) for v in r) for r in r2]
        close = lambda p, q: p == q or (isinstance(p, float) and isinstance(q, float) and abs(p - q) <= 1e-6 * max(abs(p), abs(q)))
        if len(r1) != len(r2) or not all(close(p, q) for a, b in zip(r1, r2) for p, q in zip(a, b)):
            raise SystemExit(f"answers differ: {r1[:3]} {r2[:3]}")


lite.execute("PRAGMA foreign_keys=ON")
lite.execute("CREATE TABLE s2 (id INTEGER PRIMARY KEY, cust INT REFERENCES cust (id))")
run_arc("CREATE DATABASE bench; USE bench")
for t in ("CREATE TABLE cust (id INT PRIMARY KEY, name VARCHAR(40), region VARCHAR(10))",
          "CREATE TABLE sale (id INT PRIMARY KEY, cust INT, day INT, qty INT, price FLOAT, tag VARCHAR(20))"):
    run_arc(t)
    lite.execute(t.replace("id INT PRIMARY KEY", "id INTEGER PRIMARY KEY"))
seq = lambda n: f"WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < {n})"
cust = "SELECT n, 'customer ' || n, CASE n % 4 WHEN 0 THEN 'north' WHEN 1 THEN 'south' WHEN 2 THEN 'east' ELSE 'west' END FROM"
sale = f"SELECT n, n * 7919 % {C} + 1, n / 1000, n % 10 + 1, n * 31 % 9973 / 4.0, 'tag' || (n * 17 % 5000) FROM"
both("load customers", f"INSERT INTO cust {cust} generate_series(1, {C}) AS g(n)", f"INSERT INTO cust {seq(C).replace('WITH', 'WITH', 1)} {cust} g")
both("load sales", f"INSERT INTO sale {sale} generate_series(1, {N}) AS g(n)", f"INSERT INTO sale {seq(N)} {sale} g")
both("create index", "CREATE INDEX i_cust ON sale (cust)")
lite.execute("ANALYZE")
run_arc("SELECT COUNT(*) FROM sale")
Q = [
    ("count with filter", "SELECT COUNT(*) FROM sale WHERE qty > 5 AND price < 1000"),
    ("sum over all rows", "SELECT SUM(qty * price) FROM sale"),
    ("group by, 10 groups", "SELECT qty, COUNT(*), SUM(price), MIN(price), MAX(price) FROM sale GROUP BY qty"),
    ("group by, many groups", "SELECT COUNT(*), MAX(s) FROM (SELECT cust, SUM(price) AS s FROM sale GROUP BY cust) q"),
    ("group by text", "SELECT COUNT(*), MAX(n) FROM (SELECT tag, COUNT(*) AS n FROM sale GROUP BY tag) q"),
    ("join and group", "SELECT region, COUNT(*), SUM(price * qty) FROM sale JOIN cust ON cust.id = sale.cust GROUP BY region"),
    ("sort, top 100", "SELECT id, price FROM sale ORDER BY price DESC, id LIMIT 100"),
    ("LIKE '%99%'", "SELECT COUNT(*) FROM sale WHERE tag LIKE '%99%'"),
    ("count distinct", "SELECT COUNT(DISTINCT tag) FROM sale"),
    ("customers without sales, NOT EXISTS", "SELECT COUNT(*) FROM cust WHERE NOT EXISTS (SELECT 1 FROM sale WHERE sale.cust = cust.id AND qty > 9)"),
    ("correlated average", "SELECT COUNT(*) FROM sale s WHERE price > 1.9 * (SELECT AVG(price) FROM sale x WHERE x.cust = s.cust)"),
    ("running total per customer", "SELECT SUM(r), MAX(n) FROM (SELECT SUM(price) OVER (PARTITION BY cust ORDER BY id) AS r, ROW_NUMBER() OVER (PARTITION BY cust ORDER BY id) AS n FROM sale) q"),
    ("one customer's sales by index", f"SELECT COUNT(*), SUM(price) FROM sale WHERE cust = {C // 2}"),
    ("range of 1000 by primary key", f"SELECT SUM(price) FROM sale WHERE id BETWEEN {N // 2} AND {N // 2 + 999}"),
]
for what, q in Q:
    both(what, q, n=3, check=True)
both("load a tenth of the sales with a foreign key", "CREATE TABLE s2 (id INT PRIMARY KEY, cust INT REFERENCES cust (id)); INSERT INTO s2 SELECT id, cust FROM sale WHERE qty = 1",
     "INSERT INTO s2 SELECT id, cust FROM sale WHERE qty = 1")
both("update a tenth of the rows", "UPDATE sale SET price = price + 1 WHERE qty = 3")
both("delete a tenth of the rows", "DELETE FROM sale WHERE qty = 4")
both("check the result", "SELECT COUNT(*), SUM(price) FROM sale", n=3, check=True)

arc.close()
lite.close()
shutil.rmtree(data, ignore_errors=True)
