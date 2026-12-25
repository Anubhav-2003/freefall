//! Live mode against a scripted realtime server on 127.0.0.1: a spoken
//! request becomes gated commands, the confirmation asks, and barge-in or a
//! spoken stop ends it. Nothing touches a model service, the screen or input.

use std::sync::Arc;
use std::time::Duration;

use freefall_server::{Config, Hub, Message};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::LocalSet;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as Ws;

/// The model's side of the socket.
struct Model(WebSocketStream<TcpStream>);

impl Model {
    async fn accept(listener: &TcpListener) -> Model {
        let (stream, _) = listener.accept().await.expect("accept");
        Model(tokio_tungstenite::accept_async(stream).await.expect("upgrade"))
    }

    async fn say(&mut self, event: Value) {
        self.0.send(Ws::Text(event.to_string().into())).await.expect("send");
    }

    /// The next message `want` accepts.
    async fn until(&mut self, want: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(20), self.0.next())
                .await
                .expect("a message in time")
                .expect("open")
                .expect("a message");
            let Ws::Text(text) = message else { continue };
            let message: Value = serde_json::from_str(&text).expect("JSON");
            if want(&message) {
                return message;
            }
        }
    }
}

struct Client {
    tx: mpsc::Sender<Message>,
    rx: mpsc::UnboundedReceiver<Message>,
}

impl Client {
    async fn start(cfg: Config) -> Client {
        let (tx, in_rx) = mpsc::channel(16);
        let (out_tx, rx) = mpsc::unbounded_channel();
        let hub = Hub::new(cfg, None);
        tokio::task::spawn_local(async move { hub.session(in_rx, out_tx).await });
        let mut c = Client { tx, rx };
        let data = json!({
            "modes": ["dry-run", "background"], "mode": "background", "platform": "macos",
            "capabilities": ["ax.query"],
            "displays": [{"id": 1, "width_pt": 320.0, "height_pt": 200.0, "scale": 1.0, "origin": [0.0, 0.0]}],
        });
        c.send("session.create", data).await;
        c.until("session.created").await;
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 90)
            .encode(&[255; 320 * 200 * 3], 320, 200, jpeg_encoder::ColorType::Rgb)
            .expect("encode");
        c.raw(Message::media(1, 1.0, 1, jpeg.into())).await;
        c
    }

    async fn raw(&mut self, message: Message) {
        self.tx.send(message).await.expect("the session");
    }

    async fn send(&mut self, kind: &str, data: Value) {
        self.raw(Message::Text(json!({"type": kind, "data": data}).to_string()))
            .await;
    }

    /// Loud enough for any voice detector.
    async fn talk(&mut self) {
        let pcm: Arc<[u8]> = [0u8, 64].repeat(2400).into();
        self.raw(Message::media(2, 1.0, 1, pcm)).await;
    }

    /// Every event up to and including the first of `kind`.
    async fn collect(&mut self, kind: &str) -> Vec<Value> {
        let mut seen = vec![];
        loop {
            let message = tokio::time::timeout(Duration::from_secs(20), self.rx.recv())
                .await
                .unwrap_or_else(|_| panic!("no {kind} in {seen:#?}"))
                .expect("the session is open");
            let Message::Text(text) = message else { continue };
            let event: Value = serde_json::from_str(&text).expect("JSON");
            let done = event["type"] == kind;
            seen.push(event);
            if done {
                return seen;
            }
        }
    }

    async fn until(&mut self, kind: &str) -> Value {
        self.collect(kind).await.pop().expect("one")["data"].take()
    }
}

fn config(provider: &str, vendor: &str, key: &str, port: u16) -> Config {
    let mut providers = freefall_providers::Config::default();
    providers.provider = "fake:scripted".into();
    providers.decider = "fake".into();
    providers.live_provider = provider.into();
    providers.grounder = String::new();
    providers.set_env(key, "test-key");
    providers
        .base_urls
        .insert(vendor.into(), format!("http://127.0.0.1:{port}/v1beta"));
    let mut cfg = Config::new(providers);
    cfg.data_dir = None;
    cfg
}

fn call(id: &str, lines: &[&str]) -> Value {
    json!({"type": "response.output_item.done", "item": {
        "type": "function_call", "status": "completed", "call_id": id, "name": "act",
        "arguments": json!({"lines": lines}).to_string()}})
}

fn result_of(message: &Value) -> Value {
    serde_json::from_str(message["item"]["output"].as_str().expect("output")).expect("JSON")
}

#[tokio::test]
async fn a_spoken_request_runs_through_the_gate_and_asks_before_risk() {
    LocalSet::new()
        .run_until(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let cfg = config("openai-realtime:test", "openai", "OPENAI_API_KEY", port);
            let mut c = Client::start(cfg).await;
            let server = tokio::task::spawn_local(async move { Model::accept(&listener).await });
            c.send("live.start", json!({})).await;
            let on = c.until("live.state").await;
            assert_eq!(
                (on["on"].clone(), on["provider"].clone()),
                (json!(true), json!("openai-realtime:test"))
            );
            let mut model = server.await.expect("server");
            let setup = model.until(|m| m["type"] == "session.update").await;
            assert_eq!(setup["session"]["tools"][0]["name"], "act");
            // The screen and the voice reach the model.
            model.until(|m| m["item"]["content"][0]["type"] == "input_image").await;
            c.talk().await;
            model.until(|m| m["type"] == "input_audio_buffer.append").await;
            model.say(json!({"type": "input_audio_buffer.speech_started"})).await;
            model
                .say(json!({"type": "conversation.item.input_audio_transcription.completed",
                            "transcript": "search, then quit"}))
                .await;
            assert_eq!(c.until("live.transcript").await["text"], "search, then quit");
            model
                .say(call("c1", &[r#"click @"search field""#, "press cmd+q"]))
                .await;
            // The target is found in the client's tree, then the click is gated.
            let query = c.until("ax.query").await;
            let field = json!({"role": "AXTextField", "title": "Search", "x": 10, "y": 10, "w": 100, "h": 20});
            c.send("ax.result", json!({"query_id": query["query_id"], "elements": [field]}))
                .await;
            let click = c.until("computer.commands").await;
            assert_eq!(click["cmds"][0]["line"], "click 60 20");
            // A typed request cannot act in the middle of the batch.
            c.send("input.text.append", json!({"text": "scroll down"})).await;
            assert_eq!(c.until("error").await["code"], "bad_event");
            c.send(
                "computer.command.results",
                json!({"results": [{"cmd_id": click["cmds"][0]["cmd_id"], "ok": true}]}),
            )
            .await;
            let ask = c.until("confirm.request").await;
            c.send(
                "confirm.reply",
                json!({"confirm_id": ask["confirm_id"], "approved": true}),
            )
            .await;
            let quit = c.until("computer.commands").await;
            assert_eq!(quit["cmds"][0]["confirmed"], true);
            c.send(
                "computer.command.results",
                json!({"results": [{"cmd_id": quit["cmds"][0]["cmd_id"], "ok": true}]}),
            )
            .await;
            let reply = model.until(|m| m["item"]["type"] == "function_call_output").await;
            let result = result_of(&reply);
            assert_eq!(result["ok"], true, "{result}");
            assert_eq!(result["done"].as_array().map(Vec::len), Some(2));
            // Coordinates the model made up are refused.
            model.say(call("c2", &["click 300 190"])).await;
            let reply = model.until(|m| m["item"]["call_id"] == "c2").await;
            assert!(
                result_of(&reply)["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("not raw coordinates"))
            );
            c.send("live.stop", json!({})).await;
            assert_eq!(c.until("live.state").await["on"], false);
        })
        .await;
}

#[tokio::test]
async fn barge_in_and_a_spoken_stop_end_the_action() {
    LocalSet::new()
        .run_until(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let cfg = config("gemini-duplex:gemini-live-duplex-1", "gemini", "GEMINI_API_KEY", port);
            let mut c = Client::start(cfg).await;
            let server = tokio::task::spawn_local(async move {
                let mut model = Model::accept(&listener).await;
                model.until(|m| m["event_type"] == "interaction.create").await;
                model
                    .say(json!({"event_type": "interaction.created", "interaction_id": "i1"}))
                    .await;
                model
            });
            c.send("live.start", json!({})).await;
            assert_eq!(c.until("live.state").await["on"], true);
            let mut model = server.await.expect("server");
            let quit = |id: &str| {
                json!({"event_type": "function_call", "call_id": id, "name": "act",
                       "arguments": {"lines": ["press cmd+q"]}})
            };
            let user =
                |id: &str| json!({"event_type": "output.transcript.start", "transcript_id": id, "source": "user"});
            let answered = |id: &'static str| move |m: &Value| m["call_id"] == id;

            // The user talks over a pending confirmation: the call is over.
            model.say(quit("c1")).await;
            let ask = c.until("confirm.request").await;
            model.say(user("t1")).await;
            let reply = model.until(answered("c1")).await;
            assert_eq!(reply["result"]["error"], "stopped: the user started talking over you");
            // A late yes sends nothing.
            c.send(
                "confirm.reply",
                json!({"confirm_id": ask["confirm_id"], "approved": true}),
            )
            .await;

            model.say(quit("c2")).await;
            let seen = c.collect("confirm.request").await;
            assert!(seen.iter().all(|e| e["type"] != "computer.commands"), "{seen:#?}");
            for event in [
                json!({"event_type": "output.transcript.delta", "transcript_id": "t1", "text": "stop"}),
                json!({"event_type": "output.transcript.stop", "transcript_id": "t1"}),
            ] {
                model.say(event).await;
            }
            let reply = model.until(answered("c2")).await;
            assert_eq!(reply["result"]["error"], "stopped by the user");
            // Until the user speaks again every call is refused.
            model.say(quit("c3")).await;
            let reply = model.until(answered("c3")).await;
            assert!(
                reply["result"]["error"]
                    .as_str()
                    .is_some_and(|e| e.starts_with("refused"))
            );

            // Esc twice ends Live too.
            c.send(
                "computer.input.nack",
                json!({"scope": "escape", "cmd_ids": [], "released": []}),
            )
            .await;
            let seen = c.collect("live.state").await;
            assert!(seen.iter().all(|e| e["type"] != "computer.commands"), "{seen:#?}");
            assert_eq!(seen.last().expect("one")["data"]["on"], false);
        })
        .await;
}

/// The default provider: setup, a tool call and its answer, and the session
/// resumed on a new socket after `goAway`.
#[tokio::test]
async fn gemini_answers_calls_and_resumes_after_go_away() {
    LocalSet::new()
        .run_until(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let cfg = config("gemini-live:gemini-live-1", "gemini", "GEMINI_API_KEY", port);
            let mut c = Client::start(cfg).await;
            let server = tokio::task::spawn_local(async move {
                let mut model = Model::accept(&listener).await;
                let setup = model.until(|m| m["setup"].is_object()).await;
                model.say(json!({"setupComplete": {}})).await;
                (listener, model, setup)
            });
            c.send("live.start", json!({})).await;
            assert_eq!(c.until("live.state").await["provider"], "gemini-live:gemini-live-1");
            let (listener, mut model, setup) = server.await.expect("server");
            assert_eq!(setup["setup"]["model"], "models/gemini-live-1");
            model
                .say(json!({"toolCall": {"functionCalls": [{"id": "g1", "name": "say", "args": {"text": "hi"}}]}}))
                .await;
            assert_eq!(c.until("say").await["text"], "hi");
            let reply = model.until(|m| m["toolResponse"].is_object()).await;
            assert_eq!(reply["toolResponse"]["functionResponses"][0]["response"]["ok"], true);
            model
                .say(json!({"sessionResumptionUpdate": {"newHandle": "h1", "resumable": true}}))
                .await;
            model.say(json!({"goAway": {"timeLeft": "1s"}})).await;
            let mut again = Model::accept(&listener).await;
            let setup = again.until(|m| m["setup"].is_object()).await;
            assert_eq!(setup["setup"]["sessionResumption"]["handle"], "h1");
            again.say(json!({"setupComplete": {}})).await;
            c.talk().await;
            again.until(|m| m["realtimeInput"]["audio"].is_object()).await;
        })
        .await;
}
