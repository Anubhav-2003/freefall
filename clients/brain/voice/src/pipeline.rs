//! Continuous voice (`audio/voice.py`): VAD, partial and final transcripts and
//! the "addressed to the assistant" decision. A partial that is already a
//! complete request fires the intent before the speaker finishes; the final
//! transcript follows so the planner can correct course.
//!
//! Push to talk does not use this; it is for an open microphone.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use freefall_brain_api::{Decider, Question, questions};
use tokio::sync::mpsc::Receiver;
use tokio::time::Instant;

use crate::early::EarlyTranscriber;
use crate::stt::Stt;
use crate::task::Task;
use crate::utterance::clean_transcript;
use crate::vad::{EnergyVad, VadEvent};

const INTENT_COMPLETE: &str = "This is a partial live transcript; the speaker may still be talking. Does it \
    already contain a complete, actionable request (what to do and on what), so an assistant could start acting \
    now without waiting for the rest?";
const MIN_WORDS_FOR_INTENT: usize = 4;
const DECIDE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Partial,
    Intent,
    Final,
    Ignored,
    SttError,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceEvent {
    pub kind: Kind,
    /// The transcript; for `SttError`, the reason.
    pub text: String,
    pub probability: Option<f64>,
}

#[derive(Default)]
struct Shared {
    /// Partials of the open utterance still count.
    accept: Cell<bool>,
    fired: Cell<bool>,
    /// The running partial published the intent.
    pending_fired: Cell<bool>,
    events: RefCell<Vec<VoiceEvent>>,
}

impl Shared {
    fn event(&self, kind: Kind, text: &str, probability: Option<f64>) {
        self.events.borrow_mut().push(VoiceEvent {
            kind,
            text: text.into(),
            probability,
        });
    }
}

#[derive(Clone)]
pub struct VoicePipeline {
    pub stt: Rc<Stt>,
    /// None: everything heard is addressed to the assistant.
    pub decider: Option<Rc<dyn Decider>>,
    pub partial_every: Duration,
    pub act_threshold: f64,
    /// Transcribe the final in the VAD's hangover pause.
    pub early: bool,
    pub on_intent: Rc<dyn Fn(&str)>,
    pub on_final: Rc<dyn Fn(&str)>,
}

impl VoicePipeline {
    /// P(addressed), and for a partial P(the request is already complete):
    /// the smaller. None when the decider failed or gave no answer.
    async fn addressed(&self, text: &str, partial: bool) -> Option<f64> {
        let Some(decider) = &self.decider else {
            return Some(1.0);
        };
        let mut asked: Vec<Question> = vec![questions::addressed_to_agent()];
        if partial {
            asked.push(Question {
                name: "intent_complete",
                instructions: INTENT_COMPLETE,
                ..questions::addressed_to_agent()
            });
        }
        let answers = tokio::time::timeout(DECIDE, decider.decide(&asked, text, &[]));
        let answers = answers.await.ok()?.ok()?;
        answers.iter().filter_map(|a| a.probability).reduce(f64::min)
    }

    async fn partial(self, shared: Rc<Shared>, pcm: Vec<u8>, rate: u32) {
        let Ok(text) = self.stt.transcribe(&pcm, rate).await else {
            return;
        };
        let text = clean_transcript(&text);
        if !shared.accept.get() {
            return;
        }
        shared.event(Kind::Partial, &text, None);
        if shared.fired.get() || text.split_whitespace().count() < MIN_WORDS_FOR_INTENT {
            return;
        }
        let p = self.addressed(&text, true).await;
        if shared.accept.get() && !shared.fired.get() && p.is_some_and(|p| p >= self.act_threshold) {
            shared.fired.set(true);
            shared.pending_fired.set(true);
            shared.event(Kind::Intent, &text, p);
            (self.on_intent)(&text);
        }
    }

    async fn finish(&self, shared: &Shared, pcm: Vec<u8>, rate: u32, early: Option<EarlyTranscriber>) {
        let taken = match early {
            Some(mut early) => early.take().await,
            None => None,
        };
        let text = match taken {
            Some(text) => Ok(text),
            None => self.stt.transcribe(&pcm, rate).await,
        };
        let text = match text {
            Ok(text) => clean_transcript(&text),
            Err(e) => return shared.event(Kind::SttError, &e.reason(), None),
        };
        if text.is_empty() {
            return;
        }
        let p = if shared.fired.get() {
            Some(1.0)
        } else {
            self.addressed(&text, false).await
        };
        // Fail closed: speech nobody judged as addressed never starts a task.
        if !p.is_some_and(|p| p >= 0.5) {
            return shared.event(Kind::Ignored, &text, p);
        }
        shared.event(Kind::Final, &text, p);
        if !shared.fired.replace(true) {
            (self.on_intent)(&text);
        }
        (self.on_final)(&text);
    }

    /// Run until the audio ends; (PCM, rate) chunks in.
    pub async fn run(&self, mut chunks: Receiver<(Vec<u8>, u32)>) -> Vec<VoiceEvent> {
        let shared = Rc::new(Shared::default());
        let mut vad: Option<(EnergyVad, u32)> = None;
        let mut pending: Option<Task<()>> = None;
        let mut early: Option<EarlyTranscriber> = None;
        let mut last_partial = Instant::now();
        while let Some((pcm, rate)) = chunks.recv().await {
            let (vad, rate) = vad.get_or_insert_with(|| (EnergyVad::new(rate), rate));
            let due = shared.accept.get()
                && pending.as_ref().is_none_or(|t| t.0.is_finished())
                && last_partial.elapsed() >= self.partial_every;
            let mut fed = false;
            for event in vad.feed(&pcm, due) {
                match event {
                    VadEvent::Start => {
                        // From the floor the VAD learned, so a fan is not voice.
                        early = self
                            .early
                            .then(|| EarlyTranscriber::with_noise(self.stt.clone(), *rate, vad.noise_db));
                        fed = true; // this chunk is the pre-roll, not the pause
                        shared.accept.set(true);
                        shared.fired.set(false);
                        last_partial = Instant::now();
                    }
                    VadEvent::Speech(audio) => {
                        if let Some(early) = early.as_mut().filter(|_| !fed) {
                            early.feed(&pcm, &audio);
                            fed = true;
                        }
                        last_partial = Instant::now();
                        shared.pending_fired.set(false);
                        let partial = self.clone().partial(shared.clone(), audio, *rate);
                        pending = Some(Task(tokio::task::spawn_local(partial)));
                    }
                    VadEvent::End(audio) => {
                        if let Some(early) = early.as_mut().filter(|_| !fed) {
                            early.feed(&pcm, &audio);
                            fed = true;
                        }
                        shared.accept.set(false);
                        // An unpublished partial is dropped with its task.
                        if !shared.pending_fired.get() {
                            pending = None;
                        }
                        self.finish(&shared, audio, *rate, early.take()).await;
                        shared.fired.set(false);
                    }
                }
            }
            if let Some(early) = early.as_mut().filter(|_| !fed) {
                early.feed(&pcm, vad.utterance());
            }
        }
        if let Some((mut vad, rate)) = vad
            && let Some(audio) = vad.flush()
        {
            shared.accept.set(false);
            if !shared.pending_fired.get() {
                pending = None;
            }
            self.finish(&shared, audio, rate, early.take()).await;
        }
        if let Some(mut task) = pending {
            let _ = (&mut task.0).await;
        }
        shared.events.take()
    }
}
