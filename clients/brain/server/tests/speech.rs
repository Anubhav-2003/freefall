//! Push to talk end to end: recorded PCM through a scripted speech service to
//! a task, and what the user is told when it cannot be.

#[path = "../../voice/tests/fake_service.rs"]
mod fake_service;

use std::collections::BTreeMap;

use fake_service::{pcm, service};
use freefall_server::{Config, Hub, Message};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::LocalSet;

struct Client {
    tx: mpsc::Sender<Message>,
    rx: mpsc::UnboundedReceiver<Message>,
    seq: u32,
}

impl Client {
    async fn send(&mut self, kind: &str, data: Value) {
        let text = json!({"type": kind, "data": data}).to_string();
        self.tx.send(Message::Text(text)).await.expect("running");
    }

    async fn audio(&mut self, pcm: Vec<u8>) {
        self.seq += 1;
        let m = Message::media(2, 1.0, self.seq, pcm.into());
        self.tx.send(m).await.expect("running");
    }

    async fn until(&mut self, done: impl Fn(&Value) -> bool) -> Value {
        loop {
            let next = tokio::time::timeout(std::time::Duration::from_secs(10), self.rx.recv());
            let Some(Message::Text(text)) = next.await.expect("an event in time") else {
                panic!("the session ended");
            };
            let event: Value = serde_json::from_str(&text).expect("JSON");
            if done(&event) {
                return event;
            }
        }
    }

    async fn error(&mut self) -> (String, String, bool) {
        let e = self.until(|e| e["type"] == "error").await;
        let text = |k: &str| e["data"][k].as_str().expect("text").to_string();
        (text("code"), text("message"), e["data"]["speech_fallback"] == true)
    }

    /// Hold the talk keys, say `pcm`, release.
    async fn talk(&mut self, pcm: Vec<u8>) {
        self.audio(pcm).await;
        self.send("input.audio.end", json!({})).await;
    }

    /// A dry-run session with a frame, and its session.created.
    async fn start(cfg: Config) -> (Client, Value) {
        let (tx, in_rx) = mpsc::channel(16);
        let (out_tx, rx) = mpsc::unbounded_channel();
        let hub = Hub::new(cfg, None);
        tokio::task::spawn_local(async move { hub.session(in_rx, out_tx).await });
        let mut c = Client { tx, rx, seq: 0 };
        let display = json!({"id": 1, "width_pt": 320.0, "height_pt": 200.0, "scale": 1.0, "origin": [0.0, 0.0]});
        c.send("session.create", json!({"modes": ["dry-run"], "displays": [display]}))
            .await;
        let created = c.until(|e| e["type"] == "session.created").await;
        (c, created["data"].clone())
    }
}

fn config(stt: &str, url: &str) -> Config {
    let mut providers = freefall_providers::Config::default();
    providers.provider = "fake:scripted".into();
    providers.decider = "fake".into();
    providers.base_urls.insert("openai".into(), url.into());
    providers.base_urls.insert("whisper-local".into(), url.into());
    providers.env = BTreeMap::from([("OPENAI_API_KEY".into(), "test-key".into())]);
    let mut cfg = Config::new(providers);
    cfg.stt = stt.into();
    cfg.data_dir = None;
    cfg
}

fn audio(message: &str, fallback: bool) -> (String, String, bool) {
    ("audio".into(), message.into(), fallback)
}

#[tokio::test]
async fn speech_becomes_a_task_and_failures_are_named() {
    LocalSet::new()
        .run_until(async {
            let s = service(vec![
                (200, r#"{"text":"(coughs) book a table"}"#),
                (200, r#"{"text":"Stop."}"#),
                (200, r#"{"text":"[BLANK_AUDIO]"}"#),
                (503, r#"{"error":"busy"}"#),
            ]);
            let (mut c, created) = Client::start(config("openai:gpt-4o-mini-transcribe", &s.url)).await;
            assert_eq!(
                (&created["stt"], &created["voice_local"]),
                (&json!("openai:gpt-4o-mini-transcribe"), &json!(false))
            );
            c.talk(pcm(9000, 500)).await;
            let task = c.until(|e| e["type"] == "task.updated").await;
            assert_eq!(task["data"]["title"], "book a table");
            assert_eq!(task["data"]["origin"], "user");

            c.talk(pcm(9000, 500)).await;
            c.until(|e| e["data"]["label"] == "Paused").await;

            c.talk(pcm(9000, 500)).await;
            assert_eq!(c.error().await, audio("No speech heard", false));
            c.talk(pcm(9000, 500)).await;
            assert_eq!(c.error().await, audio("Transcription failed (HTTP 503).", true));
            // Silence and too long a recording never reach the service.
            c.talk(pcm(0, 500)).await;
            assert_eq!(c.error().await, audio("No speech heard", false));
            for _ in 0..121 {
                c.audio(pcm(9000, 1000)).await;
            }
            c.send("input.audio.end", json!({})).await;
            assert_eq!(c.error().await, audio("Over 120 s. Say it in parts.", false));
            c.send("input.audio.end", json!({})).await;
            assert_eq!(c.error().await.0, "audio_empty");
            assert_eq!(s.seen.lock().expect("lock").len(), 4);
        })
        .await;
}

#[tokio::test]
async fn voice_kept_local_says_so_and_sends_nothing_off_this_computer() {
    LocalSet::new()
        .run_until(async {
            // Early on by default for a local server: one request, started
            // before the release.
            let s = service(vec![(200, r#"{"text":"book a table"}"#)]);
            let (mut c, created) = Client::start(config("whisper-local", &s.url)).await;
            assert_eq!(created["voice_local"], true);
            c.audio(pcm(9000, 500)).await;
            c.audio(pcm(0, 400)).await;
            while s.seen.lock().expect("lock").is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            c.send("input.audio.end", json!({})).await;
            c.until(|e| e["type"] == "task.updated").await;
            assert_eq!(s.seen.lock().expect("lock").len(), 1);

            let (mut c, _) = Client::start(config("whisper-local", "http://127.0.0.1:9/v1")).await;
            c.talk(pcm(9000, 500)).await;
            assert_eq!(c.error().await, audio("No local Whisper server. See Settings.", true));
            let (mut c, _) = Client::start(config("off", &s.url)).await;
            c.talk(pcm(9000, 500)).await;
            assert_eq!(c.error().await.1, "Pick a speech model in Settings > Voice.");
            let (mut c, _) = Client::start(config("parakeet:v3", &s.url)).await;
            c.talk(pcm(9000, 500)).await;
            assert_eq!(c.error().await, audio("Use whisper-local for on-device speech.", true));
        })
        .await;

    // A local planner keeps speech local unless the user named a service.
    let load = |extra: &[(&str, &str)]| {
        let mut env = BTreeMap::from([("FREEFALL_PROVIDER".to_string(), "ollama:llava".to_string())]);
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        freefall_providers::Config::load(None, env).expect("a config").stt
    };
    assert_eq!(load(&[]), "off");
    assert_eq!(load(&[("FREEFALL_STT", "openai:x")]), "openai:x");
    assert_eq!(load(&[("FREEFALL_STT", "whisper-local")]), "whisper-local");
}
