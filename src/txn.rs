//! Transactions: ids, snapshots, table locks, row-conflict waits, deadlock detection.
//!
//! Row versions carry the ids of the inserting and the deleting transaction. A rollback
//! physically reverts its versions *before* the transaction leaves the active set, so any
//! id that is not active is committed. Visibility therefore needs only the snapshot, and
//! no commit-status table.

use crate::util::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Set from another thread to stop a running statement.
pub type Cancel = Arc<AtomicBool>;

pub fn check_cancel(c: &AtomicBool) -> Result<()> {
    if c.load(Relaxed) { err!(Canceled, "query canceled") } else { Ok(()) }
}

pub struct Active {
    pub xid: u64,
    /// Identifies the transaction to the lock manager, which also serves transactions
    /// that never write and so have no xid.
    pub owner: u64,
    pub first_lsn: AtomicU64,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub xmin: u64,
    pub xmax: u64,
    pub active: Vec<u64>,
    pub own: u64,
}
impl Snapshot {
    /// Whether changes made by `xid` are visible.
    #[inline(always)]
    pub fn sees(&self, xid: u64) -> bool {
        xid < self.xmin || xid == self.own || (xid < self.xmax && self.active.binary_search(&xid).is_err())
    }
    #[inline(always)]
    pub fn visible(&self, xmin: u64, xmax: u64) -> bool {
        self.sees(xmin) && (xmax == 0 || !self.sees(xmax))
    }
}

/// Keeps vacuum away from versions a snapshot may still read.
pub struct SnapGuard {
    mgr: Arc<TxnMgr>,
    pub snap: Snapshot,
    key: u64,
}
impl Drop for SnapGuard {
    fn drop(&mut self) {
        let mut i = self.mgr.inner.lock().unwrap();
        if let Some(n) = i.snaps.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                i.snaps.remove(&self.key);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LockMode {
    Shared,
    Exclusive,
}

#[derive(Default)]
struct Lock {
    shared: Vec<u64>,
    exclusive: Option<u64>,
    /// Owners waiting for exclusive access. New shared requests queue behind them.
    waiting: Vec<u64>,
}

struct Inner {
    next_xid: u64,
    next_owner: u64,
    /// Sorted by xid.
    active: Vec<Arc<Active>>,
    snaps: BTreeMap<u64, usize>,
    locks: FastMap<String, Lock>,
    waits: FastMap<u64, Vec<u64>>,
}

pub struct TxnMgr {
    inner: Mutex<Inner>,
    cv: Condvar,
    pub deadlocks: AtomicU64,
    /// Set once a transaction was abandoned. It never ends, so nobody may wait for one.
    halted: AtomicBool,
}

impl TxnMgr {
    pub fn new(next_xid: u64) -> Arc<TxnMgr> {
        Arc::new(TxnMgr {
            inner: Mutex::new(Inner {
                next_xid,
                next_owner: 1,
                active: Vec::new(),
                snaps: BTreeMap::new(),
                locks: Default::default(),
                waits: Default::default(),
            }),
            cv: Condvar::new(),
            deadlocks: AtomicU64::new(0),
            halted: AtomicBool::new(false),
        })
    }

    pub fn next_xid(&self) -> u64 {
        self.inner.lock().unwrap().next_xid
    }
    pub fn new_owner(&self) -> u64 {
        let mut i = self.inner.lock().unwrap();
        i.next_owner += 1;
        i.next_owner
    }
    pub fn begin_write(&self, owner: u64) -> Arc<Active> {
        let mut i = self.inner.lock().unwrap();
        let xid = i.next_xid;
        i.next_xid += 1;
        let a = Arc::new(Active { xid, owner, first_lsn: AtomicU64::new(0) });
        i.active.push(a.clone());
        a
    }
    /// Re-registers a transaction found unfinished in the log, so recovery can undo it.
    pub fn adopt(&self, xid: u64, first_lsn: u64) -> Arc<Active> {
        let mut i = self.inner.lock().unwrap();
        i.next_owner += 1;
        let a = Arc::new(Active { xid, owner: i.next_owner, first_lsn: AtomicU64::new(first_lsn) });
        i.active.push(a.clone());
        i.active.sort_by_key(|a| a.xid);
        a
    }

    /// Ends a transaction: publishes its changes, releases its locks, wakes waiters.
    pub fn finish(&self, xid: Option<u64>, owner: u64, locks: &[(String, LockMode)]) {
        let mut i = self.inner.lock().unwrap();
        if let Some(x) = xid {
            i.active.retain(|a| a.xid != x);
        }
        for (name, _) in locks {
            if let Some(l) = i.locks.get_mut(name) {
                l.shared.retain(|o| *o != owner);
                if l.exclusive == Some(owner) {
                    l.exclusive = None;
                }
                if l.shared.is_empty() && l.exclusive.is_none() && l.waiting.is_empty() {
                    i.locks.remove(name);
                }
            }
        }
        let wake = !i.waits.is_empty();
        drop(i);
        if wake {
            self.cv.notify_all();
        }
    }

    /// Gives up on a transaction whose commit or rollback failed halfway. Its changes
    /// are neither undone nor known to be durable, so it stays in the active set and
    /// nobody sees them. Its locks are released. The log has stopped by then; reopening
    /// the database settles what became of the transaction.
    pub fn abandon(&self, owner: u64, locks: &[(String, LockMode)]) {
        self.halted.store(true, Release);
        self.finish(None, owner, locks);
        self.cv.notify_all();
    }

    pub fn snapshot(self: &Arc<Self>, own: Option<u64>) -> SnapGuard {
        let mut i = self.inner.lock().unwrap();
        let xmax = i.next_xid;
        let active: Vec<u64> = i.active.iter().map(|a| a.xid).filter(|x| Some(*x) != own).collect();
        let xmin = active.first().copied().unwrap_or(xmax);
        // Our own xid may be the oldest one running; it must hold back vacuum as well.
        let key = own.map_or(xmin, |o| o.min(xmin));
        *i.snaps.entry(key).or_insert(0) += 1;
        SnapGuard { mgr: self.clone(), snap: Snapshot { xmin: key, xmax, active, own: own.unwrap_or(0) }, key }
    }

    /// Versions deleted by a transaction below this are invisible to everyone, forever.
    pub fn horizon(&self) -> u64 {
        let i = self.inner.lock().unwrap();
        let a = i.active.first().map_or(i.next_xid, |a| a.xid);
        i.snaps.keys().next().map_or(a, |s| a.min(*s))
    }
    pub fn is_active(&self, xid: u64) -> bool {
        self.inner.lock().unwrap().active.binary_search_by_key(&xid, |a| a.xid).is_ok()
    }
    pub fn active_count(&self) -> usize {
        self.inner.lock().unwrap().active.len()
    }
    pub fn oldest_first_lsn(&self) -> u64 {
        let i = self.inner.lock().unwrap();
        i.active.iter().map(|a| a.first_lsn.load(Acquire)).filter(|l| *l != 0).min().unwrap_or(u64::MAX)
    }

    /// Records whom `me` waits for, fails if that closes a cycle, then sleeps for a while.
    fn block<'a>(&'a self, mut i: MutexGuard<'a, Inner>, me: u64, on: Vec<u64>, cancel: &AtomicBool) -> Result<MutexGuard<'a, Inner>> {
        let mut stack = on.clone();
        let mut seen: Vec<u64> = Vec::new();
        i.waits.insert(me, on);
        while let Some(o) = stack.pop() {
            if o == me {
                i.waits.remove(&me);
                self.deadlocks.fetch_add(1, Relaxed);
                return err!(Deadlock, "deadlock detected: this transaction was chosen as the victim and rolled back");
            }
            if !seen.contains(&o) {
                seen.push(o);
                if let Some(n) = i.waits.get(&o) {
                    stack.extend_from_slice(n);
                }
            }
        }
        let mut i = self.cv.wait_timeout(i, Duration::from_millis(50)).unwrap().0;
        i.waits.remove(&me);
        check_cancel(cancel)?;
        Ok(i)
    }

    /// Waits until transaction `xid` has committed or rolled back.
    pub fn wait_for(&self, me: u64, xid: u64, cancel: &AtomicBool) -> Result<()> {
        let mut i = self.inner.lock().unwrap();
        loop {
            let Some(owner) = i.active.iter().find(|a| a.xid == xid).map(|a| a.owner) else { return Ok(()) };
            if self.halted.load(Acquire) {
                return err!(Io, "the database stopped writing after an earlier failure; reopen it to recover");
            }
            i = self.block(i, me, vec![owner], cancel)?;
        }
    }

    /// Takes a table lock. The caller records it and passes it to `finish`.
    pub fn lock(&self, me: u64, name: &str, mode: LockMode, cancel: &AtomicBool) -> Result<()> {
        let mut i = self.inner.lock().unwrap();
        let mut queued = false;
        loop {
            let l = i.locks.entry(name.to_string()).or_default();
            let mut on: Vec<u64> = Vec::new();
            on.extend(l.exclusive.filter(|o| *o != me));
            match mode {
                LockMode::Shared => {
                    if l.exclusive != Some(me) && !l.shared.contains(&me) {
                        on.extend(l.waiting.iter().filter(|o| **o != me));
                    }
                }
                LockMode::Exclusive => on.extend(l.shared.iter().filter(|o| **o != me)),
            }
            if on.is_empty() {
                if queued {
                    l.waiting.retain(|o| *o != me);
                }
                match mode {
                    LockMode::Shared if !l.shared.contains(&me) => l.shared.push(me),
                    LockMode::Exclusive => l.exclusive = Some(me),
                    _ => {}
                }
                return Ok(());
            }
            if mode == LockMode::Exclusive && !queued {
                l.waiting.push(me);
                queued = true;
            }
            match self.block(i, me, on, cancel) {
                Ok(g) => i = g,
                Err(e) => {
                    let mut i = self.inner.lock().unwrap();
                    if let Some(l) = i.locks.get_mut(name) {
                        l.waiting.retain(|o| *o != me);
                    }
                    drop(i);
                    self.cv.notify_all();
                    return Err(e);
                }
            }
        }
    }
}
