//! Early transcription (`audio/early.py`): once the speaker has been quiet for
//! `PAUSE_MS`, what was said so far is transcribed at once. If nothing but
//! quiet follows, that transcript is the answer; if they speak again it is
//! thrown away and the whole recording is transcribed. It only transcribes:
//! nothing is planned before the recording ends.

use std::borrow::Cow;
use std::rc::Rc;

use crate::audio::rms_dbfs;
use crate::stt::{Stt, SttError, voice_stays_local};
use crate::task::Task;
use crate::utterance::SILENCE_DBFS;

const WINDOW_MS: usize = 30;
const PAUSE_MS: usize = 250;
/// Voice is this far above the noise floor, and at least this loud.
const MARGIN_DB: f64 = 12.0;
const MIN_DB: f64 = -45.0;
/// Quiet, once a run started, is at most this far above the floor, or this loud.
const AFTER_MARGIN_DB: f64 = 6.0;
const AFTER_MIN_DB: f64 = SILENCE_DBFS + 3.0;

/// Whether the `stt_early` setting (`auto`, `on`, `off`) asks for it: `auto`
/// only where a discarded run costs nothing but CPU.
pub fn early_enabled(mode: &str, stt: &str) -> bool {
    match mode {
        "on" => true,
        "off" => false,
        _ => voice_stays_local(stt),
    }
}

#[derive(Debug, PartialEq)]
enum Level {
    Voice,
    /// Under the voice threshold, above the room.
    Sound,
    Quiet,
}

/// Watches one recording as it arrives.
pub struct EarlyTranscriber {
    stt: Rc<Stt>,
    rate: u32,
    noise_db: f64,
    heard: bool,
    /// Samples of quiet since the last voiced window.
    silent: usize,
    /// Room level when the run started.
    snap_noise_db: Option<f64>,
    /// Only quiet arrived after the snapshot.
    valid: bool,
    task: Option<Task<Result<String, SttError>>>,
    /// An incomplete window carried to the next chunk.
    rest: Vec<u8>,
    /// Runs started and runs whose transcript became the answer.
    pub started: u32,
    pub used: u32,
}

impl EarlyTranscriber {
    pub fn new(stt: Rc<Stt>, rate: u32) -> EarlyTranscriber {
        Self::with_noise(stt, rate, -60.0)
    }

    pub(crate) fn with_noise(stt: Rc<Stt>, rate: u32, noise_db: f64) -> EarlyTranscriber {
        EarlyTranscriber {
            stt,
            rate,
            noise_db,
            heard: false,
            silent: 0,
            snap_noise_db: None,
            valid: false,
            task: None,
            rest: Vec::new(),
            started: 0,
            used: 0,
        }
    }

    fn level(&mut self, window: &[u8]) -> Level {
        let db = rms_dbfs(window);
        if db > MIN_DB.max(self.noise_db + MARGIN_DB) {
            return Level::Voice;
        }
        let sound = db > AFTER_MIN_DB.max(self.noise_db + AFTER_MARGIN_DB);
        // Before any voice the floor follows the room freely; after it, only
        // quiet moves it.
        if !self.heard || !sound {
            self.noise_db = 0.95 * self.noise_db + 0.05 * db;
            // A word that grows louder must not lift the floor past its cap.
            if let Some(cap) = self.snap_noise_db {
                self.noise_db = self.noise_db.min(cap);
            }
        }
        if sound { Level::Sound } else { Level::Quiet }
    }

    /// Call after appending `chunk` to `audio`, the whole recording so far. It
    /// is copied only when a run starts.
    pub fn feed(&mut self, chunk: &[u8], audio: &[u8]) {
        let step = ((self.rate as usize * WINDOW_MS / 1000) * 2).max(2);
        let mut data = Cow::Borrowed(chunk);
        if !self.rest.is_empty() {
            let mut joined = std::mem::take(&mut self.rest);
            joined.extend_from_slice(chunk);
            data = Cow::Owned(joined);
        }
        let windows = data.chunks_exact(step);
        self.rest = windows.remainder().to_vec();
        for window in windows {
            let level = self.level(window);
            if level == Level::Quiet || (level == Level::Sound && !self.heard) {
                self.silent += step / 2;
                continue;
            }
            self.heard |= level == Level::Voice;
            self.silent = 0;
            // They went on talking: the early transcript is incomplete.
            self.valid = false;
        }
        let paused = self.silent * 1000 >= PAUSE_MS * self.rate as usize;
        let free = self.task.as_ref().is_none_or(|t| t.0.is_finished());
        if self.heard && paused && !self.valid && free {
            self.start(audio.to_vec());
        }
    }

    fn start(&mut self, pcm: Vec<u8>) {
        self.snap_noise_db = Some(self.noise_db);
        self.valid = true;
        self.started += 1;
        let (stt, rate) = (self.stt.clone(), self.rate);
        self.task = Some(Task(tokio::task::spawn_local(async move {
            stt.transcribe(&pcm, rate).await
        })));
        // The carried window is part of the snapshot.
        self.rest.clear();
    }

    /// The early transcript when it covers everything said, else None: the
    /// caller then transcribes the whole recording, which reports any error.
    pub async fn take(&mut self) -> Option<String> {
        let task = self.task.take();
        let valid = std::mem::take(&mut self.valid);
        self.snap_noise_db = None;
        let mut task = task?;
        // Dropping a superseded run ends it.
        if !valid {
            return None;
        }
        // An incomplete window feed() never judged may hold speech.
        let rest = std::mem::take(&mut self.rest);
        if !rest.is_empty() && self.level(&rest) != Level::Quiet {
            return None;
        }
        let text = (&mut task.0).await.ok()?.ok()?;
        if freefall_pycompat::text::strip(&text).is_empty() {
            return None;
        }
        self.used += 1;
        Some(text)
    }
}
