"""Draws the charts and the table from the measurements of `versus.py`.

    python tests/oracle/charts.py docs/benchmark/results.tsv

Every number is the median over the runs of the median within a run. Thin lines show the
lowest and highest run. Pictures are drawn as SVG and photographed by Chrome or Edge.
"""
import glob, html, math, os, statistics as st, subprocess, sys, tempfile

SURFACE, INK, SOFT, FAINT, GRID, AXIS = "#191919", "#efefef", "#c8c8c8", "#9c9c9c", "#303030", "#7a7a7a"
ARC, LITE = "#338ced", "#e76624"
LX, W = 48, 1080
MACHINE = "Intel i5-8400 (6 cores), 64 GB, SATA SSD, Windows 11. SQLite 3.50.4."


# ---- numbers ----

def read(path):
    """times[suite][(group, name)][engine] = one value in ms per run; the same for clients and sizes."""
    times, clients, sizes, late = {}, {}, {}, set()
    for line in open(path, encoding="utf8"):
        run, suite, kind, *f = line.rstrip("\n").split("\t")
        if kind == "T":
            v = [float(x) for x in f[3].split()]
            times.setdefault(suite, {}).setdefault((f[0], f[1]), {}).setdefault(f[2], {}).setdefault(run, []).extend(v)
        elif kind == "C":
            clients.setdefault(f[0], {}).setdefault(f[2], {}).setdefault(int(f[1]), []).append([float(x) for x in f[3:]])
        elif kind == "S":
            sizes.setdefault((suite, f[0]), {}).setdefault(f[1], []).append(int(f[2]))
        elif kind == "L":
            late.add((suite, f[1]))
    for s in times.values():
        for e in s.values():
            for k in e:
                e[k] = {r: st.median(v) for r, v in e[k].items()}
    return times, clients, sizes, late


mid = lambda runs: st.median(runs.values())


def ratio(e, base=None):
    """How many times as fast DataArc is: median, lowest and highest run."""
    base = base or e["SQLite"]
    r = [base[k] / v for k, v in e["DataArc"].items() if k in base]
    return mid(base) / mid(e["DataArc"]), min(r), max(r)


def ms(v):
    if v >= 1000:
        return f"{v / 1e3:.1f} s" if v < 99_950 else f"{v / 1e3:.0f} s"
    return f"{v:.0f} ms" if v >= 9.95 else f"{v:.1f} ms" if v >= 0.995 else f"{v * 1e3:.0f} µs" if v >= 0.00995 else f"{v * 1e3:.1f} µs"


fold = lambda r: f"{r:,.0f}×" if r >= 9.95 else f"{r:.1f}×"


# ---- drawing ----

class Page:
    def __init__(self, title, sub, height):
        self.o, self.h = [], height
        self.text(LX, 76, title, 40, w=600)
        self.text(LX, 112, sub, 20, FAINT)

    def text(self, x, y, s, size=20, fill=INK, a="start", w=400):
        self.o.append(f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" fill="{fill}" text-anchor="{a}" font-weight="{w}">{html.escape(s)}</text>')

    def line(self, x1, y1, x2, y2, c=GRID, w=1, more=""):
        self.o.append(f'<line x1="{x1:.1f}" y1="{y1:.1f}" x2="{x2:.1f}" y2="{y2:.1f}" stroke="{c}" stroke-width="{w}" {more}/>')

    def box(self, x, y, w, h, c, r=0):
        self.o.append(f'<rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}" rx="{r}" fill="{c}"/>')

    def dot(self, x, y, c, r=6, hollow=False):
        self.o.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="{r}" fill="{SURFACE if hollow else c}" stroke="{c if hollow else SURFACE}" stroke-width="{2.5 if hollow else 2}"/>')

    def key(self, y, items):
        x = LX
        for c, s in items:
            self.box(x, y - 16, 18, 18, c, 4)
            self.text(x + 27, y, s, 20)
            x += 27 + 10.2 * len(s) + 34

    def notes(self, y, lines):
        for i, s in enumerate(lines):
            self.text(LX, y + i * 27, s, 17, FAINT)

    def save(self, path):
        svg = (f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{self.h}" viewBox="0 0 {W} {self.h}" font-family="Segoe UI, sans-serif" '
               f'style="font-variant-numeric:tabular-nums;display:block"><rect width="{W}" height="{self.h}" fill="{SURFACE}"/>{"".join(self.o)}</svg>')
        chrome = next(p for d in (os.environ.get("PROGRAMFILES", ""), os.environ.get("PROGRAMFILES(X86)", "")) for p in
                      glob.glob(os.path.join(d, "Google", "Chrome", "Application", "chrome.exe")) + glob.glob(os.path.join(d, "Microsoft", "Edge", "Application", "msedge.exe")))
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as t:
            page = os.path.join(t, "p.html")
            open(page, "w", encoding="utf8").write(f'<!doctype html><meta charset="utf8"><body style="margin:0;background:{SURFACE}">{svg}')
            subprocess.run([chrome, "--headless=new", f"--user-data-dir={t}\\profile", "--hide-scrollbars", "--force-device-scale-factor=2",
                            f"--window-size={W},{self.h}", f"--screenshot={os.path.abspath(path)}", "file:///" + page.replace("\\", "/")],
                           check=True, capture_output=True, timeout=60)
        print(path, os.path.getsize(path))


def scale(lo, hi, x1, x2):
    k = (x2 - x1) / (math.log(hi) - math.log(lo))
    return lambda v: x1 + k * (math.log(v) - math.log(lo))


def ticks(p, X, lo, hi, top, bottom):
    for g in (0.001, 0.01, 0.1, 1, 10, 100, 1000):
        if lo < g < hi:
            p.line(X(g), top, X(g), bottom, AXIS if g == 1 else GRID, 2 if g == 1 else 1)
            p.text(X(g), top - 10, "same" if g == 1 else f"{max(g, 1 / g):,.0f}×", 17, FAINT, "middle")


def bars(path, title, sub, groups, notes, height, row, headed=True):
    """Ratio bars around `same`, blue to the right where DataArc is faster, orange to the left."""
    p = Page(title, sub, height)
    p.key(150, [(ARC, "DataArc faster"), (LITE, "SQLite faster")])
    rows = [(n, e, ratio(e)) for _, g in groups for n, e in g]
    lo = min(1 / 3, min(r[1] for *_, r in rows) / 2.6)
    hi = max(3, max(r[2] for *_, r in rows) * 2.6)
    top, X = 206, scale(lo, hi, 352, 838)
    bottom = top + sum(len(g) * row + (28 if headed else 0) for _, g in groups)
    ticks(p, X, lo, hi, top, bottom)
    p.text(934, top - 10, "DataArc", 17, FAINT, "end")
    p.text(1032, top - 10, "SQLite", 17, FAINT, "end")
    y, size = top, min(20, row * 0.62)
    for name, g in groups:
        if headed:
            p.box(LX, y + 3, len(name) * 9.5, 24, SURFACE)
            p.text(LX, y + 20, name, 17, FAINT, w=600)
            y += 28
        for n, e in g:
            r, a, b = ratio(e)
            cy, h, d = y + row / 2, min(22, row - 7) / 2, 1 if r >= 1 else -1
            p.text(LX + (12 if headed else 0), cy + size * 0.35, n, size)
            x0, x1 = X(1), X(r)
            if abs(x1 - x0) > 5:
                p.o.append(f'<path d="M{x0 + d:.1f} {cy - h} H{x1 - d * 4:.1f} Q{x1:.1f} {cy - h} {x1:.1f} {cy - h + 4} V{cy + h - 4} Q{x1:.1f} {cy + h} {x1 - d * 4:.1f} {cy + h} H{x0 + d:.1f} Z" fill="{ARC if d > 0 else LITE}"/>')
            p.line(X(a), cy, X(b), cy, INK, 1.5, 'opacity="0.75"')
            end = max(X(b), x1, x0) if d > 0 else min(X(a), x1, x0)
            lab = fold(max(r, 1 / r))
            wide = len(lab) * size * 0.58 + 4
            p.box(end + 5 if d > 0 else end - 5 - wide, cy - h, wide, 2 * h, SURFACE)
            p.text(end + 8 * d, cy + size * 0.35, lab, size, a="start" if d > 0 else "end", w=600)
            p.text(934, cy + size * 0.35, ms(mid(e["DataArc"])), size * 0.94, SOFT, "end")
            p.text(1032, cy + size * 0.35, ms(mid(e["SQLite"])), size * 0.94, SOFT, "end")
            y += row
    p.notes(bottom + 40, notes)
    p.save(path)


def cores(path, six, one):
    """Six cores and one core against SQLite, as dots."""
    rows = [(n, ratio(six[k]), ratio(one[k], {r: mid(six[k]["SQLite"]) for r in one[k]["DataArc"]})) for k in six for n in [k[1]]
            if k in one and k[0] not in ("Loading and changing", "Small lookups")]
    rows.sort(key=lambda r: -r[2][0])
    p = Page("How much of it is just more cores?", "Speed against SQLite on 2 million rows, with DataArc on six cores and held to one", 1350)
    y0, step = 206, 29.5
    lo, hi = min(0.4, min(r[2][0] for r in rows) / 1.5), max(r[1][0] for r in rows) * 1.6
    X = scale(lo, hi, 352, 1020)
    p.dot(LX + 9, 143, ARC, 8, True)
    p.text(LX + 27, 150, "DataArc on one core", 20)
    p.dot(LX + 265, 143, ARC, 8)
    p.text(LX + 283, 150, "DataArc on six cores", 20)
    p.box(LX + 521, 134, 3, 20, LITE)
    p.text(LX + 535, 150, "SQLite", 20)
    bottom = y0 + step * len(rows)
    ticks(p, X, lo, hi, y0, bottom)
    p.line(X(1), y0, X(1), bottom, LITE, 3)
    for i, (n, a, b) in enumerate(rows):
        cy = y0 + step * (i + 0.5)
        p.text(LX, cy + 6, n, 18)
        p.line(X(b[0]), cy, X(a[0]), cy, ARC, 2, 'opacity="0.55"')
        p.dot(X(b[0]), cy, ARC, 6.5, True)
        p.dot(X(a[0]), cy, ARC, 7)
    won = sum(r[2][0] > 1 for r in rows)
    gain = st.median(a[0] / b[0] for _, a, b in rows)
    p.notes(bottom + 34, [f"On one core DataArc is still faster in {won} of {len(rows)} queries. Six cores add a factor of {gain:.1f} in the middle case.",
                          "Log scale. SQLite may use helper threads for sorting; otherwise it runs a query on one core.", MACHINE])
    p.save(path)
    return won, len(rows), gain


def panels(path, title, sub, items, notes, cols, size, height, xs, logy, xfmt, yfmt):
    """Small line charts, DataArc and SQLite in each, all with axes of their own."""
    p = Page(title, sub, height)
    p.key(150, [(ARC, "DataArc"), (LITE, "SQLite")])
    gap, (w, h) = 40, size
    for i, (name, series) in enumerate(items):
        x0 = LX + 58 + (i % cols) * (w + gap + 58)
        y0 = 226 + (i // cols) * (h + 104)
        p.text(x0 - 58, y0 - 20, name, 21, w=600)
        vals = [v for s in series.values() for t in s.values() for v in t]
        X = scale(min(xs), max(xs), x0 + 8, x0 + w - 8)
        if logy:
            lo, hi = 10 ** math.floor(math.log10(min(vals))), 10 ** math.ceil(math.log10(max(vals)))
            Y = scale(lo, hi, y0 + h, y0)
            marks = [10.0 ** k for k in range(round(math.log10(lo)), round(math.log10(hi)) + 1)]
            if len(marks) > 5:
                marks = marks[::2]
        else:
            step = next(s for e in range(-3, 9) for s in (10.0 ** e, 2 * 10.0 ** e, 5 * 10.0 ** e) if s * 4 >= max(vals))
            marks = [k * step for k in range(5) if k * step <= max(vals) * 1.25]
            hi = max(max(vals) * 1.05, marks[-1])
            Y = lambda v, y0=y0, hi=hi: y0 + h - v / hi * h
        for g in marks:
            p.line(x0, Y(g), x0 + w, Y(g), GRID)
            p.text(x0 - 8, Y(g) + 5, yfmt(g), 15, FAINT, "end")
        for x in xs:
            p.text(X(x), y0 + h + 22, xfmt(x), 15, FAINT, "middle")
        for e, c in (("SQLite", LITE), ("DataArc", ARC)):
            s = series[e]
            for x, (m, a, b) in s.items():
                p.line(X(x), Y(a), X(x), Y(b), c, 1.5, 'opacity="0.7"')
            p.o.append(f'<polyline fill="none" stroke="{c}" stroke-width="2.5" stroke-linejoin="round" points="{" ".join(f"{X(x):.1f},{Y(m):.1f}" for x, (m, *_) in s.items())}"/>')
            for x, (m, *_) in s.items():
                p.dot(X(x), Y(m), c, 5)
    rows = (len(items) + cols - 1) // cols
    p.notes(226 + rows * (h + 104) - 22, notes)
    p.save(path)


def main():
    src = sys.argv[1]
    out = os.path.dirname(os.path.abspath(src))
    times, clients, sizes, late = read(src)
    assert late <= {("scale-10000000", "Correlated subquery")}, late
    q, tp = times["queries"], times["tpch"]
    runs = len(next(iter(q.values()))["DataArc"])

    by = {}
    for (g, n), e in q.items():
        by.setdefault(g, []).append((n, e))
    change = [(g, by[g]) for g in ("Small lookups", "Loading and changing")]
    reads = [(g, v) for g, v in by.items() if g not in ("Small lookups", "Loading and changing")]
    for _, g in reads + change:
        g.sort(key=lambda x: -ratio(x[1])[0])
    both = f"Median of {runs} runs; thin lines show the lowest and highest run. Log scale. All answers were compared and agree."
    same = "Both engines in one program, files on SSD, 4 GB cache, full durability, the same indexes."
    n = sum(len(g) for _, g in reads)
    won = sum(ratio(e)[0] > 1 for _, g in reads for _, e in g)
    bars(f"{out}/queries.png", f"{n} queries on 2 million rows", f"DataArc is faster in {won} of {n}", reads, [both, same, MACHINE], 1350, 24.6)

    t = sorted(((k[1], e) for k, e in tp.items() if k[0] == "TPC-H"), key=lambda x: int(x[0][1:]))
    won = sum(ratio(e)[0] > 1 for _, e in t)
    a, b = (sum(mid(e[k]) for _, e in t) for k in ("DataArc", "SQLite"))
    geo = math.exp(st.mean(math.log(ratio(e)[0]) for _, e in t))
    tr = len(t[0][1]["DataArc"])
    bars(f"{out}/tpch.png", "22 reporting queries modelled on TPC-H", f"DataArc is faster in {won} of 22. All 22 together: {ms(a)} against {ms(b)}", [("", t)],
         [f"Median of {tr} runs; thin lines show the lowest and highest run. Log scale. All answers agree.",
          "4.3 million rows in 8 tables with 7 extra indexes. Made-up data in the style of TPC-H, not an official TPC-H result.", same, MACHINE], 1350, 44.5, False)

    n = sum(len(g) for _, g in change)
    won = sum(ratio(e)[0] > 1 for _, g in change for _, e in g)
    bars(f"{out}/changes.png", "Lookups, loading and changes", f"DataArc is faster in {won} of {n}. This is where SQLite is strong", change,
         [both, "SQLite uses prepared statements for lookups and loading. DataArc has none and gets SQL text every time.", same, MACHINE], 1350, 60)

    core = cores(f"{out}/cores.png", q, times["queries-1"])

    three = lambda v: (st.median(v), min(v), max(v))
    names = {"read": "Read one row", "insert": "Insert one row", "update": "Update one row", "transfer": "Transfer: 2 updates and an insert", "mixed": "9 reads to 1 update"}
    short = lambda v: f"{v / 1e6:g}M" if v >= 1e6 else f"{v / 1e3:g}k" if v >= 1000 else f"{v:g}"
    items = [(names[k], {e: {c: three([x[0] for x in v]) for c, v in s.items()} for e, s in clients[k].items()}) for k in names]
    panels(f"{out}/clients.png", "Many clients at once", "Operations per second by number of clients: higher is better. Every write is on disk before its client goes on", items,
           [f"Median of {runs} runs of 2 seconds each; thin lines show the lowest and highest run. No commit was lost on either side.",
            "1 million rows. SQLite: one connection per client, WAL mode, prepared statements. DataArc: SQL text.", MACHINE],
           2, (404, 236), 1350, (1, 2, 4, 8, 16, 32), False, str, short)

    grown = {}
    for s, v in times.items():
        if s.startswith("scale-"):
            for (g, n), e in v.items():
                if g != "Loading and changing":
                    for k, r in e.items():
                        grown.setdefault(n, {}).setdefault(k, {})[int(s[6:])] = three(list(r.values()))
    panels(f"{out}/scaling.png", "From ten thousand to ten million rows", "Time for one query by number of rows, log scales: lower is better", list(grown.items()),
           [f"Median of {tr} runs; thin lines show the lowest and highest run."
            + (" SQLite was stopped after 150 s in the largest correlated subquery." if late else ""), same, MACHINE],
           2, (404, 152), 1350, (10_000, 100_000, 1_000_000, 10_000_000), True, short, lambda v: ms(v).replace(".0 ", " "))

    with open(f"{out}/README.md", "w", encoding="utf8", newline="\n") as f:
        put = lambda s="": print(s, file=f)
        put("# All measurements\n\nWritten by `tests/oracle/charts.py` from [results.tsv](results.tsv).\n")
        put(f"Each number is a median over {runs} runs ({tr} for the reporting queries and the runs on one core); the range is the lowest and highest run. "
            "The last column says how many times as fast DataArc is.\n")
        put(MACHINE + "\n")
        for title, groups in (("Queries on 2 million rows", reads), ("Lookups, loading and changes", change), ("22 queries modelled on TPC-H", [("", t)]),
                              ("Setup for those 22", [("", [(k[1], e) for k, e in tp.items() if k[0] == "Setup"])])):
            put(f"## {title}\n\n| | DataArc | range | SQLite | range | |\n|---|--:|--:|--:|--:|--:|")
            for g, v in groups:
                for n, e in v:
                    r = ratio(e)[0]
                    c = [f"{ms(mid(e[k]))} | {ms(min(e[k].values()))} to {ms(max(e[k].values()))}" for k in ("DataArc", "SQLite")]
                    x = fold(r) if r > 0.95 else f"**{r:.2g}×**"
                    put(f"| {n} | {c[0]} | {c[1]} | {x} |")
            put()
        put("## Clients\n\nPer second, with the response time that half and 99 % of the operations stay under.\n\n| | Clients | DataArc | half | 99 % | SQLite | half | 99 % | |\n|---|--:|--:|--:|--:|--:|--:|--:|--:|")
        for k in names:
            for c in (1, 2, 4, 8, 16, 32):
                m = {e: [st.median(x[i] for x in clients[k][e][c]) for i in range(3)] for e in ("DataArc", "SQLite")}
                cell = lambda e: f"{m[e][0]:,.0f} | {ms(m[e][1] / 1e3)} | {ms(m[e][2] / 1e3)}"
                r = m["DataArc"][0] / m["SQLite"][0]
                put(f"| {names[k]} | {c} | {cell('DataArc')} | {cell('SQLite')} | {fold(r) if r >= 1 else ('1.0×' if r > 0.95 else f'**{r:.2g}×**')} |")
        put("\n## Size on disk\n\n| | DataArc | SQLite |\n|---|--:|--:|")
        for (s, n), v in sizes.items():
            if s in ("queries", "tpch"):
                put(f"| {'Sales, 2 million rows, one index' if n == 'sales' else 'The eight reporting tables, seven indexes'} | " + " | ".join(f"{st.median(v[e]) / 1e6:.0f} MB" for e in ("DataArc", "SQLite")) + " |")
    print(f"geometric mean over the 22: {geo:.1f}; one core: faster in {core[0]} of {core[1]}, six add {core[2]:.2f}")


if __name__ == "__main__":
    main()
