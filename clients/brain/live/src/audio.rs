//! PCM16LE mono helpers.

use std::borrow::Cow;

fn sample(pcm: &[u8], i: usize) -> f64 {
    f64::from(i16::from_le_bytes([pcm[2 * i], pcm[2 * i + 1]]))
}

/// Cheap energy check (RMS over full scale) on the first 100 ms.
pub fn voiced(pcm: &[u8]) -> bool {
    let n = pcm.len().min(4800) / 2;
    let (sum, count) = (0..n)
        .step_by(4)
        .fold((0.0, 0u32), |(sum, c), i| (sum + sample(pcm, i).powi(2), c + 1));
    count > 0 && (sum / f64::from(count)).sqrt() / 32768.0 > 0.01
}

/// Linear resample, good enough for speech. No copy when the rates match.
pub fn resample(pcm: &[u8], src: u32, dst: u32) -> Cow<'_, [u8]> {
    let n = pcm.len() / 2;
    if src == dst || n == 0 {
        return Cow::Borrowed(pcm);
    }
    let m = (n as u64 * u64::from(dst) / u64::from(src)).max(1) as usize;
    let ratio = f64::from(src) / f64::from(dst);
    let mut out = Vec::with_capacity(2 * m);
    for i in 0..m {
        let x = i as f64 * ratio;
        let j = (x as usize).min(n - 1);
        let (s0, s1) = (sample(pcm, j), sample(pcm, (j + 1).min(n - 1)));
        let v = s0 + (s1 - s0) * x.fract();
        out.extend_from_slice(&(v as i16).to_le_bytes());
    }
    Cow::Owned(out)
}
