# DataArc

A relational database engine and a desktop query tool, written from scratch in Rust.

There are no dependencies: `[dependencies]` in `Cargo.toml` is empty. Storage, logging, SQL
parsing, planning, execution and the window itself use the Rust standard library and direct
Windows calls, nothing else.

## Start

    cargo build --release
    target\release\dataarc.exe samples\shop.sql

Press F5 to run the script. It creates a demo shop with about 1.2 million rows. Double-click a
table in the tree to see its rows, with the query that produced them above.

Building needs Rust on Windows and a CPU with AVX2 (2013 or later; see `.cargo/config.toml`).
Databases live in `DataArc` in your user folder. `--data DIR` or the variable `DATAARC_DATA`
chooses another place. One process at a time can open a database.

`target\release\dataarc-cli.exe --help` describes the command line version.

## What it does

| Area | Support |
|---|---|
| Schema | CREATE/DROP DATABASE, TABLE, INDEX; TRUNCATE; PRIMARY KEY, UNIQUE, NOT NULL, DEFAULT, IDENTITY |
| Types | SMALLINT, INT, BIGINT, FLOAT, BOOLEAN, VARCHAR(n), TEXT, DATE, TIMESTAMP |
| Changes | INSERT (also from SELECT), UPDATE (also FROM another table), DELETE |
| Queries | WHERE, GROUP BY, HAVING, ORDER BY, DISTINCT, LIMIT/OFFSET, TOP, FETCH; inner, left, right, full and cross joins; subqueries, also correlated; WITH; UNION, INTERSECT, EXCEPT |
| Transactions | BEGIN, COMMIT, ROLLBACK, savepoints; READ COMMITTED (default) and SNAPSHOT |
| Maintenance | EXPLAIN, VACUUM, CHECKPOINT; vacuum, checkpoints and statistics also run on their own |

`dataarc.conf` in the data directory can set `buffer_pool_mb` (512), `page_size` (8192, for new
databases) and `checkpoint_mb` (256).

### Not there yet

DECIMAL, ALTER TABLE, views, foreign keys, CHECK, window functions, recursive WITH, users and
privileges, online backup, and remote connections. Sorts, joins and groupings must fit in memory;
nothing spills to disk. Text compares by its bytes, so it is case-sensitive.

## How it works

| Part | Source | Design |
|---|---|---|
| Buffer pool | `storage/buffer.rs` | Fixed frames, clock eviction, page checksums |
| Log | `storage/wal.rs` | Write-ahead log with group commit; full page images after each checkpoint repair torn pages |
| Tables | `storage/heap.rs` | Slotted pages; every row version carries the transactions that made and deleted it |
| Indexes | `storage/btree.rs` | B+ tree with order-preserving byte keys |
| Transactions | `txn.rs`, `db.rs` | Snapshots, so readers never wait for writers; row waits, table locks, deadlock detection |
| Recovery | `db.rs` | Replays the log from the last checkpoint, then undoes unfinished transactions |
| SQL | `sql/`, `bind.rs` | Hand-written lexer and parser, name and type checking |
| Optimizer | `plan.rs`, `stats.rs` | Cost-based join order and access paths from sampled statistics |
| Execution | `exec/` | Works on column batches, in parallel on all cores |
| Window | `gui/` | Win32 and GDI; every tab has its own thread and session |

## Tests

    cargo test
    python tests/oracle/fuzz.py --seconds 60

- `tests/sql.rs`: language, constraints, errors, transactions.
- `tests/concurrency.rs`: isolation, lost updates, unique key races, deadlocks, schema changes
  during writes, and heavy writing with a buffer pool much smaller than the data.
- `tests/crash.rs`: kills the process in the middle of writing, tears and drops pages, cuts the log
  at arbitrary places, and crashes recovery itself. Every committed change must survive and nothing
  uncommitted may. Lost power is simulated this way; no machine was actually unplugged.
- `tests/oracle/fuzz.py`: runs random queries and changes on DataArc and on SQLite and compares every
  answer.

SQLite comes with Python and serves only as a second opinion in the last test and in the benchmark.
No part of it is in DataArc, and DataArc runs without it.

## Speed

`python tests/oracle/bench.py`: 2 million sales and 100,000 customers, on an Intel i5-8400 (6 cores)
with Windows 11. Data is in memory; writes are durable on both sides.

| | DataArc | SQLite 3.50 | |
|---|--:|--:|--:|
| Load 2 million rows | 1369 ms | 2548 ms | 1.9x |
| Create an index | 722 ms | 1922 ms | 2.7x |
| Count with a filter | 7.4 ms | 134 ms | 18x |
| Group by, 10 groups | 14.5 ms | 1534 ms | 106x |
| Group by, 100,000 groups | 66 ms | 1653 ms | 25x |
| Join and group | 45 ms | 2816 ms | 63x |
| Sort, top 100 | 52 ms | 192 ms | 3.7x |
| Correlated subquery | 137 ms | 16174 ms | 118x |
| Delete a tenth of the rows | 371 ms | 1440 ms | 3.9x |
| Update a tenth of the rows | 1437 ms | 893 ms | **0.6x** |
| Load 100,000 customers | 128 ms | 75 ms | **0.6x** |
| 20 rows by index | 0.3 ms | under 0.1 ms | **0.1x** |

Read this with care. SQLite is a small embedded library that runs a query mostly on one core. DataArc
uses all of them and works on columns, which suits large queries. For tiny queries SQLite is faster:
DataArc plans every statement anew, and here it also answers through a pipe between processes.

`cargo run --release --example speed` measures small statements inside one process: 75,000 lookups by
primary key per second on one thread and 345,000 on six; 2,200 durable single-row inserts per second
on one thread and 6,800 on 32.
