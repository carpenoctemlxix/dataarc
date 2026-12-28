//! Sorting, and top-N selection with bounded memory.

use super::expr::Ex;
use super::{collect, limit_value, run as run_pipeline, Cx, BATCH};
use crate::par;
use crate::plan::Plan;
use crate::types::*;
use crate::util::*;
use std::sync::Arc;

/// Row numbers in sorted order. Ties keep their input order.
pub fn order(b: &Batch, keys: &[(Ex, bool)], cx: &Cx) -> Result<Vec<u32>> {
    if b.len >= u32::MAX as usize {
        return err!(Data, "too many rows to sort");
    }
    let cols: Vec<(Arc<ColVec>, bool)> = keys.iter().map(|(e, d)| Ok((e.eval_vec(b, Some(cx))?, *d))).collect::<Result<_>>()?;
    // Each row gets a byte string that sorts like the row. Its first 16 bytes travel with
    // the row number and usually decide the comparison.
    let encode = |r: std::ops::Range<usize>| {
        let mut buf: Vec<u8> = Vec::with_capacity(r.len() * 16);
        let mut ends = Vec::with_capacity(r.len());
        for i in r {
            for (c, desc) in &cols {
                let at = buf.len();
                encode_key(&mut buf, c, i);
                if c.nulls.is_empty() {
                    // Without NULLs the marker byte carries no information.
                    buf.copy_within(at + 1.., at);
                    buf.pop();
                }
                if *desc {
                    buf[at..].iter_mut().for_each(|b| *b = !*b);
                }
            }
            ends.push(buf.len());
        }
        (buf, ends)
    };
    let n = b.len;
    let step = if n < 32_768 { n.max(1) } else { n.div_ceil(par::threads()) };
    let parts: Vec<(Vec<u8>, Vec<usize>)> = std::thread::scope(|s| {
        let h: Vec<_> = (0..n).step_by(step).map(|i| i..(i + step).min(n)).collect();
        if h.len() <= 1 {
            return h.into_iter().map(encode).collect();
        }
        let h: Vec<_> = h.into_iter().map(|r| s.spawn(|| encode(r))).collect();
        h.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let key = |i: usize| {
        let (buf, ends) = &parts[i / step];
        let k = i % step;
        &buf[if k == 0 { 0 } else { ends[k - 1] }..ends[k]]
    };
    let mut exact = true;
    let mut v: Vec<(u128, u32)> = (0..n)
        .map(|i| {
            let k = key(i);
            let mut p = [0u8; 16];
            let m = k.len().min(16);
            p[..m].copy_from_slice(&k[..m]);
            exact &= k.len() <= 16;
            (u128::from_be_bytes(p), i as u32)
        })
        .collect();
    // Two short keys of different length may share a prefix padded with zeros.
    exact &= cols.iter().all(|c| c.0.phys() != Phys::Str && c.0.nulls.is_empty());
    if exact {
        par::sort_by(&mut v, |a, b| a.cmp(b));
    } else {
        par::sort_by(&mut v, |a, b| a.0.cmp(&b.0).then_with(|| key(a.1 as usize).cmp(key(b.1 as usize))).then(a.1.cmp(&b.1)));
    }
    Ok(v.into_iter().map(|x| x.1).collect())
}

fn top(rows: &mut Vec<Batch>, phys: &[Phys], keys: &[(Ex, bool)], n: usize, cx: &Cx) -> Result<()> {
    let all = Batch::concat(phys, rows);
    let mut idx = order(&all, keys, cx)?;
    idx.truncate(n);
    *rows = vec![all.gather(&idx)];
    Ok(())
}

pub fn run(input: &Plan, keys: &[(Ex, bool)], limit: &Option<Ex>, offset: &Option<Ex>, cx: &Cx) -> Result<Vec<Batch>> {
    let phys: Vec<Phys> = input.types.iter().map(|t| t.phys()).collect();
    if let Some(l) = limit_value(limit, cx)? {
        let n = l.saturating_add(limit_value(offset, cx)?.unwrap_or(0));
        if n <= 50_000 {
            if n == 0 {
                return Ok(vec![]);
            }
            // Every worker keeps its best rows and discards the rest as it goes.
            let cap = (n * 2).max(4 * BATCH);
            let parts = run_pipeline(input, cx, || (Vec::<Batch>::new(), 0usize), |(v, len), b| {
                *len += b.len;
                v.push(b);
                if *len > cap {
                    top(v, &phys, keys, n, cx)?;
                    *len = v[0].len;
                }
                Ok(())
            })?;
            let mut all: Vec<Batch> = parts.into_iter().flat_map(|p| p.0).collect();
            all.sort_by_key(|b| b.ord);
            top(&mut all, &phys, keys, n, cx)?;
            return Ok(all);
        }
    }
    let all = Batch::concat(&phys, &collect(input, cx)?);
    let idx = order(&all, keys, cx)?;
    if idx.len() < 32_768 {
        return Ok(vec![all.gather(&idx)]);
    }
    let size = idx.len().div_ceil(par::threads());
    Ok(std::thread::scope(|s| {
        let h: Vec<_> = idx.chunks(size).map(|c| s.spawn(|| all.gather(c))).collect();
        h.into_iter().map(|h| h.join().unwrap()).collect()
    }))
}
