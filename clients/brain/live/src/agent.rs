//! The live session: three pumps (microphone, frames, model events) and the
//! tools the model calls. Every action goes through the [`Host`], which owns
//! the turn, the safety gate and the client.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{BoxFuture, Decider, Frame, Kind, Question};
use freefall_engine::{FrameRing, FrameSource};
use freefall_lines::commands::{POINTER, Parsed, parse_line};
use freefall_lines::draw::is_draw_verb;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use crate::audio::voiced;
use crate::lines::{Target, act_denied, act_failed, next_target, verb};
use crate::resolve::{Found, Resolver};
use crate::screen::{self, Thumb};
use crate::{ACT_LINE_LIMIT, Backend, DRAW_LINE_LIMIT, Event, Events, RATE, Usage, prompt, tools};

/// Agent voice counts as still playing this long after its estimated end.
const PLAYBACK_SLACK_S: f64 = 1.0;
const BARGED_IN: &str = "stopped: the user started talking over you";
const HEARD_STOP: &str = "refused: the user said stop; nothing runs until they ask again";
const QUEUED_AFTER_DENY: &str = "skipped: an earlier action was denied, so this one did not run";
const BUSY: &str = "busy: another action is running (task stop to cancel it)";
const OFF: &str = "stopped: Live is off";
/// How long close waits for the pumps and the backend.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// Microphone chunks waiting for the backend; more are dropped.
const AUDIO_QUEUE: usize = 500;
const KEEPALIVE_S: f64 = 60.0;
const IDLE_GAP_S: f64 = 3.0;
const BUSY_HOLD_S: f64 = 4.0;
const BURST_S: f64 = 2.0;
const CROP_BELOW: f64 = 0.3;
const RAW_TOLERANCE_PX: i64 = 16;
/// Answers kept by call id, for a call delivered again.
const ANSWERS_KEPT: usize = 64;

/// The one acting turn, held until dropped.
pub trait TurnHeld {}

/// A job handed to the planner: the tool's answer now, and the note when it
/// has ended.
pub struct Delegated {
    pub reply: Value,
    pub done: BoxFuture<'static, String>,
}

/// What the live session needs from the brain's session.
pub trait Host {
    /// Session clock, seconds.
    fn now(&self) -> f64;
    fn ring(&self) -> &FrameRing;
    /// The client holds its pictures, or `frame` predates the end of a hold.
    fn held(&self, frame: Option<&Frame>) -> bool;
    fn windows(&self) -> bool;
    /// The whole utterance is a stop word.
    fn is_stop(&self, text: &str) -> bool;
    fn emit(&self, kind: &str, data: Value);
    /// The agent's voice for the client, PCM16 24 kHz.
    fn voice(&self, pcm: Vec<u8>);
    /// Elements of the app on screen; None when the client cannot say.
    fn ax_query(&self) -> BoxFuture<'_, Option<Vec<Value>>>;
    /// None while something else acts.
    fn turn(&self) -> Option<Box<dyn TurnHeld>>;
    /// Run command lines through the safety gate and the client, with the
    /// turn held. One status per line, or why nothing ran.
    fn act<'a>(&'a self, lines: &'a [String]) -> BoxFuture<'a, Vec<String>>;
    /// The user's stop: tools, tasks and held input.
    fn stop(&self) -> BoxFuture<'_, ()>;
    /// The backend is gone or cannot be sent to: end Live and say why.
    fn lost(&self, reason: &'static str);
    fn delegate(&self, text: &str) -> Result<Delegated, String>;
    fn add_task(&self, text: &str) -> i64;
    fn tasks(&self) -> Vec<Value>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    Stopped,
    BargedIn,
    /// The model withdrew the call: nothing is answered.
    Withdrawn,
}

#[derive(Default)]
struct Cancel {
    why: Cell<Option<Why>>,
    notify: Notify,
}

impl Cancel {
    fn set(&self, why: Why) {
        if self.why.get().is_none() {
            self.why.set(Some(why));
            self.notify.notify_one();
        }
    }

    async fn wait(&self) -> Why {
        loop {
            if let Some(why) = self.why.get() {
                return why;
            }
            self.notify.notified().await;
        }
    }
}

struct Running {
    /// "" for a delegated job's watcher.
    id: String,
    cancel: Rc<Cancel>,
    handle: JoinHandle<()>,
}

#[derive(Default)]
struct Metrics {
    frames_sent: u64,
    audio_bytes: u64,
    tool_calls: u64,
    interrupts: u64,
    usage: Usage,
}

pub struct Agent {
    host: Rc<dyn Host>,
    backend: Rc<dyn Backend>,
    resolver: Resolver,
    decider: Option<Rc<dyn Decider>>,
    /// The client asked for the model's voice.
    speak: bool,
    closed: Cell<bool>,
    audio_tx: mpsc::Sender<Arc<[u8]>>,
    audio_rx: Cell<Option<mpsc::Receiver<Arc<[u8]>>>>,
    pumps: RefCell<Vec<JoinHandle<()>>>,
    running: RefCell<Vec<Running>>,
    answered: RefCell<VecDeque<(String, Value)>>,
    refs: RefCell<Vec<Found>>,
    /// Wakes the frame pump when the pace may have risen.
    wake: Notify,
    last_voice: Cell<f64>,
    last_tool: Cell<f64>,
    last_act: Cell<Option<f64>>,
    act_lock: tokio::sync::Mutex<()>,
    /// Bumped on a denial: what was queued behind it does not run.
    denials: Cell<u64>,
    agent_text: RefCell<String>,
    user_text: RefCell<String>,
    playing_until: Cell<f64>,
    /// Set by a spoken "stop" until the user speaks again.
    heard_stop: Cell<bool>,
    delegated: Cell<u32>,
    metrics: RefCell<Metrics>,
}

/// The last `n` characters.
fn tail(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    s.char_indices()
        .nth(count.saturating_sub(n))
        .map_or("", |(i, _)| &s[i..])
}

fn failed(error: impl Into<String>) -> Value {
    json!({"ok": false, "error": error.into()})
}

fn text_arg<'a>(args: &'a Value, key: &str, or: &'a str) -> Result<&'a str, Value> {
    match args.get(key) {
        None => Ok(or),
        Some(v) => v
            .as_str()
            .ok_or_else(|| failed(format!("bad arguments: {key} must be a string"))),
    }
}

/// `lines` as a list, or one string with a line each.
fn line_args(args: &Value) -> Result<Vec<String>, Value> {
    let bad = || failed("bad arguments: lines must be a list of strings");
    let lines: Vec<String> = match args.get("lines") {
        None | Some(Value::Null) => vec![],
        Some(Value::String(s)) => s.lines().filter(|l| !l.trim().is_empty()).map(String::from).collect(),
        Some(v) => v
            .as_array()
            .ok_or_else(bad)?
            .iter()
            .map(|l| l.as_str().map(String::from).ok_or_else(bad))
            .collect::<Result<_, _>>()?,
    };
    if lines.is_empty() {
        return Err(failed("no lines"));
    }
    Ok(lines)
}

impl Agent {
    pub fn new(
        host: Rc<dyn Host>,
        backend: Rc<dyn Backend>,
        resolver: Resolver,
        decider: Option<Rc<dyn Decider>>,
        speak: bool,
    ) -> Rc<Agent> {
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE);
        Rc::new(Agent {
            host,
            backend,
            resolver,
            decider,
            speak,
            closed: Cell::new(false),
            audio_tx,
            audio_rx: Cell::new(Some(audio_rx)),
            pumps: RefCell::default(),
            running: RefCell::default(),
            answered: RefCell::default(),
            refs: RefCell::default(),
            wake: Notify::new(),
            last_voice: Cell::new(f64::NEG_INFINITY),
            last_tool: Cell::new(f64::NEG_INFINITY),
            last_act: Cell::new(None),
            act_lock: tokio::sync::Mutex::new(()),
            denials: Cell::new(0),
            agent_text: RefCell::default(),
            user_text: RefCell::default(),
            playing_until: Cell::new(f64::NEG_INFINITY),
            heard_stop: Cell::new(false),
            delegated: Cell::new(0),
            metrics: RefCell::default(),
        })
    }

    pub fn backend(&self) -> &dyn Backend {
        self.backend.as_ref()
    }

    /// Connect and start the pumps.
    pub async fn start(self: &Rc<Self>) -> Result<(), String> {
        let system = prompt(self.host.windows());
        let events = self.backend.connect(&system, &tools()).await?;
        let audio = self.audio_rx.take().ok_or("Live was already started")?;
        *self.pumps.borrow_mut() = vec![
            tokio::task::spawn_local(self.clone().events(events)),
            tokio::task::spawn_local(self.clone().frames()),
            tokio::task::spawn_local(self.clone().audio(audio)),
        ];
        Ok(())
    }

    /// Microphone PCM16 24 kHz. Never blocks the receive loop.
    pub fn feed_audio(&self, pcm: Arc<[u8]>) {
        let _ = self.audio_tx.try_send(pcm);
    }

    /// Cancel the running tools and return them, so a caller can wait until
    /// they have let go. The calling task is left alone: `task stop` is a
    /// tool and has to finish and answer.
    pub fn cancel_tools(&self) -> Vec<JoinHandle<()>> {
        let current = tokio::task::try_id();
        let mut running = self.running.borrow_mut();
        let (keep, cancel): (Vec<Running>, Vec<Running>) =
            running.drain(..).partition(|r| Some(r.handle.id()) == current);
        *running = keep;
        cancel
            .into_iter()
            .filter(|r| !r.handle.is_finished())
            .map(|r| {
                r.cancel.set(Why::Stopped);
                r.handle
            })
            .collect()
    }

    /// End the session. True when a delegated job was still being watched:
    /// Live started it, so the host stops it.
    pub async fn close(&self) -> bool {
        self.closed.set(true);
        let delegated = self.delegated.get() > 0;
        self.cancel_tools();
        let current = tokio::task::try_id();
        let pumps: Vec<_> = self
            .pumps
            .borrow_mut()
            .drain(..)
            .filter(|p| Some(p.id()) != current)
            .collect();
        pumps.iter().for_each(|p| p.abort());
        let _ = tokio::time::timeout(CLOSE_WAIT, async {
            for pump in pumps {
                let _ = pump.await;
            }
            self.backend.close().await;
        })
        .await;
        delegated
    }

    /// The session's future was dropped: stop everything at once.
    pub fn abort(&self) {
        self.closed.set(true);
        self.pumps.borrow_mut().drain(..).for_each(|p| p.abort());
        self.running.borrow_mut().drain(..).for_each(|r| r.handle.abort());
    }

    /// One line for the log: counts only, nothing the user said or saw.
    pub fn summary(&self) -> String {
        let m = self.metrics.borrow();
        let u = m.usage;
        format!(
            "{}: {} frames, {:.0} s of audio, {} tool calls, {} interrupts, tokens in {}/{}/{} out {}/{} \
             (text/audio/image)",
            self.backend.name(),
            m.frames_sent,
            m.audio_bytes as f64 / f64::from(2 * RATE),
            m.tool_calls,
            m.interrupts,
            u.in_text,
            u.in_audio,
            u.in_image,
            u.out_text,
            u.out_audio,
        )
    }

    // ----------------------------------------------------------------- pumps

    async fn audio(self: Rc<Self>, mut rx: mpsc::Receiver<Arc<[u8]>>) {
        while let Some(pcm) = rx.recv().await {
            self.metrics.borrow_mut().audio_bytes += pcm.len() as u64;
            if voiced(&pcm) {
                let now = self.host.now();
                if now - self.last_voice.replace(now) >= 1.0 {
                    self.wake.notify_one();
                }
            }
            if self.backend.send_audio(&pcm).await.is_err() {
                // A quiet microphone with Live on reads as the model ignoring
                // the user: say why and stop.
                return self.host.lost("Live stopped: audio could not be sent");
            }
        }
    }

    fn busy(&self) -> bool {
        self.running.borrow().iter().any(|r| !r.handle.is_finished())
    }

    /// Seconds between frames right now: the backend's fastest while the user
    /// speaks or the agent acts, one per few seconds otherwise.
    fn frame_gap(&self) -> f64 {
        let now = self.host.now();
        let fast = 1.0 / self.backend.max_fps().max(0.05);
        if self.last_act.get().is_some_and(|t| now - t < BURST_S) {
            return fast.min(1.0 / self.backend.burst_fps().max(0.05));
        }
        let busy = now - self.last_voice.get() < 1.0 || now - self.last_tool.get() < BUSY_HOLD_S || self.busy();
        if busy { fast } else { fast.max(IDLE_GAP_S) }
    }

    /// Changed frames at the backend's pace; small changes as crops for
    /// backends that bill each image.
    async fn frames(self: Rc<Self>) {
        let ring = self.host.ring();
        let (mut last_seq, mut last_sent, mut prev) = (0, f64::NEG_INFINITY, None::<Thumb>);
        loop {
            let newer = |f: &Frame| f.seq > last_seq;
            if ring.wait_for(&newer, Duration::from_secs(5)).await.is_none() {
                // Keeps an idle socket open. A held picture may be stale and
                // is never sent again as if it were the screen now.
                if let Some(f) = ring.newest()
                    && prev.is_some()
                    && self.backend.idle_s() > KEEPALIVE_S
                    && !self.host.held(Some(&f))
                    && self.backend.send_frame(&f, "").await.is_err()
                {
                    return self.host.lost("Live stopped: screen could not be sent");
                }
                continue;
            }
            loop {
                let wait = self.frame_gap() - (self.host.now() - last_sent);
                if wait <= 0.0 {
                    break;
                }
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs_f64(wait)) => {}
                    () = self.wake.notified() => {}
                }
            }
            let Some(frame) = ring.newest() else { continue };
            last_seq = frame.seq;
            if self.host.held(Some(&frame)) {
                continue;
            }
            let Some(thumb) = Thumb::of(&frame.jpeg) else { continue };
            let Some((fraction, area)) = screen::diff(prev.as_ref(), &thumb) else {
                continue;
            };
            let region = (self.backend.prefers_crops() && prev.is_some() && fraction < CROP_BELOW)
                .then(|| screen::crop(&frame, area))
                .flatten();
            let (send, note) = match &region {
                Some((region, note)) => (region, note.as_str()),
                None => (frame.as_ref(), ""),
            };
            match self.backend.send_frame(send, note).await {
                Ok(true) => {
                    self.metrics.borrow_mut().frames_sent += 1;
                    last_sent = self.host.now();
                    prev = Some(thumb);
                }
                Ok(false) => {}
                Err(_) => return self.host.lost("Live stopped: screen could not be sent"),
            }
        }
    }

    async fn events(self: Rc<Self>, mut events: Events) {
        while let Some(event) = events.recv().await {
            if event == Event::Closed {
                break;
            }
            self.on_event(event).await;
        }
        if !self.closed.get() {
            self.host.lost("live session closed");
        }
    }

    fn transcript(&self, role: &str, text: &str, fin: bool) {
        self.host.emit(
            "live.transcript",
            json!({"role": role, "text": tail(text, 400), "final": fin}),
        );
    }

    fn interrupted(&self) {
        self.playing_until.set(f64::NEG_INFINITY);
        self.agent_text.borrow_mut().clear();
        self.host.emit(
            "live.activity",
            json!({"who": "agent", "active": false, "interrupted": true}),
        );
    }

    async fn on_event(self: &Rc<Self>, event: Event) {
        // One left behind by close must never start a tool.
        if self.closed.get() {
            return;
        }
        match event {
            Event::ToolCall { id, name, args } => self.call(id, name, args).await,
            Event::ToolCancel(ids) => {
                for r in self.running.borrow().iter().filter(|r| ids.contains(&r.id)) {
                    r.cancel.set(Why::Withdrawn);
                }
            }
            Event::Heard { text, fin, last } => {
                let shown = if fin {
                    text.clone()
                } else {
                    format!("{}{text}", self.user_text.borrow())
                };
                // A final transcript is the whole utterance: the next piece
                // starts a new caption.
                *self.user_text.borrow_mut() = if fin { String::new() } else { shown.clone() };
                self.transcript("user", &shown, fin);
                if fin && self.backend.full_duplex() && (self.host.is_stop(&text) || self.host.is_stop(&last)) {
                    self.spoken_stop().await;
                }
            }
            Event::Said(text) => {
                if !self.heard_stop.get() {
                    self.agent_text.borrow_mut().push_str(&text);
                    let said = self.agent_text.borrow().clone();
                    self.transcript("agent", &said, false);
                }
            }
            Event::Voice(pcm) => {
                if self.speak && !self.heard_stop.get() {
                    let now = self.host.now();
                    let seconds = pcm.len() as f64 / f64::from(2 * RATE);
                    self.playing_until.set(self.playing_until.get().max(now) + seconds);
                    self.host.voice(pcm);
                }
            }
            Event::Activity(active) => {
                if active {
                    self.user_text.borrow_mut().clear();
                    if self.backend.full_duplex() {
                        self.heard_stop.set(false);
                        self.barge_in();
                    }
                }
                self.host
                    .emit("live.activity", json!({"who": "user", "active": active}));
            }
            Event::Interrupted => {
                self.metrics.borrow_mut().interrupts += 1;
                self.interrupted();
            }
            Event::TurnComplete => {
                let said = std::mem::take(&mut *self.agent_text.borrow_mut());
                if !said.trim().is_empty() {
                    self.transcript("agent", &said, true);
                }
            }
            Event::Usage(u) => self.metrics.borrow_mut().usage.add(u),
            Event::Error(why) => {
                let why: String = why.chars().take(200).collect();
                eprintln!("live: {why}");
            }
            Event::Closed => {}
        }
    }

    /// A full-duplex model reports no interruption and cancels nothing: tools
    /// stop before their next line, and queued voice is dropped.
    fn barge_in(&self) {
        for r in self
            .running
            .borrow()
            .iter()
            .filter(|r| !r.id.is_empty() && !r.handle.is_finished())
        {
            r.cancel.set(Why::BargedIn);
        }
        if self.host.now() < self.playing_until.get() + PLAYBACK_SLACK_S {
            self.metrics.borrow_mut().interrupts += 1;
            self.interrupted();
        }
    }

    /// The whole utterance was a stop word: stop like Esc, and refuse tool
    /// calls until the user speaks again.
    async fn spoken_stop(&self) {
        self.heard_stop.set(true);
        self.interrupted();
        self.host.stop().await;
    }

    // ----------------------------------------------------------------- tools

    async fn call(self: &Rc<Self>, id: String, name: String, args: Value) {
        if !id.is_empty() {
            // The same call again (a reconnect resends it): never a second
            // click. A running one answers when it ends.
            if self
                .running
                .borrow()
                .iter()
                .any(|r| r.id == id && !r.handle.is_finished())
            {
                return;
            }
            let again = self.answered.borrow().iter().find(|a| a.0 == id).map(|a| a.1.clone());
            if let Some(result) = again {
                return self.reply(&id, &name, result).await;
            }
        }
        if self.heard_stop.get() {
            return self.reply(&id, &name, failed(HEARD_STOP)).await;
        }
        let cancel = Rc::new(Cancel::default());
        let (agent, stop, call) = (self.clone(), cancel.clone(), id.clone());
        let handle = tokio::task::spawn_local(async move {
            agent.run_tool(call, name, args, stop).await;
        });
        self.keep(Running { id, cancel, handle });
    }

    fn keep(&self, task: Running) {
        let mut running = self.running.borrow_mut();
        running.retain(|r| !r.handle.is_finished());
        running.push(task);
        drop(running);
        self.wake.notify_one();
    }

    async fn run_tool(self: Rc<Self>, id: String, name: String, args: Value, cancel: Rc<Cancel>) {
        let started = self.host.now();
        self.last_tool.set(started);
        let outcome = tokio::select! {
            biased;
            why = cancel.wait() => Err(why),
            result = self.tool(&name, &args) => Ok(result),
        };
        let result = match outcome {
            Ok(result) => result,
            Err(Why::BargedIn) => failed(BARGED_IN),
            Err(Why::Stopped) => failed("stopped by the user"),
            Err(Why::Withdrawn) => return self.remember(&id, failed("cancelled")),
        };
        let done = self.host.now();
        self.last_tool.set(done);
        self.metrics.borrow_mut().tool_calls += 1;
        // Never the arguments, which can hold typed text; a quoted part of an
        // error can quote the line.
        let outcome = if result["ok"] == false {
            let error = result["error"].as_str().unwrap_or("");
            let mut shown = String::new();
            for (i, part) in error.split('"').enumerate() {
                shown.push_str(if i % 2 == 0 { part } else { "\"...\"" });
            }
            format!("error: {}", shown.chars().take(160).collect::<String>())
        } else {
            "ok".into()
        };
        eprintln!("live tool {name}: {outcome} ({:.0} ms)", (done - started) * 1000.0);
        self.reply(&id, &name, result).await;
    }

    fn remember(&self, id: &str, result: Value) {
        if id.is_empty() {
            return;
        }
        let mut answered = self.answered.borrow_mut();
        answered.push_back((id.into(), result));
        if answered.len() > ANSWERS_KEPT {
            answered.pop_front();
        }
    }

    async fn reply(&self, id: &str, name: &str, result: Value) {
        if !self.answered.borrow().iter().any(|a| a.0 == id) {
            self.remember(id, result.clone());
        }
        if let Err(why) = self.backend.send_tool_result(id, name, &result).await {
            eprintln!("live: tool reply: {why}");
        }
    }

    async fn tool(self: &Rc<Self>, name: &str, args: &Value) -> Value {
        if self.closed.get() {
            return failed(OFF);
        }
        let result = match name {
            "act" => self.act(args).await,
            "find" => self.find(args).await,
            "check" => self.check(args).await,
            "say" => self.say(args),
            "task" => self.task(args).await,
            "draw" => self.draw(args).await,
            _ => Err(failed(format!("unknown tool {name}"))),
        };
        result.unwrap_or_else(|e| e)
    }

    /// Keep a found target and name it `t1`, `t2`...
    fn name_ref(&self, found: Found) -> String {
        let mut refs = self.refs.borrow_mut();
        refs.push(found);
        format!("t{}", refs.len())
    }

    fn by_ref(&self, name: &str) -> Option<Found> {
        let n: usize = name.strip_prefix('t')?.parse().ok()?;
        self.refs.borrow().get(n.checked_sub(1)?).cloned()
    }

    async fn locate(&self, target: &str) -> Option<Found> {
        self.resolver
            .find(self.host.as_ref(), target, Duration::from_millis(1500))
            .await
    }

    async fn find(&self, args: &Value) -> Result<Value, Value> {
        let target = text_arg(args, "target", "")?;
        let wait = Duration::from_millis(600);
        let Some(found) = self.resolver.find(self.host.as_ref(), target, wait).await else {
            return Ok(json!({"ok": true, "found": false, "target": target}));
        };
        self.host.emit(
            "ink.draw",
            json!({"shape": "circle", "params": {"x": found.x - 14, "y": found.y - 14, "w": 28, "h": 28},
                   "color": "#4285ff", "ttl_ms": 900}),
        );
        let (label, via) = (found.label.clone(), found.via.clone());
        let name = self.name_ref(found);
        Ok(json!({"ok": true, "found": true, "ref": name, "label": label, "via": via}))
    }

    fn size(&self) -> (Option<i64>, Option<i64>) {
        let frame = self.host.ring().newest();
        (
            frame.as_ref().map(|f| i64::from(f.width)),
            frame.as_ref().map(|f| i64::from(f.height)),
        )
    }

    /// Replace `@"target"` and `@tN` with coordinates, and refuse pointer
    /// coordinates the model made up.
    async fn resolve_line(&self, line: &str) -> Result<String, String> {
        let (word, verb_end) = verb(line);
        let mut resolved = line.to_string();
        // `point` shows a place, never acts: only the word after it is a
        // target, the rest is instruction text.
        if POINTER.contains(&word.as_str()) || word == "point" {
            let first = line.len() - line[verb_end..].trim_start().len();
            let mut out = String::new();
            let (mut from, mut copied) = (0, 0);
            while let Some((start, end, target)) = next_target(line, from) {
                from = end;
                if word == "point" && start != first {
                    continue;
                }
                let found = match target {
                    Target::Described(what) => {
                        let found = self.locate(what).await;
                        let found = found.ok_or_else(|| format!("could not find '{what}' on screen"))?;
                        self.name_ref(found.clone());
                        found
                    }
                    Target::Ref(name) => self.by_ref(name).ok_or_else(|| format!("unknown ref {name}"))?,
                };
                out.push_str(&line[copied..start]);
                out.push_str(&format!("{} {}", found.x, found.y));
                copied = end;
            }
            out.push_str(&line[copied..]);
            resolved = out;
        }
        let (width, height) = self.size();
        let parsed = parse_line(&resolved, width, height, 0, None, self.host.windows());
        let command = match parsed {
            Some(Parsed::Command(c)) => c,
            Some(Parsed::Rejected(r)) => return Err(format!("bad line '{line}': {}", r.reason)),
            None => return Err(format!("not a command: '{line}'")),
        };
        if POINTER.contains(&command.verb.as_str()) {
            let keys: &[(&str, &str)] = if command.verb == "drag" {
                &[("x1", "y1"), ("x2", "y2")]
            } else {
                &[("x", "y")]
            };
            let refs = self.refs.borrow();
            for (kx, ky) in keys {
                let (x, y) = (command.int(kx), command.int(ky));
                let near = |f: &Found| (f.x - x).abs() <= RAW_TOLERANCE_PX && (f.y - y).abs() <= RAW_TOLERANCE_PX;
                if !refs.iter().any(near) {
                    return Err(format!(
                        "'{line}': use @\"description\" or a find ref, not raw coordinates"
                    ));
                }
            }
        }
        Ok(resolved)
    }

    async fn act(&self, args: &Value) -> Result<Value, Value> {
        let lines = line_args(args)?;
        // Refused whole: running the first lines would make the model retry
        // the batch and repeat what already ran.
        if lines.len() > ACT_LINE_LIMIT {
            let error = format!("act accepts at most {ACT_LINE_LIMIT} lines. No lines ran.");
            return Ok(json!({"ok": false, "done": [], "error": error}));
        }
        let denials = self.denials.get();
        let _order = self.act_lock.lock().await;
        let mut done: Vec<String> = vec![];
        let stop = |done: &[String], error: &str| Ok(json!({"ok": false, "done": done, "error": error}));
        if self.denials.get() != denials {
            return stop(&done, QUEUED_AFTER_DENY);
        }
        // One turn for the batch: nothing else starts between two lines.
        let Some(_turn) = self.host.turn() else {
            return stop(&done, BUSY);
        };
        for line in &lines {
            if self.closed.get() {
                return stop(&done, OFF);
            }
            let resolved = match self.resolve_line(line.trim()).await {
                Ok(line) => [line],
                Err(error) => return stop(&done, &error),
            };
            let status = self
                .host
                .act(&resolved)
                .await
                .pop()
                .unwrap_or_else(|| "no result".into());
            done.push(status.clone());
            self.last_act.set(Some(self.host.now()));
            self.wake.notify_one();
            if act_failed(&status) {
                if act_denied(&status) {
                    self.denials.set(self.denials.get() + 1);
                }
                return stop(&done, &status);
            }
        }
        Ok(json!({"ok": true, "done": done}))
    }

    /// Draw lines only, through the same path as act. `@target` becomes its
    /// centre.
    async fn draw(&self, args: &Value) -> Result<Value, Value> {
        let lines = line_args(args)?;
        if lines.len() > DRAW_LINE_LIMIT {
            let error = format!("draw accepts at most {DRAW_LINE_LIMIT} lines. No lines ran.");
            return Ok(json!({"ok": false, "done": [], "error": error}));
        }
        let (width, height) = self.size();
        let mut ready = Vec::with_capacity(lines.len());
        for line in &lines {
            let mut line = line.trim().to_string();
            while let Some((start, end, target)) = next_target(&line, 0) {
                let (what, found) = match target {
                    Target::Described(what) => {
                        let found = self.locate(what).await;
                        if let Some(found) = &found {
                            self.name_ref(found.clone());
                        }
                        (what, found)
                    }
                    Target::Ref(name) => (name, self.by_ref(name)),
                };
                let found = found.ok_or_else(|| failed(format!("could not find '{what}' on screen")))?;
                line.replace_range(start..end, &format!("{} {}", found.x, found.y));
            }
            match parse_line(&line, width, height, 0, None, self.host.windows()) {
                Some(Parsed::Command(c)) if is_draw_verb(&c.verb) || c.verb == "clear" => ready.push(c.raw),
                Some(Parsed::Rejected(r)) => return Err(failed(format!("'{line}': {}", r.reason))),
                _ => return Err(failed(format!("'{line}': not a draw line"))),
            }
        }
        let denials = self.denials.get();
        let _order = self.act_lock.lock().await;
        if self.denials.get() != denials {
            return Ok(json!({"ok": false, "done": [], "error": QUEUED_AFTER_DENY}));
        }
        if self.closed.get() {
            return Ok(json!({"ok": false, "done": [], "error": OFF}));
        }
        let out = match self.host.turn() {
            Some(_turn) => self.host.act(&ready).await,
            None => vec![BUSY.into()],
        };
        if out.iter().any(|o| act_denied(o)) {
            self.denials.set(self.denials.get() + 1);
        }
        let bad = |o: &String| o.starts_with("busy") || ["denied", "error", "not drawn"].iter().any(|w| o.contains(w));
        Ok(json!({"ok": !out.iter().any(bad), "done": out}))
    }

    async fn check(&self, args: &Value) -> Result<Value, Value> {
        let question = text_arg(args, "question", "")?;
        if let Some(acted) = self.last_act.get() {
            // Look at a frame taken after the last action.
            let after = |f: &Frame| f.t > acted + 0.15;
            self.host.ring().wait_for(&after, Duration::from_millis(1200)).await;
        }
        let frame = self.host.ring().newest().ok_or_else(|| failed("no screen frame"))?;
        if self.host.held(Some(&frame)) {
            return Err(failed("no screen frame"));
        }
        let decider = self.decider.as_ref().ok_or_else(|| failed("no verifier is set up"))?;
        let q = Question {
            name: "check",
            kind: Kind::Predicate,
            instructions: "Answer the yes/no question in the text about the current screen.",
            options: vec![],
            levels: 0,
        };
        let text = if question.is_empty() {
            "Is the task done?"
        } else {
            question
        };
        let asked = decider.decide(std::slice::from_ref(&q), text, std::slice::from_ref(&frame));
        let answers = tokio::time::timeout(Duration::from_secs(8), asked)
            .await
            .map_err(|_| failed("the verifier did not answer in time"))?
            .map_err(|_| failed("the verifier could not answer"))?;
        let p = answers
            .first()
            .and_then(|a| a.probability)
            .ok_or_else(|| failed("no answer"))?;
        let answer = if p >= 0.5 { "yes" } else { "no" };
        Ok(json!({"ok": true, "answer": answer, "probability": (p * 100.0).round() / 100.0}))
    }

    fn say(&self, args: &Value) -> Result<Value, Value> {
        let text: String = text_arg(args, "text", "")?.chars().take(300).collect();
        self.host.emit("say", json!({"text": text}));
        Ok(json!({"ok": true}))
    }

    async fn task(self: &Rc<Self>, args: &Value) -> Result<Value, Value> {
        let text = text_arg(args, "text", "")?;
        match text_arg(args, "op", "status")? {
            "delegate" => {
                if text.trim().is_empty() {
                    return Err(failed("delegate needs text"));
                }
                let job = self.host.delegate(text).map_err(failed)?;
                self.watch(job.done);
                Ok(job.reply)
            }
            "add" => Ok(json!({"ok": true, "task_id": self.host.add_task(text)})),
            "stop" => {
                self.host.stop().await;
                Ok(json!({"ok": true}))
            }
            _ => Ok(json!({"ok": true, "tasks": self.host.tasks()})),
        }
    }

    /// Tell the model when a delegated job ends.
    fn watch(self: &Rc<Self>, done: BoxFuture<'static, String>) {
        let cancel = Rc::new(Cancel::default());
        let (agent, stop) = (self.clone(), cancel.clone());
        self.delegated.set(self.delegated.get() + 1);
        let handle = tokio::task::spawn_local(async move {
            let note = tokio::select! {
                biased;
                _ = stop.wait() => None,
                note = done => Some(note),
            };
            if let Some(note) = note {
                let note: String = note.chars().take(500).collect();
                if let Err(why) = agent.backend.send_text(&note).await {
                    eprintln!("live: note: {why}");
                }
            }
            agent.delegated.set(agent.delegated.get() - 1);
        });
        self.keep(Running {
            id: String::new(),
            cancel,
            handle,
        });
    }
}
