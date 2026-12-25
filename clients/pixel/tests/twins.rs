//! The dispatched kernels against their scalar definition, at every width
//! that changes how a row splits into blocks, with padded rows.

use freefall_pixel::{Image, bgrx_to_rgb, changed_rect, halve, scalar};

/// xorshift: the same bytes on every run.
fn noise(n: usize, mut s: u64) -> Vec<u8> {
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 24) as u8
        })
        .collect()
}

#[test]
fn rgb_matches_scalar_at_every_width() {
    for w in 0..70 {
        let (h, stride) = (3, w * 4 + 12);
        let src = noise(stride * h, 7 + w as u64);
        let img = Image::new(&src, w, h, stride).unwrap();
        let mut got = Vec::new();
        bgrx_to_rgb(img, &mut got);
        let mut want = vec![0; w * h * 3];
        for y in 0..h {
            scalar::rgb_row(img.row(y), &mut want[y * w * 3..(y + 1) * w * 3]);
        }
        assert_eq!(got, want, "width {w}");
    }
}

#[test]
fn halve_matches_scalar_at_every_width() {
    for w in 0..70 {
        let (h, stride) = (5, w * 4 + 8);
        let src = noise(stride * h, 99 + w as u64);
        let img = Image::new(&src, w, h, stride).unwrap();
        let mut got = Vec::new();
        let (nw, nh) = halve(img, &mut got);
        assert_eq!((nw, nh), (w / 2, 2));
        let mut want = vec![0; nw * nh * 4];
        for y in 0..nh {
            let (a, b) = (&img.row(2 * y)[..nw * 8], &img.row(2 * y + 1)[..nw * 8]);
            scalar::halve_row(a, b, &mut want[y * nw * 4..(y + 1) * nw * 4]);
        }
        assert_eq!(got, want, "width {w}");
    }
}

#[test]
fn halve_rounds_and_never_overflows() {
    for (v, want) in [
        ([255; 4], 255),
        ([0, 0, 0, 1], 0),
        ([0, 0, 1, 1], 1),
        ([254, 255, 255, 255], 255),
    ] {
        let mut src = vec![0u8; 32 * 4 * 2];
        for x in 0..32 {
            for c in 0..4 {
                src[x * 4 + c] = v[x % 2];
                src[(32 + x) * 4 + c] = v[2 + x % 2];
            }
        }
        let mut out = Vec::new();
        halve(Image::new(&src, 32, 2, 128).unwrap(), &mut out);
        assert!(out.iter().all(|b| *b == want), "{v:?}");
    }
}

#[test]
fn changed_rect_finds_every_single_pixel() {
    for w in 1..45 {
        let a = noise(w * 4 * 4, 3).iter().map(|b| b / 2).collect::<Vec<_>>();
        for x in 0..w {
            for c in 0..4 {
                let mut b = a.clone();
                b[(2 * w + x) * 4 + c] += 9;
                let (ia, ib) = (
                    Image::new(&a, w, 4, w * 4).unwrap(),
                    Image::new(&b, w, 4, w * 4).unwrap(),
                );
                let want = (c < 3).then_some([x, 2, 1, 1]); // the alpha byte never counts
                assert_eq!(changed_rect(ia, ib, 8), want, "w {w} x {x} c {c}");
                assert_eq!(changed_rect(ib, ia, 8), want);
                assert_eq!(changed_rect(ia, ib, 9), None);
            }
        }
    }
}

#[test]
fn changed_rect_spans_two_far_pixels() {
    for w in 2..45 {
        let a = vec![10u8; w * 4 * 6];
        for (l, r) in [(0, w - 1), (w / 3, w / 2), (w - 2, w - 1)] {
            let mut b = a.clone();
            b[(w + r) * 4] = 200;
            b[(4 * w + l) * 4 + 2] = 200;
            let (ia, ib) = (
                Image::new(&a, w, 6, w * 4).unwrap(),
                Image::new(&b, w, 6, w * 4).unwrap(),
            );
            assert_eq!(changed_rect(ia, ib, 5), Some([l, 1, r - l + 1, 4]), "w {w}");
        }
    }
}

#[test]
fn short_or_overflowing_buffers_are_refused() {
    let d = [0u8; 64];
    assert!(Image::new(&d, 4, 4, 16).is_some());
    assert!(Image::new(&d, 4, 5, 16).is_none());
    assert!(Image::new(&d, 5, 1, 16).is_none());
    assert!(Image::new(&d, usize::MAX / 2, 1, usize::MAX).is_none());
    assert!(Image::new(&d, 1, usize::MAX, 16).is_none());
}
