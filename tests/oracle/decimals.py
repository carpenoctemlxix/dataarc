"""Checks DECIMAL arithmetic against exact fractions.

    python tests/oracle/decimals.py [--seconds 20] [--seed N] [--exe PATH]
"""
import argparse, os, random, shutil, sys, tempfile, time
from fractions import Fraction as F

from fuzz import Arc, ROOT


def fmt(v, s):
    n = v.numerator * 10**s // v.denominator
    t = str(abs(n)).rjust(s + 1, "0")
    return ("-" if n < 0 else "") + (t[:-s] + "." + t[-s:] if s else t)


def rnd(v, s):
    """Rounds half away from zero."""
    x = abs(v) * 10**s
    n = (2 * x.numerator + x.denominator) // (2 * x.denominator)
    return F(-n if v < 0 else n, 10**s)


def scale(t):
    return len(t.partition(".")[2])


ap = argparse.ArgumentParser()
ap.add_argument("--seconds", type=float, default=20)
ap.add_argument("--seed", type=int, default=1)
ap.add_argument("--exe", default=os.path.join(ROOT, "target", "release", "dataarc-cli.exe"))
a = ap.parse_args()
data = tempfile.mkdtemp(prefix="dataarc-dec-")
arc = Arc(a.exe, data)
r = random.Random(a.seed)
end, checks, refused, bad = time.time() + a.seconds, 0, 0, []


def expect(ok, *what):
    global checks
    checks += 1
    if not ok:
        bad.append(what)


LIMIT = 10**18
rounds = 0
try:
    assert not arc.run("CREATE DATABASE d; USE d")[1]
    while time.time() < end and len(bad) < 5:
        rounds += 1
        p, q = r.randint(1, 18), r.randint(1, 18)
        s, t = r.randint(0, p), r.randint(0, q)
        val = lambda p, s: F(r.randint(-10**r.randint(0, p) + 1, 10**r.randint(0, p) - 1), 10**s)
        rows = [(val(p, s), val(q, t), r.randint(-50, 50)) for _ in range(r.choice([1, 40, 6000 if rounds % 20 == 0 else 5]))]
        if r.random() < 0.3:
            rows += [(x, x, 1) for x in (F(r.randint(-9, 9)),) if abs(x) < min(10 ** (p - s), 10 ** (q - t))]
        err = arc.run(f"DROP TABLE IF EXISTS x; CREATE TABLE x (i INT PRIMARY KEY, a DECIMAL({p},{s}), b DECIMAL({q},{t}), n INT); CREATE INDEX ia ON x (a); "
                      f"INSERT INTO x VALUES " + ", ".join(f"({i}, {fmt(x, s)}, '{fmt(y, t)}', {n})" for i, (x, y, n) in enumerate(rows)))[1]
        assert not err, err
        got, err, _ = arc.run("SELECT a, b FROM x ORDER BY i")
        expect(got == [[fmt(x, s), fmt(y, t)] for x, y, _ in rows], "store", got[:3])

        # Arithmetic: the shown result is the exact one, rounded to the digits shown.
        c, cs = val(9, 3), 3
        for name, f, full in [
            ("a + b", lambda x, y, n: x + y, max(s, t)), ("a - b", lambda x, y, n: x - y, max(s, t)),
            ("a * b", lambda x, y, n: x * y, s + t), ("a * n", lambda x, y, n: x * n, s), ("n - a", lambda x, y, n: n - x, s),
            ("a / b", lambda x, y, n: x / y if y else None, None), ("a / n", lambda x, y, n: x / n if n else None, None),
            (f"a + {fmt(c, cs)}", lambda x, y, n: x + c, max(s, cs)), (f"{fmt(c, cs)} * b", lambda x, y, n: c * y, cs + t),
            ("a % b", lambda x, y, n: (abs(x) % abs(y)) * (-1 if x < 0 else 1) if y else None, max(s, t)), ("-a", lambda x, y, n: -x, s),
            ("ABS(b)", lambda x, y, n: abs(y), t), ("ROUND(a, 1)", lambda x, y, n: rnd(x, 1), min(s, 1)),
            ("FLOOR(a)", lambda x, y, n: F(x.numerator // x.denominator), 0), ("CEILING(b)", lambda x, y, n: F(-(-y.numerator // y.denominator)), 0),
            ("CAST(a AS BIGINT)", lambda x, y, n: rnd(x, 0), 0), ("CAST(CAST(a AS VARCHAR(40)) AS DECIMAL(18,6))", lambda x, y, n: rnd(x, 6), 6),
        ]:
            want = [f(*row) for row in rows]
            got, err, _ = arc.run(f"SELECT {name} FROM x ORDER BY i")
            if err:
                # Division by zero, or a result beyond 18 digits. Keeping digits after the
                # point is what may take the room.
                k = 6 if any(o in name for o in "*/") else 8
                most = max((abs(w) for w in want if w is not None), default=0)
                room = min(full, k) if full is not None else max(6, min(s, k))
                expect(None in want or most * 10**room >= LIMIT // 10 or "CAST" in name and most >= 10**12, name, p, s, q, t, err)
                refused += 1
                continue
            for w, (g,) in zip(want, got):
                d = scale(g)
                expect(w is not None and F(g) == rnd(w, d) and (full is None or d == full or d >= min(full, 6)), name, (p, s, q, t), g, float(w or 0))

        # Comparisons are exact whatever the scales.
        for l, lf in [("a", lambda x, y, n: x), ("n", lambda x, y, n: F(n))]:
            k = r.choice([c, r.choice(rows)[0], rnd(r.choice(rows)[0], 1), F(r.randint(-60, 60), 2)])
            for rt, rf in [("b", lambda x, y, n: y), (fmt(k, 18 - max(0, len(str(abs(int(k)))))) if abs(k) < 10**17 else "0", lambda x, y, n: k if abs(k) < 10**17 else 0)]:
                k_exact = rt == "b" or F(rt) == k
                for op, o in [("=", lambda u, v: u == v), ("<>", lambda u, v: u != v), ("<", lambda u, v: u < v), (">=", lambda u, v: u >= v), (">", lambda u, v: u > v), ("<=", lambda u, v: u <= v)]:
                    val_ = (lambda x, y, n: F(rt)) if rt != "b" else rf
                    want = sum(o(lf(*row), val_(*row)) for row in rows)
                    got, err, _ = arc.run(f"SELECT COUNT(*) FROM x WHERE {l} {op} {rt}")
                    expect(not err and got == [[str(want)]], f"{l} {op} {rt}", (p, s, q, t), got, err, want)
        want = sum(x == y for x, _, _ in rows for _, y, _ in rows) if len(rows) < 100 else None
        got, err, _ = arc.run("SELECT COUNT(*) FROM x u JOIN x v ON u.a = v.b")
        expect(not err and (want is None or got == [[str(want)]]), "join", (p, s, q, t), got, err, want)

        # Aggregates, plain and over a window.
        for name, w in [("SUM(a)", sum(x for x, _, _ in rows)), ("AVG(b)", sum(y for _, y, _ in rows) / len(rows)), ("MAX(a)", max(x for x, _, _ in rows))]:
            for sql in (f"SELECT {name} FROM x", f"SELECT {name} OVER () FROM x LIMIT 1"):
                got, err, _ = arc.run(sql)
                if err:
                    expect(abs(w) * 10 ** max(s if name[0] != "A" else t, 6 if name[0] == "A" else 0) >= LIMIT, sql, (p, s, q, t), err)
                else:
                    expect(F(got[0][0]) == rnd(w, scale(got[0][0])), sql, (p, s, q, t), got, float(w))
finally:
    try:
        arc.close()
    except Exception:
        arc.p.kill()
    shutil.rmtree(data, ignore_errors=True)
for b in bad:
    print(b)
print({"rounds": rounds, "checks": checks, "refused": refused}, "FAILURES" if bad else "all exact")
sys.exit(bool(bad))
