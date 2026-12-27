//! Error type, checksums, hashing and byte helpers.

use std::fmt;
use std::hash::{BuildHasher, Hasher};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrKind {
    Syntax,
    Bind,
    Constraint,
    Data,
    /// Another transaction changed a row we wanted to change.
    Conflict,
    Deadlock,
    Canceled,
    Io,
    Corrupt,
    Other,
}

#[derive(Debug, Clone)]
pub struct Error {
    pub kind: ErrKind,
    pub msg: String,
    /// Byte offset into the SQL text, for syntax errors.
    pub pos: Option<usize>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(kind: ErrKind, msg: impl Into<String>) -> Error {
        Error { kind, msg: msg.into(), pos: None }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.msg)
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::new(ErrKind::Io, format!("I/O error: {e}"))
    }
}

macro_rules! err {
    ($kind:ident, $($arg:tt)*) => { Err($crate::util::Error::new($crate::util::ErrKind::$kind, format!($($arg)*))) };
}
pub(crate) use err;

// ---------------------------------------------------------------- bytes

#[inline(always)]
pub fn r16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
#[inline(always)]
pub fn r32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
#[inline(always)]
pub fn r64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
#[inline(always)]
pub fn w16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes())
}
#[inline(always)]
pub fn w32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes())
}
#[inline(always)]
pub fn w64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes())
}

// ---------------------------------------------------------------- CRC-32C

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC: [u32; 256] = crc_table();

fn crc_soft(mut c: u32, data: &[u8]) -> u32 {
    for &b in data {
        c = (c >> 8) ^ CRC[((c ^ b as u32) & 0xff) as usize];
    }
    c
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc_hard(c: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::*;
    let mut c = c as u64;
    let mut it = data.chunks_exact(8);
    for w in &mut it {
        c = _mm_crc32_u64(c, u64::from_le_bytes(w.try_into().unwrap()));
    }
    let mut c = c as u32;
    for &b in it.remainder() {
        c = _mm_crc32_u8(c, b);
    }
    c
}

pub fn crc32c(seed: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("sse4.2") {
        return !unsafe { crc_hard(!seed, data) };
    }
    !crc_soft(!seed, data)
}

// ---------------------------------------------------------------- hashing

const K0: u64 = 0x9E37_79B9_7F4A_7C15;
const K1: u64 = 0xD6E8_FEB8_6659_FD93;

#[inline(always)]
/// Makes the creation, removal and renaming of files in a directory durable. Syncing a
/// file saves its content, not its name: on most Unix file systems a new file can be gone
/// after a power failure, and a renamed one back under its old name, until the directory
/// itself is synced. Windows keeps names in its own journal and offers no such call.
pub fn sync_dir(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub fn mix(a: u64, b: u64) -> u64 {
    let m = (a as u128).wrapping_mul(b as u128);
    (m as u64) ^ ((m >> 64) as u64)
}
/// Two secret words, drawn once per process, that every hash depends on. Hash tables
/// hold values that users choose. With fixed constants it is easy to construct values
/// that all hash alike, and they turn grouping and joining quadratic. Hashes are never
/// stored, so they need not agree between runs.
#[derive(Clone, Copy)]
pub struct Seed(u64, u64);
impl Seed {
    pub fn get() -> Seed {
        static SEED: std::sync::OnceLock<Seed> = std::sync::OnceLock::new();
        *SEED.get_or_init(|| {
            let draw = || std::hash::RandomState::new().build_hasher().finish();
            // An odd multiplier never maps everything to zero.
            Seed(draw(), draw() | 1)
        })
    }
    #[inline(always)]
    pub fn u64(self, x: u64) -> u64 {
        mix(x ^ self.0, self.1)
    }
    #[inline]
    pub fn bytes(self, b: &[u8]) -> u64 {
        let mut h = self.0 ^ (b.len() as u64).wrapping_mul(K1);
        let mut it = b.chunks_exact(8);
        for w in &mut it {
            h = mix(h ^ u64::from_le_bytes(w.try_into().unwrap()), self.1);
        }
        let r = it.remainder();
        if !r.is_empty() {
            let mut t = [0u8; 8];
            t[..r.len()].copy_from_slice(r);
            h = mix(h ^ u64::from_le_bytes(t), self.1);
        }
        mix(h ^ K0, K1)
    }
}
/// For single values. Loops fetch the seed once and use its methods.
#[inline]
pub fn hash_u64(x: u64) -> u64 {
    Seed::get().u64(x)
}
#[inline(always)]
pub fn hash_combine(h: u64, x: u64) -> u64 {
    mix(h ^ x.wrapping_add(K0), K1)
}
#[inline]
pub fn hash_bytes(b: &[u8]) -> u64 {
    Seed::get().bytes(b)
}

/// Fast non-cryptographic hasher for the standard collections.
#[derive(Clone, Copy)]
pub struct FastHash(Seed);
impl Default for FastHash {
    fn default() -> FastHash {
        FastHash(Seed::get())
    }
}
pub struct FastHasher(u64, Seed);
impl BuildHasher for FastHash {
    type Hasher = FastHasher;
    fn build_hasher(&self) -> FastHasher {
        FastHasher(K0, self.0)
    }
}
impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, b: &[u8]) {
        self.0 = hash_combine(self.0, self.1.bytes(b));
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = hash_combine(self.0, self.1.u64(x));
    }
    fn write_u32(&mut self, x: u32) {
        self.write_u64(x as u64)
    }
    fn write_u8(&mut self, x: u8) {
        self.write_u64(x as u64)
    }
    fn write_usize(&mut self, x: usize) {
        self.write_u64(x as u64)
    }
}
pub type FastMap<K, V> = std::collections::HashMap<K, V, FastHash>;
pub type FastSet<K> = std::collections::HashSet<K, FastHash>;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crc_known_answer() {
        assert_eq!(crc32c(0, b"123456789"), 0xE306_9283);
        assert_eq!(!crc_soft(!0, b"123456789"), 0xE306_9283);
    }
    /// With the old fixed constants, appending the hash state after eight bytes to those
    /// bytes gave a string that hashed to zero, for any eight bytes.
    #[test]
    fn crafted_strings_do_not_collide() {
        let old_state = |a: &[u8; 8]| mix((K1 ^ 16) ^ u64::from_le_bytes(*a), K0);
        let crafted: Vec<[u8; 16]> = (0u64..1000)
            .map(|i| {
                let a = i.to_le_bytes();
                let mut s = [0u8; 16];
                s[..8].copy_from_slice(&a);
                s[8..].copy_from_slice(&old_state(&a).to_le_bytes());
                s
            })
            .collect();
        let hashes: FastSet<u64> = crafted.iter().map(|s| hash_bytes(s)).collect();
        assert_eq!(hashes.len(), crafted.len());
        // Length matters even when the content is all zero.
        assert_ne!(hash_bytes(&[0; 8]), hash_bytes(&[0; 16]));
        assert_eq!(hash_bytes(b"same"), hash_bytes(b"same"));
    }
}
