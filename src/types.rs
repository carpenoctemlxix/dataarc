//! SQL types, values, column vectors, and order-preserving key encoding.

use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum DataType {
    /// The type of a bare NULL. Converts to anything.
    Null,
    Bool,
    SmallInt,
    Int,
    BigInt,
    Float,
    /// Exact number: digits in all, digits after the point. Stored as an integer that
    /// counts units of the last digit, so 1.50 in a DECIMAL(5,2) is 150.
    Decimal(u8, u8),
    /// Maximum length in characters; None for TEXT.
    Text(Option<u32>),
    /// Days since 1970-01-01.
    Date,
    /// Microseconds since 1970-01-01.
    Timestamp,
}
use DataType::*;

/// The physical representation behind a type.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phys {
    Int,
    Float,
    Bool,
    Str,
}

impl DataType {
    pub fn phys(self) -> Phys {
        match self {
            Bool => Phys::Bool,
            Float => Phys::Float,
            Text(_) => Phys::Str,
            _ => Phys::Int,
        }
    }
    pub fn is_int(self) -> bool {
        matches!(self, SmallInt | Int | BigInt)
    }
    /// Integers and decimals: whole counts of some power of ten.
    pub fn is_exact(self) -> bool {
        self.is_int() || matches!(self, Decimal(..))
    }
    pub fn is_num(self) -> bool {
        self.is_exact() || self == Float
    }
    /// Digits after the point.
    pub fn scale(self) -> u8 {
        if let Decimal(_, s) = self { s } else { 0 }
    }
    /// Digits before the point that every value of an exact type fits in.
    pub fn whole(self) -> u8 {
        match self {
            SmallInt => 5,
            Int => 10,
            Decimal(p, s) => p - s,
            _ => 19,
        }
    }
    /// Whether values of both types are stored in the same way and compare directly.
    pub fn same_repr(self, o: DataType) -> bool {
        self.phys() == o.phys() && self.scale() == o.scale() && (self == Timestamp) == (o == Timestamp)
    }
    pub fn is_text(self) -> bool {
        matches!(self, Text(_))
    }
    /// Bytes in the fixed part of a tuple. Text stores length, offset and location.
    pub fn width(self) -> usize {
        match self {
            Null | Bool => 1,
            SmallInt => 2,
            Int | Date => 4,
            _ => 8,
        }
    }
    pub fn name(self) -> String {
        match self {
            Null => "NULL".into(),
            Bool => "BOOLEAN".into(),
            SmallInt => "SMALLINT".into(),
            Int => "INT".into(),
            BigInt => "BIGINT".into(),
            Float => "FLOAT".into(),
            Decimal(p, s) => format!("DECIMAL({p},{s})"),
            Text(None) => "TEXT".into(),
            Text(Some(n)) => format!("VARCHAR({n})"),
            Date => "DATE".into(),
            Timestamp => "TIMESTAMP".into(),
        }
    }
    pub fn int_range(self) -> (i64, i64) {
        match self {
            SmallInt => (i16::MIN as i64, i16::MAX as i64),
            Int | Date => (i32::MIN as i64, i32::MAX as i64),
            _ => (i64::MIN, i64::MAX),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    pub fn display(&self, ty: DataType) -> String {
        match self {
            Value::Null => "NULL".into(),
            Value::Bool(b) => if *b { "true" } else { "false" }.into(),
            Value::Int(i) => match ty {
                Date => fmt_date(*i),
                Timestamp => fmt_timestamp(*i),
                Decimal(_, s) => fmt_decimal(*i, s),
                _ => i.to_string(),
            },
            Value::Float(f) => fmt_float(*f),
            Value::Str(s) => s.to_string(),
        }
    }
}

pub fn fmt_float(f: f64) -> String {
    let a = f.abs();
    if f == 0.0 {
        "0".into()
    } else if (1e-5..1e15).contains(&a) {
        format!("{f}")
    } else {
        format!("{f:e}")
    }
}

// ---------------------------------------------------------------- decimals

/// Most digits a decimal can have. All of them fit in 64 bits.
pub const MAX_DIGITS: u8 = 18;

pub fn pow10(n: u8) -> i128 {
    10i128.pow(n as u32)
}

pub fn fmt_decimal(v: i64, scale: u8) -> String {
    if scale == 0 {
        return v.to_string();
    }
    let (a, m) = (v.unsigned_abs(), pow10(scale) as u64);
    format!("{}{}.{:0w$}", if v < 0 { "-" } else { "" }, a / m, a % m, w = scale as usize)
}

/// Divides and rounds to the nearest whole number, halves away from zero.
pub fn div_round(a: i128, b: i128) -> i128 {
    let (q, r) = (a / b, a % b);
    if r.unsigned_abs() >= b.unsigned_abs() - r.unsigned_abs() { q + if (a < 0) == (b < 0) { 1 } else { -1 } } else { q }
}

/// Moves a value to another number of digits after the point.
pub fn rescale(v: i128, from: u8, to: u8) -> i128 {
    if to >= from { v * pow10(to - from) } else { div_round(v, pow10(from - to)) }
}

pub fn decimal_to_f64(v: i64, scale: u8) -> f64 {
    // Both numbers are exact below 2^53, so the division rounds correctly.
    if v.unsigned_abs() <= 1 << 53 { v as f64 / pow10(scale) as f64 } else { fmt_decimal(v, scale).parse().unwrap() }
}

/// Splits plain digits with an optional sign and point: negative, before, after.
fn digits_of(s: &str) -> Option<(bool, &str, &str)> {
    let (neg, t) = match s.strip_prefix('-') {
        Some(t) => (true, t),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (a, b) = t.split_once('.').unwrap_or((t, ""));
    if a.len() + b.len() == 0 || !a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((neg, a.trim_start_matches('0'), b))
}

/// Reads a number as it is written. Returns the value, its digits and its scale, or None
/// if it is no plain number or has too many digits.
pub fn parse_decimal(s: &str) -> Option<(i64, u8, u8)> {
    let (neg, a, b) = digits_of(s)?;
    if a.len() + b.len() > MAX_DIGITS as usize {
        return None;
    }
    let v: i64 = a.bytes().chain(b.bytes()).fold(0, |v, c| v * 10 + (c - b'0') as i64);
    Some((if neg { -v } else { v }, (a.len() + b.len()).max(1) as u8, b.len() as u8))
}

/// Reads a number and rounds it to `scale` digits after the point. Numbers far out of
/// range come back as some value that is out of range too.
pub fn parse_scaled(s: &str, scale: u8) -> Option<i128> {
    if s.contains(['e', 'E']) {
        let f = s.parse::<f64>().ok().filter(|f| f.is_finite())?;
        return parse_scaled(&format!("{f}"), scale);
    }
    let (neg, a, b) = digits_of(s)?;
    if a.len() > 19 {
        return Some(if neg { -pow10(38) } else { pow10(38) });
    }
    let b = b.as_bytes();
    let digit = |i: usize| b.get(i).map_or(0, |c| (c - b'0') as i128);
    let mut v = a.bytes().fold(0, |v, c| v * 10 + (c - b'0') as i128);
    for i in 0..scale as usize {
        v = v * 10 + digit(i);
    }
    v += (digit(scale as usize) >= 5) as i128;
    Some(if neg { -v } else { v })
}

// ---------------------------------------------------------------- dates

/// Days since the epoch for a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}
pub fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 => 28 + (y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)) as i64,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}
pub const DAY_US: i64 = 86_400_000_000;

pub fn fmt_date(d: i64) -> String {
    let (y, m, d) = civil_from_days(d);
    format!("{y:04}-{m:02}-{d:02}")
}
pub fn fmt_timestamp(t: i64) -> String {
    let s = t.rem_euclid(DAY_US);
    let us = s % 1_000_000;
    let s = s / 1_000_000;
    let mut o = format!("{} {:02}:{:02}:{:02}", fmt_date(t.div_euclid(DAY_US)), s / 3600, s / 60 % 60, s % 60);
    if us != 0 {
        o.push_str(format!(".{us:06}").trim_end_matches('0'));
    }
    o
}
fn num(s: &str) -> Option<i64> {
    if s.is_empty() || s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) { None } else { s.parse().ok() }
}
pub fn parse_date(s: &str) -> Option<i64> {
    let mut it = s.trim().split('-');
    let (y, m, d) = (num(it.next()?)?, num(it.next()?)?, num(it.next()?)?);
    if it.next().is_some() || !(1..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=days_in_month(y, m)).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let s = s.trim().trim_end_matches('Z');
    let (d, t) = match s.find([' ', 'T']) {
        Some(i) => (&s[..i], s[i + 1..].trim()),
        None => (s, ""),
    };
    let base = parse_date(d)? * DAY_US;
    if t.is_empty() {
        return Some(base);
    }
    let (t, frac) = t.split_once('.').unwrap_or((t, ""));
    let mut it = t.split(':');
    let (h, m) = (num(it.next()?)?, num(it.next()?)?);
    let sec = it.next().map_or(Some(0), num)?;
    if it.next().is_some() || h > 23 || m > 59 || sec > 59 || frac.len() > 9 {
        return None;
    }
    let us = if frac.is_empty() { 0 } else { num(&format!("{frac:0<6}")[..6])? };
    Some(base + ((h * 60 + m) * 60 + sec) * 1_000_000 + us)
}

// ---------------------------------------------------------------- column vectors

#[derive(Clone, Debug)]
pub struct StrVec {
    /// n + 1 offsets into `buf`.
    pub off: Vec<usize>,
    pub buf: Vec<u8>,
}
impl Default for StrVec {
    fn default() -> StrVec {
        StrVec { off: vec![0], buf: Vec::new() }
    }
}
impl StrVec {
    #[inline(always)]
    pub fn get(&self, i: usize) -> &[u8] {
        &self.buf[self.off[i]..self.off[i + 1]]
    }
    #[inline(always)]
    pub fn str(&self, i: usize) -> &str {
        // Only whole, valid strings are ever pushed.
        unsafe { std::str::from_utf8_unchecked(self.get(i)) }
    }
    #[inline(always)]
    pub fn push(&mut self, s: &[u8]) {
        self.buf.extend_from_slice(s);
        self.off.push(self.buf.len());
    }
    pub fn len(&self) -> usize {
        self.off.len() - 1
    }
}

#[derive(Clone, Debug)]
pub enum Data {
    Int(Vec<i64>),
    Float(Vec<f64>),
    Bool(Vec<bool>),
    Str(StrVec),
}

#[derive(Clone, Debug)]
pub struct ColVec {
    pub data: Data,
    /// One flag per row, or empty when the column holds no NULLs.
    pub nulls: Vec<bool>,
}

impl ColVec {
    pub fn new(p: Phys) -> ColVec {
        ColVec {
            data: match p {
                Phys::Int => Data::Int(Vec::new()),
                Phys::Float => Data::Float(Vec::new()),
                Phys::Bool => Data::Bool(Vec::new()),
                Phys::Str => Data::Str(StrVec::default()),
            },
            nulls: Vec::new(),
        }
    }
    pub fn len(&self) -> usize {
        match &self.data {
            Data::Int(v) => v.len(),
            Data::Float(v) => v.len(),
            Data::Bool(v) => v.len(),
            Data::Str(v) => v.len(),
        }
    }
    pub fn phys(&self) -> Phys {
        match &self.data {
            Data::Int(_) => Phys::Int,
            Data::Float(_) => Phys::Float,
            Data::Bool(_) => Phys::Bool,
            Data::Str(_) => Phys::Str,
        }
    }
    #[inline(always)]
    pub fn is_null(&self, i: usize) -> bool {
        !self.nulls.is_empty() && self.nulls[i]
    }
    pub fn push_null(&mut self) {
        let n = self.len();
        if self.nulls.is_empty() {
            self.nulls.resize(n, false);
        }
        self.nulls.push(true);
        match &mut self.data {
            Data::Int(v) => v.push(0),
            Data::Float(v) => v.push(0.0),
            Data::Bool(v) => v.push(false),
            Data::Str(v) => v.push(b""),
        }
    }
    pub fn push(&mut self, v: &Value) {
        match (&mut self.data, v) {
            (_, Value::Null) => return self.push_null(),
            (Data::Int(d), Value::Int(i)) => d.push(*i),
            (Data::Float(d), Value::Float(f)) => d.push(*f),
            (Data::Float(d), Value::Int(i)) => d.push(*i as f64),
            (Data::Bool(d), Value::Bool(b)) => d.push(*b),
            (Data::Str(d), Value::Str(s)) => d.push(s.as_bytes()),
            (d, v) => panic!("type mismatch: {v:?} pushed into {:?}", std::mem::discriminant(d)),
        }
        if !self.nulls.is_empty() {
            self.nulls.push(false);
        }
    }
    pub fn get(&self, i: usize) -> Value {
        if self.is_null(i) {
            return Value::Null;
        }
        match &self.data {
            Data::Int(v) => Value::Int(v[i]),
            Data::Float(v) => Value::Float(v[i]),
            Data::Bool(v) => Value::Bool(v[i]),
            Data::Str(v) => Value::Str(v.str(i).into()),
        }
    }
    pub fn constant(v: &Value, p: Phys, n: usize) -> ColVec {
        let mut c = ColVec::new(match v {
            Value::Null => p,
            Value::Bool(_) => Phys::Bool,
            Value::Int(_) => Phys::Int,
            Value::Float(_) => Phys::Float,
            Value::Str(_) => Phys::Str,
        });
        match (&mut c.data, v) {
            (Data::Int(d), Value::Int(x)) => d.resize(n, *x),
            (Data::Float(d), Value::Float(x)) => d.resize(n, *x),
            (Data::Bool(d), Value::Bool(x)) => d.resize(n, *x),
            _ => (0..n).for_each(|_| c.push(v)),
        }
        c
    }

    /// Picks rows by index. `u32::MAX` yields NULL.
    pub fn gather(&self, idx: &[u32]) -> ColVec {
        self.gather_impl(idx, false)
    }
    pub fn gather_opt(&self, idx: &[u32]) -> ColVec {
        self.gather_impl(idx, idx.contains(&u32::MAX))
    }
    fn gather_impl(&self, idx: &[u32], holes: bool) -> ColVec {
        if holes {
            let mut out = ColVec::new(self.phys());
            for &i in idx {
                if i == u32::MAX { out.push_null() } else { out.push_from(self, i as usize) }
            }
            return out;
        }
        let data = match &self.data {
            Data::Int(v) => Data::Int(idx.iter().map(|&i| v[i as usize]).collect()),
            Data::Float(v) => Data::Float(idx.iter().map(|&i| v[i as usize]).collect()),
            Data::Bool(v) => Data::Bool(idx.iter().map(|&i| v[i as usize]).collect()),
            Data::Str(v) => {
                let total = idx.iter().map(|&i| v.get(i as usize).len()).sum();
                let mut o = StrVec { off: Vec::with_capacity(idx.len() + 1), buf: Vec::with_capacity(total) };
                o.off.push(0);
                idx.iter().for_each(|&i| o.push(v.get(i as usize)));
                Data::Str(o)
            }
        };
        let nulls = if self.nulls.is_empty() { Vec::new() } else { idx.iter().map(|&i| self.nulls[i as usize]).collect() };
        ColVec { data, nulls }
    }
    #[inline]
    pub fn push_from(&mut self, o: &ColVec, i: usize) {
        if o.is_null(i) {
            return self.push_null();
        }
        match (&mut self.data, &o.data) {
            (Data::Int(a), Data::Int(b)) => a.push(b[i]),
            (Data::Float(a), Data::Float(b)) => a.push(b[i]),
            (Data::Bool(a), Data::Bool(b)) => a.push(b[i]),
            (Data::Str(a), Data::Str(b)) => a.push(b.get(i)),
            _ => panic!("column type mismatch"),
        }
        if !self.nulls.is_empty() {
            self.nulls.push(false);
        }
    }
    pub fn append(&mut self, o: &ColVec) {
        if !self.nulls.is_empty() || !o.nulls.is_empty() {
            self.nulls.resize(self.len(), false);
            if o.nulls.is_empty() {
                self.nulls.resize(self.nulls.len() + o.len(), false);
            } else {
                self.nulls.extend_from_slice(&o.nulls);
            }
        }
        match (&mut self.data, &o.data) {
            (Data::Int(a), Data::Int(b)) => a.extend_from_slice(b),
            (Data::Float(a), Data::Float(b)) => a.extend_from_slice(b),
            (Data::Bool(a), Data::Bool(b)) => a.extend_from_slice(b),
            (Data::Str(a), Data::Str(b)) => {
                let base = a.buf.len();
                a.buf.extend_from_slice(&b.buf);
                a.off.extend(b.off[1..].iter().map(|o| o + base));
            }
            _ => panic!("column type mismatch"),
        }
    }
    pub fn slice(&self, from: usize, to: usize) -> ColVec {
        let data = match &self.data {
            Data::Int(v) => Data::Int(v[from..to].to_vec()),
            Data::Float(v) => Data::Float(v[from..to].to_vec()),
            Data::Bool(v) => Data::Bool(v[from..to].to_vec()),
            Data::Str(v) => {
                let b = v.off[from];
                Data::Str(StrVec {
                    off: v.off[from..=to].iter().map(|o| o - b).collect(),
                    buf: v.buf[b..v.off[to]].to_vec(),
                })
            }
        };
        ColVec { data, nulls: if self.nulls.is_empty() { Vec::new() } else { self.nulls[from..to].to_vec() } }
    }
    pub fn ints(&self) -> &[i64] {
        match &self.data {
            Data::Int(v) => v,
            _ => panic!("expected an integer column"),
        }
    }
}

/// A horizontal slice of a result: columns of equal length.
#[derive(Clone, Debug, Default)]
pub struct Batch {
    pub cols: Vec<Arc<ColVec>>,
    pub len: usize,
    /// Position of the source morsel, so parallel output can be put back in order.
    pub ord: u64,
}
impl Batch {
    pub fn gather(&self, idx: &[u32]) -> Batch {
        Batch { cols: self.cols.iter().map(|c| Arc::new(c.gather(idx))).collect(), len: idx.len(), ord: self.ord }
    }
    pub fn slice(&self, from: usize, to: usize) -> Batch {
        if from == 0 && to == self.len {
            return self.clone();
        }
        Batch { cols: self.cols.iter().map(|c| Arc::new(c.slice(from, to))).collect(), len: to - from, ord: self.ord }
    }
    pub fn concat(phys: &[Phys], batches: &[Batch]) -> Batch {
        if batches.len() == 1 {
            return batches[0].clone();
        }
        let cols = phys
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let mut c = ColVec::new(*p);
                batches.iter().for_each(|b| c.append(&b.cols[i]));
                Arc::new(c)
            })
            .collect();
        Batch { cols, len: batches.iter().map(|b| b.len).sum(), ord: 0 }
    }
}

// ---------------------------------------------------------------- key encoding

/// Maps a float to bits that sort like the number. -0.0 and 0.0 become one key.
#[inline(always)]
pub fn float_key(f: f64) -> u64 {
    let b = (f + 0.0).to_bits();
    if b >> 63 != 0 { !b } else { b | 1 << 63 }
}
#[inline(always)]
pub fn int_key(i: i64) -> u64 {
    i as u64 ^ 1 << 63
}

fn key_str(out: &mut Vec<u8>, s: &[u8]) {
    if s.contains(&0) {
        for &b in s {
            out.push(b);
            if b == 0 {
                out.push(0xFF);
            }
        }
    } else {
        out.extend_from_slice(s);
    }
    out.extend_from_slice(&[0, 0]);
}

/// Appends an encoding whose byte order equals SQL order, with NULLs first. No encoding
/// is a prefix of another, so encodings can be concatenated.
#[inline]
pub fn encode_key(out: &mut Vec<u8>, c: &ColVec, i: usize) {
    if c.is_null(i) {
        out.push(0);
        return;
    }
    out.push(1);
    match &c.data {
        Data::Int(v) => out.extend_from_slice(&int_key(v[i]).to_be_bytes()),
        Data::Float(v) => out.extend_from_slice(&float_key(v[i]).to_be_bytes()),
        Data::Bool(v) => out.push(v[i] as u8),
        Data::Str(v) => key_str(out, v.get(i)),
    }
}
pub fn encode_key_value(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.push(0),
        Value::Bool(b) => out.extend_from_slice(&[1, *b as u8]),
        Value::Int(i) => {
            out.push(1);
            out.extend_from_slice(&int_key(*i).to_be_bytes())
        }
        Value::Float(f) => {
            out.push(1);
            out.extend_from_slice(&float_key(*f).to_be_bytes())
        }
        Value::Str(s) => {
            out.push(1);
            key_str(out, s.as_bytes())
        }
    }
}
/// The smallest byte string greater than every string starting with `k`.
pub fn successor(k: &[u8]) -> Option<Vec<u8>> {
    let mut v = k.to_vec();
    while let Some(l) = v.last_mut() {
        if *l < 0xFF {
            *l += 1;
            return Some(v);
        }
        v.pop();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dates_round_trip() {
        for d in (-719_162..2_932_896).step_by(37) {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
            assert_eq!(parse_date(&fmt_date(d)), Some(d));
        }
        assert_eq!(parse_date("2024-02-30"), None);
        assert_eq!(fmt_timestamp(parse_timestamp("2024-02-29 13:05:09.25").unwrap()), "2024-02-29 13:05:09.25");
    }
    #[test]
    fn decimals() {
        assert_eq!(parse_decimal("-012.50"), Some((-1250, 4, 2)));
        assert_eq!(parse_decimal(".05"), Some((5, 2, 2)));
        assert_eq!(parse_decimal("0"), Some((0, 1, 0)));
        assert_eq!(parse_decimal("999999999999999999"), Some((999_999_999_999_999_999, 18, 0)));
        for bad in ["", ".", "-", "1.2.3", "1e5", "0.1234567890123456789", "x"] {
            assert_eq!(parse_decimal(bad), None, "{bad}");
        }
        assert_eq!(fmt_decimal(-5, 2), "-0.05");
        assert_eq!(fmt_decimal(-1250, 2), "-12.50");
        assert_eq!([div_round(5, 2), div_round(-5, 2), div_round(4, 3), div_round(5, -3)], [3, -3, 1, -2]);
        assert_eq!(parse_scaled("-1.005", 2), Some(-101));
        assert_eq!(parse_scaled("1.5e2", 1), Some(1500));
        assert_eq!(parse_scaled("7", 3), Some(7000));
        assert_eq!(decimal_to_f64(123_456_789_012_345_678, 17), 1.23456789012345678);
    }
    #[test]
    fn keys_sort_like_values() {
        let vals = [
            vec![Value::Null, Value::Int(i64::MIN), Value::Int(-1), Value::Int(0), Value::Int(7), Value::Int(i64::MAX)],
            vec![Value::Null, Value::Float(-1e300), Value::Float(-0.5), Value::Float(0.0), Value::Float(1e-300), Value::Float(2.0)],
            vec![Value::Null, Value::Str("".into()), Value::Str("a".into()), Value::Str("a\0".into()), Value::Str("a\0b".into()), Value::Str("ab".into())],
        ];
        for v in vals {
            let k: Vec<Vec<u8>> = v
                .iter()
                .map(|v| {
                    let mut o = vec![];
                    encode_key_value(&mut o, v);
                    o
                })
                .collect();
            assert!(k.windows(2).all(|w| w[0] < w[1] && !w[1].starts_with(&w[0])), "{v:?}");
        }
        assert_eq!(float_key(-0.0), float_key(0.0));
    }
}
