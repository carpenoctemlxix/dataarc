# DataArc

A relational database engine and a desktop query tool, written from scratch in Rust.

There are no dependencies: `[dependencies]` in `Cargo.toml` is empty. Storage, logging, SQL
parsing, planning, execution and the window itself use the Rust standard library and direct
Windows calls, nothing else.

![The query window](docs/screenshots/dark.png)

More pictures are in [docs/screenshots](docs/screenshots).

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

Compared with SQLite 3.50.4 on an Intel i5-8400 (6 cores) with Windows 11. Both engines run inside
the same program, with the data in memory, and every commit is on disk before it counts. The numbers are
medians of several runs, and both engines gave the same answers. [All results](docs/benchmark/README.md).

| | DataArc | SQLite | |
|---|--:|--:|--:|
| Correlated subquery | 186 ms | 32.3 s | 174x |
| Group by, 10 groups | 11 ms | 1.5 s | 138x |
| Join three tables | 57 ms | 4.9 s | 86x |
| Running total | 388 ms | 4.2 s | 11x |
| Sort 2 million rows | 257 ms | 2.5 s | 9.7x |
| 22 reporting queries modelled on TPC-H, in total | 7.6 s | 18.1 s | 2.4x |
| Transfers per second, 32 clients | 6,625 | 1,566 | 4.2x |
| Reads per second, 32 clients | 376,930 | 902,990 | **0.42x** |
| One row by primary key | 14 µs | 5.1 µs | **0.36x** |
| Load 2 million rows | 9.7 s | 2.2 s | **0.23x** |
| Add a column to 2 million rows | 1.6 s | 1.5 ms | **0.001x** |

DataArc is faster in 32 of 34 queries on 2 million rows and in 18 of the 22 reporting queries, but only
in 6 of 15 lookups, loads and changes.

![Queries on 2 million rows](docs/benchmark/queries.png)

Read this with care. SQLite is a small embedded library that runs a query mostly on one core. DataArc
uses all of them and works on columns, which suits large queries; on one core it is still faster in 31 of
the 34. For small statements SQLite is faster: it keeps prepared statements, while DataArc reads and
plans every statement anew. That is also why loading is slow. The reporting queries are not an official
TPC-H result.

To repeat it (about an hour, on an otherwise idle computer):

    cargo build --release --example versus
    python tests/oracle/versus.py docs/benchmark/results.tsv
    python tests/oracle/charts.py docs/benchmark/results.tsv

`tests/oracle/bench.py` is a quick version through the command line tool, and
`cargo run --release --example speed` measures small statements alone.

## License

[MIT](LICENSE)
