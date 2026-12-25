//! Push to talk (the audio path of `server/session.py`): the recording, its
//! early transcription, and what the user is told when it cannot be heard.

use std::rc::Rc;

use freefall_voice::{EarlyTranscriber, SettingError, Stt, SttError, early_enabled, heard_speech, make_stt};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

use crate::session::{Session, log};

const RATE: u32 = 24_000;
/// Longest push to talk transcribed; also DeepSeek's cap.
const MAX_TALK_S: usize = 120;
/// The app's overlay label.
const OVERLAY_CHARS: usize = 40;

/// The push to talk of one session.
#[derive(Default)]
pub(crate) struct Mic {
    buf: Vec<u8>,
    /// The recording ran past `MAX_TALK_S`: the rest is dropped and
    /// `input.audio.end` says so.
    overflow: bool,
    /// One per recording; it only transcribes.
    early: Option<EarlyTranscriber>,
    /// The speech service of this recording, made at its first sound.
    stt: Option<Rc<Stt>>,
    /// The question on screen when this recording began: a spoken yes or no
    /// answers that one and no later one.
    pub about: Option<String>,
    /// The transcription of the last recording.
    job: Option<JoinHandle<()>>,
}

impl Mic {
    fn drop_recording(&mut self) {
        self.buf = Vec::new();
        self.early = None;
        self.stt = None;
    }

    /// Stop: the recording and its transcription are dropped.
    pub fn stop(&mut self) {
        self.drop_recording();
        self.overflow = false;
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }
}

/// The first line that fits the app's overlay.
fn fit<const N: usize>(lines: [&str; N]) -> String {
    let fits = lines.iter().find(|l| l.chars().count() <= OVERLAY_CHARS);
    let line = fits.or(lines.last()).copied().unwrap_or_default();
    line.chars().take(OVERLAY_CHARS).collect()
}

impl Session {
    /// One microphone frame.
    pub(crate) fn push_audio(self: &Rc<Self>, payload: &[u8]) {
        let first = {
            let st = &mut *self.st.borrow_mut();
            let mic = &mut st.mic;
            if mic.overflow {
                return;
            }
            if mic.buf.len() + payload.len() > RATE as usize * 2 * MAX_TALK_S {
                // Nothing of this recording is transcribed or sent anywhere.
                mic.drop_recording();
                mic.overflow = true;
                return;
            }
            let first = mic.buf.is_empty();
            mic.buf.extend_from_slice(payload);
            if first {
                mic.about.clone_from(&st.confirming);
            }
            first
        };
        if first {
            self.start_warming(); // the user is talking
            // A bad setting is reported at the release.
            if let Ok(stt) = self.speech() {
                let stt = Rc::new(stt);
                self.st.borrow_mut().mic.stt = Some(stt.clone());
                tokio::task::spawn_local(async move { stt.warm().await });
            }
        }
        self.feed_early(payload);
    }

    fn speech(&self) -> Result<Stt, SettingError> {
        make_stt(&self.cfg.stt, &self.cfg.stt_language, &self.cfg.providers)
    }

    fn feed_early(&self, payload: &[u8]) {
        if !early_enabled(&self.cfg.stt_early, &self.cfg.stt) {
            return;
        }
        let mut st = self.st.borrow_mut();
        let mic = &mut st.mic;
        if mic.early.is_none() {
            let Some(stt) = mic.stt.clone() else {
                return;
            };
            mic.early = Some(EarlyTranscriber::new(stt, RATE));
        }
        if let Some(early) = &mut mic.early {
            early.feed(payload, &mic.buf);
        }
    }

    /// Discard the recording so far.
    pub(crate) fn drop_audio(&self) {
        self.st.borrow_mut().mic.drop_recording();
    }

    pub(crate) fn audio_end(self: &Rc<Self>, d: &Map<String, Value>) {
        let overflow = std::mem::take(&mut self.st.borrow_mut().mic.overflow);
        if overflow {
            self.drop_audio();
            return self.audio_error(
                &format!("Over {MAX_TALK_S} s. Say it in parts."),
                &format!(
                    "That push to talk ran past {MAX_TALK_S} s, the most Freefall transcribes at a time. Nothing was \
                     sent. Say it in shorter parts, or type it."
                ),
                false,
            );
        }
        // Both are ordinary at the talk keys: a second utterance can end while
        // the first is transcribing, and a short tap sends no audio.
        let (busy, empty) = {
            let st = self.st.borrow();
            let busy = st.mic.job.as_ref().is_some_and(|j| !j.is_finished());
            (busy, st.mic.buf.is_empty())
        };
        if busy {
            self.drop_audio(); // never prepend it to the next utterance
            return self.error("audio_busy", "Still transcribing, try again");
        }
        if empty {
            return self.error("audio_empty", "No audio: hold the talk keys");
        }
        let (pcm, early, stt) = {
            let mut st = self.st.borrow_mut();
            // Where a spoken "click" lands: the pointer at the release.
            st.request_pointer = crate::session::point(d.get("pointer"));
            (std::mem::take(&mut st.mic.buf), st.mic.early.take(), st.mic.stt.take())
        };
        let session = self.clone();
        let job = tokio::task::spawn_local(async move { session.listen(pcm, early, stt).await });
        self.st.borrow_mut().mic.job = Some(job);
    }

    async fn listen(self: Rc<Self>, pcm: Vec<u8>, early: Option<EarlyTranscriber>, stt: Option<Rc<Stt>>) {
        let early = match early {
            Some(mut run) => run.take().await,
            None => None,
        };
        let text = match early {
            Some(text) => text,
            // Silence is never transcribed, nor sent to a speech service.
            None if !heard_speech(&pcm, RATE) => String::new(),
            None => match stt.map_or_else(|| self.speech().map(Rc::new), Ok) {
                Err(e) => return self.audio_error(e.short, &e.detail, true),
                Ok(stt) => match stt.transcribe(&pcm, RATE).await {
                    Ok(text) => text,
                    Err(e) => return self.speech_failed(&e),
                },
            },
        };
        // A spoken stop word stops everything but this.
        drop(self.st.borrow_mut().mic.job.take());
        self.heard(&text).await;
    }

    fn speech_failed(&self, error: &SttError) {
        let (short, detail, fallback) = match error {
            SttError::MissingKey { vendor } => (
                fit([
                    &format!("No key for {vendor} speech. See Settings."),
                    &format!("No {vendor} speech key. See Settings."),
                    "No speech key. See Settings.",
                ]),
                format!(
                    "No key for {vendor} speech to text. Add it in Settings > Models, or pick a speech model on \
                     this Mac in Settings > Voice. You can still type."
                ),
                true,
            ),
            SttError::Off => (
                fit([
                    "Pick a speech model in Settings > Voice.",
                    "Voice is off. See Settings.",
                ]),
                "No speech service is set up, so nothing was sent. Pick a speech model in Settings > Voice, or set \
                 stt to choose one. You can still type."
                    .into(),
                true,
            ),
            SttError::TooLong { vendor, seconds, limit } => (
                format!("Too long ({} s). Say it in parts.", seconds.ceil()),
                format!(
                    "That was {} s of speech; {vendor} transcribes at most {limit:.0} s at a time. Nothing was sent. \
                     Say it in shorter parts, or type it.",
                    seconds.ceil()
                ),
                false,
            ),
            SttError::Local { short, detail } => (
                fit([short, "Speech model not ready. See Settings."]),
                detail.clone(),
                true,
            ),
            SttError::Failed { detail, .. } => {
                let reason = error.reason();
                let short = match reason.as_str() {
                    r if r.starts_with("HTTP ") => format!("Transcription failed ({r})."),
                    "timed out" => "Speech service timed out. Try again.".into(),
                    "no server answered" => "Cannot reach the speech service.".into(),
                    "network error" => "Speech service connection failed.".into(),
                    _ => "Transcription failed. Try typing.".into(),
                };
                (short, detail.chars().take(300).collect(), true)
            }
        };
        self.audio_error(&short, &detail, fallback);
    }

    /// `short` is the whole line the app's overlay shows, `detail` the reason
    /// for brain.log. `fallback`: the app may transcribe its own copy on
    /// device.
    pub(crate) fn audio_error(&self, short: &str, detail: &str, fallback: bool) {
        log(&format!("push to talk: {short} {detail}"));
        let mut data = json!({"code": "audio", "message": short});
        if fallback {
            data["speech_fallback"] = true.into();
        }
        self.emit("error", data);
    }
}
