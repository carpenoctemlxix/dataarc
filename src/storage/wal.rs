//! Write-ahead log.
//!
//! An LSN is a byte position in one endless log stream, stored as fixed-size segment
//! files. Appends go to a memory buffer under a short lock. Commits flush: the first
//! committer writes and syncs everything buffered so far, and those queued behind it
//! usually find their records already durable (group commit).
//!
//! The first change to a page after a checkpoint logs the whole page, so a page torn by
//! a crash mid-write can always be rebuilt.
//!
//! Record: `len u32 | crc u32 | lsn u64 | txn u64 | kind u8 | npages u8 | pages | body`

use super::buffer::{read_at, write_at, WriteGuard};
use super::page;
use crate::util::*;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, Weak};

pub const SEGMENT: u64 = 64 << 20;
const REC_HDR: usize = 26;
/// Appenders push the buffer to the OS once it grows past this.
const BUF_LIMIT: usize = 8 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Rec {
    HeapInsert = 1,
    HeapDelete = 2,
    HeapUndoInsert = 3,
    HeapUndoDelete = 4,
    HeapVacuum = 5,
    BtInsert = 6,
    BtDelete = 7,
    /// Images of several pages that must change together, such as a node split.
    Pages = 8,
    Commit = 9,
    Abort = 10,
}
impl Rec {
    fn from(b: u8) -> Option<Rec> {
        use Rec::*;
        [HeapInsert, HeapDelete, HeapUndoInsert, HeapUndoDelete, HeapVacuum, BtInsert, BtDelete, Pages, Commit, Abort]
            .into_iter()
            .find(|r| *r as u8 == b)
    }
}

const P_DELTA: u8 = 0;
const P_IMAGE: u8 = 1;
/// The page started out empty; replay formats it before applying the change.
const P_INIT: u8 = 2;

struct Inner {
    buf: Vec<u8>,
    start: u64,
}
struct Writer {
    spare: Vec<u8>,
    seg: u64,
    file: Option<File>,
}

pub struct Wal {
    dir: PathBuf,
    inner: Mutex<Inner>,
    writer: Mutex<Writer>,
    flushed: AtomicU64,
    /// Pages whose LSN is below this need a full image on their next change.
    redo: AtomicU64,
    pub recovering: AtomicBool,
    failed: AtomicBool,
    pub syncs: AtomicU64,
    /// Whether a background thread is writing the buffer out.
    draining: AtomicBool,
    /// Held shared by changes that span several pages and can fail halfway, until they
    /// have either been logged or stopped the log. A checkpoint takes it exclusively
    /// before it commits to its result, so it cannot slip in between a failure and the
    /// stop and make half a change permanent.
    pub gate: std::sync::RwLock<()>,
    /// Set when pages in memory may be half changed. See `distrust`.
    suspect: AtomicBool,
    me: Weak<Wal>,
}

fn seg_path(dir: &Path, seg: u64) -> PathBuf {
    dir.join(format!("{seg:010}.wal"))
}

impl Wal {
    pub fn open(dir: &Path, at: u64, redo: u64) -> Arc<Wal> {
        Arc::new_cyclic(|me| Wal {
            dir: dir.to_path_buf(),
            inner: Mutex::new(Inner { buf: Vec::with_capacity(1 << 20), start: at }),
            writer: Mutex::new(Writer { spare: Vec::with_capacity(1 << 20), seg: u64::MAX, file: None }),
            flushed: AtomicU64::new(at),
            redo: AtomicU64::new(redo),
            recovering: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            syncs: AtomicU64::new(0),
            draining: AtomicBool::new(false),
            gate: std::sync::RwLock::new(()),
            suspect: AtomicBool::new(false),
            me: me.clone(),
        })
    }

    /// Writes a filled buffer without making the caller wait, so that large changes can
    /// compute and write at the same time. A caller that gets far ahead has to help.
    fn drain_soon(&self, size: usize) -> Result<()> {
        if size > 4 * BUF_LIMIT {
            return self.drain(&mut self.writer.lock().unwrap()).map(drop);
        }
        if !self.draining.swap(true, AcqRel) {
            let wal = self.me.upgrade().unwrap();
            let run = move || {
                // A failure is remembered in `failed` and stops the next writer.
                let _ = wal.drain(&mut wal.writer.lock().unwrap());
                wal.draining.store(false, Release);
            };
            if std::thread::Builder::new().spawn(run).is_err() {
                self.draining.store(false, Release);
                return self.drain(&mut self.writer.lock().unwrap()).map(drop);
            }
        }
        Ok(())
    }
    /// Waits for the background writer, so that no file is in use afterwards.
    pub fn quiesce(&self) {
        while self.draining.load(Acquire) {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }

    /// Refuses all further writes. Data on disk stays consistent and recovers on reopen.
    /// Pages in memory may hold changes the log knows nothing of, so from here on no
    /// page is written and no checkpoint completes: see `flush` and `stopped`.
    pub fn poison(&self) {
        self.failed.store(true, Release);
    }
    /// Stops the log because a change broke off in the middle: a page, or a group of
    /// pages that belong together, may be half changed in memory. Unlike after a failed
    /// log write, even reading is unsafe from here on, so statements are refused too.
    pub fn distrust(&self) {
        self.suspect.store(true, Release);
        self.poison();
    }
    pub fn trusted(&self) -> Result<()> {
        if self.suspect.load(Acquire) {
            return err!(Io, "the database stopped after an internal failure; reopen it to recover");
        }
        Ok(())
    }
    pub fn stopped(&self) -> Result<()> {
        if self.failed.load(Acquire) {
            return err!(Io, "the write-ahead log failed earlier; reopen the database to recover");
        }
        Ok(())
    }

    pub fn end(&self) -> u64 {
        let i = self.inner.lock().unwrap();
        i.start + i.buf.len() as u64
    }

    /// Repositions an idle log, once recovery has found where it really ends.
    pub fn reset_to(&self, at: u64) {
        let mut i = self.inner.lock().unwrap();
        assert!(i.buf.is_empty());
        i.start = at;
        self.flushed.store(at, Release);
    }

    /// Starts a checkpoint. Returns the new redo point and the oldest LSN that undo could
    /// still need. `oldest` runs under the append lock, which makes the two consistent.
    pub fn begin_checkpoint(&self, oldest: impl FnOnce() -> u64) -> (u64, u64) {
        let i = self.inner.lock().unwrap();
        let lsn = i.start + i.buf.len() as u64;
        self.redo.store(lsn, Release);
        (lsn, oldest().min(lsn))
    }

    fn encode(&self, out: &mut Vec<u8>, txn: u64, kind: Rec, pages: &[&mut WriteGuard], init: bool, body: &[u8], redo: u64) {
        out.clear();
        out.resize(16, 0);
        out.extend_from_slice(&txn.to_le_bytes());
        out.push(kind as u8);
        out.push(pages.len() as u8);
        for p in pages {
            let (rel, pno) = p.tag();
            out.extend_from_slice(&rel.to_le_bytes());
            out.extend_from_slice(&pno.to_le_bytes());
            if init {
                out.push(P_INIT);
            } else if kind == Rec::Pages || page::lsn(p) <= redo {
                out.push(P_IMAGE);
                // Leave out the unused middle of slotted pages.
                let (lo, hi) = match page::kind(p) {
                    page::K_HEAP | page::K_LEAF | page::K_INNER => (page::lower(p), page::upper(p)),
                    _ => (p.len(), p.len()),
                };
                out.extend_from_slice(&(lo as u16).to_le_bytes());
                out.extend_from_slice(&(hi as u16).to_le_bytes());
                out.extend_from_slice(&p[..lo]);
                out.extend_from_slice(&p[hi..]);
            } else {
                out.push(P_DELTA);
            }
        }
        out.extend_from_slice(body);
        let len = out.len() as u32;
        w32(out, 0, len);
        let crc = crc32c(len, &out[16..]);
        w32(out, 4, crc);
    }

    /// Logs a change already made to `pages`, which the caller holds exclusively latched.
    /// `first_lsn` belongs to the owning transaction and marks where its undo data begins.
    pub fn log(
        &self,
        txn: u64,
        first_lsn: Option<&AtomicU64>,
        kind: Rec,
        pages: &mut [&mut WriteGuard],
        init: bool,
        body: &[u8],
    ) -> Result<u64> {
        thread_local!(static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) });
        if self.failed.load(Acquire) {
            return err!(Io, "the write-ahead log failed earlier; reopen the database to recover");
        }
        BUF.with(|b| {
            let mut rec = b.borrow_mut();
            // Dirty before logging: a checkpoint starting right after must see these pages.
            for p in pages.iter() {
                p.mark_dirty();
            }
            loop {
                let redo = self.redo.load(Acquire);
                self.encode(&mut rec, txn, kind, pages, init, body, redo);
                let mut i = self.inner.lock().unwrap();
                if self.redo.load(Acquire) != redo {
                    continue; // A checkpoint began; this page may now need an image.
                }
                let lsn = i.start + i.buf.len() as u64;
                w64(&mut rec, 8, lsn);
                if let Some(f) = first_lsn {
                    if f.load(Relaxed) == 0 {
                        f.store(lsn, Release);
                    }
                }
                i.buf.extend_from_slice(&rec);
                let end = lsn + rec.len() as u64;
                let size = i.buf.len();
                drop(i);
                for p in pages.iter_mut() {
                    page::set_lsn(p, end);
                }
                if size > BUF_LIMIT {
                    self.drain_soon(size)?;
                }
                return Ok(end);
            }
        })
    }

    /// Moves the buffer to the segment files without syncing. Returns the end position.
    fn drain(&self, w: &mut Writer) -> Result<u64> {
        if self.failed.load(Acquire) {
            return err!(Io, "the write-ahead log failed earlier; reopen the database to recover");
        }
        let (data, mut lsn) = {
            let mut i = self.inner.lock().unwrap();
            let start = i.start;
            i.start += i.buf.len() as u64;
            let spare = std::mem::take(&mut w.spare);
            (std::mem::replace(&mut i.buf, spare), start)
        };
        let res = (|| -> Result<()> {
            let mut d = &data[..];
            while !d.is_empty() {
                let seg = lsn / SEGMENT;
                if w.seg != seg || w.file.is_none() {
                    if let Some(f) = w.file.take() {
                        f.sync_all()?;
                    }
                    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(seg_path(&self.dir, seg))?;
                    if f.metadata()?.len() < SEGMENT {
                        f.set_len(SEGMENT)?;
                        // Likely new. Commits written to it must not vanish with its name.
                        sync_dir(&self.dir)?;
                    }
                    w.file = Some(f);
                    w.seg = seg;
                }
                let off = lsn % SEGMENT;
                let n = d.len().min((SEGMENT - off) as usize);
                write_at(w.file.as_ref().unwrap(), &d[..n], off)?;
                d = &d[n..];
                lsn += n as u64;
            }
            Ok(())
        })();
        let mut data = data;
        data.clear();
        if data.capacity() <= 4 * BUF_LIMIT {
            w.spare = data;
        }
        if res.is_err() {
            self.failed.store(true, Release);
        }
        res?;
        Ok(lsn)
    }

    /// Makes the log durable up to `lsn`.
    pub fn flush(&self, lsn: u64) -> Result<()> {
        // Page writes ask here first. After a failure a page may carry unlogged changes
        // under an LSN that is long durable, so the answer has to be no, whatever the LSN.
        self.stopped()?;
        if self.flushed.load(Acquire) >= lsn {
            return Ok(());
        }
        let mut w = self.writer.lock().unwrap();
        if self.flushed.load(Acquire) >= lsn {
            return Ok(());
        }
        let end = self.drain(&mut w)?;
        if let Some(f) = &w.file {
            if let Err(e) = f.sync_data() {
                // After a failed sync the OS may have dropped the data. Never retry.
                self.failed.store(true, Release);
                return Err(e.into());
            }
        }
        self.syncs.fetch_add(1, Relaxed);
        self.flushed.fetch_max(end, AcqRel);
        Ok(())
    }

    /// Removes or recycles segments that lie entirely below `lsn`.
    pub fn recycle(&self, lsn: u64) {
        let keep = lsn / SEGMENT;
        let _w = self.writer.lock().unwrap();
        let mut segs = list_segments(&self.dir);
        segs.sort_unstable();
        let mut next = segs.last().map_or(0, |s| s + 1);
        let cur = self.end() / SEGMENT;
        for s in segs.into_iter().filter(|s| *s < keep) {
            let p = seg_path(&self.dir, s);
            // Reusing written files avoids growing new ones during commits. Stale content
            // is harmless: every record states its own LSN.
            if next <= cur + 3 && std::fs::rename(&p, seg_path(&self.dir, next)).is_ok() {
                next += 1;
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
        // A renamed segment is written to next. If its new name were lost, the commits in
        // it would be too, so the writer stays locked until the names are safe.
        if sync_dir(&self.dir).is_err() {
            self.poison();
        }
    }

    /// Cuts everything from `lsn` on, so remains of a torn tail can never be replayed.
    pub fn truncate_after(&self, lsn: u64) -> Result<()> {
        let seg = lsn / SEGMENT;
        for s in list_segments(&self.dir) {
            if s > seg {
                std::fs::remove_file(seg_path(&self.dir, s))?;
            }
        }
        let p = seg_path(&self.dir, seg);
        if p.exists() {
            let f = OpenOptions::new().write(true).open(p)?;
            f.set_len(lsn % SEGMENT)?;
            f.set_len(SEGMENT)?;
            f.sync_all()?;
        }
        sync_dir(&self.dir)?;
        Ok(())
    }
}

fn list_segments(dir: &Path) -> Vec<u64> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".wal")?.parse().ok())
        .collect()
}

// ---------------------------------------------------------------- reading

pub struct PageRef<'a> {
    pub rel: u32,
    pub pno: u32,
    pub init: bool,
    /// Lower bound, upper bound, and the bytes outside them.
    pub image: Option<(usize, usize, &'a [u8])>,
}
pub struct Record<'a> {
    pub lsn: u64,
    pub end: u64,
    pub txn: u64,
    pub kind: Rec,
    pub pages: Vec<PageRef<'a>>,
    pub body: &'a [u8],
}

pub struct WalReader {
    dir: PathBuf,
    pub pos: u64,
    page_size: usize,
    win: Vec<u8>,
    win_start: u64,
    file: Option<(u64, File)>,
}

impl WalReader {
    pub fn new(dir: &Path, pos: u64, page_size: usize) -> WalReader {
        WalReader { dir: dir.to_path_buf(), pos, page_size, win: Vec::new(), win_start: pos, file: None }
    }

    /// Makes `n` bytes at `pos` available in the window. False where the log ends. A
    /// failed read is an error and not an end: recovery cuts the log where reading stops.
    fn need(&mut self, n: usize) -> Result<bool> {
        let off = (self.pos - self.win_start) as usize;
        if off + n <= self.win.len() {
            return Ok(true);
        }
        self.win.drain(..off);
        self.win_start = self.pos;
        while self.win.len() < n {
            let at = self.win_start + self.win.len() as u64;
            let seg = at / SEGMENT;
            if self.file.as_ref().map(|f| f.0) != Some(seg) {
                match File::open(seg_path(&self.dir, seg)) {
                    Ok(f) => self.file = Some((seg, f)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                    Err(e) => return Err(e.into()),
                }
            }
            let off = at % SEGMENT;
            let want = ((SEGMENT - off) as usize).min((4 << 20).max(n - self.win.len()));
            let old = self.win.len();
            self.win.resize(old + want, 0);
            let got = read_at(&self.file.as_ref().unwrap().1, &mut self.win[old..], off);
            self.win.truncate(old + *got.as_ref().unwrap_or(&0));
            if got? == 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns the next intact record, or None at the end of the log: where the next
    /// bytes are not a record written for that position. A record that is intact but
    /// makes no sense is an error. It is no torn write, and replay must not index by it.
    pub fn next(&mut self) -> Result<Option<Record<'_>>> {
        if !self.need(REC_HDR)? {
            return Ok(None);
        }
        let off = (self.pos - self.win_start) as usize;
        let h = &self.win[off..off + REC_HDR];
        let len = r32(h, 0) as usize;
        if len < REC_HDR || len as u64 > SEGMENT || r64(h, 8) != self.pos || !self.need(len)? {
            return Ok(None);
        }
        let off = (self.pos - self.win_start) as usize;
        let r = &self.win[off..off + len];
        if crc32c(len as u32, &r[16..]) != r32(r, 4) {
            return Ok(None);
        }
        let lsn = self.pos;
        let bad = |what: &str| Err(Error::new(ErrKind::Corrupt, format!("the log record at position {lsn} is damaged: {what}")));
        let Some(kind) = Rec::from(r[24]) else { return bad("unknown kind") };
        let n = r[25] as usize;
        let right = match kind {
            Rec::Commit | Rec::Abort => n == 0,
            Rec::Pages => n >= 1,
            _ => n == 1,
        };
        if !right {
            return bad("wrong number of pages");
        }
        let mut o = REC_HDR;
        let mut pages = Vec::with_capacity(n);
        for _ in 0..n {
            if o + 9 > len {
                return bad("page list is cut short");
            }
            let (rel, pno, mode) = (r32(r, o), r32(r, o + 4), r[o + 8]);
            o += 9;
            if rel == 0 || pno >= super::buffer::MAX_PAGES || mode > P_INIT || (kind == Rec::Pages && mode != P_IMAGE) {
                return bad("impossible page reference");
            }
            let mut image = None;
            if mode == P_IMAGE {
                if o + 4 > len {
                    return bad("page image is cut short");
                }
                let (lo, hi) = (r16(r, o) as usize, r16(r, o + 2) as usize);
                if lo > hi || hi > self.page_size || o + 4 + lo + (self.page_size - hi) > len {
                    return bad("page image is cut short");
                }
                let n = lo + (self.page_size - hi);
                image = Some((lo, hi, &r[o + 4..o + 4 + n]));
                o += 4 + n;
            }
            pages.push(PageRef { rel, pno, init: mode == P_INIT, image });
        }
        self.pos += len as u64;
        Ok(Some(Record { lsn, end: lsn + len as u64, txn: r64(r, 16), kind, pages, body: &r[o..] }))
    }
}

/// Restores a page image. The caller sets the LSN afterwards.
pub fn restore_image(p: &mut [u8], lo: usize, hi: usize, data: &[u8]) {
    p[..lo].copy_from_slice(&data[..lo]);
    p[lo..hi].fill(0);
    p[hi..].copy_from_slice(&data[lo..]);
}
