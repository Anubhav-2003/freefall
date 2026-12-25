//! A scripted planner, decider, client and screen around the real engine and
//! the real safety gate. Time is paused: every wait finishes at once.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_brain_api::*;
use freefall_engine::*;
use freefall_gate::Platform;
use freefall_safety::{Gate, GateConfig, Verdict};
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[derive(Clone)]
pub enum Step {
    Text(&'static str),
    Ms(u64),
    /// As it was sent before: offset and attempt given.
    Raw(&'static str, usize, u32),
    Fail(ProviderError),
    Truncated,
    Hang,
}
pub use Step::*;

/// Replays one reply per request; the last one again when it runs out.
pub struct Planner {
    pub replies: RefCell<VecDeque<Vec<Step>>>,
    pub requests: RefCell<Vec<Request>>,
    /// Streams whose reader is gone before their end.
    pub closed: Arc<Mutex<u32>>,
}

struct Closed(Arc<Mutex<u32>>, bool);
impl Drop for Closed {
    fn drop(&mut self) {
        if !self.1 {
            *self.0.lock().unwrap() += 1;
        }
    }
}

impl Provider for Planner {
    fn name(&self) -> &str {
        "fake:script"
    }
    fn stream(&self, req: Request) -> ReplyStream {
        self.requests.borrow_mut().push(req);
        let mut replies = self.replies.borrow_mut();
        let steps = if replies.len() > 1 {
            replies.pop_front().unwrap()
        } else {
            replies[0].clone()
        };
        let (tx, rx) = mpsc::channel(64);
        let timing = Arc::new(Mutex::new(StreamTiming::default()));
        let (marks, closed) = (timing.clone(), self.closed.clone());
        let task = tokio::spawn(async move {
            let mut end = Closed(closed, false);
            let mut offset = 0;
            for s in steps {
                let item = match s {
                    Text(t) => {
                        let at = offset;
                        offset += t.chars().count();
                        Ok(Delta {
                            text: t.into(),
                            offset: at,
                            attempt: 0,
                        })
                    }
                    Raw(t, offset, attempt) => Ok(Delta {
                        text: t.into(),
                        offset,
                        attempt,
                    }),
                    Ms(ms) => {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        continue;
                    }
                    Fail(e) => Err(e),
                    Truncated => {
                        marks.lock().unwrap().truncated = true;
                        continue;
                    }
                    Hang => std::future::pending().await,
                };
                if tx.send(item).await.is_err() {
                    return;
                }
            }
            end.1 = true;
        });
        ReplyStream {
            rx,
            timing,
            task: Some(task),
        }
    }
}

type Answers = dyn FnMut(&str) -> ExecResult;
type Judge = dyn Fn(&str, &str) -> Option<f64>;

/// Answers each question with `judge(name, text)`; None: unavailable.
pub struct Judges {
    pub judge: RefCell<Box<Judge>>,
    pub asked: RefCell<Vec<(f64, String, String)>>,
    pub ms: Cell<u64>,
    pub clock: SessionClock,
}
impl Decider for Judges {
    fn name(&self) -> &str {
        "fake"
    }
    fn decide<'a>(
        &'a self,
        qs: &'a [Question],
        text: &'a str,
        _: &'a [Arc<Frame>],
    ) -> BoxFuture<'a, Result<Vec<Answer>, DecideError>> {
        Box::pin(async move {
            for q in qs {
                self.asked
                    .borrow_mut()
                    .push((self.clock.now(), q.name.into(), text.into()));
            }
            tokio::time::sleep(Duration::from_millis(self.ms.get())).await;
            let mut out = vec![];
            for q in qs {
                let p = (self.judge.borrow())(q.name, text)
                    .ok_or_else(|| DecideError::Unavailable("HTTP 503 from fake".into()))?;
                out.push(Answer {
                    name: q.name.into(),
                    probability: Some(p),
                    score: Some(p * f64::from(q.levels.max(2) - 1)),
                    ..Answer::default()
                });
            }
            Ok(out)
        })
    }
}

/// The client: runs lines, shows a new frame after each one that acts.
pub struct Client {
    pub ring: Rc<FrameRing>,
    pub clock: SessionClock,
    pub ran: RefCell<Vec<(f64, String)>>,
    /// The verdict each line came with.
    pub verdicts: RefCell<Vec<Verdict>>,
    pub answer: RefCell<Box<Answers>>,
    pub ms: Cell<u64>,
    /// The screen changes after an acting line.
    pub moves: Cell<bool>,
    pub released: Cell<u32>,
    pub posted_releases: Cell<u32>,
    pub held_frames: RefCell<Option<String>>,
    pub front: RefCell<Option<String>>,
    pub feed: ElementFeed,
}

impl Client {
    pub fn lines(&self) -> Vec<String> {
        self.ran.borrow().iter().map(|(_, l)| l.clone()).collect()
    }
    /// A changed frame, with its element table when the client sends any.
    pub fn show(&self) {
        let n = self.ring.newest().map_or(0, |f| f.seq) + 1;
        let frame = Frame {
            jpeg: Arc::from(n.to_be_bytes().as_slice()),
            width: 1000,
            height: 800,
            t: self.clock.now(),
            ..Frame::default()
        };
        self.ring.push(frame, None);
        self.ring.update_meta(n, |_| {});
        self.feed
            .receive(
                json!({"unchanged": true, "table": "t", "frame_seq": n, "frame": [1000, 800]})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
    }
    pub fn elements(&self, els: Value) {
        let table = json!({"table": "t", "frame_seq": 1, "frame": [1000, 800], "elements": els});
        self.feed.receive(table.as_object().unwrap()).unwrap();
    }
}

impl Sink for Client {
    fn execute<'a>(&'a self, call: Call<'a>) -> BoxFuture<'a, ExecResult> {
        Box::pin(async move {
            if (call.stopping)() {
                return ExecResult::not_sent(STOPPED_BEFORE_SEND);
            }
            self.ran.borrow_mut().push((self.clock.now(), call.cmd.raw.clone()));
            self.verdicts.borrow_mut().push(call.verdict.clone());
            tokio::time::sleep(Duration::from_millis(self.ms.get())).await;
            let mut res = (self.answer.borrow_mut())(&call.cmd.raw);
            res.posted_t = Some(self.clock.now());
            let still = ["say", "done", "wait", "note", "inspect", "move"];
            if res.error.is_none() && self.moves.get() && !still.contains(&call.cmd.verb.as_str()) {
                tokio::time::sleep(Duration::from_millis(1)).await;
                self.show();
            }
            res
        })
    }
    fn post_release(&self, _: u64, _: &Arc<Frame>) {
        self.posted_releases.set(self.posted_releases.get() + 1);
    }
    fn release_all(&self) {
        self.released.set(self.released.get() + 1);
    }
    fn held(&self) -> String {
        "none".into()
    }
}

impl ClientState for Client {
    fn frontmost_app(&self) -> Option<String> {
        self.front.borrow().clone()
    }
    fn frames_held(&self) -> Option<String> {
        self.held_frames.borrow().clone()
    }
    fn elements(&self) -> Option<&ElementFeed> {
        self.feed.reads_tables().then_some(&self.feed)
    }
}

#[derive(Default)]
pub struct Log(pub RefCell<Vec<(&'static str, Value)>>);
impl Events for Log {
    fn wants_log(&self) -> bool {
        true
    }
    fn log(&self, kind: &'static str, fields: Value) {
        self.0.borrow_mut().push((kind, fields));
    }
}

/// How the user answers a confirmation: None never answers.
pub type User = Rc<RefCell<Box<dyn FnMut(&str) -> Option<bool>>>>;

pub struct World {
    pub engine: Rc<Engine>,
    pub planner: Rc<Planner>,
    pub judges: Rc<Judges>,
    pub client: Rc<Client>,
    pub gate: Rc<Gate>,
    pub log: Rc<Log>,
    pub user: User,
    /// What the user was asked: (line, reason).
    pub questions: Rc<RefCell<Vec<(String, String)>>>,
}

pub fn config(mode: Mode) -> BrainConfig {
    BrainConfig {
        early_done_threshold: None,
        replan_check: Some(false),
        ..BrainConfig::new(mode, Platform::Macos)
    }
}

impl World {
    pub fn new(cfg: BrainConfig, replies: Vec<Vec<Step>>) -> World {
        let clock = SessionClock::default();
        let ring = Rc::new(FrameRing::default());
        let planner = Rc::new(Planner {
            replies: RefCell::new(replies.into()),
            requests: RefCell::default(),
            closed: Arc::default(),
        });
        let judges = Rc::new(Judges {
            judge: RefCell::new(Box::new(|q, _| Some(if q == "step_done" { 0.95 } else { 0.0 }))),
            asked: RefCell::default(),
            ms: Cell::new(0),
            clock,
        });
        let client = Rc::new(Client {
            ring: ring.clone(),
            clock,
            ran: RefCell::default(),
            verdicts: RefCell::default(),
            answer: RefCell::new(Box::new(|_| ExecResult::ok())),
            ms: Cell::new(0),
            moves: Cell::new(true),
            released: Cell::new(0),
            posted_releases: Cell::new(0),
            held_frames: RefCell::default(),
            front: RefCell::default(),
            feed: ElementFeed::default(),
        });
        client.show();
        let user: User = Rc::new(RefCell::new(Box::new(|_| Some(false))));
        let questions: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
        let (u, asked) = (user.clone(), questions.clone());
        let decider: Rc<dyn Decider> = judges.clone();
        let gate = Gate::new(
            GateConfig {
                platform: cfg.platform,
                threshold: 0.5,
                timeout_s: 5.0,
                mode: "mutating".into(),
                levels: 5,
                live: cfg.mode != Mode::DryRun,
                confirmations: true,
                fast_path: true,
                ease: false,
                confirm: Some(Rc::new(move |c, v| {
                    asked.borrow_mut().push((c.raw.clone(), v.reason.clone()));
                    let said = (u.borrow_mut())(&c.raw);
                    Box::pin(async move {
                        match said {
                            Some(yes) => yes,
                            None => std::future::pending().await,
                        }
                    })
                })),
            },
            Some(decider.clone()),
            Rc::default(),
        );
        let log = Rc::new(Log::default());
        let engine = Rc::new(Engine::new(
            cfg,
            Deps {
                provider: planner.clone(),
                decider: Some(decider),
                gate: gate.clone(),
                frames: ring,
                sink: client.clone(),
                client: client.clone(),
                events: log.clone(),
                tasks: Rc::default(),
                session: Rc::default(),
                clock,
                app_notes: None,
                imaging: None,
            },
        ));
        World {
            engine,
            planner,
            judges,
            client,
            gate,
            log,
            user,
            questions,
        }
    }

    pub fn judge(&self, f: impl Fn(&str, &str) -> Option<f64> + 'static) {
        *self.judges.judge.borrow_mut() = Box::new(f);
    }
    pub fn answer(&self, f: impl FnMut(&str) -> ExecResult + 'static) {
        *self.client.answer.borrow_mut() = Box::new(f);
    }
    pub fn user_says(&self, f: impl FnMut(&str) -> Option<bool> + 'static) {
        *self.user.borrow_mut() = Box::new(f);
    }
    /// The user message of request `i` (from 0).
    pub fn context(&self, i: usize) -> String {
        self.planner.requests.borrow()[i].messages[1].content.clone()
    }
    pub fn turns(&self) -> usize {
        self.planner.requests.borrow().len()
    }
    pub async fn at(&self, ms: u64) {
        let now = self.client.clock.now() * 1000.0;
        tokio::time::sleep(Duration::from_millis(ms.saturating_sub(now as u64))).await;
    }
}

/// Run a scenario on a current-thread runtime with paused time.
pub fn play(f: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(tokio::task::LocalSet::new().run_until(f));
}
