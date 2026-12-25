//! Energy voice activity detection with an adaptive noise floor and hangover
//! (`audio/vad.py`). An utterance ends after `HANGOVER_MS` of silence, or when
//! the sound after the speech has stayed quiet and steady (a fan, a hum).

use std::collections::VecDeque;

use crate::audio::rms_dbfs;

const MARGIN_DB: f64 = 12.0;
const MIN_DB: f64 = -45.0;
/// Speech needed to open, silence needed to close.
const START_MS: usize = 90;
const HANGOVER_MS: usize = 500;
/// Steady noise this long after speech closes too: at least `ESCAPE_DB` under
/// the loudest speech and within `STEADY_DB` of one level.
const ESCAPE_MS: usize = 750;
const ESCAPE_DB: f64 = 10.0;
const STEADY_DB: f64 = 6.0;
const MAX_UTTERANCE_S: usize = 20;
const PRE_CHUNKS: usize = 10;

#[derive(Debug, PartialEq)]
pub enum VadEvent {
    Start,
    /// The utterance so far.
    Speech(Vec<u8>),
    End(Vec<u8>),
}

pub struct EnergyVad {
    rate: usize,
    pub noise_db: f64,
    voiced: usize,
    silent: usize,
    steady: usize,
    steady_lo: f64,
    steady_hi: f64,
    peak_db: f64,
    active: bool,
    buf: Vec<u8>,
    pre: VecDeque<Vec<u8>>,
}

impl EnergyVad {
    pub fn new(rate: u32) -> EnergyVad {
        EnergyVad {
            rate: rate as usize,
            noise_db: -60.0,
            voiced: 0,
            silent: 0,
            steady: 0,
            steady_lo: 0.0,
            steady_hi: 0.0,
            peak_db: -120.0,
            active: false,
            buf: Vec::new(),
            pre: VecDeque::new(),
        }
    }

    /// `emit_speech`: copy the growing utterance into a `Speech` event.
    pub fn feed(&mut self, pcm: &[u8], emit_speech: bool) -> Vec<VadEvent> {
        if pcm.is_empty() {
            return Vec::new();
        }
        let samples = pcm.len() / 2;
        let db = rms_dbfs(pcm);
        let voiced = db > MIN_DB.max(self.noise_db + MARGIN_DB);
        if !voiced && !self.active {
            self.noise_db = 0.95 * self.noise_db + 0.05 * db;
        }
        if !self.active {
            self.pre.push_back(pcm.to_vec());
            if self.pre.len() > PRE_CHUNKS {
                self.pre.pop_front();
            }
            self.voiced = if voiced { self.voiced + samples } else { 0 };
            self.peak_db = if voiced { self.peak_db.max(db) } else { -120.0 };
            if self.voiced * 1000 < START_MS * self.rate {
                return Vec::new();
            }
            self.active = true;
            self.silent = 0;
            self.steady = 0;
            self.buf = self.pre.drain(..).flatten().collect();
            return vec![VadEvent::Start];
        }
        self.buf.extend_from_slice(pcm);
        if voiced {
            self.peak_db = self.peak_db.max(db);
            self.silent = 0;
            self.follow(db, samples);
        } else {
            self.silent += samples;
        }
        let mut out = Vec::new();
        if emit_speech {
            out.push(VadEvent::Speech(self.buf.clone()));
        }
        let escaped = self.steady * 1000 >= ESCAPE_MS * self.rate;
        if escaped {
            // That sound is the room now: the next request must rise above it.
            self.noise_db = self.noise_db.max(self.steady_hi);
        }
        if escaped || self.silent * 1000 >= HANGOVER_MS * self.rate || self.buf.len() >= MAX_UTTERANCE_S * 2 * self.rate
        {
            out.push(VadEvent::End(self.close()));
        }
        out
    }

    fn close(&mut self) -> Vec<u8> {
        self.active = false;
        self.voiced = 0;
        self.peak_db = -120.0;
        std::mem::take(&mut self.buf)
    }

    /// The open utterance, pre-roll included; empty between utterances.
    pub fn utterance(&self) -> &[u8] {
        if self.active { &self.buf } else { &[] }
    }

    /// The run of quiet, steady sound. Silence neither extends nor breaks it.
    fn follow(&mut self, db: f64, samples: usize) {
        if db > self.peak_db - ESCAPE_DB {
            self.steady = 0; // speech-loud: not noise
            return;
        }
        let (lo, hi) = (self.steady_lo.min(db), self.steady_hi.max(db));
        if self.steady > 0 && hi - lo <= STEADY_DB {
            (self.steady_lo, self.steady_hi) = (lo, hi);
            self.steady += samples;
        } else {
            (self.steady_lo, self.steady_hi) = (db, db);
            self.steady = samples;
        }
    }

    /// The utterance still open when the audio ends.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        (self.active && !self.buf.is_empty()).then(|| self.close())
    }
}
