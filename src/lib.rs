//! DataArc: a relational database engine written from scratch.
//!
//! Layers, bottom to top:
//! `storage` (pages, buffer pool, log, heaps, B-trees), `txn` (snapshots, locks),
//! `db` (catalog, recovery, vacuum), `ddl` (tables and views), `sql` (parser), `bind` and `plan` (names, types,
//! optimizer), `exec` (vectorized operators), `session` (the client's view).

pub mod bind;
pub mod db;
pub mod ddl;
pub mod engine;
pub mod exec;
pub mod par;
pub mod plan;
pub mod session;
pub mod sql;
pub mod stats;
pub mod storage;
pub mod txn;
pub mod types;
pub mod util;
