//! Scripted sessions over in-memory channels with the fake model: the
//! security cases of `tests/test_server.py`. Nothing touches the network
//! beyond loopback, the screen or input.
//!
//! `FREEFALL_RECORD=FILE` appends every brain event to FILE (one JSON per
//! line), for `tests/validate_events.py`.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use freefall_client_core::owner::{self, Role};
use freefall_server::{Config, Hub, Message, Refused, serve_listener};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, LocalSet};

fn config(script: Option<&str>) -> Config {
    static N: AtomicUsize = AtomicUsize::new(0);
    let mut providers = freefall_providers::Config::default();
    providers.provider = "fake:scripted".into();
    providers.decider = "fake".into();
    if let Some(script) = script {
        let path = std::env::temp_dir().join(format!(
            "freefall-server-{}-{}.txt",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, script).expect("write the script");
        providers.env = BTreeMap::from([("FREEFALL_FAKE_SCRIPT_FILE".into(), path.display().to_string())]);
    }
    let mut cfg = Config::new(providers);
    cfg.data_dir = None;
    cfg.drive_allowed = true;
    cfg
}

fn jpeg(shade: u8) -> Arc<[u8]> {
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 90)
        .encode(&vec![shade; 320 * 200 * 3], 320, 200, jpeg_encoder::ColorType::Rgb)
        .expect("encode");
    out.into()
}

struct Client {
    tx: Option<mpsc::Sender<Message>>,
    rx: mpsc::UnboundedReceiver<Message>,
    session: JoinHandle<Result<(), Refused>>,
    seq: u32,
}

impl Client {
    fn connect(hub: &std::rc::Rc<Hub>) -> Client {
        let (tx, in_rx) = mpsc::channel(16);
        let (out_tx, rx) = mpsc::unbounded_channel();
        let hub = hub.clone();
        Client {
            tx: Some(tx),
            rx,
            session: tokio::task::spawn_local(async move { hub.session(in_rx, out_tx).await }),
            seq: 0,
        }
    }

    /// A session in `mode` that has sent one frame.
    async fn start(cfg: Config, mode: &str, extra: Value) -> Client {
        let mut c = Client::connect(&Hub::new(cfg, None));
        let mut data = json!({
            "modes": ["dry-run", "background", "drive", "guide"], "mode": mode,
            "displays": [{"id": 1, "width_pt": 320.0, "height_pt": 200.0, "scale": 1.0, "origin": [0.0, 0.0]}],
            "drive_consent": true, "platform": "macos",
        });
        for (k, v) in extra.as_object().expect("an object") {
            data[k] = v.clone();
        }
        c.send("session.create", data).await;
        c.until("session.created").await;
        c.until("computer.label.updated").await;
        c.frame(255).await;
        c
    }

    async fn send(&mut self, kind: &str, data: Value) {
        let text = json!({"type": kind, "data": data}).to_string();
        self.raw(Message::Text(text)).await;
    }

    async fn raw(&mut self, message: Message) {
        self.tx
            .as_ref()
            .expect("open")
            .send(message)
            .await
            .expect("the session");
    }

    async fn frame(&mut self, shade: u8) {
        self.seq += 1;
        self.raw(Message::media(1, f64::from(self.seq), self.seq, jpeg(shade)))
            .await;
    }

    async fn say(&mut self, text: &str) {
        self.send("input.text.append", json!({"text": text})).await;
    }

    async fn next(&mut self) -> Value {
        let event = self.receive().await;
        if std::env::var_os("FREEFALL_TRACE").is_some() {
            eprintln!("{} {}", event["type"], event["data"]);
        }
        event
    }

    async fn receive(&mut self) -> Value {
        let message = tokio::time::timeout(Duration::from_secs(90), self.rx.recv())
            .await
            .expect("an event in time")
            .expect("the session is open");
        let Message::Text(text) = message else {
            panic!("binary from the brain");
        };
        if let Ok(path) = std::env::var("FREEFALL_RECORD") {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .expect("the record");
            // One write: tests run side by side.
            file.write_all(format!("{text}\n").as_bytes()).expect("record");
        }
        serde_json::from_str(&text).expect("JSON")
    }

    /// Every event up to and including the first one `done` accepts.
    async fn collect(&mut self, done: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut seen = vec![];
        loop {
            let event = self.next().await;
            let last = done(&event);
            seen.push(event);
            if last {
                return seen;
            }
        }
    }

    async fn until(&mut self, kind: &str) -> Value {
        self.collect(|e| e["type"] == kind).await.pop().expect("one")["data"].take()
    }

    async fn listening(&mut self) -> Vec<Value> {
        self.collect(|e| e["type"] == "computer.label.updated" && e["data"]["label"] == "Listening")
            .await
    }

    async fn ack(&mut self, commands: &Value) {
        let results = json!([{"cmd_id": commands["cmds"][0]["cmd_id"], "ok": true, "at": 1.0}]);
        self.send("computer.command.results", json!({"results": results})).await;
    }

    /// Acknowledge every command until the session is back to Listening.
    async fn run_to_end(&mut self) -> Vec<Value> {
        let mut seen = vec![];
        loop {
            let event = self.next().await;
            let done = event["type"] == "computer.label.updated" && event["data"]["label"] == "Listening";
            if event["type"] == "computer.commands" {
                self.ack(&event["data"]).await;
                self.frame(200 - (self.seq % 100) as u8).await;
            }
            seen.push(event);
            if done {
                return seen;
            }
        }
    }

    /// Disconnect; the session must end at once, with nothing left to say.
    async fn close(mut self) -> Vec<Value> {
        self.tx = None;
        let end = tokio::time::timeout(Duration::from_secs(5), &mut self.session).await;
        end.expect("the session ends").expect("no panic").expect("not refused");
        let mut rest = vec![];
        while let Ok(Message::Text(text)) = self.rx.try_recv() {
            rest.push(serde_json::from_str(&text).expect("JSON"));
        }
        assert!(self.rx.recv().await.is_none(), "something still holds the sender");
        rest
    }
}

fn lines(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter(|e| e["type"] == "computer.commands")
        .map(|e| e["data"]["cmds"][0]["line"].as_str().expect("a line").to_string())
        .collect()
}

fn errors(events: &[Value]) -> Vec<(String, String)> {
    events
        .iter()
        .filter(|e| e["type"] == "error")
        .map(|e| {
            let text = |k: &str| e["data"][k].as_str().unwrap_or("").to_string();
            (text("code"), text("message"))
        })
        .collect()
}

async fn local(test: impl Future<Output = ()>) {
    LocalSet::new().run_until(test).await;
}

#[tokio::test]
async fn a_scripted_task_runs_in_dry_run_in_order() {
    local(async {
        let script = "say \"hi\"\nclick 10 10\ninspect 0 0 50 50\ncopy 0 0 40 30\nnote \"n\"\ndone \"ok\"\n";
        let mut c = Client::start(config(Some(script)), "dry-run", json!({"capabilities": ["draw"]})).await;
        c.say("open the thing and look").await;
        let events = c.run_to_end().await;
        let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().expect("type")).collect();
        let at = |k: &str| {
            kinds
                .iter()
                .position(|x| *x == k)
                .unwrap_or_else(|| panic!("no {k} in {kinds:?}"))
        };
        assert!(at("task.updated") < at("computer.safety.started"));
        assert!(at("computer.safety.started") < at("computer.safety.finished"));
        assert!(at("computer.safety.finished") < at("computer.commands"));
        assert!(lines(&events).contains(&"click 10 10".to_string()), "{events:#?}");
        assert!(
            events
                .iter()
                .all(|e| e["type"] != "computer.commands" || e["data"]["cmds"][0]["mode"] == "dry-run")
        );
        let copy = events
            .iter()
            .find(|e| e["data"]["cmds"][0]["line"] == "copy 0 0 40 30")
            .expect("copy");
        assert_eq!(copy["data"]["cmds"][0]["image"]["width"], 40);
        assert!(at("say") > 0 && at("clock.report") > 0 && at("ink.draw") > 0);
        let task = events.iter().rev().find(|e| e["type"] == "task.updated").expect("task");
        assert_eq!(task["data"]["origin"], "user");
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn guide_never_acts() {
    local(async {
        let script = "click 10 10\ntype \"x\"\nsay \"press save\"\ndone \"told\"\n";
        let mut c = Client::start(config(Some(script)), "guide", json!({})).await;
        c.say("how do I save").await;
        let events = c.run_to_end().await;
        assert!(
            lines(&events)
                .iter()
                .all(|l| !l.starts_with("click") && !l.starts_with("type")),
            "{events:#?}"
        );
        c.say("click").await;
        let events = c
            .collect(|e| e["type"] == "task.updated" && e["data"]["state"] == "stopped")
            .await;
        assert!(lines(&events).is_empty());
        assert_eq!(errors(&events)[0].0, "instant");
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn a_scripted_model_stays_in_dry_run() {
    local(async {
        let mut c = Client::start(config(None), "drive", json!({})).await;
        c.say("do something for me").await;
        let error = c.until("error").await;
        assert_eq!(error["code"], "dry_run_only");
        assert!(c.close().await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_missing_key_is_named() {
    local(async {
        let mut cfg = config(None);
        cfg.providers.provider = "openai:gpt-6.1-terra".into();
        let mut c = Client::start(cfg, "dry-run", json!({})).await;
        c.say("write a letter").await;
        let error = c.until("error").await;
        assert_eq!(error["code"], "missing_key");
        assert_eq!(
            error["message"],
            "No key for OpenAI. Add it in Settings > Models, or export OPENAI_API_KEY=<your key>."
        );
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn only_the_owner_gets_a_session() {
    local(async {
        let token = "t".repeat(64);
        let hub = Hub::new(config(None), Some(token.clone()));
        let nonce = "n".repeat(64);
        let create = |proof: Option<String>| {
            let mut data = json!({"modes": ["dry-run"], "mode": "dry-run"});
            if let Some(proof) = proof {
                data["owner_nonce"] = nonce.clone().into();
                data["owner_proof"] = proof.into();
            }
            data
        };
        let good = owner::proof(&token, Role::App, &nonce);
        for bad in [
            None,
            Some("0".repeat(64)),
            Some(owner::proof(&token, Role::Brain, &nonce)),
        ] {
            let mut c = Client::connect(&hub);
            c.send("session.create", create(bad)).await;
            let refused = c.session.await.expect("no panic");
            assert_eq!(refused, Err(Refused("this brain serves only the app that started it")));
        }
        let mut c = Client::connect(&hub);
        c.send("session.create", create(Some(good.clone()))).await;
        let created = c.until("session.created").await;
        assert_eq!(created["owner_proof"], owner::proof(&token, Role::Brain, &nonce));
        // A nonce is good once.
        let mut again = Client::connect(&hub);
        again.send("session.create", create(Some(good))).await;
        assert!(again.session.await.expect("no panic").is_err());
        c.close().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn session_create_must_come_first_and_in_time() {
    local(async {
        let hub = Hub::new(config(None), None);
        let silent = Client::connect(&hub);
        assert!(silent.session.await.expect("no panic").is_err());
        for (kind, data) in [
            ("input.text.append", json!({"text": "hi"})),
            ("session.create", json!({"modes": [], "mode": "drive"})),
            ("session.create", json!({"modes": ["drive"], "mode": "drive"})),
            (
                "session.create",
                json!({"modes": [], "mode": "dry-run", "displays": [{"id": -1}]}),
            ),
        ] {
            let mut c = Client::connect(&hub);
            c.send(kind, data).await;
            assert!(c.session.await.expect("no panic").is_err(), "{kind}");
        }
    })
    .await;
}

#[tokio::test]
async fn a_target_that_changed_is_stale() {
    local(async {
        let mut cfg = config(Some("click 10 10\ndone \"ok\"\n"));
        cfg.providers.env.insert("FREEFALL_FAKE_TTFT_MS".into(), "1800".into());
        cfg.max_turns = 1;
        let mut c = Client::start(cfg, "dry-run", json!({})).await;
        c.say("click the white thing").await;
        c.until("computer.label.updated").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        c.frame(0).await;
        tokio::time::sleep(Duration::from_millis(1800)).await;
        c.frame(10).await;
        let events = c.listening().await;
        assert!(lines(&events).is_empty(), "{events:#?}");
        assert!(events.iter().any(|e| e["data"]["withdrawn"] == true));
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn held_frames_are_never_acted_on() {
    local(async {
        let mut c = Client::start(config(None), "dry-run", json!({})).await;
        let state = |held: Option<&str>| {
            let mut s = json!({"held": [], "pointer": {"x": 1.0, "y": 1.0}});
            if let Some(why) = held {
                s["frames_held"] = why.into();
            }
            s
        };
        c.send("client.state", state(Some("password field"))).await;
        c.say("scroll down").await;
        let quiet = tokio::time::timeout(Duration::from_millis(300), c.until("computer.commands")).await;
        assert!(quiet.is_err(), "acted on a held frame");
        c.send("client.state", state(None)).await;
        c.frame(100).await;
        let events = c.run_to_end().await;
        assert_eq!(lines(&events), ["scroll 160 100 0 360"]);
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn a_confirm_with_no_answer_is_a_no() {
    local(async {
        let mut c = Client::start(config(None), "background", json!({})).await;
        c.say("press cmd+q").await;
        let ask = c.until("confirm.request").await;
        assert_eq!(ask["countdown_s"], 60);
        tokio::time::pause();
        let events = c.listening().await;
        assert!(lines(&events).is_empty(), "{events:#?}");
        assert_eq!(errors(&events)[0].0, "instant");
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn a_yes_sends_the_line_confirmed() {
    local(async {
        let mut c = Client::start(config(None), "background", json!({})).await;
        c.say("press cmd+q").await;
        let ask = c.until("confirm.request").await;
        c.send(
            "confirm.reply",
            json!({"confirm_id": ask["confirm_id"], "approved": true}),
        )
        .await;
        let commands = c.until("computer.commands").await;
        assert_eq!(commands["cmds"][0]["confirmed"], true);
        assert_eq!(commands["cmds"][0]["cmd_id"], ask["cmd_id"]);
        c.ack(&commands).await;
        c.listening().await;
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn esc_twice_stops_everything() {
    local(async {
        // While the user is asked, and while the client runs a command.
        for text in ["press cmd+q", "scroll down"] {
            let mut c = Client::start(config(None), "background", json!({})).await;
            c.say(text).await;
            c.collect(|e| e["type"] == "confirm.request" || e["type"] == "computer.commands")
                .await;
            c.send(
                "computer.input.nack",
                json!({"scope": "escape", "cmd_ids": [], "released": []}),
            )
            .await;
            let events = c
                .collect(|e| e["type"] == "task.updated" && e["data"]["state"] == "stopped")
                .await;
            assert!(lines(&events).is_empty());
            assert!(events.iter().any(|e| e["data"]["label"] == "Paused"));
            // Nothing runs on the old frame; a new one is needed.
            c.say("scroll down").await;
            let quiet = tokio::time::timeout(Duration::from_millis(300), c.until("computer.commands")).await;
            assert!(quiet.is_err(), "acted on a frame from before the stop");
            c.frame(90).await;
            assert_eq!(lines(&c.run_to_end().await), ["scroll 160 100 0 360"]);
            c.close().await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_disconnect_cancels_the_model_and_the_pending_command() {
    local(async {
        // A reply that is still streaming.
        let mut cfg = config(Some("click 10 10\ndone \"ok\"\n"));
        cfg.providers.env.insert("FREEFALL_FAKE_TTFT_MS".into(), "60000".into());
        let mut c = Client::start(cfg, "dry-run", json!({})).await;
        c.say("click it for me please now").await;
        c.collect(|e| e["data"]["label"] == "Thinking").await;
        assert!(lines(&c.close().await).is_empty());
        // A command the client never answers.
        let mut c = Client::start(config(None), "background", json!({})).await;
        c.say("scroll down").await;
        c.until("computer.commands").await;
        c.close().await;
        // A question it never answers.
        let mut c = Client::start(config(None), "background", json!({})).await;
        c.say("press cmd+q").await;
        c.until("confirm.request").await;
        assert!(lines(&c.close().await).is_empty());
    })
    .await;
}

#[tokio::test]
async fn invalid_events_leave_the_session_open() {
    local(async {
        let mut c = Client::start(config(None), "dry-run", json!({})).await;
        for message in [
            Message::Text("nonsense".into()),
            Message::media(1, 1.0, 1, jpeg(3)),
            Message::media(1, f64::NAN, 9, jpeg(3)),
            Message::media(1, 2.0, 9, Arc::from(&b"not a jpeg"[..])),
            Message::media(7, 2.0, 9, jpeg(3)),
            Message::Text(json!({"type": "routines.set", "data": {}}).to_string()),
            Message::Text(json!({"type": "ax.elements", "data": {}}).to_string()),
        ] {
            c.raw(message).await;
            assert_eq!(c.until("error").await["code"], "bad_event");
        }
        // Loud enough to be speech: the test config has no speech key.
        c.raw(Message::media(2, 1.0, 1, [0, 64].repeat(2400).into())).await;
        c.send("input.audio.end", json!({})).await;
        let error = c.until("error").await;
        assert_eq!(
            (&error["code"], &error["speech_fallback"]),
            (&json!("audio"), &json!(true))
        );
        c.send("input.audio.end", json!({})).await;
        assert_eq!(c.until("error").await["code"], "audio_empty");
        c.send("live.start", json!({})).await;
        assert_eq!(c.until("live.state").await["on"], false);
        c.send("input.text.append", json!({"text": "(music)", "spoken": true}))
            .await;
        assert_eq!(c.until("error").await["message"], "No speech heard");
        c.send("input.text.append", json!({"text": "Please stop.", "spoken": true}))
            .await;
        c.collect(|e| e["data"]["label"] == "Paused").await;
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn a_list_runs_in_order_and_later_requests_queue() {
    local(async {
        let mut c = Client::start(config(None), "dry-run", json!({})).await;
        c.say("1. scroll down\n2. scroll up").await;
        let first = c.until("computer.commands").await;
        // Instant commands are refused while a list runs; a task queues.
        c.say("scroll down").await;
        assert_eq!(c.until("error").await["code"], "bad_event");
        c.say("write a poem about the sea").await;
        c.ack(&first).await;
        c.frame(90).await;
        let mut ran = vec![first["cmds"][0]["line"].clone()];
        loop {
            let event = c.next().await;
            if event["type"] == "computer.commands" {
                ran.push(event["data"]["cmds"][0]["line"].clone());
                c.ack(&event["data"]).await;
                c.frame(100 + c.seq as u8).await;
            }
            // The last task is the model's (the default script).
            if event["type"] == "task.updated"
                && event["data"]["title"] == "write a poem about the sea"
                && event["data"]["state"] != "active"
                && event["data"]["state"] != "queued"
            {
                break;
            }
        }
        // Listed tasks are planned by the model, never instant.
        assert!(
            ran.len() >= 2 && ran.iter().all(|l| !l.as_str().unwrap_or("").starts_with("scroll ")),
            "{ran:?}"
        );
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn the_websocket_refuses_browsers_other_paths_and_other_hosts() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message as Ws;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    local(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::task::spawn_local(serve_listener(listener, Hub::new(config(None), None)));
        let connect = async |path: &str, origin: bool| {
            let mut request = format!("ws://127.0.0.1:{port}{path}")
                .into_client_request()
                .expect("request");
            if origin {
                request
                    .headers_mut()
                    .insert("origin", "http://127.0.0.1".parse().expect("header"));
            }
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.expect("tcp");
            tokio_tungstenite::client_async(request, stream).await.map(|c| c.0)
        };
        assert!(connect("/v1/session", true).await.is_err(), "a browser got in");
        let mut wrong = connect("/other", false).await.expect("handshake");
        let Some(Ok(Ws::Close(Some(close)))) = wrong.next().await else {
            panic!("expected a close");
        };
        assert_eq!(
            (u16::from(close.code), close.reason.as_str()),
            (1008, "expected /v1/session")
        );
        let mut ws = connect("/v1/session", false).await.expect("handshake");
        futures_util::SinkExt::send(&mut ws, Ws::Text("{}".into()))
            .await
            .expect("send");
        let Some(Ok(Ws::Close(Some(close)))) = ws.next().await else {
            panic!("expected a close");
        };
        assert_eq!(close.reason.as_str(), "invalid session.create or missing consent");
        let anywhere = freefall_server::serve("0.0.0.0:0".parse().expect("addr"), Hub::new(config(None), None)).await;
        assert!(anywhere.is_err());
        server.abort();
    })
    .await;
}
