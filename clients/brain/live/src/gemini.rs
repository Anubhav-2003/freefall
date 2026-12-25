//! Gemini Live (BidiGenerateContent): audio and video in through
//! `realtimeInput`, calls back as `toolCall`, context compression past the
//! 2 minute cap and session resumption past the 10 minute socket cap.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use freefall_brain_api::{BoxFuture, Frame};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::audio::resample;
use crate::ws::{self, Link, Net, Source, Tasks, arguments, count, text};
use crate::{Backend, Event, Events, RATE, Tool, Usage};

const IN_RATE: u32 = 16_000;
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// A server that accepts and drops at once must not be redialled for ever.
const QUICK_RECONNECTS: u32 = 3;
const QUICK: Duration = Duration::from_secs(10);

/// What the reader needs to set the session up again.
struct Dial {
    url: String,
    key: String,
    setup: Value,
    net: Rc<Net>,
}

impl Dial {
    /// Open the socket, send `setup` and wait for `setupComplete`. Messages
    /// around it go to `early`.
    async fn open(&self, link: &Link, handle: Option<&str>, early: &mut Vec<Value>) -> Result<Source, String> {
        let (sink, mut source) = self
            .net
            .open(&self.url, &[("x-goog-api-key", self.key.clone())])
            .await?;
        link.set(Some(sink)).await;
        let mut setup = self.setup.clone();
        if let Some(handle) = handle {
            setup["setup"]["sessionResumption"]["handle"] = handle.into();
        }
        link.send(setup.to_string()).await?;
        tokio::time::timeout(SETUP_TIMEOUT, async {
            loop {
                let message = ws::recv(&mut source)
                    .await
                    .map_err(|e| format!("Gemini Live WebSocket {e}"))?;
                if let Some(error) = message.get("error") {
                    return Err(format!("Gemini Live setup error: {}", error_text(error)));
                }
                if message.get("setupComplete").is_some() {
                    return Ok(());
                }
                early.push(message);
            }
        })
        .await
        .map_err(|_| "Gemini Live setup timed out".to_string())??;
        Ok(source)
    }
}

fn error_text(error: &Value) -> String {
    let code = error.get("code").and_then(Value::as_i64).map(|c| c.to_string());
    [
        text(error, "status"),
        code.as_deref().unwrap_or(""),
        text(error, "message"),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(": ")
    .chars()
    .take(300)
    .collect()
}

/// What the server's messages add up to between two of them.
#[derive(Default)]
pub(crate) struct Heard {
    words: String,
    last: String,
}

/// `usageMetadata`: each turn bills the whole context window.
fn usage(meta: &Value) -> Usage {
    let mut u = Usage::default();
    let details = |key| meta.get(key).and_then(Value::as_array).filter(|a| !a.is_empty());
    match details("promptTokensDetails") {
        Some(list) => {
            for d in list {
                let n = count(d, "tokenCount");
                match text(d, "modality") {
                    "AUDIO" => u.in_audio += n,
                    "IMAGE" | "VIDEO" => u.in_image += n,
                    _ => u.in_text += n,
                }
            }
        }
        None => u.in_text += count(meta, "promptTokenCount"),
    }
    match details("responseTokensDetails") {
        Some(list) => {
            for d in list {
                let n = count(d, "tokenCount");
                match text(d, "modality") {
                    "AUDIO" => u.out_audio += n,
                    _ => u.out_text += n,
                }
            }
        }
        None => u.out_text += count(meta, "responseTokenCount"),
    }
    u.out_text += count(meta, "thoughtsTokenCount");
    u
}

/// The events of one server message.
pub(crate) fn map(msg: &Value, heard: &mut Heard, out: &mut Vec<Event>) {
    if let Some(error) = msg.get("error") {
        out.push(Event::Error(error_text(error)));
        return;
    }
    for call in msg["toolCall"]["functionCalls"].as_array().into_iter().flatten() {
        out.push(Event::ToolCall {
            id: text(call, "id").into(),
            name: text(call, "name").into(),
            args: arguments(call.get("args")),
        });
    }
    let ids: Vec<String> = msg["toolCallCancellation"]["ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();
    if !ids.is_empty() {
        out.push(Event::ToolCancel(ids));
    }
    if msg["voiceActivity"].is_object() {
        let start = text(&msg["voiceActivity"], "type") == "ACTIVITY_START";
        if start {
            *heard = Heard::default();
        }
        out.push(Event::Activity(start));
    }
    let content = &msg["serverContent"];
    if content.is_object() {
        // The user's words come in pieces and `finished` marks the last one,
        // so they are kept until then: a final transcript is the utterance.
        let tx = &content["inputTranscription"];
        if tx.is_object() {
            let piece = text(tx, "text");
            heard.words.push_str(piece);
            if !piece.trim().is_empty() {
                heard.last = piece.into();
            }
            if tx["finished"] == true {
                let done = std::mem::take(heard);
                if !done.words.is_empty() {
                    out.push(Event::Heard {
                        text: done.words,
                        fin: true,
                        last: done.last,
                    });
                }
            } else if !piece.is_empty() {
                out.push(Event::Heard {
                    text: piece.into(),
                    fin: false,
                    last: String::new(),
                });
            }
        }
        // Text on an interrupted message is the tail of the cut off reply.
        let interrupted = content["interrupted"] == true;
        if interrupted {
            out.push(Event::Interrupted);
        }
        for part in content["modelTurn"]["parts"].as_array().into_iter().flatten() {
            if part["thought"] == true {
                continue;
            }
            let data = text(&part["inlineData"], "data");
            if !data.is_empty() {
                out.push(Event::Voice(ws::unbase64(data)));
            }
            if !text(part, "text").is_empty() && !interrupted {
                out.push(Event::Said(text(part, "text").into()));
            }
        }
        let said = text(&content["outputTranscription"], "text");
        if !said.is_empty() && !interrupted {
            out.push(Event::Said(said.into()));
        }
        if content["turnComplete"] == true && content["interactionStatus"] != "IN_PROGRESS" {
            out.push(Event::TurnComplete);
        }
    }
    if msg["usageMetadata"].is_object() {
        out.push(Event::Usage(usage(&msg["usageMetadata"])));
    }
}

pub struct Gemini {
    name: String,
    model: String,
    key: String,
    url: String,
    silence_ms: u32,
    net: Rc<Net>,
    link: Rc<Link>,
    tasks: Tasks,
    last_frame: Cell<Option<Instant>>,
    last_send: Cell<Option<Instant>>,
}

fn url(base: &str) -> String {
    let base = if base.is_empty() {
        "https://generativelanguage.googleapis.com/v1beta"
    } else {
        base
    };
    if base.starts_with("ws") && base.contains("BidiGenerateContent") {
        return base.into();
    }
    let (scheme, rest) = base.split_once("://").unwrap_or(("https", base));
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let version = path
        .split('/')
        .next()
        .filter(|v| v.starts_with('v'))
        .unwrap_or("v1beta");
    let scheme = if matches!(scheme, "http" | "ws") { "ws" } else { "wss" };
    format!("{scheme}://{host}/ws/google.ai.generativelanguage.{version}.GenerativeService.BidiGenerateContent")
}

impl Gemini {
    pub(crate) fn new(model: &str, key: String, base: &str, silence_ms: u32, net: Net) -> Gemini {
        let model = model.strip_prefix("models/").unwrap_or(model);
        let model = if model.is_empty() { "gemini-live-1" } else { model };
        Gemini {
            name: format!("gemini-live:{model}"),
            model: model.into(),
            key,
            url: url(base),
            silence_ms,
            net: Rc::new(net),
            link: Rc::default(),
            tasks: Tasks::default(),
            last_frame: Cell::new(None),
            last_send: Cell::new(None),
        }
    }

    fn setup(&self, system: &str, tools: &[Tool]) -> Value {
        let functions: Vec<Value> = tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "parameters": t.parameters}))
            .collect();
        json!({"setup": {
            "model": format!("models/{}", self.model),
            "generationConfig": {"responseModalities": ["AUDIO"], "mediaResolution": "MEDIA_RESOLUTION_LOW"},
            "systemInstruction": {"parts": [{"text": system}]},
            "tools": [{"functionDeclarations": functions}],
            "outputAudioTranscription": {},
            "inputAudioTranscription": {},
            "realtimeInputConfig": {
                "activityHandling": "START_OF_ACTIVITY_INTERRUPTS",
                "automaticActivityDetection": {"silenceDurationMs": self.silence_ms},
            },
            "contextWindowCompression": {"slidingWindow": {}},
            "sessionResumption": {},
        }})
    }

    async fn send(&self, message: String) -> Result<(), String> {
        self.link.send(message).await?;
        self.last_send.set(Some(Instant::now()));
        Ok(())
    }
}

/// Read until the socket closes for good, rotating on `goAway` or a drop with
/// the resumption handle.
async fn read(dial: Dial, link: Rc<Link>, mut source: Source, early: Vec<Value>, tx: mpsc::Sender<Event>) {
    let (mut heard, mut out) = (Heard::default(), Vec::new());
    let mut handle: Option<String> = None;
    let mut pending = early;
    let (mut quick, mut opened) = (0, Instant::now());
    loop {
        let mut go_away = false;
        let mut closed = None;
        if pending.is_empty() {
            match ws::recv(&mut source).await {
                Ok(message) => pending.push(message),
                Err(why) => closed = Some(why),
            }
        }
        for message in pending.drain(..) {
            let update = text(&message["sessionResumptionUpdate"], "newHandle");
            if !update.is_empty() {
                handle = Some(update.into());
            }
            go_away |= message.get("goAway").is_some();
            map(&message, &mut heard, &mut out);
        }
        if closed.is_some() || (go_away && handle.is_some()) {
            quick = if opened.elapsed() < QUICK { quick + 1 } else { 0 };
            let resumed = match &handle {
                Some(h) if !link.is_closed() && quick <= QUICK_RECONNECTS => {
                    link.set(None).await;
                    opened = Instant::now();
                    dial.open(&link, Some(h), &mut pending).await.ok()
                }
                _ => None,
            };
            match resumed {
                Some(new) => source = new,
                None => {
                    let why = closed.unwrap_or_else(|| "rotation failed".into());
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

impl Backend for Gemini {
    fn name(&self) -> &str {
        &self.name
    }
    // Gemini Live accepts at most one frame per second.
    fn max_fps(&self) -> f64 {
        1.0
    }
    fn idle_s(&self) -> f64 {
        self.last_send.get().map_or(0.0, |t| t.elapsed().as_secs_f64())
    }

    fn connect<'a>(&'a self, system: &'a str, tools: &'a [Tool]) -> BoxFuture<'a, Result<Events, String>> {
        Box::pin(async move {
            let dial = Dial {
                url: self.url.clone(),
                key: self.key.clone(),
                setup: self.setup(system, tools),
                net: self.net.clone(),
            };
            let mut early = Vec::new();
            let source = dial.open(&self.link, None, &mut early).await?;
            let (tx, rx) = mpsc::channel(64);
            self.tasks.spawn(read(dial, self.link.clone(), source, early, tx));
            Ok(rx)
        })
    }

    fn send_audio<'a>(&'a self, pcm: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        let message = ws::wrap(
            r#"{"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":""#,
            &resample(pcm, RATE, IN_RATE),
            r#""}}}"#,
        );
        Box::pin(self.send(message))
    }

    fn send_frame<'a>(&'a self, frame: &'a Frame, _note: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            if self
                .last_frame
                .get()
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
            {
                return Ok(false);
            }
            self.last_frame.set(Some(Instant::now()));
            let message = ws::wrap(
                r#"{"realtimeInput":{"video":{"mimeType":"image/jpeg","data":""#,
                &frame.jpeg,
                r#""}}}"#,
            );
            self.send(message).await.map(|()| true)
        })
    }

    fn send_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(self.send(json!({"realtimeInput": {"text": text}}).to_string()))
    }

    fn send_tool_result<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        result: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        let reply = json!({"toolResponse": {"functionResponses": [{"id": id, "name": name, "response": result}]}});
        Box::pin(self.send(reply.to_string()))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            self.tasks.stop();
            self.link.close(None).await;
        })
    }
}
