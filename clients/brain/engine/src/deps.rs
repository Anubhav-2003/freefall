//! What the engine needs from its host. Every trait is object safe and lives
//! on the one runtime thread; none is called with an engine borrow held.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use freefall_brain_api::{BoxFuture, Decider, Frame, Provider};
use freefall_lines::Command;
use freefall_safety::{Gate, Verdict};
use serde_json::Value;

use crate::app_notes::AppNotes;
use crate::clock::{ActionTiming, SessionClock};
use crate::frames::FrameSource;
use crate::table::ElementFeed;
use crate::tasks::TaskGraph;

/// The sink saw a stop before it posted the line: it was never sent.
pub const STOPPED_BEFORE_SEND: &str = "stopped_before_send";
/// The line went out and no answer came back in time: it may have run.
pub const NO_ACKNOWLEDGEMENT: &str = "sent_without_acknowledgement";
/// The screen changed under the line's point: nothing was posted.
pub const STALE_TARGET: &str = "stale_target";

/// One line on its way to the client.
pub struct Call<'a> {
    pub cmd: &'a Command,
    /// The frame the line was planned on.
    pub frame: &'a Arc<Frame>,
    /// `verdict.fast`: send with `ax_only`. `verdict.confirmed`: the user
    /// said yes, send with `confirmed`.
    pub verdict: &'a Verdict,
    /// The command id is `c_{serial:012}`.
    pub serial: u64,
    /// Ask again right before posting: true means post nothing and return
    /// [`STOPPED_BEFORE_SEND`].
    pub stopping: &'a dyn Fn() -> bool,
    /// The line lets go of held input: neither a stop nor a frame hold may
    /// keep it back.
    pub releasing: bool,
}

/// What became of a line.
#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub error: Option<String>,
    /// It went to the client (or ran here): it can no longer be withdrawn.
    pub sent: bool,
    /// Session clock. None: now.
    pub posted_t: Option<f64>,
    /// The client's own clock (the acknowledgement's `at`).
    pub posted_client_t: Option<f64>,
    /// Drive: the app an `open` brought forward, as the system names it.
    pub opened_app: Option<String>,
    /// What an `open` opened: app, folder, url or draft.
    pub opened_kind: Option<String>,
    /// Dry-run: input events were planned, not posted.
    pub simulated: bool,
}

impl ExecResult {
    pub fn ok() -> ExecResult {
        ExecResult {
            sent: true,
            ..ExecResult::default()
        }
    }
    /// The client refused it or it failed there.
    pub fn failed(error: impl Into<String>) -> ExecResult {
        ExecResult {
            error: Some(error.into()),
            ..ExecResult::ok()
        }
    }
    pub fn not_sent(error: impl Into<String>) -> ExecResult {
        ExecResult {
            error: Some(error.into()),
            ..ExecResult::default()
        }
    }
}

pub trait Sink {
    /// Run one approved line and wait for its acknowledgement. Dropping the
    /// future gives up on the answer, not on a line already sent.
    fn execute<'a>(&'a self, call: Call<'a>) -> BoxFuture<'a, ExecResult>;
    /// Send `release mouse` without waiting: the move back before it stalled,
    /// and the client runs lines in order.
    fn post_release(&self, serial: u64, frame: &Arc<Frame>);
    /// Let go of everything held, now, taking a held button back to where it
    /// went down first. Also called when a run's future is dropped.
    fn release_all(&self);
    /// Held keys and button as the prompt shows them ("cmd, mouse:left"), or
    /// "none".
    fn held(&self) -> String;
}

/// The client's last `client.state` and the hold on its pictures.
pub trait ClientState {
    /// None in Private mode when another app is in front, or before the first
    /// report.
    fn frontmost_app(&self) -> Option<String> {
        None
    }
    fn frontmost_bundle(&self) -> Option<String> {
        None
    }
    /// `ax_focus` as sent, and when that report arrived (session clock).
    fn focus(&self) -> Option<(Value, f64)> {
        None
    }
    /// Keys the client says are down. None: a report nobody can read, which
    /// counts as every modifier held.
    fn held(&self) -> Option<Vec<String>> {
        Some(vec![])
    }
    /// Why the client sends no pictures now. The host calls
    /// [`crate::FrameRing::notify`] when this changes.
    fn frames_held(&self) -> Option<String> {
        None
    }
    /// The frame arrived after the last hold ended.
    fn frame_ready(&self, _frame: &Frame) -> bool {
        true
    }
    /// The session's element tables; None when it sends none.
    fn elements(&self) -> Option<&ElementFeed> {
        None
    }
}

/// What the host shows and logs. Called on the engine's own thread, often
/// between two lines: return quickly.
pub trait Events {
    /// False: run-log entries are not even built.
    fn wants_log(&self) -> bool {
        false
    }
    /// A run-log entry. Typed text is already replaced by its length.
    fn log(&self, _kind: &'static str, _fields: Value) {}
    /// `computer.safety.started`: the gate looks at a line; `target` is where
    /// it will act.
    fn safety_started(&self, _serial: u64, _target: Option<(i64, i64)>, _frame: &Frame) {}
    /// `computer.safety.finished`: allow, confirm (the user is asked next) or
    /// deny.
    fn safety_finished(&self, _serial: u64, _verdict: &Verdict) {}
    /// A line that showed its target never went out: take the preview back.
    fn withdrawn(&self, _serial: u64) {}
    /// `clock.report`; again for a line whose app response came later.
    fn clocks(&self, _timing: &ActionTiming) {}
    /// Tasks or notes changed.
    fn tasks_changed(&self) {}
    /// An acting line ran, with the element under its point (recordings).
    fn ran(&self, _cmd: &Command, _hit: Option<&Value>) {}
}

/// An `Events` that drops everything.
pub struct NoEvents;
impl Events for NoEvents {}

/// Crops a frame for `inspect` (the engine itself never decodes a JPEG).
pub trait Imaging {
    /// Pixels `left..right`, `top..bottom` as a JPEG, enlarged up to 4x while
    /// its longer side stays within 640. Label and time are the engine's.
    fn crop(&self, frame: &Frame, rect: [i64; 4]) -> Result<Frame, String>;
}

/// What outlives one engine: each task and each direct command gets a new
/// engine, and the client's reports may predate any of them.
#[derive(Debug)]
pub struct Session {
    /// The last command id given out.
    pub serial: Cell<u64>,
    /// When (session clock) and which line last moved keyboard focus.
    pub(crate) focus_moved: Cell<(f64, u64)>,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            serial: Cell::new(0),
            focus_moved: Cell::new((f64::NEG_INFINITY, 0)),
        }
    }
}

impl Session {
    pub(crate) fn next(&self) -> u64 {
        self.serial.set(self.serial.get() + 1);
        self.serial.get()
    }
}

pub struct Deps {
    pub provider: Rc<dyn Provider>,
    pub decider: Option<Rc<dyn Decider>>,
    pub gate: Rc<Gate>,
    pub frames: Rc<dyn FrameSource>,
    pub sink: Rc<dyn Sink>,
    pub client: Rc<dyn ClientState>,
    pub events: Rc<dyn Events>,
    pub tasks: Rc<TaskGraph>,
    pub session: Rc<Session>,
    pub clock: SessionClock,
    /// The user's per-app notes. None: none are sent.
    pub app_notes: Option<AppNotes>,
    /// None: `inspect` zooms fail with feedback.
    pub imaging: Option<Rc<dyn Imaging>>,
}
