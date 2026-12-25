//! A scripted backend (no network): it listens to the audio with an energy
//! VAD and, when an utterance ends, calls the next scripted tools.

use std::cell::{Cell, RefCell};

use freefall_brain_api::{BoxFuture, Frame};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::audio::voiced;
use crate::{Backend, Event, Events, RATE, Tool, Usage};

/// The tool calls of each utterance.
pub struct Script(pub Vec<Vec<(&'static str, Value)>>);

impl Script {
    /// The FixtureApp request: search for Jev, then open the second result.
    pub fn fixture() -> Script {
        Script(vec![
            vec![(
                "act",
                json!({"lines": ["click @\"search field\"", "type \"Jev\"", "press enter"]}),
            )],
            vec![
                ("act", json!({"lines": ["click @\"second result\""]})),
                ("check", json!({"question": "Is the second result opened?"})),
            ],
        ])
    }
}

pub struct Fake {
    name: String,
    script: Script,
    silence_s: f64,
    tx: RefCell<Option<mpsc::Sender<Event>>>,
    speaking: Cell<bool>,
    quiet_s: Cell<f64>,
    utterance: Cell<usize>,
    calls: Cell<u32>,
}

impl Fake {
    pub fn new(model: &str, script: Script, silence_ms: u32) -> Fake {
        let model = if model.is_empty() { "fixture" } else { model };
        Fake {
            name: format!("fake:{model}"),
            script,
            silence_s: f64::from(silence_ms) / 1000.0,
            tx: RefCell::default(),
            speaking: Cell::new(false),
            quiet_s: Cell::new(0.0),
            utterance: Cell::new(0),
            calls: Cell::new(0),
        }
    }

    fn put(&self, event: Event) {
        if let Some(tx) = self.tx.borrow().as_ref() {
            let _ = tx.try_send(event);
        }
    }

    fn hear(&self, pcm: &[u8]) {
        if voiced(pcm) {
            if !self.speaking.replace(true) {
                self.put(Event::Activity(true));
            }
            self.quiet_s.set(0.0);
            return;
        }
        if !self.speaking.get() {
            return;
        }
        self.quiet_s
            .set(self.quiet_s.get() + (pcm.len() / 2) as f64 / f64::from(RATE));
        if self.quiet_s.get() < self.silence_s {
            return;
        }
        self.speaking.set(false);
        self.put(Event::Activity(false));
        let n = self.utterance.replace(self.utterance.get() + 1);
        self.put(Event::Heard {
            text: format!("(utterance {})", n + 1),
            fin: true,
            last: String::new(),
        });
        for (name, args) in self.script.0.get(n).into_iter().flatten() {
            self.calls.set(self.calls.get() + 1);
            self.put(Event::ToolCall {
                id: format!("call_{}", self.calls.get()),
                name: (*name).into(),
                args: args.clone(),
            });
        }
        self.put(Event::TurnComplete);
    }
}

impl Backend for Fake {
    fn name(&self) -> &str {
        &self.name
    }
    fn max_fps(&self) -> f64 {
        1.0
    }
    fn burst_fps(&self) -> f64 {
        2.5
    }
    fn connect<'a>(&'a self, _: &'a str, _: &'a [Tool]) -> BoxFuture<'a, Result<Events, String>> {
        let (tx, rx) = mpsc::channel(64);
        *self.tx.borrow_mut() = Some(tx);
        Box::pin(async move { Ok(rx) })
    }
    fn send_audio<'a>(&'a self, pcm: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        self.hear(pcm);
        Box::pin(async { Ok(()) })
    }
    fn send_frame<'a>(&'a self, _: &'a Frame, _: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }
    fn send_text<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.put(Event::Said("ok".into()));
        self.put(Event::TurnComplete);
        Box::pin(async { Ok(()) })
    }
    fn send_tool_result<'a>(&'a self, _: &'a str, _: &'a str, _: &'a Value) -> BoxFuture<'a, Result<(), String>> {
        self.put(Event::Usage(Usage::default()));
        Box::pin(async { Ok(()) })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        self.tx.borrow_mut().take();
        Box::pin(async {})
    }
}
