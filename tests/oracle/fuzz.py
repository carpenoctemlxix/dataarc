"""Differential test: runs random SQL on DataArc and on SQLite and compares results.

SQLite is used here only as an independent judge. DataArc itself contains no code from it.

    python tests/oracle/fuzz.py --seconds 60 --workers 5 [--seed N] [--exe PATH]
"""
import argparse, math, multiprocessing as mp, os, random, shutil, sqlite3, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class Arc:
    def __init__(self, exe, data):
        self.p = subprocess.Popen([exe, "--data", data, "--pipe"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  encoding="utf8")

    def run(self, sql):
        """Returns (rows, error, affected)."""
        self.p.stdin.write(sql + "\n\\g\n")
        self.p.stdin.flush()
        # A statement that hangs is a failure like any other.
        dog = threading.Timer(20, self.p.kill)
        dog.start()
        try:
            return self.read()
        finally:
            dog.cancel()

    def read(self):
        rows, n = [], None
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("DataArc died or hung")
            line = line[:-1]
            if line == "#OK":
                return rows, None, n
            if line.startswith("#ERR "):
                return rows, line[5:], n
            if line.startswith("#"):
                n = int(line.split()[1])
            else:
                rows.append(line.split("\t"))

    def close(self):
        self.p.stdin.close()
        self.p.wait(30)


def norm_arc(v, ty):
    if v == "\\N":
        return None
    if ty == "s":
        return v
    if v in ("true", "false"):
        return 1.0 if v == "true" else 0.0
    try:
        return num(float(v))
    except ValueError:
        return v


def num(f):
    return 0.0 if f == 0 else float("%.9g" % f)


def norm_lite(v):
    if isinstance(v, (int, float)):
        return num(float(v))
    return v


def key(row):
    return tuple((0, 0) if v is None else (1, v) if isinstance(v, float) else (2, v) for v in row)


WORDS = ["", "a", "b", "ab", "abc", "apple", "Apple", "banana", "zebra", "x_y", "50%", "longer text value here", "q", "zz"]


class Gen:
    def __init__(self, r):
        self.r = r
        self.tables = {}  # name -> [(col, type)]
        self.views = {}
        self.keys = {}  # table -> {column: table referred to}
        self.size = {}
        self.n = 0

    def pick(self, *a):
        return self.r.choice(a)

    def lit(self, t):
        r = self.r
        if r.random() < 0.04:
            return "NULL"
        if t == "i":
            return str(r.choice([0, 1, 2, 3, 5, 7, 10, 50, 100, 1000, -1, -3, r.randint(-20, 200)]))
        if t == "f":
            # With an exponent it is a FLOAT; without, DataArc would calculate in DECIMAL.
            return "%.2fe0" % (r.randint(-40, 400) / 4)
        if t == "s":
            return "'%s'" % r.choice(WORDS)
        return r.choice(["(1=1)", "(1=0)"])

    # ---- expressions; scope is a list of (alias, col, type)

    def col(self, scope, t):
        c = [s for s in scope if s[2] == t]
        if not c:
            return self.lit(t)
        a, n, _ = self.r.choice(c)
        return f"{a}.{n}" if a else n

    def ex(self, scope, t, d):
        r = self.r
        x = r.random()
        if d <= 0 or x < 0.35:
            return self.col(scope, t) if r.random() < 0.75 else self.lit(t)
        e = lambda t, k=1: self.ex(scope, t, d - k)
        if x < 0.42:
            return f"CASE WHEN {self.pred(scope, d - 1)} THEN {e(t)} ELSE {e(t)} END"
        if x < 0.48:
            return f"COALESCE({e(t)}, {e(t)})"
        if x < 0.52:
            return f"NULLIF({e(t)}, {e(t)})"
        if t == "i":
            return self.pick(
                lambda: f"({e('i')} {self.pick('+', '-')} {e('i')})", lambda: f"({e('i')} * {r.randint(-3, 3)})",
                lambda: f"({e('i')} / {self.pick(2, 3, 7, -2)})", lambda: f"({e('i')} % {self.pick(2, 3, 7)})",
                lambda: f"ABS({e('i')})", lambda: f"LENGTH({e('s')})", lambda: f"(- {e('i')})",
                lambda: f"CAST({self.col(scope, 'i')} AS BIGINT)")()
        if t == "f":
            return self.pick(
                lambda: f"({e('f')} {self.pick('+', '-', '*')} {e('i')})", lambda: f"({e('f')} + {e('f')})",
                lambda: f"({e('f')} / 4e0)", lambda: f"ABS({e('f')})", lambda: f"CAST({e('i')} AS FLOAT)")()
        if t == "s":
            return self.pick(
                lambda: f"UPPER({e('s')})", lambda: f"LOWER({e('s')})", lambda: f"({e('s')} || {e('s')})",
                lambda: f"SUBSTR({e('s')}, {r.randint(1, 4)}, {r.randint(0, 5)})", lambda: f"TRIM({e('s')})",
                lambda: f"REPLACE({e('s')}, 'a', 'xy')")()
        return self.pred(scope, d - 1)

    def pred(self, scope, d):
        return f"({self.pred1(scope, d)})"

    def pred1(self, scope, d):
        r = self.r
        x = r.random()
        if d > 0 and x < 0.30:
            return f"({self.pred(scope, d - 1)} {self.pick('AND', 'AND', 'OR')} {self.pred(scope, d - 1)})"
        if d > 0 and x < 0.36:
            return f"(NOT {self.pred(scope, d - 1)})"
        t = self.pick("i", "i", "i", "f", "s")
        if x < 0.42:
            return f"{self.ex(scope, t, d - 1)} IS {self.pick('', 'NOT ')}NULL"
        if x < 0.50:
            return f"{self.ex(scope, t, d - 1)} {self.pick('', 'NOT ')}IN ({', '.join(self.lit(t) for _ in range(r.randint(1, 5)))})"
        if x < 0.57:
            a, b = sorted([r.randint(-20, 200), r.randint(-20, 200)])
            return f"{self.ex(scope, 'i', d - 1)} {self.pick('', 'NOT ')}BETWEEN {a} AND {b}"
        if x < 0.64:
            return f"{self.ex(scope, 's', d - 1)} {self.pick('', 'NOT ')}LIKE '{self.pick('a%', '%a%', '%e', 'a_%', '%', '_', 'ab', '%an%a', 'x%y')}'"
        if d > 0 and x < 0.76 and self.tables:
            return self.sub_pred(scope, d)
        op = self.pick("=", "=", "<", ">", "<=", ">=", "<>")
        if x < 0.90:
            return f"{self.col(scope, t)} {op} {self.lit(t)}"
        return f"{self.ex(scope, t, d - 1)} {op} {self.ex(scope, t, d - 1)}"

    def sub_pred(self, scope, d):
        r = self.r
        t = r.choice(list(self.tables))
        a = self.alias()
        inner = [(a, c, y) for c, y in self.tables[t]]
        ty = self.pick("i", "i", "s")
        where = self.pred(inner, min(d - 1, 1))
        if r.random() < 0.6:
            where = f"{self.col(inner, ty)} = {self.col(scope, ty)} AND {where}"
        if r.random() < 0.15:
            where += f" AND {self.col(inner, 'i')} < {self.col(scope, 'i')}"
        k = r.random()
        if k < 0.35:
            return f"{self.pick('', 'NOT ')}EXISTS (SELECT 1 FROM {t} {a} WHERE {where})"
        if k < 0.7:
            return f"{self.col(scope, ty)} {self.pick('', 'NOT ')}IN (SELECT {self.col(inner, ty)} FROM {t} {a} WHERE {where})"
        f = self.pick("MAX", "MIN", "COUNT", "SUM", "AVG")
        return f"{self.col(scope, 'i')} {self.pick('=', '<', '>=')} (SELECT {f}({self.col(inner, 'i')}) FROM {t} {a} WHERE {where})"

    def alias(self):
        self.n += 1
        return f"x{self.n}"

    # ---- queries

    def source(self, d):
        """Returns (sql, scope)."""
        r = self.r
        a = self.alias()
        if d > 0 and r.random() < 0.15:
            q, types, _ = self.query(d - 1, ordered=False)
            return f"({q}) {a}", [(a, f"c{i}", t) for i, t in enumerate(types)]
        every = {**self.tables, **self.views}
        t = r.choice(list(every))
        return f"{t} {a}", [(a, c, y) for c, y in every[t]]

    def window(self, scope, unique):
        """A window function and its type. `unique` names a column without duplicates. Without
        one, only functions that treat equal rows alike have a defined result."""
        r = self.r
        part = ", ".join(self.col(scope, self.pick("i", "s", "b")) for _ in range(r.choice([0, 1, 1, 2])))
        order = [self.col(scope, self.pick("i", "i", "f", "s")) + self.pick("", " DESC") for _ in range(r.choice([0, 1, 1, 2]))]
        frame = ""
        if unique:
            order.append(unique + self.pick("", " DESC"))
            edges = ["UNBOUNDED PRECEDING", f"{r.randint(2, 40)} PRECEDING", "1 PRECEDING", "CURRENT ROW", "1 FOLLOWING",
                     f"{r.randint(2, 40)} FOLLOWING", "UNBOUNDED FOLLOWING"]
            i = r.randint(0, 5)
            frame = r.choice(["", f" ROWS BETWEEN {edges[i]} AND {edges[r.randint(max(i, 1), 6)]}"])
        elif order and r.random() < 0.3:
            frame = " RANGE BETWEEN " + r.choice(["UNBOUNDED PRECEDING AND CURRENT ROW", "CURRENT ROW AND UNBOUNDED FOLLOWING",
                                                  "CURRENT ROW AND CURRENT ROW", "UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING"])
        w = (f"PARTITION BY {part}" if part else "") + (" ORDER BY " + ", ".join(order) if order else "")
        t = self.pick("i", "i", "f", "s")
        any_ = self.col(scope, t)
        n = self.pick("i", "f")
        f = r.choice([("RANK()", "i", 0), ("DENSE_RANK()", "i", 0), ("PERCENT_RANK()", "f", 0), ("CUME_DIST()", "f", 0),
                      ("COUNT(*)", "i", 1), (f"COUNT({any_})", "i", 1), (f"MIN({any_})", t, 1), (f"MAX({any_})", t, 1),
                      (f"SUM({self.col(scope, n)})", n, 1), (f"AVG({self.col(scope, n)})", "f", 1)]
                     + ([("ROW_NUMBER()", "i", 0), (f"NTILE({r.randint(1, 9)})", "i", 0),
                         (f"{self.pick('LAG', 'LEAD')}({any_})", t, 0), (f"{self.pick('LAG', 'LEAD')}({any_}, {r.randint(0, 5)}, {self.lit(t)})", t, 0),
                         (f"FIRST_VALUE({any_})", t, 1), (f"LAST_VALUE({any_})", t, 1), (f"NTH_VALUE({any_}, {r.randint(1, 5)})", t, 1)] if unique else []))
        return f"{f[0]} OVER ({w}{frame if f[2] else ''})", f[1]

    def select(self, d):
        """Returns (sql, types)."""
        r = self.r
        sql, scope = self.source(d)
        single = len(scope)
        for _ in range(r.choice([0, 0, 0, 1, 1, 1, 2, 2, 3])):
            s, sc = self.source(d if len(scope) < 10 else 0)
            kind = self.pick("JOIN", "JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN")
            t = self.pick("i", "i", "i", "s")
            # One side of the key is usually the primary key, which keeps results small.
            right = f"{sc[0][0]}.{sc[0][1]}" if t == "i" and sc[0][2] == "i" and r.random() < 0.8 else self.col(sc, t)
            on = f"{self.col(scope, t)} = {right}"
            if r.random() < 0.25:
                on += f" AND {self.pred(sc if r.random() < 0.5 else scope + sc, 0)}"
            sql += f" {kind} {s} ON {on}"
            scope = scope + sc
        where = f" WHERE {self.pred(scope, 2)}" if r.random() < 0.65 else ""
        types = [self.pick("i", "i", "f", "s", "b") for _ in range(r.randint(1, 5))]
        if r.random() < 0.35:
            keys = [self.pick("i", "s", "i", "b") for _ in range(r.randint(0, 2))]
            ke = [self.col(scope, k) if k != "b" and r.random() < 0.8 else self.ex(scope, k, 1) for k in keys]
            ke = [k if "x" in k else f"({k} || '')" if t == "s" else k if t == "b" else f"({k} + 0)" for k, t in zip(ke, keys)]
            sel, ty = [], []
            for k, t in zip(ke, keys):
                sel.append(k)
                ty.append(t)
            for _ in range(r.randint(1, 3)):
                f = self.pick("COUNT(*)", "COUNT", "SUM", "MIN", "MAX", "AVG", "COUNT(DISTINCT", "SUM(DISTINCT")
                t = self.pick("i", "i", "f")
                if f in ("MIN", "MAX"):
                    t = self.pick("i", "f", "s")
                a = self.ex(scope, t, 1)
                rt = "i" if f.startswith("COUNT") else "f" if f == "AVG" else t
                sel.append(f if f == "COUNT(*)" else f"{f} {a})" if "(" in f else f"{f}({a})")
                ty.append(rt)
            if ke and r.random() < 0.2:
                sel.append(r.choice([f"SUM(COUNT(*)) OVER (ORDER BY {ke[0]})", f"RANK() OVER (ORDER BY COUNT(*), {ke[0]})",
                                     f"MAX(COUNT(*)) OVER (PARTITION BY {ke[-1]})"]))
                ty.append("i")
            having = ""
            if r.random() < 0.25:
                having = f" HAVING COUNT(*) {self.pick('>', '<', '=')} {r.randint(0, 5)}"
            group = f" GROUP BY {', '.join(ke)}" if ke else ""
            if not ke:
                having = ""
            q = "SELECT " + ", ".join(f"{s} AS c{i}" for i, s in enumerate(sel)) + f" FROM {sql}{where}{group}{having}"
            return q, ty
        sel = [self.ex(scope, t, 2) for t in types]
        if r.random() < 0.2:
            unique = f"{scope[0][0]}.id" if len(scope) == single and scope[0][1] == "id" else None
            for _ in range(r.randint(1, 2)):
                w, t = self.window(scope, unique)
                sel.append(w)
                types.append(t)
        dis = "DISTINCT " if r.random() < 0.12 else ""
        return f"SELECT {dis}" + ", ".join(f"{s} AS c{i}" for i, s in enumerate(sel)) + f" FROM {sql}{where}", types

    def query(self, d, ordered=True):
        """Returns (sql, types, whether row order matters)."""
        r = self.r
        q, types = self.select(d)
        if r.random() < 0.10:
            while True:
                q2, t2 = self.select(0)
                if t2 == types:
                    break
                if len(t2) != len(types):
                    s = self.source(0)
                    sel = ", ".join(f"{self.ex(s[1], t, 1)} AS c{i}" for i, t in enumerate(types))
                    q2 = f"SELECT {sel} FROM {s[0]}"
                    break
            q = f"{q} {self.pick('UNION', 'UNION ALL', 'INTERSECT', 'EXCEPT')} {q2}"
        if ordered and r.random() < 0.5:
            cols = [f"c{i}" for i in range(len(types))]
            r.shuffle(cols)
            q += " ORDER BY " + ", ".join(c + self.pick("", " DESC") for c in cols)
            if r.random() < 0.6:
                q += f" LIMIT {r.choice([0, 1, 5, 20, 1000])}" + (f" OFFSET {r.randint(0, 10)}" if r.random() < 0.3 else "")
            return q, types, True
        return q, types, False

    # ---- tables and changes

    def create(self, name):
        r = self.r
        cols = [("id", "i")] + [(f"k{i}", self.pick("i", "i", "f", "s")) for i in range(r.randint(2, 6))]
        self.tables[name] = cols
        names = {"i": ["INT", "BIGINT"], "f": ["FLOAT"], "s": ["TEXT", "VARCHAR(40)"]}
        n = r.choice([0, 3, 30, 300, 300, 3000, 12000])
        self.size[name], self.keys[name] = n, {}
        extra = ""
        if r.random() < 0.35:
            to = r.choice(list(self.tables))
            cols.append(("ref", "i"))
            self.keys[name]["ref"] = to
            acts = ["NO ACTION", "CASCADE", "CASCADE", "SET NULL", "SET DEFAULT"]
            extra += f", FOREIGN KEY (ref) REFERENCES {to} (id) ON DELETE {r.choice(acts)} ON UPDATE {r.choice(acts)}"
        if r.random() < 0.4:
            # Only rows that later changes add can break it.
            extra += f", CHECK (NOT (id > 15000 AND id % 3 = 1 AND {self.check(cols)}))"
        out = [f"CREATE TABLE {name} (id INT PRIMARY KEY, " + ", ".join(f"{c} {r.choice(names[t])}" for c, t in cols[1:]) + extra + ")"]
        for lo in range(0, n, 500):
            out.append(f"INSERT INTO {name} VALUES " + ", ".join(self.row(name, i) for i in range(lo, min(n, lo + 500))))
        for i in range(r.randint(0, 3)):
            c = r.sample([c for c, _ in cols], r.randint(1, min(3, len(cols))))
            out.insert(r.randint(1, len(out)), f"CREATE INDEX ix_{name}_{i} ON {name} ({', '.join(c)})")
        return out

    def check(self, cols):
        keep, self.tables = self.tables, {}
        p = self.pred([("", c, t) for c, t in cols], 1)
        self.tables = keep
        return p

    def view(self, name):
        q, types, _ = self.query(1, ordered=False)
        self.views[name] = [(f"c{i}", t) for i, t in enumerate(types)]
        return f"CREATE VIEW {name} AS {q}"

    def alter(self):
        """A change of definition, and what to do here if it succeeds."""
        r = self.r
        t = r.choice(list(self.tables))
        cols = self.tables[t]
        self.n += 1
        x = r.random()
        if x < 0.4:
            ty = self.pick("i", "f", "s")
            d = self.lit(ty)
            d = f" DEFAULT ({d})" if d != "NULL" else ""
            c = f"n{self.n}"
            return f"ALTER TABLE {t} ADD COLUMN {c} { {'i': 'INT', 'f': 'FLOAT', 's': 'TEXT'}[ty] }{d}", lambda: cols.append((c, ty))
        # SQLite carries new names into views, DataArc leaves views alone.
        if self.views:
            return None
        c = r.choice(cols[1:])
        if x < 0.65:
            return f"ALTER TABLE {t} DROP COLUMN {c[0]}", lambda: cols.remove(c)
        if x < 0.85:
            def rename():
                cols[cols.index(c)] = (f"m{self.n}", c[1])
                if c[0] in self.keys[t]:
                    self.keys[t][f"m{self.n}"] = self.keys[t].pop(c[0])
            return f"ALTER TABLE {t} RENAME COLUMN {c[0]} TO m{self.n}", rename

        def move():
            new = f"r{self.n}"
            for d in (self.tables, self.size, self.keys):
                d[new] = d.pop(t)
            for k in self.keys.values():
                for a, b in k.items():
                    k[a] = new if b == t else b
        return f"ALTER TABLE {t} RENAME TO r{self.n}", move

    def row(self, name, i):
        r = self.r
        v = [str(i)]
        for c, t in self.tables[name][1:]:
            if r.random() < 0.08:
                v.append("NULL")
            elif c in self.keys[name]:
                n = self.size[self.keys[name][c]]
                v.append(str(r.randrange(n)) if n else "NULL")
            elif t == "i":
                v.append(str(r.randint(0, 30) if r.random() < 0.7 else r.randint(-5000, 5000)))
            elif t == "f":
                v.append("%.2f" % (r.randint(-400, 4000) / 4))
            else:
                v.append(f"'{r.choice(WORDS)}'" if r.random() < 0.6 else f"'w{r.randint(0, 500)}'")
        return "(" + ", ".join(v) + ")"

    def change(self):
        r = self.r
        t = r.choice(list(self.tables))
        scope = [("", c, y) for c, y in self.tables[t]]
        x = r.random()
        if x < 0.35:
            base = r.choice([-50, 5, 20000, 30000, r.randint(0, 90000)])
            return f"INSERT INTO {t} VALUES " + ", ".join(self.row(t, base + k) for k in range(r.choice([1, 3, 50])))
        # Only unnested predicates here: the target has no alias.
        where = self.pred([(t, c, y) for _, c, y in scope], 1)
        if x < 0.75:
            sets = r.sample(self.tables[t][1:], r.randint(1, 2))
            s = ", ".join(f"{c} = {self.ex([(t, c, y) for _, c, y in scope], y, 1)}" for c, y in sets)
            if r.random() < 0.1:
                s = f"id = id + {r.choice([100000, 200000])}"
            return f"UPDATE {t} SET {s} WHERE {where}"
        return f"DELETE FROM {t} WHERE {where} AND {t}.id % 5 = {r.randint(0, 4)}"


def worker(args):
    seed, seconds, exe, once = args
    end = time.time() + seconds
    stats = {"queries": 0, "changes": 0, "alters": 0, "rows": 0, "skipped": 0, "rounds": 0}
    fails = []
    last, history = [""], []
    data = tempfile.mkdtemp(prefix="dataarc-fuzz-")
    arc = Arc(exe, data)
    try:
        while time.time() < end and len(fails) < 4:
            r = random.Random(seed)
            g = Gen(r)
            lite = sqlite3.connect(":memory:", isolation_level=None)
            lite.execute("PRAGMA case_sensitive_like=ON")
            lite.execute("PRAGMA automatic_index=ON")
            lite.execute("PRAGMA foreign_keys=ON")
            stop = [0]
            lite.set_progress_handler(lambda: time.time() > stop[0], 10000)
            db = f"f{seed}"
            assert not arc.run(f"CREATE DATABASE {db}; USE {db}")[1]
            history = []

            def both(sql, ordered, types):
                is_change = types is None
                last[0] = sql
                stop[0] = time.time() + (30 if is_change else 3)
                try:
                    lite.execute("SAVEPOINT s") if is_change else None
                    cur = lite.execute(sql)
                    want = [tuple(norm_lite(v) for v in row) for row in cur.fetchmany(300000)]
                    werr = None
                except sqlite3.Error as e:
                    want, werr = [], str(e)
                    if "interrupt" in werr:
                        if is_change:
                            raise TimeoutError
                        stats["skipped"] += 1
                        return True
                # SQLite rejects some mixes of RIGHT and inner joins.
                if len(want) == 300000 or (werr and "tables to its right" in werr):
                    stats["skipped"] += 1
                    return True
                got, gerr, n = arc.run(sql)
                got = [tuple(norm_arc(v, t) for v, t in zip(row, types or [])) for row in got]
                # SQLite ignores VARCHAR limits.
                if gerr and "too long for VARCHAR" in gerr and not werr:
                    lite.execute("ROLLBACK TO s")
                    return True
                if werr or gerr:
                    if bool(werr) != bool(gerr):
                        fails.append((seed, sql, f"sqlite: {werr}\ndataarc: {gerr}", history[:]))
                        return False
                    return True
                if is_change:
                    history.append(sql)
                    # Rows that a cascade within the same table gets to first are not counted by SQLite.
                    own = sql.startswith("DELETE") and sql.split()[2] in g.keys[sql.split()[2]].values()
                    if sql[:2] not in ("CR", "AL") and not own and n != cur.rowcount:
                        fails.append((seed, sql, f"affected rows: sqlite {cur.rowcount}, dataarc {n}", history[:]))
                        return False
                    return True
                stats["rows"] += len(want)
                a, b = (want, got) if ordered else (sorted(want, key=key), sorted(got, key=key))
                if a != b:
                    i = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
                    fails.append((seed, sql, f"sqlite {len(a)} rows, dataarc {len(b)} rows; first difference at {i}:\n"
                                  f"  sqlite  {a[i:i+3]}\n  dataarc {b[i:i+3]}", history[:]))
                    return False
                return True

            good = True
            for i in range(r.randint(1, 4)):
                for s in g.create(f"t{i}"):
                    good = good and both(s, False, None)
            for i in range(r.choice([0, 0, 1, 2])):
                good = good and both(g.view(f"v{i}"), False, None)
            for k in range(60):
                if not good or time.time() > end:
                    break
                if r.random() < 0.05 and (a := g.alter()):
                    before = len(history)
                    good = both(a[0], False, None)
                    stats["alters"] += 1
                    if len(history) > before:
                        a[1]()
                        for t, cols in g.tables.items():
                            good = good and both(f"SELECT * FROM {t}", False, [y for _, y in cols])
                elif r.random() < 0.25:
                    s = g.change()
                    good = both(s, False, None)
                    stats["changes"] += 1
                    x = r.random()
                    if good and x < 0.08:
                        e = arc.run(r.choice(["VACUUM", "CHECKPOINT"]))[1]
                        assert not e, e
                    if good and x < 0.35:
                        t = s.split()[2 if s[0] != "U" else 1]
                        # Foreign keys can carry a change into other tables.
                        for t in g.tables if any(g.keys.values()) else [t]:
                            good = good and both(f"SELECT * FROM {t}", False, [y for _, y in g.tables[t]])
                else:
                    s, types, ordered = g.query(2)
                    good = both(s, ordered, types)
                    stats["queries"] += 1
            arc.run("USE none")
            stats["rounds"] += 1
            lite.close()
            if once:
                break
            seed += 1000
    except TimeoutError:
        # SQLite needed too long for a change; the two databases differ from here on.
        return worker((seed + 1000, end - time.time(), exe, once)) if not once and time.time() < end else (stats, fails)
    except Exception as e:
        fails.append((seed, last[0], repr(e), history))
    finally:
        try:
            arc.close()
        except Exception:
            arc.p.kill()
        shutil.rmtree(data, ignore_errors=True)
    return stats, fails


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--seconds", type=float, default=30)
    ap.add_argument("--workers", type=int, default=5)
    ap.add_argument("--seed", type=int)
    ap.add_argument("--start", type=int, default=1)
    ap.add_argument("--exe", default=os.path.join(ROOT, "target", "release", "dataarc-cli.exe"))
    ap.add_argument("--history", help="write the statements leading to the first failure here")
    a = ap.parse_args()
    jobs = [(a.seed, a.seconds, a.exe, True)] if a.seed else [(a.start + i, a.seconds, a.exe, False) for i in range(a.workers)]
    with mp.Pool(len(jobs)) as p:
        res = p.map(worker, jobs)
    total = {}
    for s, _ in res:
        for k, v in s.items():
            total[k] = total.get(k, 0) + v
    fails = [f for _, fs in res for f in fs]
    for seed, sql, why, hist in fails:
        print(f"--- seed {seed}\n{sql}\n{why}\n")
    if fails and a.history:
        with open(a.history, "w", encoding="utf8") as f:
            f.write(";\n".join(fails[0][3] + [fails[0][1]]) + ";\n")
    print(total, "FAILURES:" if fails else "all equal", len(fails) or "")
    sys.exit(bool(fails))
