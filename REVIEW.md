# DataArc engine review

Reviewed at commit `880905d`, 2026-12-27. The review itself changed no engine code. Afterwards
findings 1 to 17, 19 and a new finding 21 were fixed in the working tree (13 files, not committed);
[Fixes](#fixes) says what changed and how each fix was checked. File and line references in the
findings are those of commit `880905d`.

**Scope.** Read in full: `src/storage/*`, `src/txn.rs`, `src/db.rs`, `src/session.rs`, `src/engine.rs`,
`src/exec/*`, `src/plan.rs`, `src/sql/*`, `src/types.rs`, `src/util.rs`, `src/stats.rs`, `src/par.rs`.
Skimmed only: `src/bind.rs`. Not reviewed: `src/gui/*`, `build.rs`, `examples/`, `bench.py`, `tests/oracle`.

**How findings were confirmed.** Small experiments in a separate crate, `../DataArc-review-probes`
(its README maps each finding to the commands). They use the engine as a library, damage database
files on disk where needed, and simulate a crash by exiting the process without closing the database.
All runs were on Windows 11. During the review the repository's own test suite was not run and nothing
was stress-tested for races, so "by inspection" findings rest on reading alone. Nothing was fuzzed.
While fixing, the test suite was run after every step, and one stress test was added (finding 21).

**Reading the columns.** Severity is the worst realistic outcome. Confidence is how sure I am that
the defect is real and reachable. Findings 3, 6, 7, 8 and 10 need a database file that someone
edited on purpose (page and log checksums are plain CRC-32C, so a valid checksum is easy to
produce); they matter if DataArc should open files from untrusted sources. Findings 1, 2, 9 and 12
need no attacker at all. Findings 4 and 5 need only the ability to run SQL.

## Summary

| # | Finding | Severity | Confidence | Status | Fix |
|---|---|---|---|---|---|
| 1 | Relation ids are reused after a crash: tables share files, files get deleted | Critical | High | Confirmed | Fixed |
| 2 | Empty, zeroed or missing catalog file makes `open` delete every table's files | Critical | High | Confirmed | Fixed |
| 3 | Crafted heap page reads memory outside the page (other tables' data, UB) | High | High | Confirmed | Fixed |
| 4 | Hash functions are unkeyed and trivially collided: quadratic GROUP BY and JOIN | High | High | Confirmed | Fixed |
| 5 | SQL can overflow the stack and abort the process (`EXPLAIN` chain, deep expression) | High | High | Confirmed | Fixed |
| 6 | Page number ≥ 2^30 aliases in the page map; `pin` spins forever | Medium | High | Confirmed | Fixed |
| 7 | Control file `page_size` is not validated: panic on open | Medium | High | Confirmed | Fixed |
| 8 | WAL replay trusts record contents: panic on open | Medium | High | Confirmed (one case) | Fixed |
| 9 | A failed COMMIT or ROLLBACK leaks the transaction; its locks are never released | Medium | High | Confirmed | Fixed |
| 10 | Pointer cycles in damaged files loop forever | Medium | High | Confirmed (one case) | Fixed |
| 11 | A read error during recovery is taken for the end of the log, and the rest is erased | Medium | Medium | By inspection | Fixed, untested |
| 12 | Identity column overflow: panic, then values wrap to negative | Low | High | Confirmed | Fixed |
| 13 | Unique-index maintenance takes the exclusive tree lock once per row on UPDATE | Low (performance) | High | Confirmed (measured) | Fixed |
| 14 | A failed WAL does not stop page write-out or checkpoints | Medium | Low | By inspection | Fixed |
| 15 | A caught panic can leave poisoned latches and half-changed pages | Low | Medium | By inspection | Fixed |
| 16 | New and renamed files are never made durable with a directory sync (Unix) | Medium | Medium | By inspection | Fixed, untested |
| 17 | `find_leaf` reads a leaf root without a latch while writers hold `&mut` to it | Low | Medium | By inspection | Fixed, untested |
| 18 | No per-statement resource limits; threads are spawned per pipeline | Low | High | By inspection | Open |
| 19 | `DROP DATABASE` can race with `USE` | Low | Medium | By inspection | Fixed, untested |
| 20 | Smaller performance notes | Low | Medium | By inspection | Open |
| 21 | A unique check can take a rolled-back delete for a committed one: duplicate primary keys | High | High | Confirmed (stress test) | Fixed |

## Fixes

All in the working tree on top of `880905d`. After the last change: `cargo test` passes in debug and
release (7 unit tests, 8 concurrency, 5 crash, 14 SQL), every probe was run again from an empty
directory, and a 139-line script of unique-key statements (`unique.sql` in the probe crate) gives
byte-identical output on the original and the fixed engine.

| # | What changed | Checked by |
|---|---|---|
| 1 | Opening raises the next relation id above every id in the catalog and every `.rel` file on disk. The id counter can no longer wrap. | `relid-*`: after a kill the new table gets a fresh id; the older table and its index stay intact |
| 2 | The control file records the catalog's length at each checkpoint. A catalog that is missing, shorter than recorded or entirely blank stops the open with an error. Files are only removed as orphans when no catalog page is blank. A table whose file is missing is an error, not an empty table. | Catalog truncated, deleted, zero-filled; a table file deleted: four clean errors, no file removed |
| 3 | Every page is checked for structure when it is loaded (slot bounds, sizes). Before raw column reads, row offsets are checked against the table's fixed row size. | Original crafted page, and a second one that passes the structure check but holds a too-short row at the page end; debug and release |
| 4 | Hashing is seeded per process and mixes every block with a multiply. | 60,000 crafted keys: 18.4 s before, 0.008 s after, same as random keys. New unit test |
| 5 | `EXPLAIN` counts as a nesting level. The parser tracks how deep the tree it builds gets, including operator runs nested in each other, casts, `INTERSECT` and join chains, and stops at 2,000 levels. | 3,000,000 `EXPLAIN`s, 390 × 1,990 nested terms, 2,000,000 casts, 300,000 `INTERSECT`s, nested `UNION` and join runs: syntax error each. Long flat lists (20,000 `AND`s, `IN` items, `VALUES` rows) still run |
| 6 | Page numbers at or past the end of the file, or past 2^30, are refused before the page map is touched. Files cannot grow past 2^30 pages. | `alias`: immediate error for both cases |
| 7 | An unsupported page size in the control file is an error. | `ctl` |
| 8 | Log records are validated when read (kind, page count, page references, image bounds, body framing). A record that still does not fit its page, or leaves a malformed page, stops recovery with an error. | Six kinds of damaged record: six clean errors |
| 9 | A commit or rollback that fails releases the transaction's locks and stops the log; its changes stay invisible and the next open settles them. Nobody waits for such a transaction. | `stuck`: the second session answers; a row-level waiter gets an error instead of hanging; reopening recovers |
| 10 | Tree descents, leaf chains and long-value chains are bounded. | Self-pointing leaf: error instead of a hang. The other bounds are untested |
| 11 | A failed read of the log is an error, no longer the end of the log. | Not testable without fault injection |
| 12 | Identity values that would overflow give an error. | `sweep.sql` |
| 13 | Equal keys that all sit on the leaf being written are checked under that leaf's latch and the entry is added in place. Only runs that cross a leaf boundary take the exclusive path. | 80,000-row UPDATE with a primary key: 0.23 s before, 0.13 to 0.16 s after, level with a non-unique index. `unique.sql` comparison, stress test |
| 14 | Once the log has stopped, no page is written and no checkpoint completes. A checkpoint cannot slip in between a split failing and the log being stopped. | `failstop half`: checkpoint refused; after reopening the unlogged change is gone |
| 15 | A panic while a page is latched for writing stops the database before the latch opens. Statements are refused until it is reopened. | `failstop panic`: later statements get a clear error; reopening restores the page |
| 16 | The directory is synced after a database, relation file or log segment is created, and after segments are renamed or removed. | The Unix branch is compiled out on Windows: neither built nor run |
| 17 | The root's kind is read through a raw pointer. | By reading only |
| 19 | `USE` counts the session while holding the lock that `DROP DATABASE` checks under. | By reading only; the race was never reproduced |
| 21 | See finding 21. | Stress test: 15 of 15 runs clean, against 3 of 12 on the original engine |

**Behaviour that changed.** Rows from an unordered GROUP BY or hash join can come back in a different
order on each run. The control file is 8 bytes longer; both older and newer builds read either form.
A database whose log or pages show damage that used to be skipped or to panic now refuses to open
with a `Corrupt` error. After an internal failure, every statement is refused until the database is
reopened; before, reads carried on from memory that might be half changed.

**Still open.** Finding 18 (resource limits) needs a decision about the limit and how it is set.
Finding 20 (smaller performance notes) is untouched, as is the full scan in `identity_start`.
`Pin::read` and `Pin::write` still panic on a poisoned latch; statements no longer reach them after a
stop, but code that goes around the session (the GUI was not checked) could.

---

## 1. Relation ids are reused after a crash

- **Severity:** Critical (silent data loss and a database that no longer opens, after an ordinary crash)
- **Confidence:** High. **Confirmed by test** (`relid-1/2/3`, `relid-b1/b2`)
- **Where:** `src/db.rs:393` (`next_rel` after open), `src/db.rs:422-436` (`used` is computed but never raises `next_rel`),
  `src/db.rs:1118-1119` (`max_rel` only sees relations named in replayed WAL records), `src/db.rs:654-658` (`new_rel`),
  `src/storage/btree.rs:583-652` (`build` writes an index without WAL records), `src/db.rs:576-582` (`forget` deletes files)

`next_rel` is persisted only by a checkpoint. After a crash it is rebuilt as
`max(control.next_rel, highest relation id seen in the replayed log + 1)`. A relation whose file never got a
page-level WAL record since the last checkpoint is invisible to that calculation: an empty table, an index
built by `CREATE INDEX` (bulk build bypasses the log), or the new files of a `TRUNCATE`. The catalog knows the
id, and `load_catalog` even collects it into `used`, but does not use it to advance the counter.

Observed:

```
run 1:  CREATE TABLE a (...PRIMARY KEY...); INSERT 3 rows; CREATE INDEX a_v ON a (v)
        table a heap=rel 2, pk_a=rel 3, a_v=rel 4          <- process killed, no close
run 2:  CREATE TABLE b (x INT)   -> table b heap=rel 4     <- same file as index a_v
        DROP TABLE b             -> 00000004.rel deleted
run 3:  USE t -> ERROR [Corrupt] index file ...00000004.rel has no valid header
```

Second variant: `CREATE TABLE a (n BIGINT, m BIGINT)`, kill, reopen, `CREATE TABLE b (x BIGINT, y BIGINT);
INSERT INTO b VALUES (42, 43)`. Both tables report `heap=rel 2`, and `SELECT * FROM a` returns `42|43`.

**Fix direction:** in `load_catalog`, set `next_rel` above every id in `used` and above every `*.rel` file
present in the directory. Better, make the allocation itself durable (log a record when a relation file is
created, or persist a high-water mark ahead of use).

## 2. Empty, zeroed or missing catalog file makes `open` delete all data files

- **Severity:** Critical (one damaged 4 KB file turns into the loss of every table)
- **Confidence:** High. **Confirmed by test** (`cat-1`, then truncate or delete `t/00000001.rel`, then `open`)
- **Where:** `src/db.rs:376-379` (a missing catalog file is created empty), `src/db.rs:455-466` (every `.rel` not named
  by the catalog is deleted), `src/storage/page.rs:93-95` (an all-zero page counts as valid),
  `src/storage/buffer.rs:361-362` (a short read is zero-filled)

`load_catalog` treats "not referenced by the catalog" as "leftover of an uncommitted CREATE" and removes the
file. If the catalog heap is truncated, zeroed or missing, the catalog is simply empty, no error is raised,
and the cleanup removes everything.

Observed: a database with table `keep` (files `00000001`–`00000003.rel`). After truncating `00000001.rel`
to 0 bytes and reopening: `tables: []`, `files: ["00000001.rel"]`. Same result when the catalog file is
deleted.

**Fix direction:** opening must never create the catalog file (missing = corrupt). Do not delete on open
based on absence alone: delete only files whose creation or drop is recorded (log or a pending-delete
list), or move unknown files aside. Consider refusing zero pages inside the known length of a relation.

## 3. Crafted heap page reads memory outside the page

- **Severity:** High (out-of-bounds read in `unsafe` code: data of other tables is returned as query results; undefined behaviour)
- **Confidence:** High. **Confirmed by test** (`leak-1`, `leak-patch`, `leak-2`)
- **Where:** `src/storage/heap.rs:621-626` (fast path of `visible` takes `slot & 0xffff` as a tuple offset without checks),
  `src/storage/heap.rs:372-374`, `651-662`, `665-730`, `733-772` (raw pointer reads at `offset + column offset`), `912`

Slot offsets are 16-bit values read from the page. The scan fast path hands them to `filter` and `decode`,
which read through raw pointers with no bounds check. A page is at most 32 KB, so an offset can point up to
64 KB past the page start, into neighbouring buffer-pool frames or, for a frame near the end of the pool,
past the allocation. The statistics sampler uses a checked path and skips slots with bit 15 set
(`tuple_at`, `heap.rs:100-106`), so offsets ≥ 0x8000 pass it silently and reach the unchecked path.

Observed with a one-page table `evil (x BIGINT, y BIGINT)` holding eight rows `(1, 2)`, its slot offsets
rewritten to 34768..63448 and the CRC recomputed, next to a table `secret` filled with `0x4141414141414141`:

```
SELECT x, y FROM evil   (after secret was scanned)
    y = 0x0006414141414141, 0x0741414141414141, then 6 x 0x4141414141414141
```

All eight rows return bytes of `secret`; before `secret` was scanned the same query returned zeros.

**Fix direction:** validate page structure once when a page is read into the pool (every slot's
`offset + length` inside the page, offset above the slot array, tuple at least header-sized for the
table's layout), or bounds-check in `visible`. After that the raw reads are sound.

## 4. Unkeyed, trivially collided hash functions

- **Severity:** High (denial of service by anyone who can supply data or literals)
- **Confidence:** High. **Confirmed by test** (`hash`, release build)
- **Where:** `src/util.rs:149-162` (`hash_bytes`), `src/util.rs:141-147`, `src/exec/agg.rs:299-319` (linear probing,
  full key compare on equal hash), `src/exec/join.rs:17-31`

`hash_bytes` folds 8-byte blocks with `h = mix(h ^ block, K0)` using fixed public constants. Choosing a
block equal to the current state makes the state 0, and `mix(0, k) = 0`. So for any 8 bytes `A`, the
16-byte string `A || state_after(A)` hashes to 0. About one candidate in 3,000 is printable ASCII; the
probe generates 60,000 such strings in well under a second.

Observed (release build, 16-byte distinct keys):

| Rows | Query | Random keys | Colliding keys |
|---|---|---|---|
| 20,000 | `GROUP BY s` | 0.005 s | 2.2 s |
| 20,000 | self-join on `s` | 0.003 s | 4.8 s |
| 60,000 | `GROUP BY s` | 0.009 s | 18.4 s |
| 60,000 | self-join on `s` | 0.006 s | 9.8 s |

Cost grows with the square of the row count; a few hundred thousand rows pin a core for hours.

**Fix direction:** seed the hash per process (or per hash table) from OS randomness and use a
construction without a zero fixed point (wyhash/rapidhash style with secret, or SipHash-1-3 for strings).

## 5. SQL can overflow the stack and abort the process

- **Severity:** High (any session can kill the whole process; `catch_unwind` does not catch a stack overflow)
- **Confidence:** High. **Confirmed by test** (`explain`, `deepexpr`, release build, 64 MB stack as in `session::STACK`)
- **Where:** `src/sql/parser.rs:325-326` (`EXPLAIN` recurses into `statement()` without the depth guard),
  `src/sql/parser.rs:177-185` and `830-867` (nesting is limited to 400 and chains to 2000, but the limits multiply)

Two separate ways:

1. `EXPLAIN EXPLAIN EXPLAIN ... SELECT 1`. 30,000 repetitions still return a clean error; 60,000
   (480 KB of SQL) abort with `thread has overflowed its stack`.
2. A parenthesised expression as the *left* operand of a long chain, repeated: `((((1+1+…)+1+…)+1+…)`.
   Each of up to 400 nesting levels adds up to 2000 levels of left-deep tree, so the `Expr` tree can be
   800,000 deep while the parser's own recursion stays within its limit. 25 levels × 1990 terms
   (about 100 KB of SQL) abort the process; 10 × 1990 still work.

**Fix direction:** route `EXPLAIN` through `nested` (or reject `EXPLAIN EXPLAIN`). Track the depth of the
tree being built rather than the parser's recursion depth, and cap it at a value the binder and evaluator
can handle; or cap total nodes per statement.

## 6. Page numbers ≥ 2^30 alias in the page map and `pin` never returns

- **Severity:** Medium (hang with an I/O stripe lock held; needs a damaged page pointer)
- **Confidence:** High. **Confirmed by test** (`alias`, through the public buffer-pool API)
- **Where:** `src/storage/buffer.rs:75-80` (`p / (FAN*FAN) % FAN` wraps), `src/storage/buffer.rs:342-352` (loop assumes a
  non-matching frame is "being evicted"), `src/storage/buffer.rs:361-364` (no check against the file length)

The radix map covers 1024³ pages, but page numbers are `u32`. Page `P` and page `P + 2^30` share a slot.
If `P` is cached, pinning `P + 2^30` finds a frame with the wrong tag, yields, and retries forever.
Observed: with page 0 cached, `pool.read(rel, 1073741824)` was still spinning after 5 s; the control run
with page 5 (also past the end of the file) returned at once.

The control run shows a second problem: reading a page past the end of the file succeeds and returns a
valid empty page. A damaged child, sibling or overflow pointer is therefore not detected.

**Fix direction:** in `pin`, return `Corrupt` when `pno >= rel.npages()`; assert `pno < FAN³` in `PageMap::get`.

## 7. Control file `page_size` is not validated on open

- **Severity:** Medium (panic on open; no memory unsafety seen)
- **Confidence:** High. **Confirmed by test** (`ctl D 0`, `open D`)
- **Where:** `src/db.rs:271-288` (`Control::read`), `src/db.rs:366-369`

Only `Database::create` checks the page size. With `page_size = 0` and a valid CRC, opening panics:
`db.rs:369:39: attempt to divide by zero`. With 64 the open failed cleanly on a checksum mismatch, but
that is luck rather than a check; other values reach the buffer pool and page code with sizes they were
not written for.

**Fix direction:** accept only 4096, 8192, 16384, 32768 in `Control::read`, else `Corrupt`.

## 8. WAL replay trusts record contents

- **Severity:** Medium (database cannot be opened; panics in safe code)
- **Confidence:** High for the tested case, Medium for the others. **Confirmed by test** for one case (`wal`, `open`)
- **Where:** `src/db.rs:1108` (`r.pages[0]`), `src/db.rs:1128` (`p.pno + 1`), `src/db.rs:1120-1126` (creates a file for any
  relation id in the log), `src/db.rs:393` (`max_rel + 1`), `src/storage/wal.rs:433-447` (page count, image bounds:
  `self.page_size - hi` and the slice at 442-443 are unchecked), redo routines in `heap.rs:168-184` and `btree.rs:96-109`

Observed: one 26-byte `HeapInsert` record with zero page references and a correct CRC, appended at the
end of the log, makes every open panic at `db.rs:1108:33: index out of bounds`. By inspection, a page
number of `u32::MAX` overflows at 1128, an image with `hi > page_size` underflows at `wal.rs:442`, and a
huge page number extends the relation's page count so later scans walk billions of empty pages.

**Fix direction:** validate in `WalReader::next` (page count per record kind, `lo <= hi <= page_size`,
record length covers what it claims) and return `Corrupt` from replay instead of indexing.

## 9. A failed COMMIT or ROLLBACK leaks the transaction

- **Severity:** Medium (other sessions hang forever instead of getting an error)
- **Confidence:** High. **Confirmed by test** (`stuck`)
- **Where:** `src/db.rs:536-545` and `563-570` (`?` returns before `txns.finish`), `src/session.rs:251, 257, 263, 276`

When `wal.log` or `wal.flush` fails inside `commit`, or undo fails inside `rollback`, the `Txn` is
dropped without `finish`. Its id stays in the active set (which also pins the vacuum horizon) and its
table locks stay held.

Observed: `BEGIN; TRUNCATE TABLE t1`, then the WAL is marked failed (what any log write or sync error
does), then `COMMIT` returns `ERROR [Io] the write-ahead log failed earlier`. A second session's
`SELECT COUNT(*) FROM t1` had no answer after 5 s. With an `INSERT` instead of the `TRUNCATE` the second
session is not blocked (it reads past the uncommitted rows), so the hang needs a statement that takes an
exclusive table lock.

**Fix direction:** release locks and leave the active set on every exit path (a guard on `Txn`), and make
lock waits fail once the WAL is marked failed.

## 10. Pointer cycles in damaged files loop forever

- **Severity:** Medium (hang; in one path unbounded memory growth during open)
- **Confidence:** High for the tested case, Medium for the others. **Confirmed by test** for the leaf chain (`cycle-1/patch/2`)
- **Where:** `src/storage/btree.rs:786-796` (forward scan follows `next`), `src/storage/btree.rs:228-238` (`find_leaf` follows
  child pointers with no level check), `src/storage/heap.rs:479-492` (`read_long`), `src/storage/heap.rs:917-926` (`chunks_of`
  pushes to `out` on every step; called from `load_catalog` at `db.rs:448`)

Observed: the last leaf of a primary-key index had its next-leaf pointer set to its own page number (CRC
recomputed). `SELECT COUNT(*) FROM big WHERE id >= 4990`, which returned 10 before, had no answer after 8 s.

**Fix direction:** bound each walk by the relation's page count; in `find_leaf` require the level to
decrease; in leaf chains check that the next page's `prev` points back.

## 11. A read error during recovery is treated as the end of the log

- **Severity:** Medium (committed transactions discarded after a transient I/O error)
- **Confidence:** Medium. By inspection; I had no way to inject a read error.
- **Where:** `src/storage/wal.rs:408` (`read_at(...).unwrap_or(0)`), `src/storage/wal.rs:400-401` (open error = end),
  `src/db.rs:1155` and `src/storage/wal.rs:328-340` (the log is then cut at that point and later segments removed)

`WalReader::need` cannot tell "nothing more to read" from "the read failed". Recovery then truncates the
log at the position it reached, which permanently removes the records it could not read.

**Fix direction:** make the reader return `Result` and fail the open on I/O errors; truncate only after
an invalid record was actually read.

## 12. Identity column overflow

- **Severity:** Low. **Confidence:** High. **Confirmed by test** (`sql D sweep.sql`, debug and release)
- **Where:** `src/exec/dml.rs:98` (`saturating_add`), `src/exec/dml.rs:103-104` (`fetch_add` wraps; `first + n` overflows)

After `INSERT INTO idt (id, v) VALUES (9223372036854775807, 1)`, the next insert without an id fails with
an internal error (debug: `attempt to add with overflow`; release: `index out of bounds` at
`heap.rs:439`). The counter has advanced anyway, so the insert after that succeeds with ids
`-9223372036854775808` and `-9223372036854775807`. A `SMALLINT` identity fails cleanly with an out-of-range error.

Related performance note: `identity_start` (`dml.rs:56-77`) scans the whole heap on the first insert into
each identity table after every restart.

**Fix direction:** `checked_add` with an "identity values exhausted" error; read the start value from an
index when one exists, or persist it.

## 13. Unique-index maintenance on UPDATE takes the exclusive tree lock per row

- **Severity:** Low (performance and concurrency). **Confidence:** High. **Confirmed by measurement** (`update`, release)
- **Where:** `src/storage/btree.rs:286-308` (equal key nearby → `lookup` + `insert_split`), `src/storage/btree.rs:349-356`
  (exclusive tree lock, one WAL record per entry), `src/exec/dml.rs:218-229` (UPDATE removes all rows, then stores all)

An UPDATE writes a new version of every row, so every unique index receives an entry whose key already
exists (the old version). That always takes the slow path: release the leaf, look the key up again, then
insert under the exclusive tree lock, one entry at a time.

| 80,000 rows, `UPDATE t SET v = v + 1` | Time |
|---|---|
| no index | 0.025 s |
| non-unique index on `id` | 0.097 s |
| primary key on `id` | 0.231 s |

The cost is linear (2.4× a non-unique index), but for the whole statement readers of that index are
shut out once per row.

**Fix direction:** when the equal keys sit on the same leaf, check them under the leaf latch already held
and insert in place; fall back to the exclusive path only when the run of equal keys crosses a leaf.

## 14. A failed WAL does not stop page write-out or checkpoints

- **Severity:** Medium if it happens (durable index corruption). **Confidence:** Low. By inspection; not reproduced.
- **Where:** `src/storage/btree.rs:349-353` (comment promises reopen restores a consistent state), `src/storage/wal.rs:286-289`
  (`flush` returns early without looking at the failed flag), `src/storage/buffer.rs:430-438` and `456-519`, `src/db.rs:889-912`, `1074`

After a failed split, pages changed in memory but not logged keep their old LSN. Eviction and
checkpoints call `wal.flush(page lsn)`, which succeeds on the fast path because that LSN is already
durable, so such a page can reach the data file. If no full-page image of it exists after the last
checkpoint, recovery has nothing to repair it with. Whether those pages are ever marked dirty decides
if this can happen; I did not establish that.

**Fix direction:** check the failed flag in `take_frame`, `flush_all` and `checkpoint`, and skip the
checkpoint in `close` when it is set.

## 15. A caught panic can leave poisoned latches and half-changed pages

- **Severity:** Low. **Confidence:** Medium. By inspection.
- **Where:** `src/session.rs:237` (`catch_unwind`), `src/storage/buffer.rs:191, 196, 490` (`.unwrap()` on frame latches),
  the many `lock().unwrap()` calls on shared mutexes

A panic while a page write latch is held poisons that frame's `RwLock`; every later access to the page
panics until restart, including the checkpoint. The page may also be half-modified and unlogged, which
the statement rollback cannot undo. The same applies to shared mutexes (transaction manager, file map).

**Fix direction:** after a panic caught while a writer was active, mark the WAL failed and require a
reopen (fail-stop), rather than continuing.

## 16. No directory sync after creating or renaming files (Unix)

- **Severity:** Medium on Unix. **Confidence:** Medium. By inspection; not testable on Windows.
- **Where:** `src/storage/wal.rs:258-263` (new segment), `src/storage/wal.rs:319` (recycle by rename), `src/storage/buffer.rs:95-108`
  (new relation file), `src/db.rs:347-355` (new database)

On POSIX file systems a new or renamed file is durable only after its directory is synced. After power
loss a WAL segment holding acknowledged commits, or a new relation file, can be missing.

**Fix direction:** `File::open(dir)?.sync_all()` after create and rename, under `cfg(unix)`.

## 17. `find_leaf` reads a leaf root without a latch

- **Severity:** Low. **Confidence:** Medium. By inspection.
- **Where:** `src/storage/btree.rs:231-234`

Inner nodes are immutable under the shared tree lock, as the module comment says. But while the root is
still a leaf, `find_leaf` creates a `&[u8]` over it without a latch while an inserter may hold `&mut [u8]`
to the same bytes. Only the `kind` field is read and it does not change, so nothing goes wrong in
practice; by Rust's aliasing rules it is still undefined behaviour.

**Fix direction:** read the kind through a raw pointer, or keep the root's level in the tree header.

## 18. No per-statement resource limits

- **Severity:** Low (denial of service by a SQL user). **Confidence:** High. By inspection.
- **Where:** `src/exec/mod.rs:195-202` (one OS thread per worker per pipeline run, 16 MB stacks), `collect` in `src/exec/mod.rs`
  (results fully materialised), `generate_series` (`src/exec/mod.rs:270-288`), `REPEAT` up to 256 MB per value (`src/exec/expr.rs:1111`)

A single statement can allocate without bound (`generate_series` over a huge range joined or sorted, a
cross join, `REPEAT` per row). Each parallel pipeline also creates and joins fresh threads, which costs
time on short queries and multiplies with the number of sessions.

**Fix direction:** a memory budget per statement checked in the allocating operators; a shared worker pool.

## 19. `DROP DATABASE` can race with `USE`

- **Severity:** Low. **Confidence:** Medium. By inspection.
- **Where:** `src/session.rs:87-89` (handle fetched, then `sessions` incremented), `src/engine.rs:88-101`

Between `engine.database(name)` and `sessions.fetch_add`, another session's `DROP DATABASE` sees zero
sessions, closes the database and deletes its directory. The first session then holds a closed database.

**Fix direction:** increment the session count while holding the engine's `open` lock.

## 20. Smaller performance notes

By inspection, not measured.

- `src/txn.rs:179-181`: `is_active` takes the global transaction mutex on every call; it is called per row on write conflicts and unique checks.
- `src/storage/heap.rs:463-477`: `write_long` writes one WAL record per overflow chunk; a 1 MB value becomes hundreds of records.
- `src/exec/dml.rs:218-229`: UPDATE rewrites all index entries even when no indexed column changed (see the table in finding 13: 4× for one extra index).

## 21. A unique check can take a rolled-back delete for a committed one

Found while testing the fix for finding 13. Present in `880905d`.

- **Severity:** High (duplicate primary keys, no attacker needed). **Confidence:** High. **Confirmed by test** (`race`)
- **Where:** `src/storage/heap.rs:855-871` (`state`), used by `key_state` in `src/db.rs:153-167`

`state` reads a row's insert and delete marks under the page latch, releases the latch, and then asks
the transaction manager whether the deleting transaction is still active. "Not active" is taken to
mean "committed". If that transaction rolls back in between, it has removed its mark from the page and
left the active set, so the answer is "not active" and the row, which is live again, is treated as
deleted. The insert goes ahead and the table holds two rows with the same key.

Eight sessions inserting, updating and replacing the same 3,000 primary keys, on the original engine:
in 9 of 12 runs an `INSERT` succeeded for a key that already had a row, and 4 of those runs ended with
3,001 rows for 3,000 distinct keys. Later statements then fail in confusing ways (`UPDATE ... SET v = v + 1`
reports a duplicate key).

**Fix:** keep the page latched until the verdict is in. A rollback has to take that latch to remove its
mark, so while it is held a mark of an inactive transaction can only mean a commit. `heap.delete`
already worked this way.

---

## Checked, no issue found

- **Catalog injection** through names or defaults: the lexer rejects control characters in quoted identifiers (`src/sql/lexer.rs:78`) and DEFAULT text rejects the record separators (`src/sql/parser.rs:402-409`).
- **Edge-case arithmetic and functions** (`sweep.sql`, 60 statements, debug and release): `i64::MIN / -1`, `ABS`, negation, `SUM` overflow, `ROUND` with extreme digits, `SUBSTRING`/`LEFT`/`RIGHT` with extreme arguments and multi-byte text, `REPEAT` size, date arithmetic out of range, `generate_series` at the `i64` limits and with step 0, `LIMIT`/`OFFSET` extremes all return a value or a clean error. The identity case in finding 12 was the only panic.
- **MVCC visibility, vacuum horizon and rollback order**: undo happens before the transaction leaves the active set, so "not active means committed" holds.
- **Full-page images**: the first record for a page after the redo point always carries an image or an init, so torn pages are repaired.
- **WAL-before-data**: eviction and checkpoint flush the log up to the page LSN first (but see finding 14 for the failed-log case).
- **Segment recycling**: stale content in a renamed segment cannot be replayed, because each record carries its own position.
- **Key encoding** is order-preserving and prefix-free; the join planner's relation set (`u128`) cannot overflow because the binder caps a query at 100 relations.
- **DML reads its targets before changing them**, so an UPDATE cannot see its own new rows.
- **Deadlock detection** in the lock manager and the statement-level retry looked correct on reading.
- **Latch order**: table page latches never leave `src/storage/heap.rs`, and that file never touches an index, so an index page can be held while a table page is read.

## Not covered

`src/gui`, most of `src/bind.rs`, concurrency stress beyond the one test in finding 21 (other races
were looked for by reading only), power-loss
behaviour beyond process kill, Unix-specific paths, and performance of the scan and join operators
themselves beyond the items above.
