//! Parallel sort built on scoped threads.

use std::cmp::Ordering;

pub fn threads() -> usize {
    use std::sync::OnceLock;
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map_or(4, |n| n.get()).min(32))
}

/// Sorts with all cores when the input is large enough to be worth it. Not stable; include
/// a tiebreaker in `cmp` where that matters.
pub fn sort_by<T: Copy + Send + Sync, F: Fn(&T, &T) -> Ordering + Sync>(v: &mut Vec<T>, cmp: F) {
    let n = v.len();
    let t = threads().next_power_of_two();
    if n < 32_768 || t == 1 {
        v.sort_unstable_by(&cmp);
        return;
    }
    let size = n.div_ceil(t);
    std::thread::scope(|s| {
        for c in v.chunks_mut(size) {
            s.spawn(|| c.sort_unstable_by(&cmp));
        }
    });
    let mut other = v.clone();
    let mut run = size;
    let (mut src, mut dst) = (&mut *v, &mut other);
    let mut swapped = false;
    while run < n {
        std::thread::scope(|s| {
            for (i, o) in src.chunks(run * 2).zip(dst.chunks_mut(run * 2)) {
                let (a, b) = i.split_at(run.min(i.len()));
                let cmp = &cmp;
                s.spawn(move || merge(a, b, o, cmp));
            }
        });
        std::mem::swap(&mut src, &mut dst);
        swapped = !swapped;
        run *= 2;
    }
    if swapped {
        *v = other;
    }
}

fn merge<T: Copy + Send + Sync, F: Fn(&T, &T) -> Ordering + Sync>(a: &[T], b: &[T], out: &mut [T], cmp: &F) {
    if a.len() < b.len() {
        return merge(b, a, out, cmp);
    }
    if a.len() + b.len() > 65_536 {
        // Split both inputs around the middle of the longer one and merge the halves apart.
        let m = a.len() / 2;
        let k = b.partition_point(|x| cmp(x, &a[m]) == Ordering::Less);
        let (o1, o2) = out.split_at_mut(m + k);
        let ((a1, a2), (b1, b2)) = (a.split_at(m), b.split_at(k));
        std::thread::scope(|s| {
            s.spawn(move || merge(a1, b1, o1, cmp));
            merge(a2, b2, o2, cmp);
        });
        return;
    }
    let (mut i, mut j) = (0, 0);
    for o in out.iter_mut() {
        if j >= b.len() || (i < a.len() && cmp(&a[i], &b[j]) != Ordering::Greater) {
            *o = a[i];
            i += 1;
        } else {
            *o = b[j];
            j += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sorts_large_input() {
        let mut x = 7u64;
        let mut v: Vec<u64> = (0..300_001)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                x >> 40
            })
            .collect();
        let mut w = v.clone();
        w.sort();
        super::sort_by(&mut v, |a, b| a.cmp(b));
        assert_eq!(v, w);
    }
}
