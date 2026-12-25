//! PCM16 little-endian mono: level, WAV and the one resampling Whisper needs.

use std::borrow::Cow;

fn samples(pcm: &[u8]) -> impl ExactSizeIterator<Item = i16> {
    pcm.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]]))
}

pub fn rms_dbfs(pcm: &[u8]) -> f64 {
    let n = pcm.len() / 2;
    let sum: u64 = samples(pcm)
        .map(|x| u64::from(x.unsigned_abs()) * u64::from(x.unsigned_abs()))
        .sum();
    if sum == 0 {
        return -120.0;
    }
    20.0 * ((sum as f64 / n as f64).sqrt() / 32768.0).log10()
}

/// Length in seconds.
pub fn pcm_seconds(pcm: &[u8], rate: u32) -> f64 {
    if rate == 0 {
        0.0
    } else {
        pcm.len() as f64 / (2.0 * f64::from(rate))
    }
}

/// The 44 bytes before `len` bytes of PCM in a WAV file.
pub fn wav_header(len: usize, rate: u32) -> [u8; 44] {
    let len = u32::try_from(len).unwrap_or(u32::MAX - 36);
    let mut h = [0; 44];
    let fields: [(usize, &[u8]); 13] = [
        (0, b"RIFF"),
        (4, &(36 + len).to_le_bytes()),
        (8, b"WAVE"),
        (12, b"fmt "),
        (16, &16u32.to_le_bytes()),
        (20, &1u16.to_le_bytes()), // PCM
        (22, &1u16.to_le_bytes()), // mono
        (24, &rate.to_le_bytes()),
        (28, &(rate * 2).to_le_bytes()),
        (32, &2u16.to_le_bytes()),
        (34, &16u16.to_le_bytes()),
        (36, b"data"),
        (40, &len.to_le_bytes()),
    ];
    for (at, bytes) in fields {
        h[at..at + bytes.len()].copy_from_slice(bytes);
    }
    h
}

pub fn pcm_to_wav(pcm: &[u8], rate: u32) -> Vec<u8> {
    [&wav_header(pcm.len(), rate)[..], pcm].concat()
}

/// Linear resampling, good enough for speech; the samples of `audio/sources.py`.
pub fn resample(pcm: &[u8], src: u32, dst: u32) -> Cow<'_, [u8]> {
    if src == dst || src == 0 {
        return pcm.into();
    }
    let n = (pcm.len() / 2) as u64 * u64::from(dst) / u64::from(src);
    let at = |j: u64| {
        let j = j as usize * 2;
        pcm.get(j..j + 2).map(|s| i16::from_le_bytes([s[0], s[1]]))
    };
    let mut out = Vec::with_capacity(n as usize * 2);
    for i in 0..n {
        // The position in whole samples and `dst`ths of one.
        let pos = i * u64::from(src);
        let (j, frac) = (pos / u64::from(dst), pos % u64::from(dst));
        let a = at(j).unwrap_or(0);
        let b = at(j + 1).unwrap_or(a);
        let step = (i64::from(b) - i64::from(a)) as f64 * (frac as f64 / f64::from(dst));
        // Toward zero, as Python's int().
        out.extend_from_slice(&((f64::from(a) + step) as i16).to_le_bytes());
    }
    out.into()
}
