//! The engine and its entry points for the host.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::rc::Rc;

use freefall_lines::Command;
use freefall_pycompat::text::{repr, strip};
use freefall_safety::Verdict;
use serde_json::json;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::config::BrainConfig;
use crate::deps::Deps;
use crate::settle::Waiter;
use crate::signals::{Signals, until};
use crate::state::{Env, Hint, Planned, State, Timing};

/// A spawned task that ends with its owner.
pub(crate) struct Owned<T>(JoinHandle<T>);

impl<T: 'static> Owned<T> {
    pub fn spawn(f: impl Future<Output = T> + 'static) -> Owned<T> {
        Owned(tokio::task::spawn_local(f))
    }
    /// None when the task panicked.
    pub async fn join(&mut self) -> Option<T> {
        (&mut self.0).await.ok()
    }
}
impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) enum Assessment {
    /// Nobody assessed the line yet: the dispatcher does, in order.
    None,
    /// Running while the model still writes.
    Task(Owned<Verdict>),
    /// The engine's own line, which skips the gate's checks.
    Given(Verdict),
}

/// One line on its way through the dispatcher.
pub(crate) struct Line {
    pub cmd: Rc<Command>,
    pub timing: Timing,
    pub planned: Option<Planned>,
    pub assessment: Assessment,
}

/// The lines of one reply, in order.
#[derive(Default)]
pub(crate) struct Queue {
    lines: RefCell<VecDeque<Line>>,
    /// The reply ended: no line follows.
    closed: Cell<bool>,
    notify: Notify,
}

impl Queue {
    pub fn push(&self, line: Line) {
        self.lines.borrow_mut().push_back(line);
        self.notify.notify_waiters();
    }
    pub fn close(&self) {
        self.closed.set(true);
        self.notify.notify_waiters();
    }
    pub async fn next(&self) -> Option<Line> {
        until(&self.notify, || match self.lines.borrow_mut().pop_front() {
            Some(l) => Some(Some(l)),
            None => self.closed.get().then_some(None),
        })
        .await
    }
}

/// The lines still to run after the one dispatching now.
#[derive(Default)]
pub(crate) enum After {
    /// The reply still streams, or nothing runs.
    #[default]
    Unknown,
    Reply(Rc<Queue>),
    Batch(Vec<Command>),
}

/// One planner. Each task (and each direct command batch) gets its own; what
/// outlives it is in [`crate::Session`]. Everything runs on the current
/// thread and needs a `tokio::task::LocalSet`.
pub struct Engine {
    pub(crate) env: Env,
    pub(crate) st: RefCell<State>,
    pub(crate) signals: Signals,
    pub(crate) after: RefCell<After>,
    /// App-response clocks: they outlive their turn.
    pub(crate) watchers: RefCell<Vec<Owned<()>>>,
    /// Letting go of held input: a stop does not keep these lines back.
    pub(crate) releasing: Cell<bool>,
    /// The move back is out and has not finished.
    pub(crate) moving_back: Cell<bool>,
}

impl Engine {
    pub fn new(cfg: BrainConfig, deps: Deps) -> Engine {
        Engine {
            env: Env { cfg, deps },
            st: RefCell::default(),
            signals: Signals::default(),
            after: RefCell::default(),
            watchers: RefCell::default(),
            releasing: Cell::new(false),
            moving_back: Cell::new(false),
        }
    }

    /// End the run (Esc twice): the model request closes at once, no further
    /// line is sent, and held input is let go.
    pub fn stop(&self, reason: &str) {
        self.signals.stop(reason);
    }
    pub fn stopped(&self) -> bool {
        self.signals.stopped()
    }

    /// Drop the rest of this turn and plan again. A reason that starts with
    /// "user" is a takeover.
    pub fn interrupt(&self, reason: &str) {
        self.signals.interrupt(reason);
        self.env.log("interrupt", || json!({"reason": reason}));
    }

    /// The task text came from a transcript that is not final yet.
    pub fn task_is_partial(&self) {
        self.st.borrow_mut().task_from_partial = true;
    }
    /// A final transcript. A task that started from a partial one takes it.
    pub fn add_utterance(&self, text: &str) {
        let mut s = self.st.borrow_mut();
        s.transcript.push(text.into());
        if s.task_from_partial && !s.task.is_empty() {
            s.task_from_partial = false;
            if strip(text) != strip(&s.task) {
                s.feedback
                    .push(format!("The user finished speaking; full request: {}", repr(text)));
                s.task = text.into();
            }
        }
    }
    /// A line for every turn's context. `private`: kept out of the run log.
    pub fn add_hint(&self, text: &str, private: bool) {
        self.st.borrow_mut().hints.push(Hint {
            text: text.into(),
            private,
        });
    }

    /// The client reported something about the drawings (`draw.event`).
    pub fn draw_event(&self, kind: &str, ids: &[String], by: &str) {
        let mut s = self.st.borrow_mut();
        match kind {
            "cleared" => s.draw_budget.cleared(),
            "dismissed" => s.draw_budget.dismissed(ids),
            _ => {}
        }
        let line = draw_feedback(kind, ids, by);
        if !s.feedback.contains(&line) {
            s.feedback.push(line);
        }
    }

    /// The sends an earlier engine ran (a routine that hands off to the
    /// planner) count as sent in an earlier turn.
    pub fn carry_sends(&self, earlier: &Engine) {
        let before = earlier
            .st
            .borrow()
            .sent
            .iter()
            .map(|(_, k)| (0, k.clone()))
            .collect::<Vec<_>>();
        self.st.borrow_mut().sent.splice(0..0, before);
    }

    /// Every line so far with its outcome, as the planner reads it.
    pub fn confirmed(&self) -> Vec<String> {
        self.st.borrow().confirmed.iter().map(|c| c.line.clone()).collect()
    }
    /// `say` and `answer` texts, in order.
    pub fn said(&self) -> Vec<String> {
        self.st.borrow().said.clone()
    }

    /// A stop or an interrupt is in force, outside the lines that let go.
    pub(crate) fn stopping(&self) -> bool {
        (self.signals.stopped() || self.signals.interrupted()) && !self.releasing.get()
    }

    pub(crate) fn waiter(&self) -> Waiter<'_> {
        Waiter {
            frames: &*self.env.deps.frames,
            client: &*self.env.deps.client,
            clock: self.env.deps.clock,
            signals: &self.signals,
        }
    }

    /// The lines after the one dispatching, or None while they are unknown.
    pub(crate) fn lines_after(&self) -> Option<Vec<Command>> {
        match &*self.after.borrow() {
            After::Unknown => None,
            After::Batch(lines) => Some(lines.clone()),
            After::Reply(q) => q
                .closed
                .get()
                .then(|| q.lines.borrow().iter().map(|l| (*l.cmd).clone()).collect()),
        }
    }
}

/// One planner feedback line for a `draw.event`.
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
        "moved" => {
            format!("{names} moved with its window or element: the screen changed, look again before clicking.")
        }
        "paused" => {
            "The user paused drawing: draw lines are not shown until they turn it back on. Answer with say.".into()
        }
        "resumed" => "Drawing is back on.".into(),
        kind => format!("drawing event {kind}"),
    }
}
