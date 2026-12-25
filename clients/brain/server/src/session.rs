//! One app, one task store and at most one acting turn at a time: the state
//! of `server/session.py`, its events and what a client may send.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{Frame, Provider};
use freefall_engine::Imaging;
use freefall_engine::{ElementFeed, Engine, FrameRing, FrameSource, SessionClock, TaskGraph};
use freefall_gate::Platform;
use freefall_pycompat::text::{is_printable, strip};
use freefall_safety::{Gate, TypedLine};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::run::{Failure, List};
use crate::{HEADER, Message, imaging, utterance};

const MAX_TALK_S: usize = 120;
const MAX_MEMORY_CHARS: usize = 2000;
const MAX_TYPE_CHARS: usize = 2000;
const MODES: [&str; 4] = ["dry-run", "background", "drive", "guide"];

pub(crate) fn random_u64() -> u64 {
    // A system without randomness cannot serve safely.
    getrandom::u64().expect("the system random source")
}

fn random_hex() -> String {
    format!("{:016x}{:016x}", random_u64(), random_u64())
}

/// One line on stderr (brain.log). Typed values print as length and kind.
pub(crate) fn log(line: &str) {
    eprintln!("{}", freefall_engine::typed::scrub(line));
}

/// What changes while a session runs. Never borrowed across an await.
#[derive(Default)]
pub(crate) struct State {
    pub mode: String,
    pub modes: HashSet<String>,
    pub consent: bool,
    pub capabilities: HashSet<String>,
    pub target_app: Option<String>,
    /// Private mode: frames show only the target app.
    pub app_capture: bool,
    pub confirmations: bool,
    pub platform: Option<Platform>,
    pub app_notes: bool,
    pub displays: Map<String, Value>,
    pub display: u64,
    /// The last client.state, merged, and when it arrived (session clock).
    pub client: Map<String, Value>,
    pub client_t: f64,
    pub frames_held: Option<(String, f64)>,
    frame_hold: Option<(String, f64)>,
    frame_generation: u64,
    pub fresh_after: Option<f64>,
    /// Kind, size and dimensions of the last JPEG, for exact heartbeats.
    validated: Option<(Arc<[u8]>, u32, u32)>,
    audio: usize,
    audio_overflow: bool,
    pub label: String,
    pub memory: String,
    /// (time, mode, request, result, from_user)
    pub history: Vec<(f64, String, String, String, bool)>,
    pub guide_history: Vec<(String, String)>,
    pub draw_notes: Vec<String>,
    pub last_scroll: Option<(f64, i64, i64)>,
    pub request_pointer: Option<(f64, f64)>,

    pub current: Option<i64>,
    pub stopping: bool,
    pub closing: bool,
    pub stopped: HashSet<i64>,
    pub asked: HashSet<i64>,
    pub user_tasks: HashSet<i64>,
    pub published: HashMap<i64, Value>,
    pub job: Option<JoinHandle<()>>,
    pub list_job: Option<JoinHandle<()>>,
    pub list: Option<List>,
    pub list_typed: HashSet<i64>,
    pub ends: HashMap<i64, freefall_engine::Status>,
    /// (task id, its engine) of the last planner run: its sends count for the
    /// next list task.
    pub last_planned: Option<(i64, Rc<Engine>)>,
    /// The engine inside `run` or `run_lines` now.
    pub running: Option<Rc<Engine>>,
    /// The engine of the planned task, for draw events.
    pub planning: Option<Rc<Engine>>,
    /// The newest gate: it knows what is held.
    pub gate: Option<Rc<Gate>>,
    warming: Option<JoinHandle<()>>,
    pub live: crate::live::LiveState,
}

pub(crate) struct Session {
    pub cfg: Rc<Config>,
    pub id: String,
    pub clock: SessionClock,
    pub ring: Rc<FrameRing>,
    pub tasks: Rc<TaskGraph>,
    pub engine_session: Rc<freefall_engine::Session>,
    pub typed_line: Rc<RefCell<TypedLine>>,
    pub elements: ElementFeed,
    pub imaging: Rc<dyn Imaging>,
    pub st: RefCell<State>,
    pub owner: bool,
    owner_proof: Option<String>,
    pub pending: RefCell<HashMap<String, oneshot::Sender<Value>>>,
    out: RefCell<Option<UnboundedSender<Message>>>,
    events: Cell<u64>,
    media: Cell<u32>,
    event_prefix: u64,
    /// Changes when a task's job ends, however it ends.
    pub done: watch::Sender<()>,
}

/// Held by a task's job.
pub(crate) struct Ending(Rc<Session>);

impl Drop for Ending {
    fn drop(&mut self) {
        self.0.done.send_replace(());
    }
}

/// Aborts what a session still runs if its future is dropped.
pub(crate) struct Guard(Rc<Session>);

impl Drop for Guard {
    fn drop(&mut self) {
        let live = self.0.st.borrow_mut().live.agent.take();
        if let Some(agent) = live {
            agent.abort();
        }
        let jobs = {
            let mut st = self.0.st.borrow_mut();
            st.closing = true;
            st.running = None;
            st.planning = None;
            st.last_planned = None;
            st.list = None;
            [st.job.take(), st.list_job.take(), st.warming.take()]
        };
        for job in jobs.into_iter().flatten() {
            job.abort();
        }
        self.0.pending.borrow_mut().clear();
        self.0.out.borrow_mut().take();
    }
}

/// Removes a pending request however the wait ends.
struct Waiting<'a>(&'a Session, String);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.pending.borrow_mut().remove(&self.1);
    }
}

fn point(v: Option<&Value>) -> Option<(f64, f64)> {
    let v = v?.as_object()?;
    let (x, y) = (v.get("x")?.as_f64()?, v.get("y")?.as_f64()?);
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

fn strings(v: Option<&Value>) -> Option<Vec<&str>> {
    v?.as_array()?.iter().map(Value::as_str).collect()
}

/// A bool field that may be absent; anything else is a bad event.
fn flag(d: &Map<String, Value>, key: &str) -> Result<bool, Failure> {
    match d.get(key) {
        None => Ok(false),
        Some(v) => v.as_bool().ok_or(Failure::Bad),
    }
}

fn text_field<'a>(d: &'a Map<String, Value>, key: &str) -> Result<&'a str, Failure> {
    d.get(key).and_then(Value::as_str).ok_or(Failure::Bad)
}

/// What Insert types: one line without control or format characters.
fn insert_text(text: &str) -> String {
    let format = |c: char| {
        matches!(u32::from(c),
            0xAD | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x890..=0x891 | 0x8E2 | 0x180E
            | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
            | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
    };
    text.split_whitespace()
        .map(|w| w.chars().filter(|c| !c.is_control() && !format(*c)).collect::<String>())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

impl Session {
    pub fn new(
        cfg: Rc<Config>,
        out: UnboundedSender<Message>,
        task_ids: Rc<Cell<i64>>,
        imaging: Rc<dyn Imaging>,
        owner_proof: Option<String>,
    ) -> Rc<Session> {
        let st = State {
            mode: "dry-run".into(),
            confirmations: cfg.confirmations,
            app_notes: cfg.app_notes,
            label: "Listening".into(),
            ..State::default()
        };
        Rc::new(Session {
            id: format!("s_{}", random_hex()),
            clock: SessionClock::default(),
            ring: Rc::new(FrameRing::new(cfg.ring_size)),
            tasks: Rc::new(TaskGraph::with_ids(task_ids)),
            engine_session: Rc::default(),
            typed_line: Rc::default(),
            elements: ElementFeed::default(),
            imaging,
            st: RefCell::new(st),
            owner: owner_proof.is_some(),
            owner_proof,
            pending: RefCell::default(),
            out: RefCell::new(Some(out)),
            events: Cell::new(0),
            media: Cell::new(0),
            event_prefix: random_u64(),
            done: watch::Sender::new(()),
            cfg,
        })
    }

    pub fn ending(self: &Rc<Self>) -> Ending {
        Ending(self.clone())
    }

    pub fn guard(self: &Rc<Self>) -> Guard {
        Guard(self.clone())
    }

    pub fn emit(&self, kind: &str, data: Value) {
        let Some(out) = self.out.borrow().clone() else {
            return;
        };
        self.events.set(self.events.get() + 1);
        let envelope = json!({
            "type": kind,
            "id": format!("evt_{:016x}{:016x}", self.event_prefix, self.events.get()),
            "session": self.id,
            "ts": self.clock.now(),
            "data": data,
        });
        // A client that went away is noticed by the receiving side.
        let _ = out.send(Message::Text(envelope.to_string()));
    }

    /// A message as it is (the live agent's voice).
    pub fn send(&self, message: Message) {
        if let Some(out) = self.out.borrow().as_ref() {
            let _ = out.send(message);
        }
    }

    /// The sequence number of the next media frame to the client.
    pub fn next_media(&self) -> u32 {
        let n = self.media.get().wrapping_add(1);
        self.media.set(n);
        n
    }

    pub fn error(&self, code: &str, message: &str) {
        self.emit("error", json!({"code": code, "message": message}));
    }

    pub fn label(&self, value: &str) {
        {
            let mut st = self.st.borrow_mut();
            if matches!(value, "Paused" | "Listening") {
                if let Some(gate) = &st.gate {
                    gate.held.borrow_mut().clear();
                }
            }
            if st.label == value {
                return;
            }
            st.label = value.into();
        }
        self.emit("computer.label.updated", json!({"label": value}));
    }

    /// Emit a request and wait for the client's answer to `key`. None on a
    /// timeout, or when the session closes.
    pub async fn request(&self, key: &str, kind: &str, timeout: Duration, data: Value) -> Option<Value> {
        let (tx, rx) = oneshot::channel();
        self.pending.borrow_mut().insert(key.into(), tx);
        let _waiting = Waiting(self, key.into());
        if self.st.borrow().closing {
            return None;
        }
        self.emit(kind, data);
        let answer = tokio::time::timeout(timeout, rx).await.ok()?.ok()?;
        (!answer.is_null()).then_some(answer)
    }

    pub fn confirm_id() -> String {
        random_hex()
    }

    fn resolve(&self, key: &str, value: Value) {
        if let Some(tx) = self.pending.borrow_mut().remove(key) {
            let _ = tx.send(value);
        }
    }

    pub fn current_cmd_id(&self) -> Option<String> {
        let serial = self.engine_session.serial.get();
        (serial > 0).then(|| format!("c_{serial:012}"))
    }

    pub fn validate_mode(&self, mode: &str) -> Result<(), Failure> {
        let st = self.st.borrow();
        let ok = MODES.contains(&mode) && st.modes.contains(mode) && (mode != "drive" || st.consent);
        ok.then_some(()).ok_or(Failure::Bad)
    }

    /// A client's drive_consent is a request: the app that started the brain
    /// sets it, any other only when the brain's config allows Drive.
    fn drive_consent(&self, asked: Option<&Value>) -> bool {
        asked == Some(&Value::Bool(true)) && (self.owner || self.cfg.drive_allowed)
    }

    pub fn create(&self, data: &Map<String, Value>) -> Result<(), Failure> {
        let list = |key| match data.get(key) {
            None => Ok(&[][..]),
            Some(v) => v.as_array().map(Vec::as_slice).ok_or(Failure::Bad),
        };
        let (modes, displays) = (list("modes")?, list("displays")?);
        let id = |d: &Value| {
            d.get("id")
                .filter(|i| i.is_u64())
                .and_then(Value::as_u64)
                .filter(|i| *i <= u64::from(u32::MAX))
        };
        if displays.first().is_some_and(|d| id(d).is_none()) {
            return Err(Failure::Bad);
        }
        let consent = self.drive_consent(data.get("drive_consent"));
        let mode = match data.get("mode") {
            None => "dry-run",
            Some(v) => v.as_str().ok_or(Failure::Bad)?,
        };
        {
            let mut st = self.st.borrow_mut();
            st.modes = modes
                .iter()
                .filter_map(Value::as_str)
                .filter(|m| MODES.contains(m))
                .map(String::from)
                .collect();
            st.modes.insert("dry-run".into());
            st.consent = consent;
            st.mode = mode.into();
        }
        self.validate_mode(mode)?;
        let target = match data.get("target_app") {
            None | Some(Value::Null) => None,
            Some(Value::String(t)) if t.chars().count() <= 256 && is_printable(t) => {
                Some(t.clone()).filter(|t| !strip(t).is_empty())
            }
            Some(_) => return Err(Failure::Bad),
        };
        let capture = match data.get("capture") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .filter(|c| ["screen", "app"].contains(c))
                    .ok_or(Failure::Bad)?,
            ),
        };
        let platform = match data.get("platform") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_str().and_then(Platform::parse).ok_or(Failure::Bad)?),
        };
        let routines = {
            let mut st = self.st.borrow_mut();
            st.display = displays.first().and_then(id).unwrap_or(0);
            st.displays = displays
                .iter()
                .filter_map(|d| Some((id(d)?.to_string(), d.clone())))
                .collect();
            st.capabilities = strings_of(data.get("capabilities"));
            st.app_capture = capture.map_or(target.is_some(), |c| c == "app");
            st.target_app = target;
            match data.get("confirmations") {
                Some(Value::Bool(true)) => st.confirmations = true,
                // Only the app that started the brain turns them off.
                Some(Value::Bool(false)) if self.owner => st.confirmations = false,
                _ => {}
            }
            st.platform = platform;
            if data.get("app_notes") == Some(&Value::Bool(false)) {
                st.app_notes = false;
            }
            st.capabilities.contains("routines")
        };
        let providers = &self.cfg.providers;
        let voice = freefall_providers::split_spec(&self.cfg.stt).0;
        let voice_local = ["whisper-local", "parakeet", "canary", "whisper"].contains(&voice.as_str());
        let mut out = json!({
            "session": self.id,
            "brain": "freefall/0.2",
            "provider": providers.provider,
            "decider": providers.decider,
            "stt": self.cfg.stt,
            "voice_local": voice_local,
            "screen_local": providers.is_local(false, &providers.provider) && providers.is_local(true, &providers.decider),
        });
        if platform == Some(Platform::Windows)
            && let Err(Failure::MissingKey { env, .. }) = self.require_key(&providers.provider)
        {
            out["missing_key_env"] = env.into();
        }
        if routines {
            // Saved routines are not in the native brain yet.
            out["routines"] = false.into();
        }
        if let Some(proof) = &self.owner_proof {
            out["owner_proof"] = proof.clone().into();
        }
        self.emit("session.created", out);
        let label = self.st.borrow().label.clone();
        self.emit("computer.label.updated", json!({"label": label}));
        Ok(())
    }

    /// Handle one message; a failure is answered with its error event.
    pub async fn receive(self: &Rc<Self>, message: Message) {
        let outcome = match message {
            Message::Binary { header, payload } => self.media(header, payload),
            Message::Text(text) => self.event(&text).await,
        };
        if let Err(failure) = outcome {
            self.error(failure.code(), &failure.message());
        }
    }

    fn media(self: &Rc<Self>, header: [u8; HEADER], payload: Arc<[u8]>) -> Result<(), Failure> {
        let kind = header[0];
        let ts = f64::from_be_bytes(header[1..9].try_into().map_err(|_| Failure::Bad)?);
        let seq = u64::from(u32::from_be_bytes(header[9..].try_into().map_err(|_| Failure::Bad)?));
        if !ts.is_finite() || ts < 0.0 {
            return Err(Failure::Bad);
        }
        // With Live on the microphone streams to it.
        if kind == 2
            && let Some(agent) = self.live_agent()
        {
            if payload.len() % 2 != 0 {
                return Err(Failure::Bad);
            }
            agent.feed_audio(payload);
            return Ok(());
        }
        if kind == 2 {
            if payload.len() % 2 != 0 {
                self.drop_audio();
                return Err(Failure::Bad);
            }
            let first = {
                let mut st = self.st.borrow_mut();
                if st.audio_overflow {
                    return Ok(());
                }
                if st.audio + payload.len() > 24_000 * 2 * MAX_TALK_S {
                    st.audio = 0;
                    st.audio_overflow = true;
                    return Ok(());
                }
                let first = st.audio == 0;
                st.audio += payload.len();
                first
            };
            if first {
                self.start_warming();
            }
            return Ok(());
        }
        let newest = self.ring.newest();
        if kind != 1 || newest.as_ref().is_some_and(|f| seq <= f.seq) {
            return Err(Failure::Bad);
        }
        let previous = self.st.borrow().validated.clone().filter(|p| p.0 == payload);
        let (jpeg, width, height) = match previous {
            Some(same) => same,
            None => {
                let (w, h) = imaging::dimensions(&payload).map_err(|_| Failure::Bad)?;
                (payload, w, h)
            }
        };
        let t = self.clock.now();
        let mut meta = Map::new();
        meta.insert("client_ts".into(), ts.into());
        {
            let mut st = self.st.borrow_mut();
            meta.insert("display".into(), st.display.into());
            if st.frame_generation != 0 {
                let generation = if st.frames_held.is_none() {
                    st.frame_generation as i64
                } else {
                    -1
                };
                meta.insert("hold_generation".into(), generation.into());
            }
            st.validated = Some((jpeg.clone(), width, height));
        }
        let changed = newest.is_none_or(|p| p.jpeg != jpeg);
        meta.insert("changed".into(), changed.into());
        self.ring.push(
            Frame {
                jpeg,
                width,
                height,
                t,
                meta,
                ..Frame::default()
            },
            Some(seq),
        );
        Ok(())
    }

    pub fn drop_audio(&self) {
        self.st.borrow_mut().audio = 0;
    }

    fn audio_end(&self, d: &Map<String, Value>) {
        let (overflow, audio) = {
            let mut st = self.st.borrow_mut();
            let taken = (st.audio_overflow, st.audio);
            st.audio_overflow = false;
            st.audio = 0;
            taken
        };
        if overflow {
            self.audio_error(
                &format!("Over {MAX_TALK_S} s. Say it in parts."),
                &format!(
                    "That push to talk ran past {MAX_TALK_S} s, the most Freefall transcribes at a time. Nothing was \
                     sent. Say it in shorter parts, or type it."
                ),
                false,
            );
        } else if audio == 0 {
            self.error("audio_empty", "No audio: hold the talk keys");
        } else {
            self.st.borrow_mut().request_pointer = point(d.get("pointer"));
            // No speech-to-text in the native brain: as Python with it off.
            // The app may transcribe on device and send the words.
            self.audio_error(
                "Pick a speech model in Settings > Voice.",
                "push to talk is off: pick a speech model on this computer, or set stt",
                true,
            );
        }
    }

    fn audio_error(&self, short: &str, detail: &str, fallback: bool) {
        log(&format!("push to talk: {short} {detail}"));
        let mut data = json!({"code": "audio", "message": short});
        if fallback {
            data["speech_fallback"] = true.into();
        }
        self.emit("error", data);
    }

    /// A transcript the app made on device: a stop word stops, anything else
    /// is the user's task.
    async fn heard(self: &Rc<Self>, text: &str) {
        let text = utterance::clean_transcript(text);
        if text.is_empty() {
            return self.error("audio", "No speech heard");
        }
        if utterance::is_stop(&text) {
            return self.stop(true).await;
        }
        match self.start(&text, true) {
            Ok(()) => {}
            Err(f @ Failure::MissingKey { .. }) => self.error(f.code(), &f.message()),
            Err(_) => self.audio_error("Speech recognized. Task did not start.", "the task was refused", false),
        }
    }

    /// Open the model server's connection while nothing waits on it. Only
    /// once the client went on past session.created.
    fn start_warming(self: &Rc<Self>) {
        let providers = &self.cfg.providers;
        if self.require_key(&providers.provider).is_err()
            || self.st.borrow().warming.as_ref().is_some_and(|j| !j.is_finished())
        {
            return;
        }
        let Ok(provider) = freefall_providers::get_provider(&providers.provider, providers) else {
            return; // the first real call reports a bad setting
        };
        let provider: Rc<dyn Provider> = provider;
        self.st.borrow_mut().warming = Some(tokio::task::spawn_local(async move { provider.warm().await }));
    }

    async fn event(self: &Rc<Self>, text: &str) -> Result<(), Failure> {
        let mut event: Value = serde_json::from_str(text).map_err(|_| Failure::Bad)?;
        let Some(Value::Object(d)) = event.get_mut("data").map(Value::take) else {
            return Err(Failure::Bad);
        };
        let kind = event.get("type").and_then(Value::as_str).ok_or(Failure::Bad)?;
        match kind {
            "media.frame.meta" => self.frame_meta(&d)?,
            "input.audio.end" => self.audio_end(&d),
            "input.text.append" => {
                let replay = flag(&d, "replay")?;
                let spoken = flag(&d, "spoken")?;
                if (spoken && replay) || flag(&d, "routine_only")? {
                    return Err(Failure::Bad);
                }
                let text = text_field(&d, "text")?;
                if spoken {
                    self.heard(text).await;
                } else {
                    self.st.borrow_mut().request_pointer = point(d.get("pointer"));
                    // A History replay may be model text: never a user task.
                    self.start(text, !replay)?;
                }
            }
            "client.state" => self.client_state(d).await?,
            "computer.command.results" => {
                for r in d.get("results").and_then(Value::as_array).ok_or(Failure::Bad)? {
                    let current = self.current_cmd_id();
                    if current.is_some() && r.get("cmd_id").and_then(Value::as_str) == current.as_deref() {
                        self.resolve(current.as_deref().unwrap_or_default(), r.clone());
                    }
                }
            }
            "confirm.reply" => {
                let id = text_field(&d, "confirm_id")?;
                if Some(id) != self.current_cmd_id().as_deref() {
                    let approved = d.get("approved").ok_or(Failure::Bad)?;
                    self.resolve(id, Value::Bool(approved == &Value::Bool(true)));
                }
            }
            "computer.input.nack" => {
                self.stop(true).await;
                if d.get("scope").and_then(Value::as_str) == Some("escape") {
                    self.live_stop(true, None).await; // Esc twice ends Live too
                }
            }
            "memory.set" => {
                let text = text_field(&d, "text")?;
                if text.chars().count() > MAX_MEMORY_CHARS {
                    return Err(Failure::Bad);
                }
                {
                    let mut st = self.st.borrow_mut();
                    st.memory = strip(text).into();
                    if st.memory.is_empty() {
                        st.history.clear();
                    }
                }
                self.start_warming();
            }
            "answer.insert" => self.insert_answer(d.get("text"))?,
            "draw.event" => self.draw_event(&d)?,
            "live.start" => self.live_start(&d).await?,
            "live.stop" => self.live_stop(true, None).await,
            "ax.result" => self.resolve(text_field(&d, "query_id")?, Value::Object(d.clone())),
            "ax.elements" => {
                if self.st.borrow().target_app.is_none() {
                    return Err(Failure::Bad);
                }
                self.elements.receive(&d).map_err(|_| Failure::Bad)?;
            }
            "task.activate" | "task.dismiss" | "task.finish" => self.task_action(kind, &d).await?,
            _ => return Err(Failure::Bad),
        }
        Ok(())
    }

    fn frame_meta(&self, d: &Map<String, Value>) -> Result<(), Failure> {
        let seq = d.get("seq").and_then(Value::as_i64).ok_or(Failure::Bad)?;
        if let Some(display) = d.get("display")
            && !display.as_u64().is_some_and(|i| i <= u64::from(u32::MAX))
        {
            return Err(Failure::Bad);
        }
        let Ok(seq) = u64::try_from(seq) else {
            return Ok(());
        };
        let captured = d.get("captured").and_then(Value::as_f64).filter(|c| c.is_finite());
        self.ring.update_meta(seq, |meta| {
            for key in ["display", "scale", "changed_rect", "region", "windows"] {
                if let Some(v) = d.get(key) {
                    meta.insert(key.into(), v.clone());
                }
            }
            // Only a real time at or before the frame's own `ts` counts.
            let ts = meta.get("client_ts").and_then(Value::as_f64);
            if let (Some(c), Some(ts)) = (captured, ts)
                && c <= ts
            {
                meta.insert("captured".into(), c.into());
            }
        });
        Ok(())
    }

    async fn client_state(self: &Rc<Self>, d: Map<String, Value>) -> Result<(), Failure> {
        if d.contains_key("held") && strings(d.get("held")).is_none() {
            return Err(Failure::Bad);
        }
        // Checked first: a malformed hold rejects the whole report.
        self.note_frames_held(d.get("frames_held"))?;
        let consent = d.get("drive_consent").map(|v| self.drive_consent(Some(v)));
        let revoked = {
            let mut st = self.st.borrow_mut();
            for key in ["ax_focus", "frontmost_bundle", "frames_held", "frames_held_since"] {
                st.client.remove(key);
            }
            st.client.extend(d);
            st.client_t = self.clock.now();
            if let Some(consent) = consent {
                st.consent = consent;
            }
            !st.consent && st.mode == "drive"
        };
        if revoked {
            self.stop(true).await;
            self.st.borrow_mut().mode = "dry-run".into();
        }
        Ok(())
    }

    fn note_frames_held(&self, reason: Option<&Value>) -> Result<(), Failure> {
        let now = self.clock.now();
        {
            let mut st = self.st.borrow_mut();
            match reason {
                None | Some(Value::Null) => st.frames_held = None,
                Some(v) => {
                    let reason = v
                        .as_str()
                        .filter(|r| !r.is_empty() && r.chars().count() <= 200 && is_printable(r))
                        .ok_or(Failure::Bad)?;
                    if st.frames_held.is_none() {
                        st.frame_generation += 1;
                    }
                    let since = st.frames_held.as_ref().map_or(now, |h| h.1);
                    st.frames_held = Some((reason.into(), since));
                    st.frame_hold = st.frames_held.clone();
                }
            }
        }
        self.ring.notify();
        Ok(())
    }

    /// The reason while a hold, or the recovery from one, keeps `frame` (the
    /// newest without one) from being acted on.
    pub fn frame_hold(&self, frame: Option<&Frame>) -> Option<String> {
        let newest = frame.is_none().then(|| self.ring.newest()).flatten();
        let frame = frame.or(newest.as_deref());
        let st = self.st.borrow();
        if let Some((why, _)) = &st.frames_held {
            return Some(why.clone());
        }
        let generation = |f: &Frame| f.meta.get("hold_generation").and_then(Value::as_i64).unwrap_or(0);
        st.frame_hold
            .as_ref()
            .filter(|_| frame.is_none_or(|f| generation(f) != st.frame_generation as i64))
            .map(|h| h.0.clone())
    }

    pub fn frame_ready(&self, frame: &Frame) -> bool {
        self.frame_hold(Some(frame)).is_none() && self.st.borrow().fresh_after.is_none_or(|a| frame.t > a)
    }

    pub fn held_message(&self) -> String {
        match &self.st.borrow().frames_held {
            Some((why, _)) => format!("held: the app is not sending the screen ({why}); wait until it does"),
            None => "held: waiting for a fresh frame after the app resumed sending the screen".into(),
        }
    }

    /// Wait for a frame taken after the last stop or hold. The error is for
    /// the user.
    pub async fn fresh(&self, allow_held: bool) -> Result<(), String> {
        loop {
            let (held, after, generation) = {
                let st = self.st.borrow();
                (st.frames_held.is_some(), st.fresh_after, st.frame_generation)
            };
            if held {
                return if allow_held { Ok(()) } else { Err(self.held_message()) };
            }
            if after.is_none() && self.frame_hold(None).is_none() {
                return Ok(());
            }
            let changed = || {
                let st = self.st.borrow();
                st.frames_held.is_some() || st.frame_generation != generation
            };
            let ready = |f: &Frame| changed() || (self.frame_hold(Some(f)).is_none() && after.is_none_or(|a| f.t > a));
            if self.ring.wait_for(&ready, Duration::from_secs(5)).await.is_none() {
                return Err("waiting for a fresh frame".into());
            }
            let (held, now_generation, now_after) = {
                let st = self.st.borrow();
                (st.frames_held.is_some(), st.frame_generation, st.fresh_after)
            };
            if now_generation != generation && !allow_held {
                return Err(self.held_message());
            }
            if held || now_generation != generation || now_after != after {
                continue;
            }
            self.st.borrow_mut().fresh_after = None;
            return Ok(());
        }
    }

    pub fn describe(&self, id: i64) -> Option<Value> {
        let task = self.tasks.get(id)?;
        let st = self.st.borrow();
        Some(json!({
            "task_id": task.id,
            "title": task.title,
            "state": if st.stopped.contains(&id) { "stopped" } else { task.status.as_str() },
            "notes": self.tasks.notes(Some(id)),
            "origin": if st.user_tasks.contains(&id) { "user" } else { "model" },
        }))
    }

    /// Each task once, then only when something of it changes.
    pub fn publish_tasks(&self) {
        for task in self.tasks.list() {
            let Some(data) = self.describe(task.id) else {
                continue;
            };
            if self.st.borrow().published.get(&task.id) == Some(&data) {
                continue;
            }
            self.st.borrow_mut().published.insert(task.id, data.clone());
            self.emit("task.updated", data);
        }
    }

    async fn task_action(self: &Rc<Self>, kind: &str, d: &Map<String, Value>) -> Result<(), Failure> {
        let id = d.get("task_id").ok_or(Failure::Bad)?;
        let id = id
            .as_i64()
            .or_else(|| id.as_str().and_then(|s| s.trim().parse().ok()))
            .ok_or(Failure::Bad)?;
        let task = self.tasks.get(id).ok_or(Failure::Bad)?;
        let activate = kind == "task.activate";
        if self.st.borrow().current == Some(id) || (activate && self.planning_busy()) {
            self.stop(true).await;
        }
        if activate {
            let user = self.st.borrow().user_tasks.contains(&id);
            return self.reactivate(&task.title, id, user);
        }
        self.tasks.done(id);
        {
            let mut st = self.st.borrow_mut();
            st.asked.remove(&id);
            if kind == "task.dismiss" {
                st.stopped.insert(id);
            } else {
                st.stopped.remove(&id);
            }
        }
        self.publish_tasks();
        Ok(())
    }

    fn draw_event(&self, d: &Map<String, Value>) -> Result<(), Failure> {
        let kind = text_field(d, "kind")?;
        let by = match d.get("by") {
            None => "user",
            Some(v) => v.as_str().ok_or(Failure::Bad)?,
        };
        let ids = match d.get("ids") {
            None => vec![],
            Some(v) => strings(Some(v)).ok_or(Failure::Bad)?,
        };
        let id_ok = |i: &str| {
            (1..=24).contains(&i.len()) && i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        if !["cleared", "dismissed", "moved", "paused", "resumed"].contains(&kind)
            || !["user", "client"].contains(&by)
            || ids.len() > 32
            || !ids.iter().all(|i| id_ok(i))
        {
            return Err(Failure::Bad);
        }
        let ids: Vec<String> = ids.into_iter().map(String::from).collect();
        let planning = self.st.borrow().planning.clone();
        match planning {
            Some(engine) => engine.draw_event(kind, &ids, by),
            None => {
                let line = draw_feedback(kind, &ids, by);
                let mut st = self.st.borrow_mut();
                if !st.draw_notes.contains(&line) {
                    st.draw_notes.push(line);
                    let extra = st.draw_notes.len().saturating_sub(4);
                    st.draw_notes.drain(..extra);
                }
            }
        }
        Ok(())
    }

    fn insert_answer(self: &Rc<Self>, text: Option<&Value>) -> Result<(), Failure> {
        let text = insert_text(text.and_then(Value::as_str).ok_or(Failure::Bad)?);
        if text.is_empty() || text.chars().count() > MAX_TYPE_CHARS {
            return Err(Failure::Bad);
        }
        self.idle()?;
        let mode = self.st.borrow().mode.clone();
        self.validate_mode(&mode)?;
        // Private Drive types into the app in front: it must be the shared one.
        let elsewhere = {
            let st = self.st.borrow();
            st.target_app.as_deref().is_some_and(|t| {
                st.mode == "drive" && st.client.get("frontmost_app").and_then(Value::as_str) != Some(t)
            })
        };
        if elsewhere {
            self.error(
                "insert",
                "Private mode inserts only into the shared app; switch to it first",
            );
            return Ok(());
        }
        self.insert(text);
        Ok(())
    }

    pub async fn stop(self: &Rc<Self>, notify: bool) {
        let tools = self.live_cancel();
        let (running, list_job, job) = {
            let mut st = self.st.borrow_mut();
            st.stopping = true;
            st.audio = 0;
            st.audio_overflow = false;
            st.fresh_after = Some(self.clock.now());
            (st.running.clone(), st.list_job.take(), st.job.take())
        };
        // The list first, so it starts nothing more.
        if let Some(list_job) = list_job {
            list_job.abort();
            let _ = list_job.await;
        }
        if let Some(mut job) = job {
            match running {
                // Let the engine take back a held mouse button, within bounds.
                Some(engine) => {
                    engine.stop("stop");
                    if tokio::time::timeout(Duration::from_secs(3), &mut job).await.is_err() {
                        job.abort();
                        let _ = job.await;
                    }
                }
                None => {
                    job.abort();
                    let _ = job.await;
                }
            }
        }
        let (entries, current) = {
            let mut st = self.st.borrow_mut();
            st.running = None;
            st.planning = None;
            (st.list.take(), st.current.take())
        };
        if let Some(list) = entries {
            self.end_list_tasks(&list);
        }
        if let Some(id) = current {
            self.st.borrow_mut().stopped.insert(id);
            self.tasks.done(id);
        }
        Session::live_wait(tools).await;
        self.st.borrow_mut().stopping = false;
        if notify {
            self.label("Paused");
            self.publish_tasks();
        }
    }

    /// The client is gone: nothing waits on it any longer.
    pub async fn close(self: &Rc<Self>) {
        self.st.borrow_mut().closing = true;
        let pending: Vec<_> = self.pending.borrow_mut().drain().collect();
        for (_, tx) in pending {
            let _ = tx.send(Value::Null);
        }
        let warming = self.st.borrow_mut().warming.take();
        if let Some(job) = warming {
            job.abort();
        }
        self.stop(false).await;
        self.live_stop(false, None).await;
    }
}

fn strings_of(v: Option<&Value>) -> HashSet<String> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect()
}

/// One planner feedback line for a `draw.event` that arrived between tasks.
fn draw_feedback(kind: &str, ids: &[String], by: &str) -> String {
    let names = if ids.is_empty() {
        "a drawing".to_string()
    } else {
        ids.iter().map(|i| format!("@{i}")).collect::<Vec<_>>().join(", ")
    };
    match kind {
        "cleared" if by == "user" => "The user cleared your drawings. Do not draw them again unless asked.".into(),
        "cleared" => "Your drawings were cleared.".into(),
        "dismissed" if by == "client" => format!("The client removed {names}."),
        "dismissed" => format!("The user dismissed {names}. Do not draw it again unless asked."),
        "moved" => format!("{names} moved with its window or element: the screen changed, look again before clicking."),
        "paused" => {
            "The user paused drawing: draw lines are not shown until they turn it back on. Answer with say.".into()
        }
        _ => "Drawing is back on.".into(),
    }
}
