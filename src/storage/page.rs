//! On-disk page layout shared by heap and B-tree pages.
//!
//! ```text
//! 0   lsn        u64   end of the last WAL record that touched the page
//! 8   checksum   u32   CRC-32C of the page, with this field zeroed
//! 12  kind       u16
//! 14  flags      u16
//! 16  nslots     u16
//! 18  free slots u16   heap: slots available for reuse
//! 20  upper      u16   start of the tuple area, which grows downwards
//! 22  garbage    u16   btree: bytes lost to deleted entries
//! 24  aux        u64   heap: highest inserting xid / btree: next, prev page
//! 32  level      u16   btree: 0 for leaves
//! 40  slot array, 4 bytes each: offset u16, length u16
//! ```

use crate::util::*;

pub const HDR: usize = 40;
pub const SLOT: usize = 4;

pub const K_EMPTY: u16 = 0;
pub const K_HEAP: u16 = 1;
pub const K_LEAF: u16 = 2;
pub const K_INNER: u16 = 3;
pub const K_META: u16 = 4;
pub const K_FREE: u16 = 5;

#[inline(always)]
pub fn lsn(p: &[u8]) -> u64 {
    r64(p, 0)
}
#[inline(always)]
pub fn set_lsn(p: &mut [u8], l: u64) {
    w64(p, 0, l)
}
#[inline(always)]
pub fn kind(p: &[u8]) -> u16 {
    r16(p, 12)
}
#[inline(always)]
pub fn flags(p: &[u8]) -> u16 {
    r16(p, 14)
}
#[inline(always)]
pub fn set_flags(p: &mut [u8], f: u16) {
    w16(p, 14, f)
}
#[inline(always)]
pub fn nslots(p: &[u8]) -> usize {
    r16(p, 16) as usize
}
#[inline(always)]
pub fn set_nslots(p: &mut [u8], n: usize) {
    w16(p, 16, n as u16)
}
#[inline(always)]
pub fn upper(p: &[u8]) -> usize {
    r16(p, 20) as usize
}
#[inline(always)]
pub fn set_upper(p: &mut [u8], n: usize) {
    w16(p, 20, n as u16)
}
#[inline(always)]
pub fn lower(p: &[u8]) -> usize {
    HDR + nslots(p) * SLOT
}
#[inline(always)]
pub fn slot(p: &[u8], i: usize) -> (usize, usize) {
    let v = r32(p, HDR + i * SLOT);
    ((v & 0xffff) as usize, (v >> 16) as usize)
}
#[inline(always)]
pub fn set_slot(p: &mut [u8], i: usize, off: usize, len: usize) {
    w32(p, HDR + i * SLOT, off as u32 | (len as u32) << 16)
}

pub fn init(p: &mut [u8], k: u16) {
    p.fill(0);
    w16(p, 12, k);
    let n = p.len();
    set_upper(p, n);
}

pub fn checksum(p: &[u8]) -> u32 {
    let c = crc32c(0, &p[..8]);
    let c = crc32c(c, &p[12..]);
    if c == 0 { 1 } else { c }
}

/// Whether the slot array and everything it points to lie inside the page. A checksum
/// only shows that the page is what was written; code that follows slot offsets, some of
/// it without bounds checks, relies on this. Checked once, when a page is read from disk.
pub fn well_formed(p: &[u8]) -> bool {
    let k = kind(p);
    if k != K_HEAP && k != K_LEAF && k != K_INNER {
        return k <= K_FREE;
    }
    let (lo, up) = (lower(p), upper(p));
    if lo > up || up > p.len() {
        return false;
    }
    (0..nslots(p)).all(|i| {
        let (off, len) = slot(p, i);
        match k {
            // Free slots are zero. The top bits mark chunks of long values and rows
            // whose insert was rolled back; a chunk starts with a longer header.
            K_HEAP if (off, len) == (0, 0) => true,
            K_HEAP => {
                let (o, l) = (off & 0x7fff, len & 0x7fff);
                o >= lo && l >= if off & 0x8000 != 0 { 24 } else { 16 } && o + l <= p.len()
            }
            // Leaf entries end in a row address, inner entries start with a child page.
            K_LEAF => off >= lo && len >= 6 && off + len <= p.len(),
            _ => off >= lo && len >= 4 && off + len <= p.len(),
        }
    })
}

/// Zeroed pages are legitimate: the file was extended but the page never made it to disk.
pub fn verify(p: &[u8]) -> bool {
    r32(p, 8) == checksum(p) || p.iter().all(|&b| b == 0)
}
