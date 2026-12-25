//! OpenAI Realtime: one WebSocket with server VAD (barge-in cancels the
//! reply), 24 kHz audio, screen frames as still `input_image` items (changed
//! regions when small, old ones deleted) and function calling.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use freefall_brain_api::{BoxFuture, Frame};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::ws::{self, Link, Net, Tasks, arguments, count, text};
use crate::{Backend, Event, Events, Tool, Usage};

const KEEP_IMAGES: usize = 2;

pub struct OpenAi {
    name: String,
    key: String,
    url: String,
    silence_ms: u32,
    net: Net,
    link: Rc<Link>,
    tasks: Tasks,
    images: RefCell<Vec<String>>,
    crops_since_full: Cell<usize>,
    crops_ok: Cell<bool>,
    seq: Cell<u64>,
}

impl OpenAi {
    pub(crate) fn new(model: &str, key: String, base: &str, silence_ms: u32, net: Net) -> OpenAi {
        let model = if model.is_empty() { "gpt-realtime-2.1" } else { model };
        let base = if base.is_empty() {
            "https://api.openai.com/v1"
        } else {
            base
        };
        // http -> ws, https -> wss. Cleartext passes the config's check only
        // for loopback.
        let url = format!("{}/realtime?model={}", base.replacen("http", "ws", 1), encode(model));
        OpenAi {
            name: format!("openai-realtime:{model}"),
            key,
            url,
            silence_ms,
            net,
            link: Rc::default(),
            tasks: Tasks::default(),
            images: RefCell::default(),
            crops_since_full: Cell::new(0),
            crops_ok: Cell::new(false),
            seq: Cell::new(0),
        }
    }

    fn session_update(&self, system: &str, tools: &[Tool]) -> Value {
        let tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters})
            })
            .collect();
        json!({"type": "session.update", "session": {
            "type": "realtime",
            "instructions": system,
            "output_modalities": ["text"],
            "audio": {"input": {
                "format": {"type": "audio/pcm", "rate": 24000},
                "turn_detection": {"type": "server_vad", "silence_duration_ms": self.silence_ms,
                                   "create_response": true, "interrupt_response": true},
                "transcription": {"model": "gpt-4o-mini-transcribe"},
            }},
            "tools": tools,
            "tool_choice": "auto",
        }})
    }

    async fn respond(&self, item: Value) -> Result<(), String> {
        let create = json!({"type": "conversation.item.create", "item": item});
        self.link.send(create.to_string()).await?;
        self.link.send(r#"{"type":"response.create"}"#.into()).await
    }

    async fn frame(&self, frame: &Frame, note: &str) -> Result<bool, String> {
        let crop = frame.meta.contains_key("crop");
        if crop && (self.images.borrow().is_empty() || !self.crops_ok.get()) {
            return Ok(false);
        }
        self.seq.set(self.seq.get() + 1);
        let id = format!("img_{:06}", self.seq.get());
        let note = if note.is_empty() {
            String::new()
        } else {
            format!(r#"{{"type":"input_text","text":{}}},"#, Value::from(note))
        };
        let before = format!(
            r#"{{"type":"conversation.item.create","item":{{"id":"{id}","type":"message","role":"user","content":[{note}{{"type":"input_image","image_url":"data:image/jpeg;base64,"#
        );
        self.link.send(ws::wrap(&before, &frame.jpeg, r#""}]}}"#)).await?;
        // Crops are relative to the previous update. Keep the whole chain from
        // its full screen, then replace it with a fresh full screen.
        let rebase = self.crops_since_full.get() > 0 && !crop;
        loop {
            let old = {
                let mut images = self.images.borrow_mut();
                if images.is_empty() || !(rebase || images.len() >= KEEP_IMAGES) {
                    break;
                }
                // Dependent crops go before their base.
                if rebase {
                    images.pop().expect("not empty")
                } else {
                    images.remove(0)
                }
            };
            let delete = json!({"type": "conversation.item.delete", "item_id": old});
            self.link.send(delete.to_string()).await?;
        }
        self.images.borrow_mut().push(id);
        let crops = if crop { self.crops_since_full.get() + 1 } else { 0 };
        self.crops_since_full.set(crops);
        self.crops_ok.set(crops + 1 < KEEP_IMAGES);
        Ok(true)
    }
}

/// Percent-encode a model name for the query.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || b"-._~".contains(&b) => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn usage(u: &Value) -> Usage {
    let null = Value::Null;
    let (i, o) = (
        u.get("input_token_details").unwrap_or(&null),
        u.get("output_token_details").unwrap_or(&null),
    );
    let mut out = Usage {
        in_text: count(i, "text_tokens"),
        in_audio: count(i, "audio_tokens"),
        in_image: count(i, "image_tokens"),
        out_text: count(o, "text_tokens"),
        out_audio: count(o, "audio_tokens"),
    };
    if i.is_null() {
        out.in_text = count(u, "input_tokens");
    }
    if o.is_null() {
        out.out_text = count(u, "output_tokens");
    }
    out
}

/// The events of one server message.
pub(crate) fn map(ev: &Value, out: &mut Vec<Event>) {
    let heard = |key, fin| Event::Heard {
        text: text(ev, key).into(),
        fin,
        last: String::new(),
    };
    match text(ev, "type") {
        "response.output_text.delta" | "response.output_audio_transcript.delta" => {
            out.push(Event::Said(text(ev, "delta").into()));
        }
        "response.output_audio.delta" => out.push(Event::Voice(ws::unbase64(text(ev, "delta")))),
        "conversation.item.input_audio_transcription.delta" => out.push(heard("delta", false)),
        "conversation.item.input_audio_transcription.completed" => out.push(heard("transcript", true)),
        "input_audio_buffer.speech_started" => out.push(Event::Activity(true)),
        "input_audio_buffer.speech_stopped" => out.push(Event::Activity(false)),
        // The argument stream can end even when the call is interrupted, so
        // only a completed item runs.
        "response.output_item.done" => {
            let item = &ev["item"];
            if text(item, "type") == "function_call" && text(item, "status") == "completed" {
                out.push(Event::ToolCall {
                    id: text(item, "call_id").into(),
                    name: text(item, "name").into(),
                    args: arguments(item.get("arguments")),
                });
            }
        }
        "response.done" => {
            let response = &ev["response"];
            if text(response, "status") == "cancelled" {
                out.push(Event::Interrupted);
            }
            if response["usage"].is_object() {
                out.push(Event::Usage(usage(&response["usage"])));
            }
            out.push(Event::TurnComplete);
        }
        "error" => {
            let error = &ev["error"];
            let why = [text(error, "code"), text(error, "message"), "error"];
            out.push(Event::Error(
                why.into_iter().find(|s| !s.is_empty()).unwrap_or("").into(),
            ));
        }
        _ => {}
    }
}

impl Backend for OpenAi {
    fn name(&self) -> &str {
        &self.name
    }
    // Every image is a separate item billed on each reply.
    fn max_fps(&self) -> f64 {
        0.5
    }
    fn burst_fps(&self) -> f64 {
        2.5
    }
    fn prefers_crops(&self) -> bool {
        self.crops_ok.get()
    }

    fn connect<'a>(&'a self, system: &'a str, tools: &'a [Tool]) -> BoxFuture<'a, Result<Events, String>> {
        Box::pin(async move {
            let auth = [("authorization", format!("Bearer {}", self.key))];
            let (sink, mut source) = self.net.open(&self.url, &auth).await?;
            self.link.set(Some(sink)).await;
            self.link.send(self.session_update(system, tools).to_string()).await?;
            self.images.borrow_mut().clear();
            self.crops_since_full.set(0);
            self.crops_ok.set(false); // no full screen in the new conversation yet
            let (tx, rx) = mpsc::channel(64);
            self.tasks.spawn(async move {
                let mut out = Vec::new();
                loop {
                    match ws::recv(&mut source).await {
                        Ok(message) => map(&message, &mut out),
                        Err(why) => {
                            out.push(Event::Error(why));
                            out.push(Event::Closed);
                        }
                    }
                    for event in out.drain(..) {
                        let end = event == Event::Closed;
                        if tx.send(event).await.is_err() || end {
                            return;
                        }
                    }
                }
            });
            Ok(rx)
        })
    }

    fn send_audio<'a>(&'a self, pcm: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        let message = ws::wrap(r#"{"type":"input_audio_buffer.append","audio":""#, pcm, r#""}"#);
        Box::pin(self.link.send(message))
    }

    fn send_frame<'a>(&'a self, frame: &'a Frame, note: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(self.frame(frame, note))
    }

    fn send_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(
            self.respond(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})),
        )
    }

    fn send_tool_result<'a>(
        &'a self,
        id: &'a str,
        _name: &'a str,
        result: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(self.respond(json!({"type": "function_call_output", "call_id": id, "output": result.to_string()})))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            self.tasks.stop();
            self.link.close(None).await;
        })
    }
}
