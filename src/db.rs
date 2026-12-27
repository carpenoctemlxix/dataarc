//! One database: catalog, transactions over tables, checkpoints, recovery and vacuum.

use crate::storage::btree::{self, BTree, Entries, InsertStop, KeyState};
use crate::storage::buffer::{read_at, tag_of, write_at, BufferPool, RelFile};
use crate::storage::heap::{self, Heap, RowLayout, RowState, Store, Tid, Writer};
use crate::storage::page;
use crate::storage::wal::{self, Rec, Wal, WalReader, SEGMENT};
use crate::txn::*;
use crate::types::*;
use crate::util::*;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

// ---------------------------------------------------------------- definitions

#[derive(Clone, Debug)]
pub struct ColumnDef {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    pub identity: bool,
    /// SQL text of the default expression.
    pub default: Option<String>,
}
#[derive(Clone, Debug)]
pub struct IndexDef {
    pub name: String,
    pub rel: u32,
    pub cols: Vec<usize>,
    pub unique: bool,
    pub primary: bool,
}
#[derive(Clone, Debug)]
pub struct TableDef {
    pub name: String,
    pub rel: u32,
    pub cols: Vec<ColumnDef>,
    pub indexes: Vec<IndexDef>,
}

const FS: char = '\x1f';
const RS: char = '\x1e';

pub fn parse_type(s: &str) -> Option<DataType> {
    Some(match s {
        "BOOLEAN" => DataType::Bool,
        "SMALLINT" => DataType::SmallInt,
        "INT" => DataType::Int,
        "BIGINT" => DataType::BigInt,
        "FLOAT" => DataType::Float,
        "TEXT" => DataType::Text(None),
        "DATE" => DataType::Date,
        "TIMESTAMP" => DataType::Timestamp,
        _ => DataType::Text(Some(s.strip_prefix("VARCHAR(")?.strip_suffix(')')?.parse().ok()?)),
    })
}

impl TableDef {
    fn encode(&self) -> String {
        let mut s = format!("T{FS}{}{FS}{}", self.name, self.rel);
        for c in &self.cols {
            s += &format!("{RS}C{FS}{}{FS}{}{FS}{}{FS}{}", c.name, c.ty.name(), c.not_null as u8, c.identity as u8);
            if let Some(d) = &c.default {
                s += &format!("{FS}{d}");
            }
        }
        for i in &self.indexes {
            let cols: Vec<String> = i.cols.iter().map(|c| c.to_string()).collect();
            s += &format!("{RS}I{FS}{}{FS}{}{FS}{}{FS}{}{FS}{}", i.name, i.rel, i.unique as u8, i.primary as u8, cols.join(","));
        }
        s
    }
    fn decode(s: &str) -> Option<TableDef> {
        let mut t = TableDef { name: String::new(), rel: 0, cols: vec![], indexes: vec![] };
        for r in s.split(RS) {
            let f: Vec<&str> = r.split(FS).collect();
            match *f.first()? {
                "T" => {
                    t.name = f.get(1)?.to_string();
                    t.rel = f.get(2)?.parse().ok()?;
                }
                "C" => t.cols.push(ColumnDef {
                    name: f.get(1)?.to_string(),
                    ty: parse_type(f.get(2)?)?,
                    not_null: *f.get(3)? == "1",
                    identity: *f.get(4)? == "1",
                    default: f.get(5).map(|s| s.to_string()),
                }),
                "I" => t.indexes.push(IndexDef {
                    name: f.get(1)?.to_string(),
                    rel: f.get(2)?.parse().ok()?,
                    unique: *f.get(3)? == "1",
                    primary: *f.get(4)? == "1",
                    cols: f.get(5)?.split(',').map(|c| c.parse().ok()).collect::<Option<_>>()?,
                }),
                _ => return None,
            }
        }
        Some(t)
    }
    pub fn col(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.name.eq_ignore_ascii_case(name))
    }
}

pub struct Index {
    pub def: IndexDef,
    pub tree: BTree,
}

/// State that outlives a single version of the definition.
#[derive(Default)]
pub struct Shared {
    pub stats: Mutex<Option<Arc<crate::stats::Stats>>>,
    /// Next identity value; 0 until first needed.
    pub identity: AtomicI64,
    vacuuming: Mutex<()>,
}

pub struct Table {
    pub def: TableDef,
    pub heap: Arc<Heap>,
    pub indexes: Vec<Arc<Index>>,
    pub shared: Arc<Shared>,
    /// Row in the system catalog describing this version.
    cat_tid: Tid,
}

impl Table {
    /// Builds index entries for the rows of a batch holding every table column.
    pub fn entries(&self, ix: &Index, cols: &[Arc<ColVec>], tids: &[Tid]) -> Result<Entries> {
        let max = BTree::max_key(self.heap.store.pool.page_size);
        let mut e = Entries::default();
        e.buf.reserve(tids.len() * 16);
        for (i, &t) in tids.iter().enumerate() {
            let start = e.buf.len();
            let mut has_null = false;
            for &c in &ix.def.cols {
                has_null |= cols[c].is_null(i);
                encode_key(&mut e.buf, &cols[c], i);
            }
            if e.buf.len() - start > max {
                return err!(Data, "value too long for index \"{}\": keys are limited to {max} bytes", ix.def.name);
            }
            e.finish(t, has_null);
        }
        Ok(e)
    }

    fn key_state(&self, ix: &Index, t: Tid, key: &[u8], own: u64) -> Result<KeyState> {
        let st = self.heap.state(t, own)?;
        if matches!(st, RowState::Gone) {
            return Ok(KeyState::Free);
        }
        // Vacuum may have reused the slot since the index was read. Compare the key itself.
        let Ok(cols) = self.heap.read_versions(&[t], &ix.def.cols) else { return Ok(KeyState::Free) };
        let mut k = Vec::with_capacity(key.len());
        cols.iter().for_each(|c| encode_key(&mut k, c, 0));
        Ok(match st {
            _ if k != key => KeyState::Free,
            RowState::Pending(x) => KeyState::Pending(x),
            _ => KeyState::Taken,
        })
    }

    /// Adds inserted rows to all indexes, waiting for rival transactions where a unique
    /// key depends on their outcome.
    pub fn index_rows(&self, db: &Database, txn: &Txn, cols: &[Arc<ColVec>], tids: &[Tid], cancel: &AtomicBool) -> Result<()> {
        let own = txn.xid();
        for ix in &self.indexes {
            let mut e = self.entries(ix, cols, tids)?;
            e.sort();
            let check = |t: Tid, k: &[u8]| self.key_state(ix, t, k, own);
            let mut from = 0;
            loop {
                match ix.tree.insert(&e, from, if ix.def.unique { Some(&check) } else { None })? {
                    None => break,
                    Some((at, InsertStop::Pending(x))) => {
                        db.store.txns.wait_for(txn.owner, x, cancel)?;
                        from = at;
                    }
                    Some((_, InsertStop::Duplicate(t))) => {
                        let row = tids.iter().position(|x| *x == t).unwrap_or(0);
                        return Err(self.duplicate_error(ix, cols, row));
                    }
                }
            }
        }
        Ok(())
    }

    fn duplicate_error(&self, ix: &Index, cols: &[Arc<ColVec>], row: usize) -> Error {
        let names: Vec<&str> = ix.def.cols.iter().map(|&c| &self.def.cols[c].name[..]).collect();
        let vals: Vec<String> = ix.def.cols.iter().map(|&c| cols[c].get(row).display(self.def.cols[c].ty)).collect();
        let what = if ix.def.primary { "primary key" } else { "unique index" };
        Error::new(
            ErrKind::Constraint,
            format!(
                "duplicate key: ({}) = ({}) already exists in table \"{}\" ({what} \"{}\")",
                names.join(", "),
                vals.join(", "),
                self.def.name,
                ix.def.name
            ),
        )
    }

    pub fn est_rows(&self) -> f64 {
        match &*self.shared.stats.lock().unwrap() {
            Some(s) => s.rows,
            None => self.heap.rel.npages() as f64 * 50.0,
        }
    }
}

// ---------------------------------------------------------------- transactions

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Isolation {
    /// Each statement sees everything committed before it started.
    ReadCommitted,
    /// The whole transaction works on one snapshot; write conflicts abort it.
    Snapshot,
}

struct Savepoint {
    name: String,
    mark: usize,
    overlay: FastMap<String, Option<Arc<Table>>>,
    dropped: usize,
}

pub struct Txn {
    pub owner: u64,
    pub isolation: Isolation,
    pub writer: Option<Writer>,
    pub snap: Option<SnapGuard>,
    locks: Vec<(String, LockMode)>,
    /// Uncommitted schema changes, visible only here. None marks a dropped table.
    overlay: FastMap<String, Option<Arc<Table>>>,
    created: Vec<Arc<RelFile>>,
    dropped: Vec<Arc<RelFile>>,
    savepoints: Vec<Savepoint>,
}
impl Txn {
    pub fn xid(&self) -> u64 {
        self.writer.as_ref().map_or(0, |w| w.active.xid)
    }
    pub fn mark(&self) -> usize {
        self.writer.as_ref().map_or(0, |w| w.undo.mark())
    }
}

// ---------------------------------------------------------------- control file

#[derive(Clone, Copy, Debug)]
struct Control {
    seq: u64,
    page_size: u32,
    next_rel: u32,
    redo: u64,
    undo: u64,
    next_xid: u64,
    /// Length of the catalog file in pages at the checkpoint; 0 if not recorded. The file
    /// never shrinks, so finding it shorter means it was damaged.
    cat_pages: u32,
}
const MAGIC: u64 = 0x3130_4352_4154_4144; // "DATARC01"

impl Control {
    fn read(f: &File) -> Option<Control> {
        (0..2)
            .filter_map(|i| {
                let mut b = [0u8; 64];
                let n = read_at(f, &mut b, i * 4096).ok()?;
                if n < 56 || r64(&b, 0) != MAGIC || r32(&b, 48) != crc32c(0, &b[..48]) {
                    return None;
                }
                // Files written by earlier versions end after the first checksum.
                let cat_pages = if n == 64 && r32(&b, 60) == crc32c(0, &b[..60]) { r32(&b, 56) } else { 0 };
                Some(Control {
                    seq: r64(&b, 8),
                    page_size: r32(&b, 16),
                    next_rel: r32(&b, 20),
                    redo: r64(&b, 24),
                    undo: r64(&b, 32),
                    next_xid: r64(&b, 40),
                    cat_pages,
                })
            })
            .max_by_key(|c| c.seq)
    }
    /// Alternates between two slots, so a torn write leaves the previous state intact.
    fn write(&self, f: &File) -> Result<()> {
        let mut b = [0u8; 64];
        w64(&mut b, 0, MAGIC);
        w64(&mut b, 8, self.seq);
        w32(&mut b, 16, self.page_size);
        w32(&mut b, 20, self.next_rel);
        w64(&mut b, 24, self.redo);
        w64(&mut b, 32, self.undo);
        w64(&mut b, 40, self.next_xid);
        let c = crc32c(0, &b[..48]);
        w32(&mut b, 48, c);
        w32(&mut b, 56, self.cat_pages);
        let c = crc32c(0, &b[..60]);
        w32(&mut b, 60, c);
        write_at(f, &b, self.seq % 2 * 4096)?;
        f.sync_all()?;
        Ok(())
    }
}

// ---------------------------------------------------------------- database

/// The heap that stores table definitions.
const CATALOG_REL: u32 = 1;
const PAGE_SIZES: [usize; 4] = [4096, 8192, 16384, 32768];

pub struct Database {
    pub name: String,
    pub dir: PathBuf,
    pub store: Arc<Store>,
    catalog: RwLock<FastMap<String, Arc<Table>>>,
    cat_heap: Arc<Heap>,
    files: Mutex<FastMap<u32, Arc<RelFile>>>,
    next_rel: AtomicU32,
    control: Mutex<Control>,
    control_file: File,
    _lock: File,
    stop: AtomicBool,
    /// Tables waiting for vacuum.
    queue: Mutex<Vec<String>>,
    wake: Condvar,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub vacuums: AtomicU64,
    pub checkpoints: AtomicU64,
    /// Sessions currently using this database.
    pub sessions: AtomicUsize,
}

pub struct Options {
    pub page_size: usize,
    pub pool_bytes: usize,
    /// Checkpoint after this much log.
    pub checkpoint_bytes: u64,
}
impl Default for Options {
    fn default() -> Options {
        Options { page_size: 8192, pool_bytes: 512 << 20, checkpoint_bytes: 256 << 20 }
    }
}

impl Database {
    pub fn create(dir: &Path, page_size: usize) -> Result<()> {
        if !PAGE_SIZES.contains(&page_size) {
            return err!(Data, "page size must be 4096, 8192, 16384 or 32768");
        }
        std::fs::create_dir_all(dir)?;
        let f = OpenOptions::new().write(true).create(true).truncate(true).open(dir.join("control"))?;
        // The log starts past zero, so a zeroed page always looks older than any checkpoint.
        Control { seq: 1, page_size: page_size as u32, next_rel: 2, redo: SEGMENT, undo: SEGMENT, next_xid: 1, cat_pages: 0 }.write(&f)?;
        sync_dir(dir)?;
        if let Some(up) = dir.parent() {
            sync_dir(up)?;
        }
        Ok(())
    }

    pub fn open(name: &str, dir: &Path, opt: &Options) -> Result<Arc<Database>> {
        let lock = OpenOptions::new().write(true).create(true).truncate(false).open(dir.join("lock"))?;
        if lock.try_lock().is_err() {
            return err!(Io, "database \"{name}\" is in use by another process");
        }
        let control_file = OpenOptions::new().read(true).write(true).open(dir.join("control"))?;
        let Some(ctl) = Control::read(&control_file) else {
            return err!(Corrupt, "database \"{name}\" has no valid control file");
        };
        let ps = ctl.page_size as usize;
        if !PAGE_SIZES.contains(&ps) {
            return err!(Corrupt, "the control file of database \"{name}\" names an unsupported page size ({ps})");
        }
        // The catalog decides which files belong to the database, so a catalog that went
        // missing or lost its end must stop the open before anything is cleaned up.
        let cat_path = dir.join(format!("{CATALOG_REL:08}.rel"));
        match std::fs::metadata(&cat_path) {
            Ok(m) if m.len() / (ps as u64) < ctl.cat_pages as u64 => {
                return err!(
                    Corrupt,
                    "the catalog of database \"{name}\" is damaged: {} holds {} pages, the last checkpoint recorded {}",
                    cat_path.display(),
                    m.len() / ps as u64,
                    ctl.cat_pages
                );
            }
            Ok(_) => {}
            // Only a database that was never opened has no catalog file yet.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && ctl.seq > 1 => {
                return err!(Corrupt, "the catalog of database \"{name}\" is missing: {} does not exist", cat_path.display());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let wal = Wal::open(dir, ctl.redo, ctl.redo);
        let store = Arc::new(Store {
            pool: BufferPool::new(ps, opt.pool_bytes / ps, wal.clone()),
            wal,
            txns: TxnMgr::new(ctl.next_xid),
        });
        let mut files: FastMap<u32, Arc<RelFile>> = Default::default();
        let (store, max_rel) = recover(dir, store, &ctl, &mut files)?;

        let cat_rel = match files.get(&CATALOG_REL) {
            Some(r) => r.clone(),
            None => RelFile::open(dir, CATALOG_REL, ps)?,
        };
        files.insert(CATALOG_REL, cat_rel.clone());
        let cat_heap = Arc::new(Heap::new(
            store.clone(),
            cat_rel,
            RowLayout::new(&[(DataType::BigInt, false), (DataType::Text(None), false)]),
        ));
        let db = Database {
            name: name.to_string(),
            dir: dir.to_path_buf(),
            store,
            catalog: Default::default(),
            cat_heap,
            files: Mutex::new(files),
            next_rel: AtomicU32::new(ctl.next_rel.max(max_rel.saturating_add(1))),
            control: Mutex::new(ctl),
            control_file,
            _lock: lock,
            stop: AtomicBool::new(false),
            queue: Mutex::new(Vec::new()),
            wake: Condvar::new(),
            worker: Mutex::new(None),
            vacuums: AtomicU64::new(0),
            checkpoints: AtomicU64::new(0),
            sessions: AtomicUsize::new(0),
        };
        db.load_catalog()?;
        db.checkpoint()?;
        let db = Arc::new(db);
        let (weak, limit) = (Arc::downgrade(&db), opt.checkpoint_bytes);
        *db.worker.lock().unwrap() = Some(std::thread::spawn(move || {
            while let Some(db) = weak.upgrade() {
                if !db.maintain(limit) {
                    break;
                }
            }
        }));
        Ok(db)
    }

    fn load_catalog(&self) -> Result<()> {
        let snap = self.store.txns.snapshot(None);
        let mut map: FastMap<String, Arc<Table>> = Default::default();
        let mut used: FastSet<u32> = [CATALOG_REL].into_iter().collect();
        let (mut offs, mut slots) = (Vec::new(), Vec::new());
        // Pages the last checkpoint wrote must still hold something.
        let recorded = self.control.lock().unwrap().cat_pages;
        let mut blank = 0;
        for pno in 0..self.cat_heap.rel.npages() {
            let mut defs = ColVec::new(Phys::Str);
            self.cat_heap.with_page(pno, |p| {
                if pno < recorded && page::kind(p) == page::K_EMPTY {
                    blank += 1;
                }
                Heap::visible(p, &snap.snap, &mut offs, Some(&mut slots));
                self.cat_heap.decode(p, &offs, 1, &mut defs)
            })?;
            for (i, s) in slots.iter().enumerate() {
                let Value::Str(text) = defs.get(i) else { continue };
                let Some(def) = TableDef::decode(&text) else {
                    return err!(Corrupt, "damaged catalog entry in database \"{}\"", self.name);
                };
                used.insert(def.rel);
                used.extend(def.indexes.iter().map(|i| i.rel));
                let t = self.open_table(def, heap::tid(pno, *s as usize), None, true)?;
                map.insert(t.def.name.to_lowercase(), Arc::new(t));
            }
        }
        if recorded > 0 && blank == recorded {
            return err!(Corrupt, "the catalog of database \"{}\" is damaged: every page of it is blank", self.name);
        }
        *self.catalog.write().unwrap() = map;
        drop(snap);
        // Rows of old definitions. Nothing else runs yet, so they can go right away.
        for pno in 0..self.cat_heap.rel.npages() {
            if let Ok(tids) = self.cat_heap.find_dead(pno, self.store.txns.horizon(), &mut Vec::new())? {
                let mut all = tids.clone();
                for t in tids {
                    self.cat_heap.chunks_of(t, &mut all)?;
                }
                all.sort_unstable();
                all.dedup();
                self.cat_heap.free(&all)?;
            }
        }
        // Leftovers of tables whose creation never committed, or whose drop did. They are
        // kept if part of the catalog is blank: the definitions that would claim them may
        // be what was lost.
        let mut files = self.files.lock().unwrap();
        let mut top = used.iter().copied().max().unwrap_or(CATALOG_REL);
        for e in std::fs::read_dir(&self.dir)?.flatten() {
            let n = e.file_name();
            let Some(id) = n.to_str().and_then(|s| s.strip_suffix(".rel")?.parse::<u32>().ok()) else { continue };
            top = top.max(id);
            if !used.contains(&id) && blank == 0 {
                match files.remove(&id) {
                    Some(r) => r.drop_file(),
                    None => std::fs::remove_file(e.path())?,
                }
            }
        }
        // The control file learns of new ids only at a checkpoint and the log only names
        // relations whose pages it changed, so neither is enough to keep an id from being
        // handed out twice after a crash. The catalog and the directory are.
        self.next_rel.fetch_max(top.saturating_add(1), AcqRel);
        Ok(())
    }

    /// `must_exist`: the relation belongs to a committed table, so its file has to be there.
    fn rel(&self, id: u32, must_exist: bool) -> Result<Arc<RelFile>> {
        let mut f = self.files.lock().unwrap();
        if let Some(r) = f.get(&id) {
            return Ok(r.clone());
        }
        let path = self.dir.join(format!("{id:08}.rel"));
        if must_exist && !path.exists() {
            return err!(Corrupt, "{} is missing: the database is damaged", path.display());
        }
        let r = RelFile::open(&self.dir, id, self.store.pool.page_size)?;
        f.insert(id, r.clone());
        Ok(r)
    }

    /// Opens a table. `from` lends runtime state from the previous version of its definition.
    fn open_table(&self, def: TableDef, cat_tid: Tid, from: Option<&Table>, committed: bool) -> Result<Table> {
        let (heap, shared) = match from {
            Some(t) => (t.heap.clone(), t.shared.clone()),
            None => {
                let cols: Vec<_> = def.cols.iter().map(|c| (c.ty, !c.not_null)).collect();
                let h = Heap::new(self.store.clone(), self.rel(def.rel, committed)?, RowLayout::new(&cols));
                (Arc::new(h), Default::default())
            }
        };
        let mut indexes = Vec::new();
        for d in &def.indexes {
            let old = from.and_then(|t| t.indexes.iter().find(|i| i.def.rel == d.rel));
            indexes.push(match old {
                Some(i) => i.clone(),
                None => Arc::new(Index { def: d.clone(), tree: BTree::open(self.store.clone(), self.rel(d.rel, committed)?)? }),
            });
        }
        Ok(Table { def, heap, indexes, shared, cat_tid })
    }

    // ------------------------------------------------------------ transactions

    pub fn begin(&self, isolation: Isolation) -> Txn {
        Txn {
            owner: self.store.txns.new_owner(),
            isolation,
            writer: None,
            snap: None,
            locks: Vec::new(),
            overlay: Default::default(),
            created: Vec::new(),
            dropped: Vec::new(),
            savepoints: Vec::new(),
        }
    }

    /// Turns the transaction into a writing one.
    pub fn start_writing(&self, txn: &mut Txn) {
        if txn.writer.is_none() {
            let active = self.store.txns.begin_write(txn.owner);
            if let Some(s) = &mut txn.snap {
                s.snap.own = active.xid;
            }
            txn.writer = Some(Writer { active, undo: Default::default() });
        }
    }

    /// Picks the snapshot for the next statement.
    pub fn statement_snapshot(&self, txn: &mut Txn) {
        if txn.isolation == Isolation::ReadCommitted || txn.snap.is_none() {
            txn.snap = None;
            txn.snap = Some(self.store.txns.snapshot(txn.writer.as_ref().map(|w| w.active.xid)));
        }
    }

    /// Ends a transaction whose commit or rollback failed halfway, so that it does not
    /// keep its locks for good. Writing stops: only a reopen can tell what became of it.
    pub fn abandon(&self, mut txn: Txn) {
        txn.snap = None;
        self.store.wal.poison();
        self.store.txns.abandon(txn.owner, &txn.locks);
    }

    pub fn commit(&self, mut txn: Txn) -> Result<()> {
        if let Some(w) = &txn.writer {
            if w.active.first_lsn.load(Relaxed) != 0 {
                let wal = &self.store.wal;
                let logged = wal.log(w.active.xid, None, Rec::Commit, &mut [], false, &[]).and_then(|lsn| wal.flush(lsn));
                if let Err(e) = logged {
                    self.abandon(txn);
                    return Err(e);
                }
            }
        }
        if !txn.overlay.is_empty() {
            let mut c = self.catalog.write().unwrap();
            for (k, v) in txn.overlay.drain() {
                match v {
                    Some(t) => c.insert(k, t),
                    None => c.remove(&k),
                };
            }
        }
        txn.snap = None;
        self.store.txns.finish(txn.writer.as_ref().map(|w| w.active.xid), txn.owner, &txn.locks);
        self.forget(&txn.dropped);
        for (name, _) in &txn.locks {
            if let Some(t) = self.catalog.read().unwrap().get(name).cloned() {
                self.consider_vacuum(&t);
            }
        }
        Ok(())
    }

    pub fn rollback(&self, mut txn: Txn) -> Result<()> {
        if txn.writer.is_some() {
            if let Err(e) = self.store.wal.stopped() {
                // Undoing could not be logged, and would touch pages that may be half changed.
                self.abandon(txn);
                return Err(e);
            }
        }
        if let Some(w) = &mut txn.writer {
            let undone = w.undo.rollback_to(0, w.active.xid).and_then(|_| {
                if w.active.first_lsn.load(Relaxed) != 0 {
                    self.store.wal.log(w.active.xid, None, Rec::Abort, &mut [], false, &[])?;
                }
                Ok(())
            });
            if let Err(e) = undone {
                self.abandon(txn);
                return Err(e);
            }
        }
        txn.snap = None;
        self.store.txns.finish(txn.writer.as_ref().map(|w| w.active.xid), txn.owner, &txn.locks);
        self.forget(&txn.created);
        Ok(())
    }

    fn forget(&self, rels: &[Arc<RelFile>]) {
        let mut f = self.files.lock().unwrap();
        for r in rels {
            r.drop_file();
            f.remove(&r.id);
        }
    }

    /// Reverts everything after `mark`, keeping the transaction open.
    pub fn rollback_statement(&self, txn: &mut Txn, mark: usize) -> Result<()> {
        if let Some(w) = &mut txn.writer {
            self.store.wal.stopped()?;
            w.undo.rollback_to(mark, w.active.xid)?;
        }
        Ok(())
    }
    pub fn savepoint(&self, txn: &mut Txn, name: &str) {
        txn.savepoints.push(Savepoint {
            name: name.to_lowercase(),
            mark: txn.mark(),
            overlay: txn.overlay.clone(),
            dropped: txn.dropped.len(),
        });
    }
    pub fn rollback_to_savepoint(&self, txn: &mut Txn, name: &str) -> Result<()> {
        let Some(i) = txn.savepoints.iter().rposition(|s| s.name == name.to_lowercase()) else {
            return err!(Bind, "savepoint \"{name}\" does not exist");
        };
        self.rollback_statement(txn, txn.savepoints[i].mark)?;
        txn.overlay = txn.savepoints[i].overlay.clone();
        // Files created since stay listed and vanish if the transaction rolls back;
        // otherwise nothing refers to them and the next open removes them.
        txn.dropped.truncate(txn.savepoints[i].dropped);
        txn.savepoints.truncate(i + 1);
        Ok(())
    }
    pub fn release_savepoint(&self, txn: &mut Txn, name: &str) -> Result<()> {
        let Some(i) = txn.savepoints.iter().rposition(|s| s.name == name.to_lowercase()) else {
            return err!(Bind, "savepoint \"{name}\" does not exist");
        };
        txn.savepoints.truncate(i);
        Ok(())
    }

    fn lock(&self, txn: &mut Txn, key: &str, mode: LockMode, cancel: &AtomicBool) -> Result<()> {
        if txn.locks.iter().any(|(n, m)| n == key && (*m == mode || *m == LockMode::Exclusive)) {
            return Ok(());
        }
        self.store.txns.lock(txn.owner, key, mode, cancel)?;
        txn.locks.push((key.to_string(), mode));
        Ok(())
    }

    pub fn find_table(&self, txn: &Txn, name: &str) -> Option<Arc<Table>> {
        let key = name.to_lowercase();
        match txn.overlay.get(&key) {
            Some(t) => t.clone(),
            None => self.catalog.read().unwrap().get(&key).cloned(),
        }
    }

    /// Locks and returns a table. The lock is held until the transaction ends.
    pub fn table(&self, txn: &mut Txn, name: &str, mode: LockMode, cancel: &AtomicBool) -> Result<Arc<Table>> {
        self.lock(txn, &name.to_lowercase(), mode, cancel)?;
        match self.find_table(txn, name) {
            Some(t) => Ok(t),
            None => err!(Bind, "table \"{name}\" does not exist"),
        }
    }

    /// All committed tables, sorted by name.
    pub fn tables(&self) -> Vec<Arc<Table>> {
        let mut v: Vec<_> = self.catalog.read().unwrap().values().cloned().collect();
        v.sort_by_key(|t| t.def.name.to_lowercase());
        v
    }

    // ------------------------------------------------------------ schema changes

    fn new_rel(&self, txn: &mut Txn) -> Result<Arc<RelFile>> {
        let Ok(id) = self.next_rel.try_update(AcqRel, Acquire, |n| n.checked_add(1)) else {
            return err!(Other, "database \"{}\" has no relation ids left", self.name);
        };
        let r = self.rel(id, false)?;
        txn.created.push(r.clone());
        Ok(r)
    }

    /// Writes the definition's catalog row, replacing the row of `old`.
    fn store_def(&self, txn: &mut Txn, def: Option<&TableDef>, old: Option<&Table>) -> Result<Tid> {
        self.start_writing(txn);
        let w = txn.writer.as_mut().unwrap();
        if let Some(o) = old {
            if self.cat_heap.delete(w, &[o.cat_tid])?.is_some() {
                return err!(Conflict, "table \"{}\" was changed by another transaction", o.def.name);
            }
        }
        let Some(d) = def else { return Ok(0) };
        let (mut a, mut b) = (ColVec::new(Phys::Int), ColVec::new(Phys::Str));
        a.push(&Value::Int(d.rel as i64));
        b.push(&Value::Str(d.encode().into()));
        let t = self.cat_heap.encode(w, &Batch { cols: vec![Arc::new(a), Arc::new(b)], len: 1, ord: 0 }, 0, 1)?;
        Ok(self.cat_heap.insert(w, &t)?[0])
    }

    fn index_names(&self, txn: &Txn) -> Vec<(String, String)> {
        let mut all = self.catalog.read().unwrap().clone();
        for (k, v) in &txn.overlay {
            match v {
                Some(t) => all.insert(k.clone(), t.clone()),
                None => all.remove(k),
            };
        }
        all.values().flat_map(|t| t.def.indexes.iter().map(|i| (i.name.to_lowercase(), t.def.name.clone()))).collect()
    }
    pub fn table_of_index(&self, txn: &Txn, index: &str) -> Option<String> {
        self.index_names(txn).into_iter().find(|x| x.0 == index.to_lowercase()).map(|x| x.1)
    }

    /// `indexes`: name (made up if None), columns, unique, primary.
    pub fn create_table(
        &self,
        txn: &mut Txn,
        name: &str,
        cols: Vec<ColumnDef>,
        indexes: Vec<(Option<String>, Vec<usize>, bool, bool)>,
        cancel: &AtomicBool,
    ) -> Result<Arc<Table>> {
        let key = name.to_lowercase();
        self.lock(txn, &key, LockMode::Exclusive, cancel)?;
        if self.find_table(txn, name).is_some() {
            return err!(Bind, "table \"{name}\" already exists");
        }
        let mut def = TableDef { name: name.to_string(), rel: self.new_rel(txn)?.id, cols, indexes: vec![] };
        for (iname, icols, unique, primary) in indexes {
            let iname = iname.unwrap_or_else(|| {
                let c: Vec<&str> = icols.iter().map(|&c| &def.cols[c].name[..]).collect();
                if primary { format!("pk_{name}") } else { format!("uq_{name}_{}", c.join("_")) }
            });
            let taken = def.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(&iname));
            let iname = self.claim_index_name(txn, iname, taken, cancel)?;
            let rel = self.new_rel(txn)?;
            let mut e = Entries::default();
            e.sort();
            BTree::build(&self.store, &rel, &e)?;
            def.indexes.push(IndexDef { name: iname, rel: rel.id, cols: icols, unique, primary });
        }
        let tid = self.store_def(txn, Some(&def), None)?;
        let t = Arc::new(self.open_table(def, tid, None, false)?);
        t.shared.identity.store(1, Release);
        txn.overlay.insert(key, Some(t.clone()));
        Ok(t)
    }

    fn claim_index_name(&self, txn: &mut Txn, name: String, taken: bool, cancel: &AtomicBool) -> Result<String> {
        self.lock(txn, &format!("index\0{}", name.to_lowercase()), LockMode::Exclusive, cancel)?;
        if taken || self.table_of_index(txn, &name).is_some() {
            return err!(Bind, "index \"{name}\" already exists");
        }
        Ok(name)
    }

    pub fn drop_table(&self, txn: &mut Txn, name: &str, cancel: &AtomicBool) -> Result<()> {
        let t = self.table(txn, name, LockMode::Exclusive, cancel)?;
        self.store_def(txn, None, Some(&t))?;
        txn.dropped.push(t.heap.rel.clone());
        txn.dropped.extend(t.indexes.iter().map(|i| i.tree.rel.clone()));
        txn.overlay.insert(name.to_lowercase(), None);
        Ok(())
    }

    /// Replaces the table with an empty copy.
    pub fn truncate(&self, txn: &mut Txn, name: &str, cancel: &AtomicBool) -> Result<()> {
        let t = self.table(txn, name, LockMode::Exclusive, cancel)?;
        let mut def = t.def.clone();
        def.rel = self.new_rel(txn)?.id;
        for i in &mut def.indexes {
            let r = self.new_rel(txn)?;
            let mut e = Entries::default();
            e.sort();
            BTree::build(&self.store, &r, &e)?;
            i.rel = r.id;
        }
        let tid = self.store_def(txn, Some(&def), Some(&t))?;
        txn.dropped.push(t.heap.rel.clone());
        txn.dropped.extend(t.indexes.iter().map(|i| i.tree.rel.clone()));
        let n = self.open_table(def, tid, None, false)?;
        n.shared.identity.store(1, Release);
        txn.overlay.insert(name.to_lowercase(), Some(Arc::new(n)));
        Ok(())
    }

    pub fn create_index(&self, txn: &mut Txn, name: &str, table: &str, cols: &[String], unique: bool, cancel: &AtomicBool) -> Result<()> {
        let t = self.table(txn, table, LockMode::Exclusive, cancel)?;
        let mut idx = Vec::new();
        for c in cols {
            match t.def.col(c) {
                Some(i) if idx.contains(&i) => return err!(Bind, "column \"{c}\" is listed twice"),
                Some(i) => idx.push(i),
                None => return err!(Bind, "column \"{c}\" does not exist in table \"{}\"", t.def.name),
            }
        }
        let name = self.claim_index_name(txn, name.to_string(), false, cancel)?;
        self.start_writing(txn);
        let rel = self.new_rel(txn)?;
        let mut def = t.def.clone();
        def.indexes.push(IndexDef { name, rel: rel.id, cols: idx.clone(), unique, primary: false });
        let ix_def = def.indexes.last().unwrap().clone();
        let own = txn.xid();

        // Index every version some snapshot could still see. The exclusive lock means
        // nobody else has uncommitted changes here.
        let horizon = self.store.txns.horizon();
        let next = AtomicU32::new(0);
        let n = t.heap.rel.npages();
        let max = BTree::max_key(self.store.pool.page_size);
        let work = || -> Result<Entries> {
            let mut e = Entries::default();
            let mut offs: Vec<u32> = Vec::new();
            let mut slots: Vec<u16> = Vec::new();
            loop {
                check_cancel(cancel)?;
                let from = next.fetch_add(32, Relaxed);
                if from >= n {
                    return Ok(e);
                }
                for pno in from..(from + 32).min(n) {
                    t.heap.with_page(pno, |p| {
                        offs.clear();
                        slots.clear();
                        if page::kind(p) != page::K_HEAP {
                            return Ok(());
                        }
                        for s in 0..page::nslots(p) {
                            if let Some(o) = heap::tuple_at(p, s) {
                                let x = r64(p, o + 8);
                                if x == 0 || x >= horizon {
                                    offs.push(o as u32);
                                    slots.push(s as u16);
                                }
                            }
                        }
                        let mut cv: Vec<ColVec> = Vec::new();
                        for &c in &idx {
                            let mut v = ColVec::new(t.def.cols[c].ty.phys());
                            t.heap.decode(p, &offs, c, &mut v)?;
                            cv.push(v);
                        }
                        for (i, s) in slots.iter().enumerate() {
                            let start = e.buf.len();
                            cv.iter().for_each(|c| encode_key(&mut e.buf, c, i));
                            if e.buf.len() - start > max {
                                return err!(Data, "a value is too long to index: keys are limited to {max} bytes");
                            }
                            e.finish(heap::tid(pno, *s as usize), cv.iter().any(|c| c.is_null(i)));
                        }
                        Ok(())
                    })?;
                }
            }
        };
        let workers = if n > 64 { crate::par::threads() } else { 1 };
        let parts: Vec<Result<Entries>> = std::thread::scope(|s| {
            let h: Vec<_> = (0..workers).map(|_| s.spawn(work)).collect();
            h.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut all = Entries::default();
        for p in parts {
            all.append(p?);
        }
        all.sort();
        if unique {
            // Old versions may share a key; two live rows may not.
            let mut live: Option<Tid> = None;
            let mut last = Tid::MAX;
            for (a, b) in all.equal_neighbours() {
                if a != last {
                    live = matches!(t.heap.state(a, own)?, RowState::Live).then_some(a);
                }
                last = b;
                if matches!(t.heap.state(b, own)?, RowState::Live) {
                    if live.is_some() {
                        let v = t.heap.read_versions(&[b], &idx)?;
                        let vals: Vec<String> = v.iter().zip(&idx).map(|(v, &c)| v.get(0).display(t.def.cols[c].ty)).collect();
                        return err!(Constraint, "cannot create unique index \"{}\": duplicate key ({})", ix_def.name, vals.join(", "));
                    }
                    live = Some(b);
                }
            }
        }
        BTree::build(&self.store, &rel, &all)?;
        let tid = self.store_def(txn, Some(&def), Some(&t))?;
        let nt = self.open_table(def, tid, Some(&t), false)?;
        txn.overlay.insert(table.to_lowercase(), Some(Arc::new(nt)));
        Ok(())
    }

    pub fn drop_index(&self, txn: &mut Txn, name: &str, table: &str, cancel: &AtomicBool) -> Result<()> {
        let t = self.table(txn, table, LockMode::Exclusive, cancel)?;
        let Some(i) = t.indexes.iter().position(|i| i.def.name.eq_ignore_ascii_case(name)) else {
            return err!(Bind, "index \"{name}\" does not exist on table \"{table}\"");
        };
        if t.indexes[i].def.primary {
            return err!(Bind, "index \"{name}\" enforces the primary key and cannot be dropped");
        }
        let mut def = t.def.clone();
        def.indexes.remove(i);
        let tid = self.store_def(txn, Some(&def), Some(&t))?;
        txn.dropped.push(t.indexes[i].tree.rel.clone());
        let nt = self.open_table(def, tid, Some(&t), false)?;
        txn.overlay.insert(table.to_lowercase(), Some(Arc::new(nt)));
        Ok(())
    }

    // ------------------------------------------------------------ maintenance

    /// Fuzzy checkpoint: writes run on while dirty pages go to disk.
    pub fn checkpoint(&self) -> Result<()> {
        let mut c = self.control.lock().unwrap();
        let wal = &self.store.wal;
        // Once the log has stopped, pages in memory can no longer be trusted, and moving
        // the redo point past their last logged image would make them permanent.
        wal.stopped()?;
        let (redo, undo) = wal.begin_checkpoint(|| self.store.txns.oldest_first_lsn());
        self.store.pool.flush_all()?;
        let files: Vec<_> = self.files.lock().unwrap().values().cloned().collect();
        for f in files {
            f.sync()?;
        }
        // From here on the log no longer recreates these files, so their names have to last.
        sync_dir(&self.dir)?;
        wal.flush(redo)?;
        // Wait out changes that are between failing and stopping the log, then look again.
        let _gate = wal.gate.write().unwrap_or_else(|e| e.into_inner());
        wal.stopped()?;
        let next = Control {
            seq: c.seq + 1,
            page_size: c.page_size,
            next_rel: self.next_rel.load(Acquire),
            redo,
            undo,
            next_xid: self.store.txns.next_xid(),
            // Read after the sync above, so the file is at least this long on disk.
            cat_pages: self.cat_heap.rel.disk_pages(c.page_size as usize)?,
        };
        next.write(&self.control_file)?;
        *c = next;
        wal.recycle(undo.min(redo));
        self.checkpoints.fetch_add(1, Relaxed);
        Ok(())
    }

    fn consider_vacuum(&self, t: &Table) {
        if t.heap.dead.load(Relaxed) as f64 > 500.0 + t.est_rows() * 0.1 {
            let mut q = self.queue.lock().unwrap();
            if !q.contains(&t.def.name) {
                q.push(t.def.name.clone());
                self.wake.notify_one();
            }
        }
    }
    pub fn request_vacuum(&self, name: &str) {
        self.queue.lock().unwrap().push(name.to_string());
        self.wake.notify_one();
    }

    /// One round of the background worker. Returns false to stop it.
    fn maintain(&self, limit: u64) -> bool {
        let job = {
            let mut q = self.queue.lock().unwrap();
            if q.is_empty() && !self.stop.load(Acquire) {
                q = self.wake.wait_timeout(q, Duration::from_millis(250)).unwrap().0;
            }
            q.pop()
        };
        if self.stop.load(Acquire) {
            return false;
        }
        if let Some(name) = job {
            let _ = self.vacuum(&name, &self.stop);
            // Versions still needed by a running transaction get another chance later.
            std::thread::sleep(Duration::from_millis(5));
        }
        let redo = self.control.lock().unwrap().redo;
        if self.store.wal.end() - redo > limit {
            let _ = self.checkpoint();
        }
        true
    }

    /// Removes row versions nobody can see. Runs alongside normal reads and writes.
    pub fn vacuum(&self, name: &str, cancel: &AtomicBool) -> Result<usize> {
        let mut txn = self.begin(Isolation::ReadCommitted);
        let r = self.table(&mut txn, name, LockMode::Shared, cancel).and_then(|t| self.vacuum_table(&t, cancel));
        self.store.txns.finish(None, txn.owner, &txn.locks);
        r
    }

    fn vacuum_table(&self, t: &Table, cancel: &AtomicBool) -> Result<usize> {
        let _one = t.shared.vacuuming.lock().unwrap();
        let horizon = self.store.txns.horizon();
        let dead_before = t.heap.dead.load(Relaxed);
        let mut need: Vec<usize> = t.indexes.iter().flat_map(|i| i.def.cols.clone()).collect();
        need.sort_unstable();
        need.dedup();
        let mut fsm = Vec::new();
        let mut gone: Vec<Tid> = Vec::new();
        let mut chunks: Vec<Tid> = Vec::new();
        let mut removed = 0;
        let mut pending: Vec<Tid> = Vec::new();
        // First every index entry goes, for the whole table. Only then are slots released,
        // so no entry can ever point at a reused slot.
        let flush = |rows: &mut Vec<Tid>| -> Result<()> {
            if rows.is_empty() || t.indexes.is_empty() {
                rows.clear();
                return Ok(());
            }
            let vals = t.heap.read_versions(rows, &need)?;
            let empty = Arc::new(ColVec::new(Phys::Int));
            let mut cols = vec![empty; t.def.cols.len()];
            for (c, v) in need.iter().zip(vals) {
                cols[*c] = Arc::new(v);
            }
            for ix in &t.indexes {
                let mut e = t.entries(ix, &cols, rows)?;
                e.sort();
                ix.tree.delete(&e)?;
            }
            rows.clear();
            Ok(())
        };
        let mut is_row = Vec::new();
        for pno in 0..t.heap.rel.npages() {
            is_row.clear();
            match t.heap.find_dead(pno, horizon, &mut is_row)? {
                Err(free) => fsm.push((pno, free as u16)),
                Ok(tids) => {
                    for (&tid, &row) in tids.iter().zip(&is_row) {
                        if row {
                            pending.push(tid);
                            t.heap.chunks_of(tid, &mut chunks)?;
                            removed += 1;
                        }
                        gone.push(tid);
                    }
                }
            }
            if pending.len() > 8192 {
                check_cancel(cancel)?;
                flush(&mut pending)?;
            }
        }
        flush(&mut pending)?;
        gone.append(&mut chunks);
        gone.sort_unstable();
        gone.dedup();
        fsm.extend(t.heap.free(&gone)?);
        fsm.sort_unstable();
        t.heap.set_fsm(fsm);
        t.heap.dead.fetch_sub(dead_before.min(t.heap.dead.load(Relaxed)), Relaxed);
        self.vacuums.fetch_add(1, Relaxed);
        Ok(removed)
    }

    /// Checks heap, indexes and their agreement. Needs the table to be otherwise idle.
    pub fn check_table(&self, t: &Table) -> Result<()> {
        let snap = self.store.txns.snapshot(None);
        let all: Vec<usize> = (0..t.def.cols.len()).collect();
        let (mut offs, mut slots) = (Vec::new(), Vec::new());
        for ix in &t.indexes {
            ix.tree.check()?;
        }
        for pno in 0..t.heap.rel.npages() {
            let mut cols: Vec<ColVec> = all.iter().map(|&c| ColVec::new(t.def.cols[c].ty.phys())).collect();
            t.heap.with_page(pno, |p| {
                Heap::visible(p, &snap.snap, &mut offs, Some(&mut slots));
                for &c in &all {
                    t.heap.decode(p, &offs, c, &mut cols[c])?;
                }
                Ok(())
            })?;
            for ix in &t.indexes {
                let mut k = Vec::new();
                for (i, &s) in slots.iter().enumerate() {
                    k.clear();
                    ix.def.cols.iter().for_each(|&c| encode_key(&mut k, &cols[c], i));
                    let me = heap::tid(pno, s as usize);
                    let hits = ix.tree.lookup(&k)?;
                    if !hits.contains(&me) {
                        return err!(Corrupt, "a row of \"{}\" is missing from index \"{}\"", t.def.name, ix.def.name);
                    }
                    if ix.def.unique && !ix.def.cols.iter().any(|&c| cols[c].is_null(i)) {
                        for h in hits {
                            if h != me && matches!(t.heap.state(h, 0)?, RowState::Live) {
                                return err!(Corrupt, "duplicate key in unique index \"{}\"", ix.def.name);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Stops the background worker and leaves a clean checkpoint behind.
    pub fn close(&self) {
        self.stop.store(true, Release);
        self.wake.notify_all();
        if let Some(h) = self.worker.lock().unwrap().take() {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
            let _ = self.checkpoint();
            self.store.wal.quiesce();
        }
    }
}
impl Drop for Database {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------- recovery

/// Replays the log from the last checkpoint, then rolls back unfinished transactions.
/// Returns the store ready for use and the highest relation id seen.
fn recover(dir: &Path, store: Arc<Store>, ctl: &Control, files: &mut FastMap<u32, Arc<RelFile>>) -> Result<(Arc<Store>, u32)> {
    let ps = ctl.page_size as usize;
    let mut rd = WalReader::new(dir, ctl.undo.min(ctl.redo), ps);
    /// Changes of a transaction not known to have ended: relation, is-insert, rows.
    struct Open {
        first: u64,
        ops: Vec<(u32, bool, Vec<Tid>)>,
    }
    let mut open: FastMap<u64, Open> = Default::default();
    let (mut max_xid, mut max_rel) = (0, 0);
    store.wal.recovering.store(true, Release);
    let damaged = |lsn: u64, what: &str| Error::new(ErrKind::Corrupt, format!("the log record at position {lsn} is damaged: {what}"));
    while let Some(r) = rd.next()? {
        max_xid = max_xid.max(r.txn);
        let framed = match r.kind {
            Rec::Commit | Rec::Abort | Rec::Pages => r.body.is_empty(),
            Rec::BtInsert | Rec::BtDelete => btree::framed(r.kind, r.body),
            k => heap::framed(k, r.body),
        };
        if !framed {
            return Err(damaged(r.lsn, "its content is cut short"));
        }
        match r.kind {
            Rec::Commit | Rec::Abort => {
                open.remove(&r.txn);
                continue;
            }
            Rec::HeapInsert | Rec::HeapDelete => {
                let p = &r.pages[0];
                let tids = heap::touched(r.kind, r.body).into_iter().map(|s| heap::tid(p.pno, s)).collect();
                let o = open.entry(r.txn).or_insert(Open { first: r.lsn, ops: vec![] });
                o.ops.push((p.rel, r.kind == Rec::HeapInsert, tids));
            }
            _ => {}
        }
        if r.lsn < ctl.redo {
            continue;
        }
        for p in &r.pages {
            max_rel = max_rel.max(p.rel);
            let rel = match files.get(&p.rel) {
                Some(f) => f.clone(),
                None => {
                    let f = RelFile::open(dir, p.rel, ps)?;
                    files.insert(p.rel, f.clone());
                    f
                }
            };
            rel.ensure_pages(p.pno + 1);
            let mut g = store.pool.write(&rel, p.pno)?;
            if p.init || p.image.is_some() {
                store.pool.suspects.lock().unwrap().remove(&tag_of(p.rel, p.pno));
            }
            if let Some((lo, hi, data)) = p.image {
                wal::restore_image(&mut g, lo, hi, data);
            } else {
                if p.init {
                    page::init(&mut g, page::K_HEAP);
                } else if page::lsn(&g) >= r.end {
                    continue;
                }
                // Replay relies on the page being in the state the record was written
                // for. Where it is not, the code fails an index or a subtraction.
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match r.kind {
                    Rec::BtInsert | Rec::BtDelete => btree::redo(&mut g, r.kind, r.body),
                    k => heap::redo(&mut g, k, r.txn, r.body),
                }));
                if done.is_err() {
                    return Err(damaged(r.lsn, "it does not fit the page it changes"));
                }
            }
            if !page::well_formed(&g) {
                return Err(damaged(r.lsn, "it leaves a malformed page behind"));
            }
            page::set_lsn(&mut g, r.end);
            g.mark_dirty();
        }
    }
    let end = rd.pos;
    if let Some(t) = store.pool.suspects.lock().unwrap().iter().next() {
        return err!(Corrupt, "page {} of relation {} is damaged and the log holds no copy of it", *t as u32, t >> 32);
    }
    store.wal.recovering.store(false, Release);
    store.wal.truncate_after(end)?;
    store.wal.reset_to(end);
    // Same pool and log, but transaction ids continue after the highest one used.
    let store = Arc::new(Store {
        pool: store.pool.clone(),
        wal: store.wal.clone(),
        txns: TxnMgr::new(ctl.next_xid.max(max_xid.saturating_add(1))),
    });
    // Undo is logged like any rollback, so a crash during recovery is just another crash.
    let losers: Vec<_> = open.into_iter().map(|(x, o)| (store.txns.adopt(x, o.first), o.ops)).collect();
    for (a, ops) in losers {
        for (rel, insert, tids) in ops.iter().rev() {
            let f = match files.get(rel) {
                Some(f) => f.clone(),
                None => {
                    let f = RelFile::open(dir, *rel, ps)?;
                    files.insert(*rel, f.clone());
                    f
                }
            };
            max_rel = max_rel.max(*rel);
            // The file may already be gone if the table was dropped along the way.
            let n = f.npages();
            for run in tids.chunk_by(|a, b| heap::tid_page(*a) == heap::tid_page(*b)) {
                if heap::tid_page(run[0]) < n {
                    heap::undo(&store, &f, a.xid, *insert, run)?;
                }
            }
        }
        store.wal.log(a.xid, None, Rec::Abort, &mut [], false, &[])?;
        store.txns.finish(Some(a.xid), a.owner, &[]);
    }
    store.wal.flush(store.wal.end())?;
    Ok((store, max_rel))
}
