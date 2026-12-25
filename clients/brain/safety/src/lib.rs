//! The screen-aware half of the safety gate. `freefall-gate` holds the pure
//! text and key rules; this crate adds what `freefall/safety/gate.py` does
//! with the screen: always-ask targets, the risk question, floors, the typed
//! line and the ordered verdict. The Python gate is the reference.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use freefall_brain_api::{BoxFuture, Decider, Frame};
use freefall_gate::{Action, Platform};
use freefall_lines::Command;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub action: Action,
    pub reason: String,
    /// Normalized 0..1.
    pub risk: Option<f64>,
    pub decision_ms: Option<f64>,
    pub backend: String,
    /// Allowed by the fast path, without a decider call.
    pub fast: bool,
    /// Asks even with confirmations off.
    pub force: bool,
    /// The user said yes to this line.
    pub confirmed: bool,
}

/// Asks the user; false on no, on a timeout and on any failure.
pub type Confirm = Rc<dyn Fn(Command, Verdict) -> BoxFuture<'static, bool>>;

pub struct GateConfig {
    pub platform: Platform,
    pub threshold: f64,
    pub timeout_s: f64,
    /// `mutating`, `all` or `off`, as in Python.
    pub mode: String,
    pub levels: u32,
    pub live: bool,
    pub confirmations: bool,
    pub fast_path: bool,
    pub confirm: Option<Confirm>,
}

/// What is typed since the last Return. Shared by every gate of a session.
#[derive(Debug, Default)]
pub struct TypedLine {
    pub text: String,
    pub overflow: bool,
}

/// What the loop knows about where a line lands (`SafetyGate.assess`).
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub under: String,
    pub targets: Vec<Value>,
    pub held: Vec<String>,
    pub allow_fast: bool,
    pub app: Option<String>,
    pub screen: Vec<Value>,
    pub blind: String,
}

pub struct Gate {
    pub cfg: GateConfig,
    pub decider: Option<Rc<dyn Decider>>,
    pub line: Rc<RefCell<TypedLine>>,
    /// Keys and buttons held by lines that ran.
    pub held: RefCell<std::collections::BTreeSet<String>>,
    /// Direct commands with no task text behind them are running.
    pub untasked: std::cell::Cell<bool>,
}

impl Gate {
    pub fn new(cfg: GateConfig, decider: Option<Rc<dyn Decider>>, line: Rc<RefCell<TypedLine>>) -> Rc<Gate> {
        Rc::new(Gate {
            cfg,
            decider,
            line,
            held: Default::default(),
            untasked: Default::default(),
        })
    }
    /// Rules plus risk score, no user interaction; safe to run concurrently.
    pub async fn assess(&self, _cmd: &Command, _frame: Option<&Arc<Frame>>, _context: &str, _plan: &Plan) -> Verdict {
        todo!("safety")
    }
    /// In command order: re-check, ask the user, update held keys and the typed line.
    pub async fn finalize(&self, _cmd: &Command, _v: Verdict) -> Verdict {
        todo!("safety")
    }
    /// Ask the risk question for a line the planner has not written yet.
    pub fn prefetch_risk(self: &Rc<Self>, _cmd: &Command, _frame: Option<Arc<Frame>>, _context: &str, _plan: &Plan) {
        todo!("safety")
    }
    pub fn drop_prefetched(&self) {}
}
