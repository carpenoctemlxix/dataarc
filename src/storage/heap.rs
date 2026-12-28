//! Heap files: unordered row storage with multi-version rows.
//!
//! Tuple: `xmin u64 | xmax u64 | null bitmap | fixed columns | variable data`
//!
//! Every column sits at a constant offset, so scans read a column without walking the
//! row. A text column's fixed part is `length u32 | offset u16 | kind u16`. Long text
//! moves out of line into a chain of chunk tuples in the same file.

use super::buffer::{BufferPool, RelFile, WriteGuard};
use super::page::{self, *};
use super::wal::{Rec, Wal};
use crate::txn::{Active, Snapshot, TxnMgr};
use crate::types::*;
use crate::util::*;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex};

/// Page number in the upper bits, slot in the lowest 16.
pub type Tid = u64;
#[inline(always)]
pub fn tid(pno: u32, slot: usize) -> Tid {
    (pno as u64) << 16 | slot as u64
}
#[inline(always)]
pub fn tid_page(t: Tid) -> u32 {
    (t >> 16) as u32
}
#[inline(always)]
pub fn tid_slot(t: Tid) -> usize {
    (t & 0xffff) as usize
}
const NO_TID: u64 = u64::MAX;

// Page flags: what the page may contain. A page with none of these set, whose newest
// inserter is older than the snapshot, needs no per-row visibility checks.
pub const F_XMAX: u16 = 1;
pub const F_DEAD: u16 = 2;
pub const F_CHUNK: u16 = 4;
pub const F_OVERFLOW: u16 = 8;

/// Slot marker on the offset: the tuple is a piece of a long value.
const S_CHUNK: usize = 0x8000;
/// Slot marker on the length: the inserting transaction rolled back.
const S_DEAD: usize = 0x8000;

pub const TUPLE_HDR: usize = 16;
const CHUNK_HDR: usize = 24;

/// Everything storage code needs to reach.
pub struct Store {
    pub pool: Arc<BufferPool>,
    pub wal: Arc<Wal>,
    pub txns: Arc<TxnMgr>,
}

// ---------------------------------------------------------------- page operations
// Used both by live changes and by replay, so the two cannot drift apart.

pub fn free_space(p: &[u8]) -> usize {
    (upper(p) - lower(p)).saturating_sub(if r16(p, 18) > 0 { 0 } else { SLOT })
}

fn find_slot(p: &[u8]) -> usize {
    let n = nslots(p);
    if r16(p, 18) == 0 {
        return n;
    }
    (0..n).find(|&i| slot(p, i) == (0, 0)).unwrap_or(n)
}

const T_CHUNK: u8 = 1;
const T_OVERFLOW: u8 = 2;

fn put(p: &mut [u8], s: usize, fl: u8, data: &[u8]) {
    let n = nslots(p);
    if s >= n {
        set_nslots(p, s + 1);
    } else {
        let c = r16(p, 18);
        w16(p, 18, c - 1);
    }
    let off = upper(p) - data.len();
    set_upper(p, off);
    p[off..off + data.len()].copy_from_slice(data);
    set_slot(p, s, if fl & T_CHUNK != 0 { off | S_CHUNK } else { off }, data.len());
    let mut f = flags(p);
    if fl & T_CHUNK != 0 {
        f |= F_CHUNK;
    }
    if fl & T_OVERFLOW != 0 {
        f |= F_OVERFLOW;
    }
    set_flags(p, f);
    let x = r64(data, 0).max(r64(p, 24));
    w64(p, 24, x);
}

/// Offset of a plain, live-slot tuple.
#[inline(always)]
pub fn tuple_at(p: &[u8], s: usize) -> Option<usize> {
    if s >= nslots(p) {
        return None;
    }
    let (off, len) = slot(p, s);
    if off == 0 || (off | len) & 0x8000 != 0 { None } else { Some(off) }
}

fn set_xmax(p: &mut [u8], s: usize, xid: u64) {
    let off = slot(p, s).0 & 0x7fff;
    w64(p, off + 8, xid);
    let f = flags(p) | F_XMAX;
    set_flags(p, f);
}
fn mark_dead(p: &mut [u8], s: usize) {
    let (off, len) = slot(p, s);
    set_slot(p, s, off, len | S_DEAD);
    let f = flags(p) | F_DEAD;
    set_flags(p, f);
}

/// Frees the given slots, then rebuilds the page without gaps.
fn vacuum_slots(p: &mut [u8], gone: impl Iterator<Item = usize>) {
    for s in gone {
        set_slot(p, s, 0, 0);
    }
    let old = p.to_vec();
    let mut n = nslots(p);
    while n > 0 && slot(p, n - 1) == (0, 0) {
        n -= 1;
    }
    set_nslots(p, n);
    let (mut up, mut free, mut f, mut maxx) = (p.len(), 0u16, 0u16, 0u64);
    f |= flags(p) & F_OVERFLOW;
    for s in 0..n {
        let (off, len) = slot(&old, s);
        if (off, len) == (0, 0) {
            free += 1;
            continue;
        }
        let (o, l) = (off & 0x7fff, len & 0x7fff);
        up -= l;
        p[up..up + l].copy_from_slice(&old[o..o + l]);
        set_slot(p, s, up | (off & S_CHUNK), len);
        if off & S_CHUNK != 0 {
            f |= F_CHUNK;
        }
        if len & S_DEAD != 0 {
            f |= F_DEAD;
        }
        if r64(&old, o + 8) != 0 {
            f |= F_XMAX;
        }
        maxx = maxx.max(r64(&old, o));
    }
    let lo = lower(p);
    p[lo..up].fill(0);
    set_upper(p, up);
    w16(p, 18, free);
    set_flags(p, f);
    w64(p, 24, maxx);
}

fn body_slots(b: &[u8]) -> impl Iterator<Item = usize> + '_ {
    b.chunks_exact(2).map(|c| r16(c, 0) as usize)
}

/// Replays a logged change. The page holds exactly the state from before it.
pub fn redo(p: &mut [u8], kind: Rec, txn: u64, body: &[u8]) {
    match kind {
        Rec::HeapInsert => for_inserted(body, |s, fl, d| put(p, s, fl, d)),
        Rec::HeapDelete => body_slots(body).for_each(|s| set_xmax(p, s, txn)),
        Rec::HeapUndoInsert => body_slots(body).for_each(|s| mark_dead(p, s)),
        Rec::HeapUndoDelete => body_slots(body).for_each(|s| set_xmax(p, s, 0)),
        Rec::HeapVacuum => vacuum_slots(p, body_slots(body)),
        _ => unreachable!(),
    }
}
fn for_inserted(mut b: &[u8], mut f: impl FnMut(usize, u8, &[u8])) {
    while !b.is_empty() {
        let (s, l) = (r16(b, 0) as usize, r16(b, 2) as usize);
        f(s, b[4], &b[5..5 + l]);
        b = &b[5 + l..];
    }
}
/// Whether a record body has the shape `redo` and `touched` take apart.
pub fn framed(kind: Rec, mut b: &[u8]) -> bool {
    if kind != Rec::HeapInsert {
        return b.len() % 2 == 0;
    }
    while !b.is_empty() {
        if b.len() < 5 || r16(b, 2) as usize > b.len() - 5 || (r16(b, 2) as usize) < TUPLE_HDR {
            return false;
        }
        b = &b[5 + r16(b, 2) as usize..];
    }
    true
}
/// Slots a record touched, for collecting the undo list of an unfinished transaction.
pub fn touched(kind: Rec, body: &[u8]) -> Vec<usize> {
    let mut v = Vec::new();
    match kind {
        Rec::HeapInsert => for_inserted(body, |s, _, _| v.push(s)),
        Rec::HeapDelete => v.extend(body_slots(body)),
        _ => {}
    }
    v
}

/// Splits TIDs into runs on the same page.
fn page_runs(tids: &[Tid]) -> impl Iterator<Item = &[Tid]> {
    tids.chunk_by(|a, b| tid_page(*a) == tid_page(*b))
}

fn log_slots(store: &Store, xid: u64, first: Option<&AtomicU64>, kind: Rec, g: &mut WriteGuard, slots: &[u16]) -> Result<()> {
    if slots.is_empty() {
        return Ok(());
    }
    let body: Vec<u8> = slots.iter().flat_map(|s| s.to_le_bytes()).collect();
    store.wal.log(xid, first, kind, &mut [g], false, &body)?;
    Ok(())
}

/// Reverts inserts or deletes of `xid`. Safe to repeat: rows it no longer owns are left alone.
pub fn undo(store: &Store, rel: &Arc<RelFile>, xid: u64, insert: bool, tids: &[Tid]) -> Result<()> {
    if rel.is_dropped() {
        return Ok(());
    }
    for run in page_runs(tids) {
        let mut g = store.pool.write(rel, tid_page(run[0]))?;
        let mut done: Vec<u16> = Vec::with_capacity(run.len());
        for &t in run {
            let s = tid_slot(t);
            if s >= nslots(&g) {
                continue;
            }
            let (off, len) = slot(&g, s);
            if (off, len) == (0, 0) || len & S_DEAD != 0 {
                continue;
            }
            let o = off & 0x7fff;
            if insert && r64(&g, o) == xid {
                mark_dead(&mut g, s);
                done.push(s as u16);
            } else if !insert && r64(&g, o + 8) == xid {
                set_xmax(&mut g, s, 0);
                done.push(s as u16);
            }
        }
        log_slots(store, xid, None, if insert { Rec::HeapUndoInsert } else { Rec::HeapUndoDelete }, &mut g, &done)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- undo list

struct UndoRun {
    heap: Arc<Heap>,
    insert: bool,
    tids: Vec<Tid>,
}
/// Everything a transaction changed, newest last.
#[derive(Default)]
pub struct UndoLog {
    runs: Vec<UndoRun>,
    n: usize,
}
impl UndoLog {
    pub fn mark(&self) -> usize {
        self.n
    }
    fn push(&mut self, heap: &Arc<Heap>, insert: bool, t: Tid) {
        self.n += 1;
        if let Some(r) = self.runs.last_mut() {
            if r.insert == insert && Arc::ptr_eq(&r.heap, heap) {
                r.tids.push(t);
                return;
            }
        }
        self.runs.push(UndoRun { heap: heap.clone(), insert, tids: vec![t] });
    }
    pub fn rollback_to(&mut self, mark: usize, xid: u64) -> Result<()> {
        while self.n > mark {
            let r = self.runs.last_mut().unwrap();
            let k = r.tids.len().min(self.n - mark);
            let at = r.tids.len() - k;
            undo(&r.heap.store, &r.heap.rel, xid, r.insert, &r.tids[at..])?;
            if r.insert {
                r.heap.dead.fetch_add(k as u64, Relaxed);
            }
            r.tids.truncate(at);
            self.n -= k;
            if at == 0 {
                self.runs.pop();
            }
        }
        Ok(())
    }
}

/// The write side of a transaction.
pub struct Writer {
    pub active: Arc<Active>,
    pub undo: UndoLog,
}

// ---------------------------------------------------------------- rows

#[derive(PartialEq)]
pub struct RowLayout {
    pub types: Vec<DataType>,
    pub nullable: Vec<bool>,
    /// Offset of each column from the start of the tuple.
    pub off: Vec<usize>,
    fixed_end: usize,
}
impl RowLayout {
    pub fn new(cols: &[(DataType, bool)]) -> RowLayout {
        let mut o = TUPLE_HDR + cols.len().div_ceil(8);
        let mut off = Vec::new();
        for (t, _) in cols {
            off.push(o);
            o += t.width();
        }
        RowLayout { types: cols.iter().map(|c| c.0).collect(), nullable: cols.iter().map(|c| c.1).collect(), off, fixed_end: o }
    }
    pub fn fixed_size(&self) -> usize {
        self.fixed_end
    }
}

/// Encoded tuples, back to back.
#[derive(Default)]
pub struct TupleBuf {
    buf: Vec<u8>,
    ends: Vec<(usize, u8)>,
}
impl TupleBuf {
    fn get(&self, i: usize) -> (&[u8], u8) {
        let s = if i == 0 { 0 } else { self.ends[i - 1].0 };
        (&self.buf[s..self.ends[i].0], self.ends[i].1)
    }
    pub fn len(&self) -> usize {
        self.ends.len()
    }
}

/// A filter simple enough to test on the raw tuple during a scan.
#[derive(Clone, Debug)]
pub enum RawPred {
    Int { col: usize, lo: i64, hi: i64 },
    Float { col: usize, lo: f64, hi: f64 },
    StrEq { col: usize, val: Vec<u8> },
    IsNull { col: usize, want: bool },
    /// Matches nothing, such as a comparison with NULL.
    Never,
}

pub enum DeleteStop {
    /// Another running transaction has already deleted this row.
    Blocked(u64),
    /// Another transaction deleted it and committed.
    Conflict,
}

pub enum RowState {
    Gone,
    Live,
    /// The outcome depends on this running transaction.
    Pending(u64),
}

pub struct Heap {
    pub store: Arc<Store>,
    pub rel: Arc<RelFile>,
    pub layout: RowLayout,
    /// Pages currently being filled, spread by transaction to limit contention.
    target: [AtomicU32; 16],
    fsm: Mutex<Vec<(u32, u16)>>,
    /// Dead versions since the last vacuum.
    pub dead: AtomicU64,
    /// Rows changed, for deciding when statistics are stale.
    pub mods: AtomicU64,
}

#[inline(always)]
unsafe fn rd<T: Copy>(p: *const u8, o: usize) -> T {
    (p.add(o) as *const T).read_unaligned()
}

impl Heap {
    pub fn new(store: Arc<Store>, rel: Arc<RelFile>, layout: RowLayout) -> Heap {
        let last = rel.npages().wrapping_sub(1);
        Heap {
            store,
            rel,
            layout,
            target: std::array::from_fn(|i| AtomicU32::new(if i == 0 { last } else { u32::MAX })),
            fsm: Mutex::new(Vec::new()),
            dead: AtomicU64::new(0),
            mods: AtomicU64::new(0),
        }
    }

    fn page_size(&self) -> usize {
        self.store.pool.page_size
    }

    // ------------------------------------------------------------ encoding

    /// Encodes rows `from..to`. Long values are written to the heap right away.
    pub fn encode(self: &Arc<Self>, w: &mut Writer, b: &Batch, from: usize, to: usize) -> Result<TupleBuf> {
        let l = &self.layout;
        let limit = (self.page_size() - HDR) / 4 - SLOT;
        let xmin = w.active.xid.to_le_bytes();
        let mut out = TupleBuf { buf: Vec::with_capacity((to - from) * (l.fixed_end + 16)), ends: Vec::with_capacity(to - from) };
        for i in from..to {
            let start = out.buf.len();
            out.buf.resize(start + l.fixed_end, 0);
            out.buf[start..start + 8].copy_from_slice(&xmin);
            let mut moved: Vec<usize> = Vec::new();
            let size = l.fixed_end + b.cols.iter().map(|c| if let Data::Str(s) = &c.data { s.get(i).len() } else { 0 }).sum::<usize>();
            if size > limit {
                // Move the longest values out until the rest fits.
                let mut by_len: Vec<(usize, usize)> = b
                    .cols
                    .iter()
                    .enumerate()
                    .filter_map(|(c, v)| if let Data::Str(s) = &v.data { Some((s.get(i).len(), c)) } else { None })
                    .filter(|x| x.0 > 64)
                    .collect();
                by_len.sort_unstable_by(|a, b| b.cmp(a));
                let mut size = size;
                for (len, c) in by_len {
                    if size <= limit {
                        break;
                    }
                    moved.push(c);
                    size = size - len + 8;
                }
                if size > self.page_size() - HDR - SLOT {
                    return err!(Data, "row too large: {size} bytes, the maximum is {}", self.page_size() - HDR - SLOT);
                }
            }
            for (c, col) in b.cols.iter().enumerate() {
                if col.is_null(i) {
                    out.buf[start + TUPLE_HDR + c / 8] |= 1 << (c % 8);
                    continue;
                }
                let o = start + l.off[c];
                match &col.data {
                    Data::Int(v) => {
                        let k = l.types[c].width();
                        out.buf[o..o + k].copy_from_slice(&v[i].to_le_bytes()[..k]);
                    }
                    Data::Float(v) => w64(&mut out.buf, o, v[i].to_bits()),
                    Data::Bool(v) => out.buf[o] = v[i] as u8,
                    Data::Str(v) => {
                        let s = v.get(i);
                        w32(&mut out.buf, o, s.len() as u32);
                        let at = (out.buf.len() - start) as u16;
                        w16(&mut out.buf, o + 4, at);
                        if moved.contains(&c) {
                            w16(&mut out.buf, o + 6, 1);
                            let first = self.write_long(w, s)?;
                            out.buf.extend_from_slice(&first.to_le_bytes());
                        } else {
                            out.buf.extend_from_slice(s);
                        }
                    }
                }
            }
            out.ends.push((out.buf.len(), if moved.is_empty() { 0 } else { T_OVERFLOW }));
        }
        Ok(out)
    }

    fn write_long(self: &Arc<Self>, w: &mut Writer, s: &[u8]) -> Result<Tid> {
        let size = (self.page_size() - HDR) / 4 - SLOT - CHUNK_HDR;
        let mut next = NO_TID;
        // Back to front, so each chunk can point to the one after it.
        for c in s.chunks(size).rev() {
            let mut t = TupleBuf::default();
            t.buf.extend_from_slice(&w.active.xid.to_le_bytes());
            t.buf.extend_from_slice(&[0; 8]);
            t.buf.extend_from_slice(&next.to_le_bytes());
            t.buf.extend_from_slice(c);
            t.ends.push((t.buf.len(), T_CHUNK));
            next = self.insert(w, &t)?[0];
        }
        Ok(next)
    }

    fn read_long(&self, mut t: Tid, len: usize, out: &mut Vec<u8>) -> Result<()> {
        // A value cannot be longer than the file that holds it. The stated length comes
        // from the row and decides how much memory is taken, so it is checked first.
        if len as u64 > self.rel.npages() as u64 * self.page_size() as u64 {
            return err!(Corrupt, "long value is incomplete");
        }
        let want = out.len() + len;
        while t != NO_TID && out.len() < want {
            let g = self.store.pool.read(&self.rel, tid_page(t))?;
            let s = tid_slot(t);
            let (off, l) = if s < nslots(&g) { slot(&g, s) } else { (0, 0) };
            let o = off & 0x7fff;
            let l = l & 0x7fff;
            // Every chunk carries data, so the loop ends even if the chain is a circle.
            if off & S_CHUNK == 0 || l <= CHUNK_HDR {
                break;
            }
            out.extend_from_slice(&g[o + CHUNK_HDR..o + l]);
            t = r64(&g, o + 16);
        }
        if out.len() != want {
            return err!(Corrupt, "long value is incomplete");
        }
        Ok(())
    }

    // ------------------------------------------------------------ writing

    fn page_for(&self, hint: usize, need: usize) -> Result<WriteGuard<'_>> {
        let t = &self.target[hint];
        let cur = t.load(Relaxed);
        if cur != u32::MAX {
            let g = self.store.pool.write(&self.rel, cur)?;
            if kind(&g) == K_HEAP {
                let free = free_space(&g);
                if free >= need {
                    return Ok(g);
                }
                if free >= g.len() / 8 {
                    self.fsm.lock().unwrap().push((cur, free as u16));
                }
            } else if kind(&g) == K_EMPTY {
                return Ok(g);
            }
        }
        loop {
            let pick = {
                let mut f = self.fsm.lock().unwrap();
                let n = f.len();
                (n.saturating_sub(16)..n).rev().find(|&i| f[i].1 as usize >= need).map(|i| f.swap_remove(i).0)
            };
            let Some(p) = pick else { break };
            let g = self.store.pool.write(&self.rel, p)?;
            if kind(&g) == K_EMPTY || free_space(&g) >= need {
                t.store(p, Relaxed);
                return Ok(g);
            }
        }
        let g = self.store.pool.extend(&self.rel)?;
        t.store(g.pno(), Relaxed);
        Ok(g)
    }

    pub fn insert(self: &Arc<Self>, w: &mut Writer, t: &TupleBuf) -> Result<Vec<Tid>> {
        let mut tids = Vec::with_capacity(t.len());
        let mut body: Vec<u8> = Vec::new();
        let mut i = 0;
        let hint = (w.active.xid % 16) as usize;
        while i < t.len() {
            let mut g = self.page_for(hint, t.get(i).0.len())?;
            let fresh = kind(&g) == K_EMPTY;
            if fresh {
                page::init(&mut g, K_HEAP);
            }
            body.clear();
            let pno = g.pno();
            while i < t.len() {
                let (d, fl) = t.get(i);
                if free_space(&g) < d.len() {
                    break;
                }
                let s = find_slot(&g);
                put(&mut g, s, fl, d);
                body.extend_from_slice(&(s as u16).to_le_bytes());
                body.extend_from_slice(&(d.len() as u16).to_le_bytes());
                body.push(fl);
                body.extend_from_slice(d);
                tids.push(tid(pno, s));
                w.undo.push(self, true, tid(pno, s));
                i += 1;
            }
            self.store.wal.log(w.active.xid, Some(&w.active.first_lsn), Rec::HeapInsert, &mut [&mut g], fresh, &body)?;
        }
        self.mods.fetch_add(t.len() as u64, Relaxed);
        Ok(tids)
    }

    /// Marks rows deleted. TIDs must be grouped by page. Stops at the first row somebody
    /// else got to; the caller resumes from the returned position after waiting.
    pub fn delete(self: &Arc<Self>, w: &mut Writer, tids: &[Tid]) -> Result<Option<(usize, DeleteStop)>> {
        let xid = w.active.xid;
        let mut at = 0;
        for run in page_runs(tids) {
            let mut g = self.store.pool.write(&self.rel, tid_page(run[0]))?;
            let mut done: Vec<u16> = Vec::with_capacity(run.len());
            let mut stop = None;
            for (k, &t) in run.iter().enumerate() {
                let s = tid_slot(t);
                let Some(o) = tuple_at(&g, s) else {
                    stop = Some((at + k, DeleteStop::Conflict));
                    break;
                };
                let x = r64(&g, o + 8);
                if x != 0 && x != xid {
                    let running = self.store.txns.is_active(x);
                    stop = Some((at + k, if running { DeleteStop::Blocked(x) } else { DeleteStop::Conflict }));
                    break;
                }
                if x == 0 {
                    set_xmax(&mut g, s, xid);
                    done.push(s as u16);
                    w.undo.push(self, false, t);
                }
            }
            log_slots(&self.store, xid, Some(&w.active.first_lsn), Rec::HeapDelete, &mut g, &done)?;
            self.dead.fetch_add(done.len() as u64, Relaxed);
            self.mods.fetch_add(done.len() as u64, Relaxed);
            if stop.is_some() {
                return Ok(stop);
            }
            at += run.len();
        }
        Ok(None)
    }

    // ------------------------------------------------------------ reading

    /// Collects the offsets of all rows on a page visible to `snap`.
    #[inline]
    pub fn visible(p: &[u8], snap: &Snapshot, out: &mut Vec<u32>, mut slots: Option<&mut Vec<u16>>) {
        out.clear();
        if let Some(s) = slots.as_deref_mut() {
            s.clear();
        }
        if kind(p) != K_HEAP {
            return;
        }
        let n = nslots(p);
        if flags(p) & (F_XMAX | F_DEAD | F_CHUNK) == 0 && r16(p, 18) == 0 && r64(p, 24) < snap.xmin {
            out.extend((0..n).map(|i| r32(p, HDR + i * SLOT) & 0xffff));
            if let Some(s) = slots {
                s.extend(0..n as u16);
            }
            return;
        }
        for i in 0..n {
            if let Some(o) = tuple_at(p, i) {
                if snap.visible(r64(p, o), r64(p, o + 8)) {
                    out.push(o as u32);
                    if let Some(s) = slots.as_deref_mut() {
                        s.push(i as u16);
                    }
                }
            }
        }
    }

    /// Counts visible rows without touching the tuples where possible.
    pub fn count_page(&self, pno: u32, snap: &Snapshot, tmp: &mut Vec<u32>) -> Result<usize> {
        let g = self.store.pool.read(&self.rel, pno)?;
        if kind(&g) == K_HEAP && flags(&g) & (F_XMAX | F_DEAD | F_CHUNK) == 0 && r16(&g, 18) == 0 && r64(&g, 24) < snap.xmin {
            return Ok(nslots(&g));
        }
        Heap::visible(&g, snap, tmp, None);
        Ok(tmp.len())
    }

    #[inline(always)]
    unsafe fn null_at(p: *const u8, tuple: usize, c: usize) -> bool {
        *p.add(tuple + TUPLE_HDR + c / 8) >> (c % 8) & 1 != 0
    }

    #[inline(always)]
    unsafe fn int_at(p: *const u8, at: usize, w: usize) -> i64 {
        match w {
            4 => rd::<i32>(p, at) as i64,
            8 => rd::<i64>(p, at),
            _ => rd::<i16>(p, at) as i64,
        }
    }

    /// The readers below take columns straight from memory at `offset + column offset`.
    /// Slots were checked to lie inside the page when it was read from disk; this adds
    /// that the fixed part of this table's rows fits behind each offset.
    #[inline]
    fn check_offs(&self, page: &[u8], offs: &[u32]) -> Result<()> {
        let limit = page.len().saturating_sub(self.layout.fixed_end) as u32;
        if offs.iter().fold(0, |m, &o| m.max(o)) > limit {
            return err!(Corrupt, "a row in {} lies partly outside its page: the data file is damaged", self.rel.path.display());
        }
        Ok(())
    }
    fn damaged_text(&self) -> Error {
        Error::new(ErrKind::Corrupt, format!("a text value in {} points outside its page: the data file is damaged", self.rel.path.display()))
    }

    /// Keeps only the tuples that satisfy `pred`.
    pub fn filter(&self, page: &[u8], pred: &RawPred, offs: &mut Vec<u32>, mut slots: Option<&mut Vec<u16>>) -> Result<()> {
        self.check_offs(page, offs)?;
        let p = page.as_ptr();
        let l = &self.layout;
        let mut n = 0;
        // In bounds: see `check_offs`.
        macro_rules! keep {
            ($o:ident, $e:expr) => {{
                for i in 0..offs.len() {
                    let $o = offs[i] as usize;
                    let k: bool = unsafe { $e };
                    offs[n] = $o as u32;
                    if let Some(s) = slots.as_deref_mut() {
                        s[n] = s[i];
                    }
                    n += k as usize;
                }
            }};
        }
        match pred {
            RawPred::Int { col, lo, hi } => {
                let (at, c, lo, hi, w) = (l.off[*col], *col, *lo, *hi, l.types[*col].width());
                let inside = |v: i64| (v >= lo) & (v <= hi);
                match (w, l.nullable[c]) {
                    (4, false) => keep!(o, inside(Heap::int_at(p, o + at, 4))),
                    (8, false) => keep!(o, inside(Heap::int_at(p, o + at, 8))),
                    (_, false) => keep!(o, inside(Heap::int_at(p, o + at, w))),
                    (_, true) => keep!(o, !Heap::null_at(p, o, c) & inside(Heap::int_at(p, o + at, w))),
                }
            }
            RawPred::Float { col, lo, hi } => {
                let (at, c, nl) = (l.off[*col], *col, l.nullable[*col]);
                keep!(o, {
                    let v = rd::<f64>(p, o + at);
                    (v >= *lo) & (v <= *hi) & !(nl && Heap::null_at(p, o, c))
                })
            }
            RawPred::StrEq { col, val } => {
                let (at, c, nl) = (l.off[*col], *col, l.nullable[*col]);
                for i in 0..offs.len() {
                    let o = offs[i] as usize;
                    let ok = !(nl && unsafe { Heap::null_at(p, o, c) }) && r32(page, o + at) as usize == val.len() && {
                        let d = o + r16(page, o + at + 4) as usize;
                        if r16(page, o + at + 6) == 0 {
                            page.get(d..d + val.len()).ok_or_else(|| self.damaged_text())? == &val[..]
                        } else {
                            let mut b = Vec::new();
                            let head = page.get(d..d + 8).ok_or_else(|| self.damaged_text())?;
                            self.read_long(r64(head, 0), val.len(), &mut b)?;
                            b == *val
                        }
                    };
                    offs[n] = o as u32;
                    if let Some(s) = slots.as_deref_mut() {
                        s[n] = s[i];
                    }
                    n += ok as usize;
                }
            }
            RawPred::IsNull { col, want } => keep!(o, Heap::null_at(p, o, *col) == *want),
            RawPred::Never => {}
        }
        offs.truncate(n);
        if let Some(s) = slots {
            s.truncate(n);
        }
        Ok(())
    }

    /// Appends one column of the given tuples to `out`.
    pub fn decode(&self, page: &[u8], offs: &[u32], c: usize, out: &mut ColVec) -> Result<()> {
        self.check_offs(page, offs)?;
        let p = page.as_ptr();
        let l = &self.layout;
        let at = l.off[c];
        let before = out.len();
        if l.nullable[c] {
            let any = offs.iter().any(|&o| unsafe { Heap::null_at(p, o as usize, c) });
            if any && out.nulls.is_empty() {
                out.nulls.resize(before, false);
            }
            if any || !out.nulls.is_empty() {
                out.nulls.extend(offs.iter().map(|&o| unsafe { Heap::null_at(p, o as usize, c) }));
            }
        } else if !out.nulls.is_empty() {
            out.nulls.resize(before + offs.len(), false);
        }
        match &mut out.data {
            Data::Int(v) => match l.types[c].width() {
                4 => v.extend(offs.iter().map(|&o| unsafe { Heap::int_at(p, o as usize + at, 4) })),
                8 => v.extend(offs.iter().map(|&o| unsafe { Heap::int_at(p, o as usize + at, 8) })),
                _ => v.extend(offs.iter().map(|&o| unsafe { Heap::int_at(p, o as usize + at, 2) })),
            },
            Data::Float(v) => v.extend(offs.iter().map(|&o| unsafe { rd::<f64>(p, o as usize + at) })),
            Data::Bool(v) => v.extend(offs.iter().map(|&o| page[o as usize + at] != 0)),
            Data::Str(v) => {
                for &o in offs {
                    let o = o as usize;
                    let len = r32(page, o + at) as usize;
                    let d = o + r16(page, o + at + 4) as usize;
                    if r16(page, o + at + 6) == 0 {
                        v.push(page.get(d..d + len).ok_or_else(|| self.damaged_text())?);
                    } else {
                        let head = page.get(d..d + 8).ok_or_else(|| self.damaged_text())?;
                        self.read_long(r64(head, 0), len, &mut v.buf)?;
                        v.off.push(v.buf.len());
                    }
                }
            }
        }
        Ok(())
    }

    /// Runs `f` on a page. Pages with out-of-line values are copied first, because
    /// following those needs latches on other pages of the same file.
    pub fn with_page<R>(&self, pno: u32, f: impl FnOnce(&[u8]) -> Result<R>) -> Result<R> {
        let g = self.store.pool.read(&self.rel, pno)?;
        if flags(&g) & F_OVERFLOW != 0 {
            let copy = g.to_vec();
            drop(g);
            return f(&copy);
        }
        f(&g)
    }

    /// Fetches the visible rows among `tids`, appending `cols` to `out`. `kept` receives
    /// the positions of the rows that were visible and passed the filters.
    pub fn fetch(
        &self,
        tids: &[Tid],
        snap: &Snapshot,
        preds: &[RawPred],
        cols: &[usize],
        out: &mut [ColVec],
        kept: &mut Vec<u32>,
    ) -> Result<()> {
        let mut at = 0u32;
        let mut offs: Vec<u32> = Vec::new();
        for run in page_runs(tids) {
            self.with_page(tid_page(run[0]), |p| {
                offs.clear();
                let base = kept.len();
                for (k, &t) in run.iter().enumerate() {
                    if let Some(o) = tuple_at(p, tid_slot(t)) {
                        if snap.visible(r64(p, o), r64(p, o + 8)) {
                            offs.push(o as u32);
                            kept.push(at + k as u32);
                        }
                    }
                }
                if !preds.is_empty() && !offs.is_empty() {
                    // Carry run positions through the filters in place of slot numbers.
                    let mut pos: Vec<u16> = (0..offs.len() as u16).collect();
                    for pr in preds {
                        self.filter(p, pr, &mut offs, Some(&mut pos))?;
                    }
                    for (i, &k) in pos.iter().enumerate() {
                        kept[base + i] = kept[base + k as usize];
                    }
                    kept.truncate(base + pos.len());
                }
                for (c, o) in cols.iter().zip(out.iter_mut()) {
                    self.decode(p, &offs, *c, o)?;
                }
                Ok(())
            })?;
            at += run.len() as u32;
        }
        Ok(())
    }

    /// Reads columns of all row versions on pages `from..to` that `keep` picks by the ids
    /// of their inserting and deleting transactions.
    pub fn read_pages(&self, from: u32, to: u32, cols: &[usize], keep: impl Fn(u64, u64) -> bool) -> Result<(Vec<Tid>, Vec<ColVec>)> {
        let mut out: Vec<ColVec> = cols.iter().map(|&c| ColVec::new(self.layout.types[c].phys())).collect();
        let (mut tids, mut offs) = (Vec::new(), Vec::new());
        for pno in from..to {
            self.with_page(pno, |p| {
                offs.clear();
                if page::kind(p) != page::K_HEAP {
                    return Ok(());
                }
                for s in 0..page::nslots(p) {
                    if let Some(o) = tuple_at(p, s).filter(|&o| keep(r64(p, o), r64(p, o + 8))) {
                        offs.push(o as u32);
                        tids.push(tid(pno, s));
                    }
                }
                cols.iter().zip(&mut out).try_for_each(|(&c, v)| self.decode(p, &offs, c, v))
            })?;
        }
        Ok((tids, out))
    }

    /// Goes through the whole heap that way, with several threads if it is large. Each
    /// thread folds what it reads into a state of its own.
    pub fn scan<L: Send>(
        &self,
        cols: &[usize],
        cancel: &AtomicBool,
        parallel: bool,
        keep: impl Fn(u64, u64) -> bool + Sync,
        init: impl Fn() -> L + Sync,
        each: impl Fn(&mut L, &[Tid], &[ColVec]) -> Result<()> + Sync,
    ) -> Result<Vec<L>> {
        let (next, n) = (AtomicU32::new(0), self.rel.npages());
        let work = || -> Result<L> {
            let mut st = init();
            loop {
                crate::txn::check_cancel(cancel)?;
                let from = next.fetch_add(32, Relaxed);
                if from >= n {
                    return Ok(st);
                }
                let (tids, out) = self.read_pages(from, (from + 32).min(n), cols, &keep)?;
                if !tids.is_empty() {
                    each(&mut st, &tids, &out)?;
                }
            }
        };
        if !parallel || n <= 64 {
            return Ok(vec![work()?]);
        }
        std::thread::scope(|s| {
            let h: Vec<_> = (0..crate::par::threads()).map(|_| s.spawn(work)).collect();
            h.into_iter().map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
        })
    }

    /// Reads columns of row versions regardless of visibility. All must exist.
    pub fn read_versions(&self, tids: &[Tid], cols: &[usize]) -> Result<Vec<ColVec>> {
        let mut out: Vec<ColVec> = cols.iter().map(|&c| ColVec::new(self.layout.types[c].phys())).collect();
        let mut offs = Vec::new();
        for run in page_runs(tids) {
            self.with_page(tid_page(run[0]), |p| {
                offs.clear();
                for &t in run {
                    match tuple_or_dead(p, tid_slot(t)) {
                        Some(o) => offs.push(o as u32),
                        None => return err!(Corrupt, "row version is gone"),
                    }
                }
                for (c, v) in cols.iter().zip(out.iter_mut()) {
                    self.decode(p, &offs, *c, v)?;
                }
                Ok(())
            })?;
        }
        Ok(out)
    }

    /// Whether this version is there and neither deleted nor about to be.
    pub fn is_live(&self, t: Tid, own: u64) -> Result<bool> {
        Ok(matches!(self.state(t, own)?, RowState::Live))
    }
    pub fn all_visible(&self, tids: &[Tid], snap: &Snapshot) -> Result<bool> {
        for run in page_runs(tids) {
            let sees = |p: &[u8], t: Tid| tuple_at(p, tid_slot(t)).is_some_and(|o| snap.visible(r64(p, o), r64(p, o + 8)));
            if !self.with_page(tid_page(run[0]), |p| Ok(run.iter().all(|&t| sees(p, t))))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The latest state of a row, for uniqueness checks.
    pub fn state(&self, t: Tid, own: u64) -> Result<RowState> {
        // The latch stays until the verdict is in. A transaction that rolls back takes its
        // marks off the page, under this latch, before it leaves the active set. So while
        // the latch is held, a mark of a transaction that is not active means it committed.
        // Asking after the latch is gone would take a deletion that was just rolled back
        // for a committed one, and let a second row with the same key in.
        let g = self.store.pool.read(&self.rel, tid_page(t))?;
        let Some(o) = tuple_at(&g, tid_slot(t)) else { return Ok(RowState::Gone) };
        let (xmin, xmax) = (r64(&g, o), r64(&g, o + 8));
        if xmax == own && own != 0 {
            return Ok(RowState::Gone);
        }
        if xmin != own && self.store.txns.is_active(xmin) {
            return Ok(RowState::Pending(xmin));
        }
        if xmax == 0 {
            return Ok(RowState::Live);
        }
        Ok(if self.store.txns.is_active(xmax) { RowState::Pending(xmax) } else { RowState::Gone })
    }

    // ------------------------------------------------------------ vacuum

    /// Lists row versions on a page that no snapshot can see any more. Pages with
    /// nothing to clean report their free space instead.
    /// `rows` gets one flag per TID: true for rows, false for chunks of long values.
    pub fn find_dead(&self, pno: u32, horizon: u64, rows: &mut Vec<bool>) -> Result<std::result::Result<Vec<Tid>, usize>> {
        let g = self.store.pool.read(&self.rel, pno)?;
        if kind(&g) != K_HEAP {
            // Allocated just before a crash and never used.
            return Ok(Err(g.len() - HDR - SLOT));
        }
        let mut v = Vec::new();
        if flags(&g) & (F_XMAX | F_DEAD) != 0 {
            for s in 0..nslots(&g) {
                let (off, len) = slot(&g, s);
                if (off, len) == (0, 0) {
                    continue;
                }
                let (xmin, xmax) = (r64(&g, off & 0x7fff), r64(&g, (off & 0x7fff) + 8));
                // For rolled-back rows the horizon proves the rollback is complete, so a
                // row and its chunks are always found together.
                if (len & S_DEAD != 0 && xmin < horizon) || (len & S_DEAD == 0 && off & S_CHUNK == 0 && xmax != 0 && xmax < horizon) {
                    v.push(tid(pno, s));
                    rows.push(off & S_CHUNK == 0);
                }
            }
        }
        Ok(if v.is_empty() { Err(free_space(&g)) } else { Ok(v) })
    }

    /// Chunks belonging to a deleted row. Rows that were rolled back list none, because
    /// their chunks carry their own rollback marks.
    pub fn chunks_of(&self, t: Tid, out: &mut Vec<Tid>) -> Result<()> {
        let mut heads = Vec::new();
        {
            let g = self.store.pool.read(&self.rel, tid_page(t))?;
            let Some(o) = tuple_at(&g, tid_slot(t)) else { return Ok(()) };
            self.check_offs(&g, &[o as u32])?;
            for (c, ty) in self.layout.types.iter().enumerate() {
                let at = o + self.layout.off[c];
                if ty.is_text() && !unsafe { Heap::null_at(g.as_ptr(), o, c) } && r16(&g, at + 6) == 1 {
                    let d = o + r16(&g, at + 4) as usize;
                    let head = g.get(d..d + 8).ok_or_else(|| self.damaged_text())?;
                    heads.push((r64(head, 0), r32(&g, at) as usize));
                }
            }
        }
        // The value's length bounds its chain, so a chain that is a circle ends too.
        for (mut c, mut left) in heads {
            while c != NO_TID && left > 0 {
                let g = self.store.pool.read(&self.rel, tid_page(c))?;
                let s = tid_slot(c);
                let (off, l) = if s < nslots(&g) { slot(&g, s) } else { (0, 0) };
                let l = l & 0x7fff;
                if off & S_CHUNK == 0 || l <= CHUNK_HDR {
                    break;
                }
                out.push(c);
                left = left.saturating_sub(l - CHUNK_HDR);
                c = r64(&g, (off & 0x7fff) + 16);
            }
        }
        Ok(())
    }

    /// Releases slots whose index entries are already gone. Returns the page's free space.
    pub fn free(&self, tids: &[Tid]) -> Result<Vec<(u32, u16)>> {
        let mut out = Vec::new();
        for run in page_runs(tids) {
            let mut g = self.store.pool.write(&self.rel, tid_page(run[0]))?;
            let slots: Vec<u16> = run.iter().map(|t| tid_slot(*t) as u16).collect();
            vacuum_slots(&mut g, slots.iter().map(|s| *s as usize));
            log_slots(&self.store, 0, None, Rec::HeapVacuum, &mut g, &slots)?;
            out.push((g.pno(), free_space(&g) as u16));
        }
        Ok(out)
    }
    pub fn set_fsm(&self, mut v: Vec<(u32, u16)>) {
        v.retain(|x| x.1 as usize >= self.page_size() / 8);
        // Fill low pages first.
        v.reverse();
        *self.fsm.lock().unwrap() = v;
    }
}

/// Like `tuple_at`, but also finds rolled-back tuples.
fn tuple_or_dead(p: &[u8], s: usize) -> Option<usize> {
    if s >= nslots(p) {
        return None;
    }
    let (off, _) = slot(p, s);
    if off == 0 || off & S_CHUNK != 0 { None } else { Some(off) }
}
