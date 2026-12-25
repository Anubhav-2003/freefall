//! `cargo run --release -p freefall-pixel --example bench`: median time per
//! kernel on a 2880 x 1800 screen, against the scalar twin.

use std::hint::black_box;
use std::time::Instant;

use freefall_pixel::{Image, backend, bgrx_to_rgb, changed_rect, halve, scalar};

fn median(mut f: impl FnMut()) -> f64 {
    let mut t: Vec<f64> = (0..101)
        .map(|_| {
            let s = Instant::now();
            f();
            s.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    t.sort_by(f64::total_cmp);
    t[50]
}

fn main() {
    let (w, h) = (2880, 1800);
    let a: Vec<u8> = (0..w * h * 4).map(|i| ((i * 31) >> 3) as u8).collect();
    let mut b = a.clone();
    // The worst case for the change map: every row differs, below the level.
    b.iter_mut().step_by(w * 4).for_each(|v| *v ^= 1);
    let ia = Image::new(&a, w, h, w * 4).unwrap();
    let ib = Image::new(&b, w, h, w * 4).unwrap();
    let mut out = Vec::new();
    let mut rgb = vec![0u8; w * h * 3];
    let mut half = vec![0u8; w * 2 * (h / 2)];
    // black_box on every output: without it the compiler drops the work.
    let rows = [
        (
            "bgrx_to_rgb",
            median(|| {
                bgrx_to_rgb(black_box(ia), &mut out);
                black_box(out.as_slice());
            }),
            median(|| {
                for (y, d) in rgb.chunks_exact_mut(w * 3).enumerate() {
                    scalar::rgb_row(black_box(ia).row(y), d);
                    black_box(&*d);
                }
            }),
        ),
        (
            "halve",
            median(|| {
                halve(black_box(ia), &mut out);
                black_box(out.as_slice());
            }),
            median(|| {
                for (y, d) in half.chunks_exact_mut(w * 2).enumerate() {
                    scalar::halve_row(black_box(ia).row(2 * y), ia.row(2 * y + 1), d);
                    black_box(&*d);
                }
            }),
        ),
        (
            "changed_rect",
            median(|| {
                black_box(changed_rect(black_box(ia), black_box(ib), 6));
            }),
            median(|| {
                for y in 0..h {
                    black_box(scalar::changed_span(black_box(ia).row(y), black_box(ib).row(y), 6));
                }
            }),
        ),
    ];
    println!("{w}x{h}, {} against scalar, median of 101 (ms)", backend());
    for (name, simd, plain) in rows {
        println!("{name:14} {simd:7.3} {plain:8.3}   {:.1}x", plain / simd);
    }
}
