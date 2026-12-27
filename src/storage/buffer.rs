//! Buffer pool.
//!
//! Every relation carries a direct page-number-to-frame table, so a cached page is
//! located and pinned without taking a lock: read the frame number, pin it
//! optimistically, then confirm the frame still holds the wanted page. Misses take a
//! striped I/O lock. Replacement is a clock sweep. A frame's `state` holds its pin
//! count, plus an EVICT bit that keeps new pins out while the frame changes hands.

use super::page;
use super::wal::Wal;
use crate::util::*;
use std::cell::UnsafeCell;
use std::fs::{File, OpenOptions};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

const NONE: u32 = u32::MAX;
const EVICT: u32 = 1 << 31;
const FAN: usize = 1024;
/// What the page table of a relation can address.
pub const MAX_PAGES: u32 = (FAN * FAN * FAN) as u32;

#[cfg(windows)]
pub fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    let mut n = 0;
    while n < buf.len() {
        match f.seek_read(&mut buf[n..], off + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}
#[cfg(windows)]
pub fn write_at(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut n = 0;
    while n < buf.len() {
        n += f.seek_write(&buf[n..], off + n as u64)?;
    }
    Ok(())
}
#[cfg(unix)]
pub fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let mut n = 0;
    while n < buf.len() {
        match f.read_at(&mut buf[n..], off + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}
#[cfg(unix)]
pub fn write_at(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

type Leaf = Box<[AtomicU32]>;
type Mid = Box<[OnceLock<Leaf>]>;

/// Three-level radix table from page number to frame number.
struct PageMap(Box<[OnceLock<Mid>]>);
impl PageMap {
    fn new() -> PageMap {
        PageMap((0..FAN).map(|_| OnceLock::new()).collect())
    }
    #[inline]
    fn get(&self, pno: u32) -> &AtomicU32 {
        let p = pno as usize;
        let mid = self.0[p / (FAN * FAN) % FAN].get_or_init(|| (0..FAN).map(|_| OnceLock::new()).collect());
        let leaf = mid[p / FAN % FAN].get_or_init(|| (0..FAN).map(|_| AtomicU32::new(NONE)).collect());
        &leaf[p % FAN]
    }
}

/// One file on disk: a heap or an index.
pub struct RelFile {
    pub id: u32,
    pub path: PathBuf,
    file: File,
    npages: AtomicU32,
    map: PageMap,
    dropped: AtomicBool,
    unsynced: AtomicBool,
}

impl RelFile {
    pub fn open(dir: &Path, id: u32, page_size: usize) -> Result<Arc<RelFile>> {
        let path = dir.join(format!("{id:08}.rel"));
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path)?;
        let n = file.metadata()?.len().div_ceil(page_size as u64) as u32;
        Ok(Arc::new(RelFile {
            id,
            path,
            file,
            npages: AtomicU32::new(n),
            map: PageMap::new(),
            dropped: AtomicBool::new(false),
            unsynced: AtomicBool::new(false),
        }))
    }
    #[inline]
    pub fn npages(&self) -> u32 {
        self.npages.load(Acquire)
    }
    /// Whole pages the file holds on disk right now.
    pub fn disk_pages(&self, page_size: usize) -> Result<u32> {
        Ok((self.file.metadata()?.len() / page_size as u64).min(u32::MAX as u64) as u32)
    }
    /// Used by recovery, which may replay records for pages the file does not have yet.
    pub fn ensure_pages(&self, n: u32) {
        self.npages.fetch_max(n, AcqRel);
    }
    /// Deletes the file. Cached pages are discarded instead of written back.
    pub fn drop_file(&self) {
        self.dropped.store(true, Release);
        let _ = std::fs::remove_file(&self.path);
    }
    pub fn is_dropped(&self) -> bool {
        self.dropped.load(Acquire)
    }
    pub fn sync(&self) -> Result<()> {
        if self.unsynced.swap(false, AcqRel) && !self.is_dropped() {
            if let Err(e) = self.file.sync_all() {
                self.unsynced.store(true, Release);
                return Err(e.into());
            }
        }
        Ok(())
    }
    /// Writes finished pages straight to the file, bypassing pool and WAL. Only valid for
    /// a relation nobody else can see yet; the caller must sync before committing.
    pub fn write_direct(&self, pno: u32, data: &[u8], page_size: usize) -> Result<()> {
        write_at(&self.file, data, pno as u64 * page_size as u64)?;
        self.unsynced.store(true, Release);
        self.npages.fetch_max(pno + (data.len() / page_size) as u32, AcqRel);
        Ok(())
    }
}

struct Frame {
    state: AtomicU32,
    usage: AtomicU8,
    dirty: AtomicBool,
    tag: AtomicU64,
    latch: RwLock<()>,
    /// Changed only while EVICT is held.
    rel: UnsafeCell<Option<Arc<RelFile>>>,
}

pub struct BufferPool {
    pub page_size: usize,
    frames: Box<[Frame]>,
    mem: *mut u8,
    layout: std::alloc::Layout,
    hand: AtomicUsize,
    fresh: AtomicUsize,
    io: Box<[Mutex<()>]>,
    wal: Arc<Wal>,
    pub reads: AtomicU64,
    pub writes: AtomicU64,
    /// Damaged pages met during recovery and not yet restored from the log.
    pub suspects: Mutex<FastSet<u64>>,
}
unsafe impl Send for BufferPool {}
unsafe impl Sync for BufferPool {}

impl Drop for BufferPool {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.mem, self.layout) }
    }
}

/// A pinned page. The frame cannot be reused while this exists.
pub struct Pin<'a> {
    pool: &'a BufferPool,
    f: usize,
}
impl Drop for Pin<'_> {
    #[inline]
    fn drop(&mut self) {
        self.pool.frames[self.f].state.fetch_sub(1, Release);
    }
}
impl<'a> Pin<'a> {
    #[inline]
    pub fn read(self) -> ReadGuard<'a> {
        let _latch = self.pool.frames[self.f].latch.read().unwrap();
        ReadGuard { _latch, pin: self }
    }
    #[inline]
    pub fn write(self) -> WriteGuard<'a> {
        let _latch = self.pool.frames[self.f].latch.write().unwrap();
        WriteGuard { _latch, pin: self }
    }
    /// Reads without latching. Only sound when something else rules out writers; the
    /// B-tree uses it for inner nodes, which change only under the exclusive tree lock.
    #[inline]
    pub unsafe fn unlatched(&self) -> &[u8] {
        std::slice::from_raw_parts(self.pool.ptr(self.f), self.pool.page_size)
    }
    /// The page kind, read without latching and without a reference to the page. Sound
    /// for any page whose kind cannot change while the caller looks: one that is part
    /// of a tree whose lock the caller holds.
    #[inline]
    pub unsafe fn kind_unlatched(&self) -> u16 {
        u16::from_le((self.pool.ptr(self.f).add(12) as *const u16).read_unaligned())
    }
}

pub struct ReadGuard<'a> {
    _latch: RwLockReadGuard<'a, ()>,
    pin: Pin<'a>,
}
impl Deref for ReadGuard<'_> {
    type Target = [u8];
    #[inline(always)]
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.pin.pool.ptr(self.pin.f), self.pin.pool.page_size) }
    }
}

pub struct WriteGuard<'a> {
    _latch: RwLockWriteGuard<'a, ()>,
    pin: Pin<'a>,
}
impl Drop for WriteGuard<'_> {
    /// A panic that unwinds through a latched page may leave it half changed and the
    /// change unlogged. Sessions catch panics and carry on, so the database is stopped
    /// here, before the latch opens: the page is then never written, nobody reads it,
    /// and a reopen restores it.
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.pin.pool.wal.distrust();
        }
    }
}
impl WriteGuard<'_> {
    pub fn mark_dirty(&self) {
        self.pin.pool.frames[self.pin.f].dirty.store(true, Release)
    }
    pub fn tag(&self) -> (u32, u32) {
        let t = self.pin.pool.frames[self.pin.f].tag.load(Relaxed);
        ((t >> 32) as u32, t as u32)
    }
    pub fn pno(&self) -> u32 {
        self.tag().1
    }
}
impl Deref for WriteGuard<'_> {
    type Target = [u8];
    #[inline(always)]
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.pin.pool.ptr(self.pin.f), self.pin.pool.page_size) }
    }
}
impl DerefMut for WriteGuard<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.pin.pool.ptr(self.pin.f), self.pin.pool.page_size) }
    }
}

#[inline(always)]
pub fn tag_of(rel: u32, pno: u32) -> u64 {
    (rel as u64) << 32 | pno as u64
}

impl BufferPool {
    pub fn new(page_size: usize, nframes: usize, wal: Arc<Wal>) -> Arc<BufferPool> {
        let nframes = nframes.max(64);
        let layout = std::alloc::Layout::from_size_align(page_size * nframes, 4096).unwrap();
        // Zeroed memory comes straight from the OS, so untouched frames cost nothing.
        let mem = unsafe { std::alloc::alloc_zeroed(layout) };
        if mem.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Arc::new(BufferPool {
            page_size,
            frames: (0..nframes)
                .map(|_| Frame {
                    state: AtomicU32::new(0),
                    usage: AtomicU8::new(0),
                    dirty: AtomicBool::new(false),
                    tag: AtomicU64::new(u64::MAX),
                    latch: RwLock::new(()),
                    rel: UnsafeCell::new(None),
                })
                .collect(),
            mem,
            layout,
            hand: AtomicUsize::new(0),
            fresh: AtomicUsize::new(0),
            io: (0..256).map(|_| Mutex::new(())).collect(),
            wal,
            reads: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            suspects: Mutex::new(Default::default()),
        })
    }

    pub fn nframes(&self) -> usize {
        self.frames.len()
    }

    #[inline(always)]
    fn ptr(&self, f: usize) -> *mut u8 {
        unsafe { self.mem.add(f * self.page_size) }
    }

    #[inline]
    fn try_pin(&self, f: usize, tag: u64) -> Option<Pin<'_>> {
        let fr = &self.frames[f];
        if fr.state.fetch_add(1, Acquire) & EVICT != 0 {
            fr.state.fetch_sub(1, Release);
            return None;
        }
        let pin = Pin { pool: self, f };
        if fr.tag.load(Acquire) == tag { Some(pin) } else { None }
    }

    /// Like `try_pin`, but waits out an eviction in progress. After `None` the evictor's
    /// write has reached the file, so a following sync covers it.
    fn pin_settled(&self, f: usize, tag: u64) -> Option<Pin<'_>> {
        loop {
            if let Some(p) = self.try_pin(f, tag) {
                return Some(p);
            }
            if self.frames[f].tag.load(Acquire) != tag {
                return None;
            }
            std::thread::yield_now();
        }
    }

    #[inline]
    pub fn pin(&self, rel: &Arc<RelFile>, pno: u32) -> Result<Pin<'_>> {
        let slot = rel.map.get(pno);
        let f = slot.load(Acquire);
        if f != NONE {
            if let Some(p) = self.try_pin(f as usize, tag_of(rel.id, pno)) {
                let u = &self.frames[f as usize].usage;
                if u.load(Relaxed) < 3 {
                    u.store(3, Relaxed);
                }
                return Ok(p);
            }
        }
        self.pin_slow(rel, pno)
    }

    #[cold]
    fn pin_slow(&self, rel: &Arc<RelFile>, pno: u32) -> Result<Pin<'_>> {
        // Page numbers also arrive from pages: child and sibling pointers, row addresses.
        // One that names no page is damage, and past the page table's reach it would be
        // taken for another page.
        if pno >= rel.npages() || pno >= MAX_PAGES {
            return Err(Error::new(
                ErrKind::Corrupt,
                format!("{} has no page {pno}: a reference to it is damaged", rel.path.display()),
            ));
        }
        let tag = tag_of(rel.id, pno);
        let _io = self.io[(hash_u64(tag) & 255) as usize].lock().unwrap();
        let slot = rel.map.get(pno);
        loop {
            let f = slot.load(Acquire);
            if f == NONE {
                break;
            }
            if let Some(p) = self.try_pin(f as usize, tag) {
                return Ok(p);
            }
            // Being evicted. The evictor clears the slot once the old copy is on disk.
            std::thread::yield_now();
        }
        let f = self.take_frame()?;
        let fr = &self.frames[f];
        let buf = unsafe { std::slice::from_raw_parts_mut(self.ptr(f), self.page_size) };
        let release = |e: Error| {
            fr.tag.store(u64::MAX, Release);
            fr.state.fetch_sub(EVICT, Release);
            Err(e)
        };
        match read_at(&rel.file, buf, pno as u64 * self.page_size as u64) {
            Ok(n) => buf[n..].fill(0),
            Err(e) => return release(e.into()),
        }
        self.reads.fetch_add(1, Relaxed);
        let sound = page::verify(buf);
        if !sound || !page::well_formed(buf) {
            if self.wal.recovering.load(Relaxed) {
                // Probably torn by the crash. The log must hold an image to repair it.
                self.suspects.lock().unwrap().insert(tag);
            } else {
                let what = if sound { "malformed page" } else { "checksum mismatch" };
                return release(Error::new(
                    ErrKind::Corrupt,
                    format!("{what} in {} page {pno}: the data file is damaged", rel.path.display()),
                ));
            }
        }
        unsafe { *fr.rel.get() = Some(rel.clone()) };
        fr.usage.store(1, Relaxed);
        fr.dirty.store(false, Relaxed);
        fr.tag.store(tag, Release);
        fr.state.fetch_sub(EVICT - 1, Release);
        slot.store(f as u32, Release);
        Ok(Pin { pool: self, f })
    }

    #[inline]
    pub fn read(&self, rel: &Arc<RelFile>, pno: u32) -> Result<ReadGuard<'_>> {
        Ok(self.pin(rel, pno)?.read())
    }
    #[inline]
    pub fn write(&self, rel: &Arc<RelFile>, pno: u32) -> Result<WriteGuard<'_>> {
        Ok(self.pin(rel, pno)?.write())
    }

    /// Appends a zeroed page to the relation and returns it latched.
    pub fn extend(&self, rel: &Arc<RelFile>) -> Result<WriteGuard<'_>> {
        let Ok(pno) = rel.npages.try_update(AcqRel, Acquire, |n| (n < MAX_PAGES).then_some(n + 1)) else {
            return err!(Other, "{} has reached the largest size a table or index can have", rel.path.display());
        };
        self.write(rel, pno)
    }

    /// Returns a frame in EVICT state, already detached from its old page.
    fn take_frame(&self) -> Result<usize> {
        let n = self.frames.len();
        if self.fresh.load(Relaxed) < n {
            let f = self.fresh.fetch_add(1, Relaxed);
            if f < n && self.frames[f].state.compare_exchange(0, EVICT, AcqRel, Relaxed).is_ok() {
                return Ok(f);
            }
        }
        let mut failed = None;
        for step in 0..n * 64 {
            let f = self.hand.fetch_add(1, Relaxed) % n;
            let fr = &self.frames[f];
            if fr.state.load(Relaxed) != 0 {
                if step > n * 4 {
                    std::thread::yield_now();
                }
                continue;
            }
            let u = fr.usage.load(Relaxed);
            if u > 0 {
                fr.usage.store(u - 1, Relaxed);
                continue;
            }
            if fr.state.compare_exchange(0, EVICT, AcqRel, Relaxed).is_err() {
                continue;
            }
            let rel = unsafe { &mut *fr.rel.get() };
            if let Some(r) = rel {
                let tag = fr.tag.load(Relaxed);
                if fr.dirty.load(Acquire) && !r.is_dropped() {
                    let buf = unsafe { std::slice::from_raw_parts_mut(self.ptr(f), self.page_size) };
                    let res = self.wal.flush(page::lsn(buf)).and_then(|_| {
                        let c = page::checksum(buf);
                        w32(buf, 8, c);
                        write_at(&r.file, buf, (tag as u32) as u64 * self.page_size as u64)?;
                        r.unsynced.store(true, Release);
                        Ok(())
                    });
                    if let Err(e) = res {
                        // This page has to stay. One that needs no writing may still turn up.
                        fr.state.fetch_sub(EVICT, Release);
                        failed = Some(e);
                        continue;
                    }
                    self.writes.fetch_add(1, Relaxed);
                }
                fr.dirty.store(false, Relaxed);
                fr.tag.store(u64::MAX, Release);
                r.map.get(tag as u32).store(NONE, Release);
                *rel = None;
            }
            return Ok(f);
        }
        match failed {
            Some(e) => Err(e),
            None => err!(Other, "buffer pool exhausted: every page is in use (increase buffer_pool_mb)"),
        }
    }

    /// Writes out every dirty page, in file order and in large runs.
    pub fn flush_all(&self) -> Result<()> {
        let mut dirty: Vec<(u64, u32)> = Vec::new();
        for (i, fr) in self.frames.iter().enumerate().take(self.fresh.load(Relaxed)) {
            if fr.dirty.load(Acquire) {
                dirty.push((fr.tag.load(Acquire), i as u32));
            }
        }
        dirty.sort_unstable();
        const RUN: usize = 32;
        let mut buf = Vec::with_capacity(RUN * self.page_size);
        let mut i = 0;
        while i < dirty.len() {
            let start = dirty[i].0;
            // Pins stay until the write finishes, so nobody can evict one of these pages
            // and read back a stale copy.
            let mut pins = Vec::with_capacity(RUN);
            let mut max_lsn = 0;
            let mut rel: Option<Arc<RelFile>> = None;
            buf.clear();
            while i < dirty.len() && pins.len() < RUN && dirty[i].0 == start + pins.len() as u64 {
                let (tag, f) = dirty[i];
                let fr = &self.frames[f as usize];
                let Some(pin) = self.pin_settled(f as usize, tag) else {
                    // Already evicted, and therefore written.
                    if pins.is_empty() {
                        i += 1;
                    }
                    break;
                };
                i += 1;
                if rel.is_none() {
                    rel = unsafe { (*fr.rel.get()).clone() };
                }
                {
                    // A latch is poisoned by a panic that may have left its page half changed.
                    // The log stopped before the latch opened, so the write below is refused.
                    let _l = fr.latch.read().unwrap_or_else(|e| e.into_inner());
                    fr.dirty.store(false, Release);
                    let p = unsafe { std::slice::from_raw_parts(self.ptr(f as usize), self.page_size) };
                    max_lsn = max_lsn.max(page::lsn(p));
                    let at = buf.len();
                    buf.extend_from_slice(p);
                    let c = page::checksum(&buf[at..]);
                    w32(&mut buf[at..], 8, c);
                }
                pins.push(pin);
            }
            let Some(rel) = rel else { continue };
            if rel.is_dropped() {
                continue;
            }
            let res = self.wal.flush(max_lsn).and_then(|_| {
                write_at(&rel.file, &buf, (start as u32) as u64 * self.page_size as u64)?;
                rel.unsynced.store(true, Release);
                Ok(())
            });
            if let Err(e) = res {
                for p in &pins {
                    self.frames[p.f].dirty.store(true, Release);
                }
                return Err(e);
            }
            self.writes.fetch_add(pins.len() as u64, Relaxed);
        }
        Ok(())
    }
}
