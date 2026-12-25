//! The definition of every kernel. The SIMD versions also use these for the
//! pixels left over at the end of a row.

pub fn rgb_row(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
    }
}

pub fn halve_row(a: &[u8], b: &[u8], dst: &mut [u8]) {
    for ((a, b), d) in a.chunks_exact(8).zip(b.chunks_exact(8)).zip(dst.chunks_exact_mut(4)) {
        for c in 0..4 {
            let sum = a[c] as u16 + a[c + 4] as u16 + b[c] as u16 + b[c + 4] as u16;
            d[c] = ((sum + 2) >> 2) as u8;
        }
    }
}

fn differs(a: &[u8], b: &[u8], level: u8) -> bool {
    (0..3).any(|c| a[c].abs_diff(b[c]) > level)
}

/// First and last changed pixel of a row.
pub fn changed_span(a: &[u8], b: &[u8], level: u8) -> Option<(usize, usize)> {
    let px = |i: usize| (&a[i * 4..i * 4 + 4], &b[i * 4..i * 4 + 4]);
    let hit = |i: &usize| {
        let (p, q) = px(*i);
        differs(p, q, level)
    };
    let n = a.len().min(b.len()) / 4;
    let first = (0..n).find(hit)?;
    let last = (first..n).rev().find(hit)?;
    Some((first, last))
}
