//! B+tree indexes.
//!
//! An entry is the order-preserving key followed by the row's TID, compared as plain
//! bytes, so entries are always distinct. Separators in inner nodes are cut to the
//! shortest string that still separates.
//!
//! Latching: every operation holds the tree lock. Shared is enough for reading and for
//! changes inside one leaf; splits and unlinking take it exclusively. Inner nodes are
//! therefore immutable under the shared lock and are read without page latches.

use super::buffer::{RelFile, WriteGuard};
use super::heap::{tid, tid_page, tid_slot, Store, Tid};
use super::page::{self, *};
use super::wal::Rec;
use crate::util::*;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

const TID_LEN: usize = 6;
const M_ROOT: usize = 48;
const M_FREE: usize = 52;
/// More levels than a tree over the largest possible file has. A descent that takes
/// more steps is following damaged child pointers in a circle.
const MAX_HEIGHT: usize = 64;

#[inline(always)]
fn next(p: &[u8]) -> u32 {
    r32(p, 24)
}
#[inline(always)]
fn prev(p: &[u8]) -> u32 {
    r32(p, 28)
}
#[inline(always)]
fn item(p: &[u8], i: usize) -> &[u8] {
    let (o, l) = slot(p, i);
    &p[o..o + l]
}
#[inline(always)]
fn child(p: &[u8], i: usize) -> u32 {
    r32(p, slot(p, i).0)
}

/// First position whose entry is >= `k`.
#[inline]
fn lower_bound(p: &[u8], k: &[u8]) -> usize {
    let (mut lo, mut hi) = (0, nslots(p));
    while lo < hi {
        let m = (lo + hi) / 2;
        if item(p, m) < k { lo = m + 1 } else { hi = m }
    }
    lo
}
/// Child to follow for `k`. The first child's separator counts as minus infinity.
#[inline]
fn route(p: &[u8], k: &[u8]) -> usize {
    let (mut lo, mut hi) = (1, nslots(p));
    while lo < hi {
        let m = (lo + hi) / 2;
        if &item(p, m)[4..] <= k { lo = m + 1 } else { hi = m }
    }
    lo - 1
}

fn fits(p: &[u8], len: usize) -> bool {
    upper(p) - lower(p) + r16(p, 22) as usize >= len + SLOT
}
fn insert_item(p: &mut [u8], pos: usize, e: &[u8]) {
    if upper(p) - lower(p) < e.len() + SLOT {
        let old = p.to_vec();
        let mut up = p.len();
        for i in 0..nslots(&old) {
            let it = item(&old, i);
            up -= it.len();
            p[up..up + it.len()].copy_from_slice(it);
            set_slot(p, i, up, it.len());
        }
        set_upper(p, up);
        w16(p, 22, 0);
    }
    let n = nslots(p);
    let at = HDR + pos * SLOT;
    p.copy_within(at..HDR + n * SLOT, at + SLOT);
    let off = upper(p) - e.len();
    p[off..off + e.len()].copy_from_slice(e);
    set_upper(p, off);
    set_slot(p, pos, off, e.len());
    set_nslots(p, n + 1);
}
fn remove_item(p: &mut [u8], pos: usize) {
    let n = nslots(p);
    let g = r16(p, 22) as usize + slot(p, pos).1;
    w16(p, 22, g as u16);
    let at = HDR + pos * SLOT;
    p.copy_within(at + SLOT..HDR + n * SLOT, at);
    set_nslots(p, n - 1);
}

pub fn redo(p: &mut [u8], kind: Rec, body: &[u8]) {
    match kind {
        Rec::BtInsert => {
            let mut b = body;
            while !b.is_empty() {
                let l = r16(b, 2) as usize;
                insert_item(p, r16(b, 0) as usize, &b[4..4 + l]);
                b = &b[4 + l..];
            }
        }
        Rec::BtDelete => body.chunks_exact(2).for_each(|c| remove_item(p, r16(c, 0) as usize)),
        _ => unreachable!(),
    }
}

/// Whether a record body has the shape `redo` takes apart.
pub fn framed(kind: Rec, mut b: &[u8]) -> bool {
    if kind != Rec::BtInsert {
        return b.len() % 2 == 0;
    }
    while !b.is_empty() {
        if b.len() < 4 || r16(b, 2) as usize > b.len() - 4 {
            return false;
        }
        b = &b[4 + r16(b, 2) as usize..];
    }
    true
}

pub fn push_tid(out: &mut Vec<u8>, t: Tid) {
    out.extend_from_slice(&tid_page(t).to_be_bytes());
    out.extend_from_slice(&(tid_slot(t) as u16).to_be_bytes());
}
fn entry_tid(e: &[u8]) -> Tid {
    let b = &e[e.len() - TID_LEN..];
    tid(u32::from_be_bytes(b[..4].try_into().unwrap()), u16::from_be_bytes([b[4], b[5]]) as usize)
}

/// Index entries in one buffer, plus their sorted order.
#[derive(Default)]
pub struct Entries {
    pub buf: Vec<u8>,
    /// End offset, and whether any key column is NULL.
    ends: Vec<(usize, bool)>,
    order: Vec<(u128, u32)>,
}
impl Entries {
    /// Completes the entry whose key was just appended to `buf`.
    pub fn finish(&mut self, t: Tid, has_null: bool) {
        push_tid(&mut self.buf, t);
        self.ends.push((self.buf.len(), has_null));
    }
    pub fn append(&mut self, o: Entries) {
        let base = self.buf.len();
        self.buf.extend_from_slice(&o.buf);
        self.ends.extend(o.ends.iter().map(|e| (e.0 + base, e.1)));
    }
    pub fn len(&self) -> usize {
        self.ends.len()
    }
    fn raw(&self, i: usize) -> &[u8] {
        let s = if i == 0 { 0 } else { self.ends[i - 1].0 };
        &self.buf[s..self.ends[i].0]
    }
    pub fn sort(&mut self) {
        self.order = (0..self.len())
            .map(|i| {
                // An integer key with its TID fits in these 16 bytes completely.
                let e = self.raw(i);
                let mut b = [0u8; 16];
                let n = e.len().min(16);
                b[..n].copy_from_slice(&e[..n]);
                (u128::from_be_bytes(b), i as u32)
            })
            .collect();
        let mut o = std::mem::take(&mut self.order);
        if !o.is_sorted_by(|a, b| a.0 < b.0) {
            crate::par::sort_by(&mut o, |a, b| {
                a.0.cmp(&b.0).then_with(|| self.raw(a.1 as usize).cmp(self.raw(b.1 as usize)))
            });
        }
        self.order = o;
    }
    fn get(&self, i: usize) -> &[u8] {
        self.raw(self.order[i].1 as usize)
    }
    fn key(&self, i: usize) -> &[u8] {
        let e = self.get(i);
        &e[..e.len() - TID_LEN]
    }
    fn has_null(&self, i: usize) -> bool {
        self.ends[self.order[i].1 as usize].1
    }
    /// Positions of neighbours with equal, non-NULL keys.
    pub fn equal_neighbours(&self) -> impl Iterator<Item = (Tid, Tid)> + '_ {
        (1..self.len())
            .filter(|&i| !self.has_null(i) && self.key(i) == self.key(i - 1))
            .map(|i| (entry_tid(self.get(i - 1)), entry_tid(self.get(i))))
    }
}

pub enum KeyState {
    Free,
    Taken,
    Pending(u64),
}
pub enum InsertStop {
    Duplicate(Tid),
    Pending(u64),
}

pub struct BTree {
    pub store: Arc<Store>,
    pub rel: Arc<RelFile>,
    lock: RwLock<()>,
    root: AtomicU32,
    /// Bumped when a page is unlinked, which invalidates remembered sibling pointers.
    version: AtomicU64,
    /// Serialize inserts of equal keys into unique indexes.
    stripes: Box<[Mutex<()>]>,
}

impl BTree {
    pub fn open(store: Arc<Store>, rel: Arc<RelFile>) -> Result<BTree> {
        let root = {
            let g = store.pool.read(&rel, 0)?;
            if kind(&g) != K_META {
                return err!(Corrupt, "index file {} has no valid header", rel.path.display());
            }
            r32(&g, M_ROOT)
        };
        Ok(BTree {
            store,
            rel,
            lock: RwLock::new(()),
            root: AtomicU32::new(root),
            version: AtomicU64::new(0),
            stripes: (0..256).map(|_| Mutex::new(())).collect(),
        })
    }

    pub fn max_key(page_size: usize) -> usize {
        (page_size - HDR) / 4 - SLOT - 4 - TID_LEN
    }

    /// Finds the leaf responsible for `k`. The caller holds the tree lock.
    fn find_leaf(&self, k: &[u8]) -> Result<u32> {
        let mut pno = self.root.load(Acquire);
        for _ in 0..MAX_HEIGHT {
            let pin = self.store.pool.pin(&self.rel, pno)?;
            // A leaf may be changing under its latch right now, so only its kind is
            // looked at, and not through a reference to the whole page.
            if unsafe { pin.kind_unlatched() } != K_INNER {
                return Ok(pno);
            }
            let p = unsafe { pin.unlatched() };
            if nslots(p) == 0 {
                break;
            }
            pno = child(p, route(p, k));
        }
        Err(self.damaged())
    }
    fn last_leaf(&self) -> Result<u32> {
        let mut pno = self.root.load(Acquire);
        for _ in 0..MAX_HEIGHT {
            let pin = self.store.pool.pin(&self.rel, pno)?;
            if unsafe { pin.kind_unlatched() } != K_INNER {
                return Ok(pno);
            }
            let p = unsafe { pin.unlatched() };
            if nslots(p) == 0 {
                break;
            }
            pno = child(p, nslots(p) - 1);
        }
        Err(self.damaged())
    }
    fn damaged(&self) -> Error {
        Error::new(ErrKind::Corrupt, format!("index file {} is damaged: its pages do not form a tree", self.rel.path.display()))
    }

    fn log_leaf(&self, kind: Rec, g: &mut WriteGuard, body: &mut Vec<u8>) -> Result<()> {
        if !body.is_empty() {
            self.store.wal.log(0, None, kind, &mut [g], false, body)?;
            body.clear();
        }
        Ok(())
    }

    /// Inserts entries in sorted order from position `from`. `check` marks a unique index:
    /// it tells whether an existing row with the same key is still in the way. When the
    /// insert stops early, everything before the returned position is in the tree.
    pub fn insert(
        &self,
        ents: &Entries,
        from: usize,
        check: Option<&dyn Fn(Tid, &[u8]) -> Result<KeyState>>,
    ) -> Result<Option<(usize, InsertStop)>> {
        let mut i = from;
        let mut body = Vec::new();
        let stripe_of = |i: usize| (hash_bytes(ents.key(i)) & 255) as usize;
        'outer: while i < ents.len() {
            let mut stripe: Option<(usize, MutexGuard<()>)> = None;
            if check.is_some() && !ents.has_null(i) {
                let s = stripe_of(i);
                stripe = Some((s, self.stripes[s].lock().unwrap()));
            }
            let tree = self.lock.read().unwrap();
            let mut g = self.store.pool.write(&self.rel, self.find_leaf(ents.get(i))?)?;
            // Entries come sorted, so the next one often goes right behind the last.
            let mut hint = usize::MAX;
            loop {
                let e = ents.get(i);
                let n = nslots(&g);
                let pos = if hint == n || (hint < n && item(&g, hint) >= e) { hint } else { lower_bound(&g, e) };
                hint = pos + 1;
                if stripe.is_some() {
                    let key = ents.key(i);
                    let n = nslots(&g);
                    let same = |j: usize| item(&g, j).starts_with(key);
                    let clear = (if pos > 0 { !same(pos - 1) } else { prev(&g) == 0 })
                        && (if pos < n { !same(pos) } else { next(&g) == 0 });
                    // Equal keys that all sit on this leaf are checked right here. That is
                    // the usual case: an UPDATE adds a version next to the one it replaces.
                    // Reading the rows while the leaf is latched cannot deadlock, because
                    // nobody holds a table page while waiting for an index page.
                    let (mut lo, mut hi) = (pos, pos);
                    while lo > 0 && same(lo - 1) {
                        lo -= 1;
                    }
                    while hi < n && same(hi) {
                        hi += 1;
                    }
                    let whole = (lo > 0 || prev(&g) == 0) && (hi < n || next(&g) == 0);
                    let mut checked = false;
                    if !clear && whole {
                        let rivals: Vec<Tid> = (lo..hi).map(|j| entry_tid(item(&g, j))).collect();
                        let mut verdict = Ok(None);
                        for t in rivals {
                            match check.unwrap()(t, key) {
                                Ok(KeyState::Free) => {}
                                Ok(KeyState::Taken) => verdict = Ok(Some(InsertStop::Duplicate(entry_tid(e)))),
                                Ok(KeyState::Pending(x)) => verdict = Ok(Some(InsertStop::Pending(x))),
                                Err(x) => verdict = Err(x),
                            }
                            if !matches!(verdict, Ok(None)) {
                                break;
                            }
                        }
                        if !matches!(verdict, Ok(None)) {
                            // Entries already placed on this leaf stay, so they get logged.
                            self.log_leaf(Rec::BtInsert, &mut g, &mut body)?;
                            return verdict.map(|stop| stop.map(|s| (i, s)));
                        }
                        checked = true;
                    }
                    if !clear && !checked {
                        // Equal keys may exist here or next door. Look them all up; the
                        // stripe keeps rivals out in the meantime.
                        self.log_leaf(Rec::BtInsert, &mut g, &mut body)?;
                        drop(g);
                        drop(tree);
                        for t in self.lookup(key)? {
                            match check.unwrap()(t, key)? {
                                KeyState::Free => {}
                                KeyState::Taken => return Ok(Some((i, InsertStop::Duplicate(entry_tid(e))))),
                                KeyState::Pending(x) => return Ok(Some((i, InsertStop::Pending(x)))),
                            }
                        }
                        self.insert_split(e)?;
                        i += 1;
                        continue 'outer;
                    }
                }
                if !fits(&g, e.len()) {
                    self.log_leaf(Rec::BtInsert, &mut g, &mut body)?;
                    drop(g);
                    drop(tree);
                    self.insert_split(e)?;
                    i += 1;
                    continue 'outer;
                }
                insert_item(&mut g, pos, e);
                body.extend_from_slice(&(pos as u16).to_le_bytes());
                body.extend_from_slice(&(e.len() as u16).to_le_bytes());
                body.extend_from_slice(e);
                i += 1;
                // Stay on this leaf while the next entry belongs here too.
                let mut stay = i < ents.len() && (next(&g) == 0 || ents.get(i) < item(&g, nslots(&g) - 1));
                if stay && check.is_some() {
                    if ents.has_null(i) {
                        stripe = None;
                    } else {
                        let s = stripe_of(i);
                        if stripe.as_ref().map(|x| x.0) != Some(s) {
                            // Only try: waiting while holding the leaf could deadlock.
                            match self.stripes[s].try_lock() {
                                Ok(m) => stripe = Some((s, m)),
                                Err(_) => stay = false,
                            }
                        }
                    }
                }
                if !stay {
                    self.log_leaf(Rec::BtInsert, &mut g, &mut body)?;
                    continue 'outer;
                }
            }
        }
        Ok(None)
    }

    /// Inserts one entry under the exclusive lock, splitting as needed.
    fn insert_split(&self, e: &[u8]) -> Result<()> {
        // A failure halfway leaves changed but unlogged pages in memory. Stop all writing
        // then; reopening the database restores the last consistent state. The gate keeps
        // a checkpoint from completing between the failure and the stop.
        let _gate = self.store.wal.gate.read().unwrap_or_else(|e| e.into_inner());
        self.split_inner(e).inspect_err(|_| self.store.wal.distrust())
    }

    fn split_inner(&self, e: &[u8]) -> Result<()> {
        let _tree = self.lock.write().unwrap();
        let pool = &self.store.pool;
        let mut path: Vec<(u32, usize)> = Vec::new();
        let mut pno = self.root.load(Acquire);
        let mut rightmost = true;
        loop {
            let g = pool.read(&self.rel, pno)?;
            if kind(&g) != K_INNER {
                break;
            }
            if path.len() == MAX_HEIGHT || nslots(&g) == 0 {
                return Err(self.damaged());
            }
            let i = route(&g, e);
            rightmost &= i + 1 == nslots(&g);
            path.push((pno, i));
            pno = child(&g, i);
        }
        let mut leaf = pool.write(&self.rel, pno)?;
        let pos = lower_bound(&leaf, e);
        if pos < nslots(&leaf) && item(&leaf, pos) == e {
            return Ok(());
        }
        if fits(&leaf, e.len()) {
            insert_item(&mut leaf, pos, e);
            let mut body = Vec::with_capacity(e.len() + 4);
            body.extend_from_slice(&(pos as u16).to_le_bytes());
            body.extend_from_slice(&(e.len() as u16).to_le_bytes());
            body.extend_from_slice(e);
            return self.log_leaf(Rec::BtInsert, &mut leaf, &mut body);
        }

        // Everything touched stays latched until the single log record is written.
        let mut held: Vec<WriteGuard> = Vec::new();
        let mut meta = pool.write(&self.rel, 0)?;
        let mut node = leaf;
        let mut pos = pos;
        let mut new_item = e.to_vec();
        loop {
            let k = kind(&node);
            let level = r16(&node, 32);
            let old = node.to_vec();
            let n = nslots(&old) + 1;
            let get = |i: usize| match i.cmp(&pos) {
                std::cmp::Ordering::Less => item(&old, i),
                std::cmp::Ordering::Equal => &new_item[..],
                std::cmp::Ordering::Greater => item(&old, i - 1),
            };
            let m = if rightmost && pos == n - 1 {
                // Ascending inserts: leave the left page nearly full. The slack takes the
                // entries that later updates of these rows add.
                (n - n / 10).min(n - 1)
            } else {
                let total: usize = (0..n).map(|i| get(i).len() + SLOT).sum();
                let (mut acc, mut m) = (0, 0);
                while m < n - 1 && acc < total / 2 {
                    acc += get(m).len() + SLOT;
                    m += 1;
                }
                m.max(1)
            };
            let mut right = self.alloc_page(&mut meta)?;
            page::init(&mut right, k);
            w16(&mut right, 32, level);
            let keep = lsn(&node);
            page::init(&mut node, k);
            set_lsn(&mut node, keep);
            w16(&mut node, 32, level);
            for i in 0..m {
                insert_item(&mut node, i, get(i));
            }
            let sep: Vec<u8> = if k == K_LEAF {
                let (a, b) = (get(m - 1), get(m));
                let c = a.iter().zip(b).take_while(|(x, y)| x == y).count();
                b[..c + 1].to_vec()
            } else {
                get(m)[4..].to_vec()
            };
            for i in m..n {
                let it = get(i);
                insert_item(&mut right, i - m, if k == K_INNER && i == m { &it[..4] } else { it });
            }
            if k == K_LEAF {
                let nx = next(&old);
                w32(&mut right, 24, nx);
                w32(&mut right, 28, node.pno());
                w32(&mut node, 24, right.pno());
                w32(&mut node, 28, prev(&old));
                if nx != 0 {
                    let mut g = pool.write(&self.rel, nx)?;
                    w32(&mut g, 28, right.pno());
                    held.push(g);
                }
            }
            new_item = right.pno().to_le_bytes().to_vec();
            new_item.extend_from_slice(&sep);
            let left_no = node.pno();
            held.push(node);
            held.push(right);
            match path.pop() {
                Some((pp, i)) => {
                    let mut parent = pool.write(&self.rel, pp)?;
                    pos = i + 1;
                    if fits(&parent, new_item.len()) {
                        insert_item(&mut parent, pos, &new_item);
                        held.push(parent);
                        break;
                    }
                    node = parent;
                }
                None => {
                    let mut root = self.alloc_page(&mut meta)?;
                    page::init(&mut root, K_INNER);
                    w16(&mut root, 32, level + 1);
                    insert_item(&mut root, 0, &left_no.to_le_bytes());
                    insert_item(&mut root, 1, &new_item);
                    w32(&mut meta, M_ROOT, root.pno());
                    self.root.store(root.pno(), Release);
                    held.push(root);
                    break;
                }
            }
        }
        held.push(meta);
        let mut refs: Vec<&mut WriteGuard> = held.iter_mut().collect();
        self.store.wal.log(0, None, Rec::Pages, &mut refs, false, &[])?;
        Ok(())
    }

    fn alloc_page(&self, meta: &mut WriteGuard) -> Result<WriteGuard<'_>> {
        let f = r32(meta, M_FREE);
        if f != 0 {
            let g = self.store.pool.write(&self.rel, f)?;
            w32(meta, M_FREE, next(&g));
            return Ok(g);
        }
        self.store.pool.extend(&self.rel)
    }

    /// TIDs of all entries with exactly this key.
    pub fn lookup(&self, key: &[u8]) -> Result<Vec<Tid>> {
        let mut c = Cursor::new(key.to_vec(), crate::types::successor(key), false);
        let mut v = Vec::new();
        while c.next(self, &mut v)? {}
        Ok(v)
    }

    /// Removes entries. Entries that are already gone are ignored.
    pub fn delete(&self, ents: &Entries) -> Result<()> {
        let mut i = 0;
        let mut body = Vec::new();
        while i < ents.len() {
            let tree = self.lock.read().unwrap();
            let mut g = self.store.pool.write(&self.rel, self.find_leaf(ents.get(i))?)?;
            loop {
                let e = ents.get(i);
                let pos = lower_bound(&g, e);
                if pos < nslots(&g) && item(&g, pos) == e {
                    remove_item(&mut g, pos);
                    body.extend_from_slice(&(pos as u16).to_le_bytes());
                }
                i += 1;
                let n = nslots(&g);
                if n == 0 || i >= ents.len() || ents.get(i) >= item(&g, n - 1) && next(&g) != 0 {
                    break;
                }
            }
            self.log_leaf(Rec::BtDelete, &mut g, &mut body)?;
            let empty = nslots(&g) == 0;
            drop(g);
            drop(tree);
            if empty {
                self.unlink_empty(ents.get(i - 1))?;
            }
        }
        Ok(())
    }

    /// Takes the empty leaf responsible for `k` out of the tree and onto the free list.
    fn unlink_empty(&self, k: &[u8]) -> Result<()> {
        let _gate = self.store.wal.gate.read().unwrap_or_else(|e| e.into_inner());
        self.unlink_inner(k).inspect_err(|_| self.store.wal.distrust())
    }

    fn unlink_inner(&self, k: &[u8]) -> Result<()> {
        let _tree = self.lock.write().unwrap();
        let pool = &self.store.pool;
        let mut parent = None;
        let mut pno = self.root.load(Acquire);
        for depth in 0.. {
            let g = pool.read(&self.rel, pno)?;
            if kind(&g) != K_INNER {
                break;
            }
            if depth == MAX_HEIGHT || nslots(&g) == 0 {
                return Err(self.damaged());
            }
            let i = route(&g, k);
            parent = Some((pno, i));
            pno = child(&g, i);
        }
        let Some((pp, i)) = parent else { return Ok(()) };
        let mut leaf = pool.write(&self.rel, pno)?;
        let mut par = pool.write(&self.rel, pp)?;
        // The last child of a node stays, so inner nodes never become empty.
        if nslots(&leaf) != 0 || nslots(&par) < 2 {
            return Ok(());
        }
        let (nx, pv) = (next(&leaf), prev(&leaf));
        let mut held = Vec::new();
        if nx != 0 {
            let mut g = pool.write(&self.rel, nx)?;
            w32(&mut g, 28, pv);
            held.push(g);
        }
        if pv != 0 {
            let mut g = pool.write(&self.rel, pv)?;
            w32(&mut g, 24, nx);
            held.push(g);
        }
        remove_item(&mut par, i);
        let mut meta = pool.write(&self.rel, 0)?;
        page::init(&mut leaf, K_FREE);
        w32(&mut leaf, 24, r32(&meta, M_FREE));
        w32(&mut meta, M_FREE, pno);
        held.extend([leaf, par, meta]);
        self.version.fetch_add(1, AcqRel);
        let mut refs: Vec<&mut WriteGuard> = held.iter_mut().collect();
        self.store.wal.log(0, None, Rec::Pages, &mut refs, false, &[])?;
        Ok(())
    }

    /// Builds a new index file from sorted entries, bottom up. The file is synced, so the
    /// build needs no logging; until the creating transaction commits, nobody can see it.
    pub fn build(store: &Store, rel: &Arc<RelFile>, ents: &Entries) -> Result<()> {
        let ps = store.pool.page_size;
        let fill = ps / 12;
        let mut w = Bulk { rel, ps, buf: Vec::new(), first: 1 };
        // Page 0 is the header and is written last.
        let mut level = 0u16;
        let mut seps: Vec<(Vec<u8>, u32)> = Vec::new();
        let mut page = vec![0u8; ps];
        let mut pno = 1u32;
        page::init(&mut page, K_LEAF);
        let mut last: Vec<u8> = Vec::new();
        for i in 0..ents.len() {
            let e = ents.get(i);
            if nslots(&page) > 0 && upper(&page) - lower(&page) < e.len() + SLOT + fill {
                w32(&mut page, 24, pno + 1);
                w.push(&mut page)?;
                page::init(&mut page, K_LEAF);
                w32(&mut page, 28, pno);
                pno += 1;
                let c = last.iter().zip(e).take_while(|(x, y)| x == y).count();
                if seps.is_empty() {
                    seps.push((Vec::new(), pno - 1));
                }
                seps.push((e[..c + 1].to_vec(), pno));
            }
            let n = nslots(&page);
            insert_item(&mut page, n, e);
            last.clear();
            last.extend_from_slice(e);
        }
        w.push(&mut page)?;
        let mut root = pno;
        while seps.len() > 1 {
            level += 1;
            let mut up: Vec<(Vec<u8>, u32)> = Vec::new();
            page::init(&mut page, K_INNER);
            w16(&mut page, 32, level);
            pno += 1;
            let mut it: Vec<u8> = Vec::new();
            for (k, c) in &seps {
                let n = nslots(&page);
                if n > 1 && upper(&page) - lower(&page) < k.len() + 4 + SLOT + fill {
                    w.push(&mut page)?;
                    page::init(&mut page, K_INNER);
                    w16(&mut page, 32, level);
                    pno += 1;
                }
                let n = nslots(&page);
                it.clear();
                it.extend_from_slice(&c.to_le_bytes());
                if n == 0 {
                    up.push((k.clone(), pno));
                } else {
                    it.extend_from_slice(k);
                }
                insert_item(&mut page, n, &it);
            }
            w.push(&mut page)?;
            root = pno;
            seps = up;
        }
        w.flush()?;
        page.fill(0);
        page::init(&mut page, K_META);
        w32(&mut page, M_ROOT, root);
        w.first = 0;
        w.push(&mut page)?;
        w.flush()?;
        rel.sync()
    }

    /// Walks the whole tree and checks its invariants. Returns the number of entries.
    pub fn check(&self) -> Result<usize> {
        let _t = self.lock.write().unwrap();
        let mut leaves = Vec::new();
        self.check_node(self.root.load(Acquire), &[], None, None, &mut leaves)?;
        let mut n = 0;
        for (i, &l) in leaves.iter().enumerate() {
            let g = self.store.pool.read(&self.rel, l)?;
            let (p, x) = (if i > 0 { leaves[i - 1] } else { 0 }, leaves.get(i + 1).copied().unwrap_or(0));
            if prev(&g) != p || next(&g) != x {
                return err!(Corrupt, "index {}: broken sibling links at leaf {l}", self.rel.id);
            }
            n += nslots(&g);
        }
        Ok(n)
    }
    fn check_node(&self, pno: u32, lo: &[u8], hi: Option<&[u8]>, level: Option<u16>, leaves: &mut Vec<u32>) -> Result<()> {
        let g = self.store.pool.read(&self.rel, pno)?.to_vec();
        let n = nslots(&g);
        let bad = |m: &str| err!(Corrupt, "index {}: {m} in page {pno}", self.rel.id);
        if level.is_some_and(|l| l != r16(&g, 32)) {
            return bad("wrong level");
        }
        if kind(&g) == K_LEAF {
            for i in 0..n {
                let e = item(&g, i);
                if e < lo || hi.is_some_and(|h| e >= h) || (i > 0 && item(&g, i - 1) >= e) {
                    return bad("entries out of order");
                }
            }
            leaves.push(pno);
            return Ok(());
        }
        if kind(&g) != K_INNER || n == 0 {
            return bad("unexpected page type");
        }
        for i in 0..n {
            let a = if i == 0 { lo } else { &item(&g, i)[4..] };
            let b = if i + 1 < n { Some(&item(&g, i + 1)[4..]) } else { hi };
            if b.is_some_and(|b| a >= b) {
                return bad("separators out of order");
            }
            self.check_node(child(&g, i), a, b, Some(r16(&g, 32) - 1), leaves)?;
        }
        Ok(())
    }
}

struct Bulk<'a> {
    rel: &'a Arc<RelFile>,
    ps: usize,
    buf: Vec<u8>,
    first: u32,
}
impl Bulk<'_> {
    fn push(&mut self, p: &mut [u8]) -> Result<()> {
        set_lsn(p, 1);
        let c = checksum(p);
        w32(p, 8, c);
        self.buf.extend_from_slice(p);
        if self.buf.len() >= 1 << 20 { self.flush() } else { Ok(()) }
    }
    fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            self.rel.write_direct(self.first, &self.buf, self.ps)?;
            self.first += (self.buf.len() / self.ps) as u32;
            self.buf.clear();
        }
        Ok(())
    }
}

/// A range scan that yields TIDs one leaf at a time and holds no latch in between.
pub struct Cursor {
    /// Inclusive lower bound.
    lo: Vec<u8>,
    /// Exclusive upper bound.
    hi: Option<Vec<u8>>,
    desc: bool,
    done: bool,
    /// Next leaf, and the tree version for which that pointer is good.
    at: Option<(u32, u64)>,
    /// Leaves in a row that gave nothing. More of them than the file has pages means
    /// the sibling pointers run in a circle.
    idle: u32,
}
impl Cursor {
    pub fn new(lo: Vec<u8>, hi: Option<Vec<u8>>, desc: bool) -> Cursor {
        let done = hi.as_ref().is_some_and(|h| *h <= lo);
        Cursor { lo, hi, desc, done, at: None, idle: 0 }
    }

    /// Appends the TIDs of the next leaf. Returns false once the range is exhausted.
    pub fn next(&mut self, t: &BTree, out: &mut Vec<Tid>) -> Result<bool> {
        if self.done {
            return Ok(false);
        }
        let _tree = t.lock.read().unwrap();
        let version = t.version.load(Acquire);
        if self.desc {
            let mut pno = match &self.hi {
                Some(h) => t.find_leaf(h)?,
                None => t.last_leaf()?,
            };
            for _ in 0..=t.rel.npages() {
                let g = t.store.pool.read(&t.rel, pno)?;
                let n = self.hi.as_ref().map_or(nslots(&g), |h| lower_bound(&g, h));
                if n == 0 {
                    // Sibling pointers are stable while the tree lock is held.
                    if prev(&g) == 0 {
                        self.done = true;
                        return Ok(false);
                    }
                    pno = prev(&g);
                    continue;
                }
                for i in (0..n).rev() {
                    let e = item(&g, i);
                    if e < &self.lo[..] {
                        self.done = true;
                        return Ok(true);
                    }
                    out.push(entry_tid(e));
                }
                self.hi = Some(item(&g, 0).to_vec());
                return Ok(true);
            }
            // Every page was passed without finding an entry or the first leaf.
            return Err(t.damaged());
        }
        let (pno, resumed) = match self.at {
            Some((p, v)) if v == version => (p, true),
            _ => (t.find_leaf(&self.lo)?, false),
        };
        let g = t.store.pool.read(&t.rel, pno)?;
        let n = nslots(&g);
        // A right sibling holds only larger entries: `lo` is by now the smallest key
        // past the last entry returned. Anything else is a damaged sibling pointer, and
        // following it could go on forever.
        if resumed && n > 0 && item(&g, 0) < &self.lo[..] {
            return Err(t.damaged());
        }
        let from = if resumed { 0 } else { lower_bound(&g, &self.lo) };
        let to = self.hi.as_ref().map_or(n, |h| if n > 0 && item(&g, n - 1) < &h[..] { n } else { lower_bound(&g, h) });
        out.reserve(to.saturating_sub(from));
        for i in from..to {
            out.push(entry_tid(item(&g, i)));
        }
        self.idle = if to > from { 0 } else { self.idle + 1 };
        if self.idle > t.rel.npages() {
            return Err(t.damaged());
        }
        if to < n || next(&g) == 0 {
            self.done = true;
        } else {
            self.at = Some((next(&g), version));
            if to > from {
                self.lo.clear();
                self.lo.extend_from_slice(item(&g, to - 1));
                self.lo.push(0);
            }
        }
        Ok(true)
    }
}
