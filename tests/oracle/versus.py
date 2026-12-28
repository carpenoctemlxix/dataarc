"""Runs the `versus` example many times and keeps every measurement.

    cargo build --release --example versus
    python tests/oracle/versus.py docs/benchmark/results.tsv     (takes about an hour)
    python tests/oracle/charts.py docs/benchmark/results.tsv     (draws the charts)

Runs one thing at a time, waits for a quiet computer before each, and lets the engines
take turns at going first. SQLite is the sqlite3.dll of this Python.
"""
import ctypes, glob, os, subprocess, sys, time
from ctypes import wintypes

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
EXE = os.path.join(ROOT, "target", "release", "examples", "versus.exe")
DLL = glob.glob(os.path.join(sys.base_prefix, "DLLs", "sqlite3.dll"))[0]
SCALE = "Count with a filter,Group by 10 groups,Join and group,Correlated subquery,Running total,Sort all rows,One row by primary key,20 rows by index"


def busy(seconds):
    """How much of the processor is in use, from 0 to 1."""
    def now():
        t = [wintypes.FILETIME() for _ in range(3)]
        ctypes.windll.kernel32.GetSystemTimes(*map(ctypes.byref, t))
        return [x.dwHighDateTime << 32 | x.dwLowDateTime for x in t]
    a = now()
    time.sleep(seconds)
    idle, kernel, user = (y - x for x, y in zip(a, now()))
    return 1 - idle / (kernel + user)


def plan():
    for r in range(5):
        yield r, "clients", []
        yield r, "queries", []
        if r < 3:
            yield r, "tpch", []
            yield r, "queries-1", ["--one-core"]
            for n in (10_000, 100_000, 1_000_000, 10_000_000):
                yield r, f"scale-{n}", ["--rows", str(n), "--only", SCALE]


def main():
    ctypes.windll.kernel32.SetThreadExecutionState(0x80000001)  # Stay awake until this ends.
    os.makedirs(os.path.dirname(os.path.abspath(sys.argv[1])), exist_ok=True)
    with open(sys.argv[1], "w", encoding="utf8", newline="\n") as out:
        for r, name, extra in plan():
            for _ in range(60):
                load = busy(5)
                if load < 0.12:
                    break
            suite = "queries" if name.startswith("scale") else name.split("-")[0]
            cmd = [EXE, suite, "--sqlite", DLL, "--cache", "4096", *extra] + (["--swap"] if r % 2 else [])
            t = time.time()
            p = subprocess.run(cmd, capture_output=True, encoding="utf8")
            if p.returncode:
                raise SystemExit(f"{name} failed:\n{p.stderr}")
            for line in p.stdout.splitlines():
                out.write(f"{r}\t{name}\t{line}\n")
            out.flush()
            print(f"round {r} {name:16} {time.time() - t:6.0f} s, computer {load:.0%} busy before", flush=True)


if __name__ == "__main__":
    main()
