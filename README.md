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
| Schema | CREATE/DROP DATABASE, TABLE, INDEX, VIEW; ALTER TABLE; ALTER VIEW; TRUNCATE |
| Constraints | PRIMARY KEY, UNIQUE, NOT NULL, CHECK, DEFAULT, IDENTITY; FOREIGN KEY with CASCADE, SET NULL and SET DEFAULT |
| Types | SMALLINT, INT, BIGINT, DECIMAL(p,s) up to 18 digits, FLOAT, BOOLEAN, VARCHAR(n), TEXT, DATE, TIMESTAMP |
| Changes | INSERT (also from SELECT), UPDATE (also FROM another table), DELETE |
| Queries | WHERE, GROUP BY, HAVING, ORDER BY, DISTINCT, LIMIT/OFFSET, TOP, FETCH; inner, left, right, full and cross joins; subqueries, also correlated; WITH; UNION, INTERSECT, EXCEPT |
| Window functions | ROW_NUMBER, RANK, DENSE_RANK, PERCENT_RANK, CUME_DIST, NTILE, LAG, LEAD, FIRST_VALUE, LAST_VALUE, NTH_VALUE and all aggregates; PARTITION BY, ORDER BY, ROWS and RANGE frames, named windows |
| Transactions | BEGIN, COMMIT, ROLLBACK, savepoints; READ COMMITTED (default) and SNAPSHOT |
| Maintenance | EXPLAIN, VACUUM, CHECKPOINT; vacuum, checkpoints and statistics also run on their own |

`dataarc.conf` in the data directory can set `buffer_pool_mb` (512), `page_size` (8192, for new
databases) and `checkpoint_mb` (256).

Schema changes are part of transactions like everything else and can be rolled back. Some rules worth
knowing:

- A number with a point, such as `0.1`, is an exact DECIMAL; `1e-1` is a FLOAT. Results that do not fit
  in 18 digits are an error, never a silent loss.
- ALTER TABLE rewrites the table when rows change shape: ADD and DROP COLUMN, narrower types, SET NOT
  NULL. Renames, wider types and constraints only change the definition; new constraints check the rows
  that are there.
- Foreign keys are checked at the end of each statement. An index on the referring columns is not made
  for you, but makes deletes in the other table fast.
- Views are queries by name; they are read-only and planned together with the query around them. A view
  whose table was dropped or changed says so when used.

### Not there yet

Users and privileges, recursive WITH, triggers and stored procedures, writing through views, RANGE
frames with a distance, online backup, and remote connections. Sorts, joins and groupings must fit in memory;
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
| Foreign keys | `exec/foreign.rs` | Each side writes first and then checks the newest state of the other, so no table locks are needed |
| Schema changes | `ddl.rs` | A rewrite fills new files; the commit switches to them |
| Window | `gui/` | Win32 and GDI; every tab has its own thread and session |

## Tests

    cargo test
    python tests/oracle/fuzz.py --seconds 60
    python tests/oracle/decimals.py

- `tests/sql.rs`: language, errors, transactions.
- `tests/features.rs`: constraints, views, ALTER TABLE, DECIMAL, foreign keys, window functions.
- `tests/concurrency.rs`: isolation, lost updates, unique and foreign key races, deadlocks, schema
  changes during writes, and heavy writing with a buffer pool much smaller than the data.
- `tests/crash.rs`: kills the process in the middle of writing or of ALTER TABLE, tears and drops pages, cuts the log
  at arbitrary places, and crashes recovery itself. Every committed change must survive and nothing
  uncommitted may. Lost power is simulated this way; no machine was actually unplugged.
- `tests/oracle/fuzz.py`: runs random queries, changes and ALTER TABLEs on DataArc and on SQLite, with
  views, CHECKs, foreign keys and window functions, and compares every answer.
- `tests/oracle/decimals.py`: compares DECIMAL calculations with exact fractions in Python.

SQLite comes with Python and serves only as a second opinion in `fuzz.py` and in the benchmark.
No part of it is in DataArc, and DataArc runs without it.

## Speed

`python tests/oracle/bench.py`: 2 million sales and 100,000 customers, on an Intel i5-8400 (6 cores)
with Windows 11. Data is in memory; writes are durable on both sides.

| | DataArc | SQLite 3.50 | |
|---|--:|--:|--:|
| Load 2 million rows | 2451 ms | 2979 ms | 1.2x |
| Create an index | 858 ms | 2313 ms | 2.7x |
| Count with a filter | 12.8 ms | 169 ms | 13x |
| Group by, 10 groups | 14.2 ms | 1615 ms | 114x |
| Group by, 100,000 groups | 69 ms | 1809 ms | 26x |
| Join and group | 42 ms | 3127 ms | 74x |
| Sort, top 100 | 52 ms | 193 ms | 3.7x |
| Correlated subquery | 201 ms | 19434 ms | 97x |
| Running total and row number per customer | 454 ms | 5034 ms | 11x |
| Insert 200,000 rows with a foreign key | 149 ms | 270 ms | 1.8x |
| Delete a tenth of the rows | 359 ms | 1592 ms | 4.4x |
| Update a tenth of the rows | 1386 ms | 922 ms | **0.7x** |
| Load 100,000 customers | 231 ms | 152 ms | **0.7x** |
| 20 rows by index | 0.2 ms | under 0.1 ms | **0.1x** |

All from one run. Loads and updates depend on the disk and vary a lot from run to run.

Read this with care. SQLite is a small embedded library that runs a query mostly on one core. DataArc
uses all of them and works on columns, which suits large queries. For tiny queries SQLite is faster:
DataArc plans every statement anew, and here it also answers through a pipe between processes.

`cargo run --release --example speed` measures small statements inside one process: 75,000 lookups by
primary key per second on one thread and 345,000 on six; 2,200 durable single-row inserts per second
on one thread and 6,800 on 32.

## License

[MIT](LICENSE)
