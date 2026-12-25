//! Gemini Live Interactions (`gemini-live-duplex-1`): full-duplex voice. The
//! audio stream must never stop (silence is sent while the mic is quiet), and
//! there is no interruption event or tool cancel: the agent does both.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use freefall_brain_api::{BoxFuture, Frame};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::audio::resample;
use crate::screen;
use crate::ws::{self, Link, Net, Source, Tasks, arguments, count, text};
use crate::{Backend, Event, Events, RATE, Tool, Usage};

const DEFAULT_MODEL: &str = "gemini-live-duplex-1";
const IN_RATE: u32 = 16_000;
/// Zero PCM this often while the mic sends nothing.
const KEEPALIVE: Duration = Duration::from_millis(100);
/// Screen frames: at most this on the longest edge.
const MAX_EDGE: u32 = 1280;
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
const QUICK_RECONNECTS: u32 = 3;
const QUICK: Duration = Duration::from_secs(10);

struct Dial {
    url: String,
    key: String,
    net: Rc<Net>,
}

impl Dial {
    /// Open, send `first` and wait to be told the interaction exists.
    async fn open(&self, link: &Link, first: &Value, early: &mut Vec<Value>) -> Result<(Source, String), String> {
        let (sink, mut source) = self
            .net
            .open(&self.url, &[("x-goog-api-key", self.key.clone())])
            .await?;
        link.set(Some(sink)).await;
        link.send(first.to_string()).await?;
        let id = tokio::time::timeout(SETUP_TIMEOUT, async {
            loop {
                let message = ws::recv(&mut source)
                    .await
                    .map_err(|e| format!("Gemini Live WebSocket {e}"))?;
                for event in batch(message) {
                    match text(&event, "event_type") {
                        "error" => return Err(format!("Gemini Live setup error: {}", error_text(&event))),
                        "interaction.created" | "interaction.connected" => {
                            return Ok(text(&event, "interaction_id").to_string());
                        }
                        _ => early.push(event), // output before the answer
                    }
                }
            }
        })
        .await
        .map_err(|_| "Gemini Live setup timed out".to_string())??;
        Ok((source, id))
    }
}

/// A message is one event, or `{"events": [...]}`.
fn batch(mut message: Value) -> Vec<Value> {
    match message.get_mut("events").map(Value::take) {
        Some(Value::Array(events)) => events,
        _ => vec![message],
    }
}

fn error_text(event: &Value) -> String {
    let error = &event["error"];
    let parts = [text(error, "code"), text(error, "message")];
    let joined = parts
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(": ");
    let joined = if joined.is_empty() { "error".into() } else { joined };
    joined.chars().take(300).collect()
}

/// Transcripts by id: whose they are, and the user's words so far.
#[derive(Default)]
pub(crate) struct Talk {
    sources: HashMap<String, String>,
    said: HashMap<String, String>,
    usage: Usage,
}

/// The events of one server event.
pub(crate) fn map(ev: &Value, talk: &mut Talk, out: &mut Vec<Event>) {
    let call = |from: &Value, id: &str| Event::ToolCall {
        id: id.into(),
        name: text(from, "name").into(),
        args: arguments(from.get("arguments")),
    };
    let piece = |text: &str, fin| Event::Heard {
        text: text.into(),
        fin,
        last: String::new(),
    };
    let kind = text(ev, "event_type");
    match kind {
        "output.audio.append" if !text(ev, "data").is_empty() => {
            out.push(Event::Voice(ws::unbase64(text(ev, "data"))));
        }
        "function_call" => {
            let id = text(ev, "call_id");
            out.push(call(ev, if id.is_empty() { text(ev, "id") } else { id }));
        }
        "step.start" if text(&ev["step"], "type") == "function_call" => {
            out.push(call(&ev["step"], text(&ev["step"], "id")));
        }
        "output.transcript.start" => {
            let source = text(ev, "source");
            talk.sources.insert(text(ev, "transcript_id").into(), source.into());
            if source == "user" {
                out.push(Event::Activity(true));
            }
        }
        "output.transcript.delta" => {
            let id = text(ev, "transcript_id");
            let words = text(ev, "text");
            if text(ev, "transcription_type") == "interim" || words.is_empty() {
                return;
            }
            let mut source = text(ev, "source");
            if source.is_empty() {
                source = talk.sources.get(id).map_or("", String::as_str);
            }
            if source == "user" {
                talk.said.entry(id.into()).or_default().push_str(words);
                out.push(piece(words, false));
            } else {
                out.push(Event::Said(words.into()));
            }
        }
        "output.transcript.stop" => {
            let id = text(ev, "transcript_id");
            let source = talk.sources.remove(id).unwrap_or_else(|| text(ev, "source").into());
            if source == "user" {
                // The final transcript is the whole utterance, never empty.
                if let Some(said) = talk.said.remove(id).filter(|s| !s.is_empty()) {
                    out.push(piece(&said, true));
                }
                out.push(Event::Activity(false));
            } else {
                out.push(Event::TurnComplete);
            }
        }
        "output.interrupted" => out.push(Event::Interrupted), // gemini-live-1 only
        "interaction.status_update" | "interaction.completed" => {
            let u = &ev["usage"];
            if u.is_object() {
                // Cumulative: report what is new.
                let total = |a, b| match count(u, a) {
                    0 => count(u, b),
                    n => n,
                };
                let now = Usage {
                    in_text: total("input_tokens", "total_input_tokens"),
                    out_text: total("output_tokens", "total_output_tokens"),
                    ..Usage::default()
                };
                out.push(Event::Usage(Usage {
                    in_text: now.in_text.saturating_sub(talk.usage.in_text),
                    out_text: now.out_text.saturating_sub(talk.usage.out_text),
                    ..Usage::default()
                }));
                talk.usage = now;
            }
            if kind == "interaction.completed" {
                out.push(Event::Closed);
            }
        }
        "interaction.cancelled" | "interaction.canceled" => out.push(Event::Closed),
        "error" => out.push(Event::Error(error_text(ev))),
        _ => {}
    }
}

pub struct Duplex {
    name: String,
    model: String,
    key: String,
    url: String,
    net: Rc<Net>,
    link: Rc<Link>,
    tasks: Tasks,
    last_audio: Rc<Cell<Option<Instant>>>,
}

fn url(base: &str) -> String {
    let base = if base.is_empty() {
        "https://generativelanguage.googleapis.com/v1beta"
    } else {
        base
    };
    let base = base.trim_end_matches('/');
    if base.starts_with("ws") && base.ends_with("/interactions/live") {
        return base.into();
    }
    let (scheme, rest) = base.split_once("://").unwrap_or(("https", base));
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let version = path.split('/').find(|p| p.starts_with('v')).unwrap_or("v1beta");
    let scheme = if matches!(scheme, "http" | "ws") { "ws" } else { "wss" };
    format!("{scheme}://{host}/{version}/interactions/live")
}

impl Duplex {
    pub(crate) fn new(model: &str, key: String, base: &str, net: Net) -> Duplex {
        let model = model.strip_prefix("models/").unwrap_or(model);
        let model = if model.is_empty() { DEFAULT_MODEL } else { model };
        Duplex {
            name: format!("gemini-duplex:{model}"),
            model: model.into(),
            key,
            url: url(base),
            net: Rc::new(net),
            link: Rc::default(),
            tasks: Tasks::default(),
            last_audio: Rc::default(),
        }
    }

    /// `gemini-live-1` on this protocol takes text turns; duplex models do not.
    fn text_turns(&self) -> bool {
        self.model.starts_with("gemini-live-1")
    }

    fn create(&self, system: &str, tools: &[Tool]) -> Value {
        let tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters})
            })
            .collect();
        json!({
            "event_type": "interaction.create",
            "model": self.model,
            "store": false, // required: nothing is kept after the session
            "generation_config": {
                "audio_config": {"input_stream": format!("audio/pcm;rate={IN_RATE}")},
                "thinking_level": "low",
            },
            "system_instruction": system,
            "tools": tools,
        })
    }

    async fn append_audio(link: &Link, pcm: &[u8]) -> Result<(), String> {
        let message = ws::wrap(r#"{"event_type":"input.audio.append","data":""#, pcm, r#""}"#);
        link.send(message).await
    }
}

/// The server drains a stream leg with `requires_reconnection` or a close:
/// attach again to the same interaction.
async fn read(
    dial: Dial,
    link: Rc<Link>,
    mut source: Source,
    id: String,
    mut pending: Vec<Value>,
    tx: mpsc::Sender<Event>,
) {
    let (mut talk, mut out) = (Talk::default(), Vec::new());
    let (mut quick, mut opened) = (0, Instant::now());
    loop {
        let mut closed = None;
        if pending.is_empty() {
            match ws::recv(&mut source).await {
                Ok(message) => pending = batch(message),
                Err(why) => closed = Some(why),
            }
        }
        for event in pending.drain(..) {
            map(&event, &mut talk, &mut out);
        }
        if let Some(why) = closed {
            quick = if opened.elapsed() < QUICK { quick + 1 } else { 0 };
            let again = if !id.is_empty() && !link.is_closed() && quick <= QUICK_RECONNECTS {
                link.set(None).await;
                opened = Instant::now();
                let connect = json!({"event_type": "interaction.connect", "id": id});
                dial.open(&link, &connect, &mut pending).await.ok()
            } else {
                None
            };
            match again {
                Some((new, _)) => source = new,
                None => {
                    out.push(Event::Error(format!("Gemini Live WebSocket {why}")));
                    out.push(Event::Closed);
                }
            }
        }
        for event in out.drain(..) {
            let end = event == Event::Closed;
            if tx.send(event).await.is_err() || end {
                return;
            }
        }
    }
}

impl Backend for Duplex {
    fn name(&self) -> &str {
        &self.name
    }
    fn max_fps(&self) -> f64 {
        1.0
    }
    fn full_duplex(&self) -> bool {
        !self.text_turns()
    }

    fn connect<'a>(&'a self, system: &'a str, tools: &'a [Tool]) -> BoxFuture<'a, Result<Events, String>> {
        Box::pin(async move {
            let dial = Dial {
                url: self.url.clone(),
                key: self.key.clone(),
                net: self.net.clone(),
            };
            let mut early = Vec::new();
            let (source, id) = dial.open(&self.link, &self.create(system, tools), &mut early).await?;
            let (tx, rx) = mpsc::channel(64);
            self.tasks.spawn(read(dial, self.link.clone(), source, id, early, tx));
            let (link, last) = (self.link.clone(), self.last_audio.clone());
            self.tasks.spawn(async move {
                let silence = vec![0u8; (IN_RATE as usize / 10) * 2];
                loop {
                    tokio::time::sleep(KEEPALIVE).await;
                    if link.is_closed() {
                        return;
                    }
                    if last.get().is_none_or(|t| t.elapsed() >= KEEPALIVE) {
                        let _ = Duplex::append_audio(&link, &silence).await;
                    }
                }
            });
            Ok(rx)
        })
    }

    fn send_audio<'a>(&'a self, pcm: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if pcm.is_empty() {
                return Ok(());
            }
            self.last_audio.set(Some(Instant::now()));
            Duplex::append_audio(&self.link, &resample(pcm, RATE, IN_RATE)).await
        })
    }

    fn send_frame<'a>(&'a self, frame: &'a Frame, _note: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let small = screen::fit(frame, MAX_EDGE);
            let message = ws::wrap(
                r#"{"event_type":"input.video.append","mime_type":"image/jpeg","stream_id":"screen","data":""#,
                small.as_deref().unwrap_or(&frame.jpeg),
                r#""}"#,
            );
            self.link.send(message).await.map(|()| true)
        })
    }

    fn send_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            // A duplex model takes no text turns.
            if text.is_empty() || !self.text_turns() {
                return Ok(());
            }
            let input = json!({"event_type": "input", "content": [{"type": "text", "text": text}]});
            self.link.send(input.to_string()).await
        })
    }

    fn send_tool_result<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        result: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        let mut event = json!({"event_type": "function_result", "call_id": id, "name": name, "result": result});
        if result["ok"] == false {
            event["is_error"] = true.into();
        }
        Box::pin(async move { self.link.send(event.to_string()).await })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            self.tasks.stop();
            self.link
                .close(Some(r#"{"event_type":"interaction.complete"}"#.into()))
                .await;
        })
    }
}
