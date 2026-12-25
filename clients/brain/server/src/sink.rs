//! The engine's view of one session: the acknowledging client (`WireSink`),
//! what the client reported, what it is shown, and the question it is asked
//! (`server/dispatch.py`).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{BoxFuture, Frame};
use freefall_engine::{ActionTiming, ElementFeed, FrameSource, STALE_TARGET, describe_command, target};
use freefall_engine::{
    Call, ClientState, Events as EngineEvents, ExecResult, NO_ACKNOWLEDGEMENT, STOPPED_BEFORE_SEND, Sink,
};
use freefall_gate::Action;
use freefall_gate::Platform;
use freefall_lines::Command;
use freefall_lines::keys::normalize_key;
use freefall_safety::{Confirm, Verdict};
use serde_json::{Value, json};

use crate::imaging::{self, Rgb};
use crate::session::Session;

const CONFIRM_S: u64 = 60;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const CLIPBOARD_NOTICE: &str = "I copied a picture to your clipboard. It replaced what you had copied before.";
const OPEN_KINDS: [&str; 4] = ["app", "folder", "url", "draft"];
const MUTATING: [&str; 13] = [
    "move", "click", "double", "drag", "scroll", "type", "press", "hold", "release", "open", "copy", "el_press",
    "el_type",
];

const ELEMENT_VERBS: [&str; 3] = ["el_press", "el_type", "el_focus"];

fn display(frame: &Frame) -> Value {
    frame.meta.get("display").cloned().unwrap_or(json!(0))
}

fn point_on(at: (i64, i64), frame: &Frame) -> Value {
    json!({"x": at.0, "y": at.1, "display": display(frame)})
}

/// Whether the screen changed under the line's point since it was planned.
fn stale(cmd: &Command, frame: &Arc<Frame>, latest: &Arc<Frame>, now: f64) -> bool {
    if ELEMENT_VERBS.contains(&cmd.verb.as_str()) || cmd.verb == "inspect" {
        return false;
    }
    let Some((x, y)) = target(cmd) else {
        return false;
    };
    if Arc::ptr_eq(frame, latest) || now - frame.t <= 1.5 {
        return false;
    }
    let shape = |f: &Frame| (f.width, f.height, f.meta.get("display").cloned());
    if shape(frame) != shape(latest) {
        return true;
    }
    if frame.jpeg == latest.jpeg {
        return false;
    }
    let other = |k: &str, or: i64| cmd.args.get(k).and_then(Value::as_i64).unwrap_or(or);
    let (u, v) = (other("x2", x), other("y2", y));
    let area = [x.min(u) - 8, y.min(v) - 8, x.max(u) + 9, y.max(v) + 9];
    let pixels = |f: &Frame| Rgb::decode(&f.jpeg).ok().and_then(|p| p.crop(area)).map(|p| p.pixels);
    // What cannot be compared counts as changed.
    match (pixels(frame), pixels(latest)) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

/// Standard base64.
fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub(crate) struct Wire {
    s: Rc<Session>,
    /// A scripted planner drives this sink: its lines never leave dry-run.
    scripted: bool,
    clipboard_said: Cell<bool>,
}

impl Wire {
    pub fn new(s: Rc<Session>, scripted: bool) -> Wire {
        Wire {
            s,
            scripted,
            clipboard_said: Cell::new(false),
        }
    }

    async fn run(&self, call: Call<'_>) -> ExecResult {
        let s = &self.s;
        let cmd = call.cmd;
        let verb = cmd.verb.as_str();
        let mode = s.st.borrow().mode.clone();
        if self.scripted && !s.scripted_ok(&mode) {
            return ExecResult::not_sent("dry_run_only");
        }
        if mode == "guide" && MUTATING.contains(&verb) {
            // The engine refuses these first; this holds if it ever did not.
            return ExecResult::not_sent("guide_mode: Guide never acts");
        }
        let text = |k: &str| cmd.args.get(k).and_then(Value::as_str).unwrap_or("");
        if verb == "say" {
            s.emit("say", json!({"text": text("text")}));
        }
        if verb == "task" {
            s.publish_tasks();
        }
        if s.validate_mode(&mode).is_err() {
            return ExecResult::not_sent("mode_unavailable");
        }
        let Some(latest) = s.ring.newest() else {
            return ExecResult::not_sent(STALE_TARGET);
        };
        if stale(cmd, call.frame, &latest, s.clock.now()) {
            return ExecResult::not_sent(STALE_TARGET);
        }
        if verb == "inspect" {
            s.emit(
                "ink.draw",
                json!({"shape": "rect", "params": cmd.args, "color": "#4285ff", "ttl_ms": 1200}),
            );
        }
        let cmd_id = format!("c_{:012}", call.serial);
        let seq = call.frame.seq;
        let mut item = json!({"cmd_id": cmd_id, "line": cmd.raw, "seq": seq, "frame_seq": seq, "mode": mode});
        if let Some(at) = target(cmd) {
            item["target"] = point_on(at, call.frame);
        }
        if verb == "copy" {
            // Cut from the frame the model looked at.
            let rect = ["x", "y", "w", "h"].map(|k| cmd.int(k));
            let Some((png, width, height)) = imaging::crop_png(call.frame, rect) else {
                return ExecResult::not_sent("bad_command: nothing to copy in that region");
            };
            item["image"] = json!({"png": base64(&png), "width": width, "height": height});
        }
        if ELEMENT_VERBS.contains(&verb) {
            let Some(table) = cmd.args.get("table").filter(|t| !t.is_null()) else {
                return ExecResult::not_sent("no element table");
            };
            item["element"] = json!({"table": table, "n": cmd.args.get("el")});
            if call.verdict.fast {
                item["ax_only"] = true.into();
            }
        }
        if call.verdict.confirmed {
            item["confirmed"] = true.into();
        }
        s.label("Working");
        if (call.stopping)() {
            return ExecResult::not_sent(STOPPED_BEFORE_SEND);
        }
        if verb != "release" && !call.releasing && s.frame_hold(Some(call.frame)).is_some() {
            return ExecResult::not_sent(s.held_message());
        }
        let data = json!({"cmds": [item]});
        let Some(reply) = s.request(&cmd_id, "computer.commands", COMMAND_TIMEOUT, data).await else {
            // It may have run.
            return ExecResult {
                error: Some(NO_ACKNOWLEDGEMENT.into()),
                ..ExecResult::ok()
            };
        };
        if reply.get("ok") != Some(&Value::Bool(true)) {
            let error = reply.get("error").and_then(Value::as_str).filter(|e| !e.is_empty());
            return ExecResult::failed(error.unwrap_or("refused by the app"));
        }
        if verb == "copy" && mode != "dry-run" && !self.clipboard_said.replace(true) {
            s.emit("say", json!({"text": CLIPBOARD_NOTICE}));
        }
        if verb == "scroll" {
            s.st.borrow_mut().last_scroll = Some((s.clock.now(), cmd.int("dx"), cmd.int("dy")));
        }
        let mut result = ExecResult {
            posted_t: Some(s.clock.now()),
            posted_client_t: reply.get("at").and_then(Value::as_f64).filter(|a| a.is_finite()),
            ..ExecResult::ok()
        };
        let observed = |k: &str| reply.get("observed").and_then(|o| o.get(k)).and_then(Value::as_str);
        if verb == "open" {
            result.opened_kind = observed("open").filter(|k| OPEN_KINDS.contains(k)).map(String::from);
            if mode == "drive" {
                result.opened_app = observed("opened_app")
                    .filter(|a| freefall_pycompat::text::is_printable(a) && a.chars().count() <= 256)
                    .map(String::from);
            }
        }
        result
    }
}

impl Sink for Wire {
    fn execute<'a>(&'a self, call: Call<'a>) -> BoxFuture<'a, ExecResult> {
        Box::pin(self.run(call))
    }

    fn post_release(&self, serial: u64, frame: &Arc<Frame>) {
        let item = json!({
            "cmd_id": format!("c_{serial:012}"), "line": "release mouse",
            "seq": frame.seq, "frame_seq": frame.seq, "mode": self.s.st.borrow().mode,
        });
        self.s.emit("computer.commands", json!({"cmds": [item]}));
    }

    /// The client holds the input and lets go of it itself on a stop.
    fn release_all(&self) {}

    fn held(&self) -> String {
        let st = self.s.st.borrow();
        let windows = st.platform.unwrap_or_else(Platform::host) == Platform::Windows;
        let mut keys: Vec<String> = vec![];
        let mut button = None;
        for name in st.client.get("held").and_then(Value::as_array).into_iter().flatten() {
            let name = name.as_str().unwrap_or("").trim().to_lowercase();
            if let Some(b) = name.strip_prefix("mouse") {
                let b = b.trim_start_matches('_');
                button = Some(if b.is_empty() { "left" } else { b }.to_string());
            } else if let Some(key) = normalize_key(&name, windows)
                && !keys.contains(&key)
            {
                keys.push(key);
            }
        }
        keys.extend(button.map(|b| format!("mouse:{b}")));
        if keys.is_empty() {
            "none".into()
        } else {
            keys.join(", ")
        }
    }
}

pub(crate) struct Client(pub Rc<Session>);

impl ClientState for Client {
    fn frontmost_app(&self) -> Option<String> {
        self.0
            .st
            .borrow()
            .client
            .get("frontmost_app")?
            .as_str()
            .map(String::from)
    }
    fn frontmost_bundle(&self) -> Option<String> {
        self.0
            .st
            .borrow()
            .client
            .get("frontmost_bundle")?
            .as_str()
            .map(String::from)
    }
    fn focus(&self) -> Option<(Value, f64)> {
        let st = self.0.st.borrow();
        Some((st.client.get("ax_focus")?.clone(), st.client_t))
    }
    fn held(&self) -> Option<Vec<String>> {
        match self.0.st.borrow().client.get("held") {
            None | Some(Value::Null) => Some(vec![]),
            Some(v) => v.as_array()?.iter().map(|k| k.as_str().map(String::from)).collect(),
        }
    }
    fn frames_held(&self) -> Option<String> {
        self.0.st.borrow().frames_held.as_ref().map(|h| h.0.clone())
    }
    fn frame_ready(&self, frame: &Frame) -> bool {
        self.0.frame_ready(frame)
    }
    fn elements(&self) -> Option<&ElementFeed> {
        // Only a client bound to one app sends tables.
        self.0.st.borrow().target_app.as_ref()?;
        Some(&self.0.elements)
    }
}

/// The engine's progress as protocol events, and what each line became.
pub(crate) struct Events {
    s: Rc<Session>,
    lines: RefCell<BTreeMap<u64, (Option<String>, bool)>>,
}

impl Events {
    pub fn new(s: Rc<Session>) -> Events {
        Events {
            s,
            lines: RefCell::default(),
        }
    }

    /// (lines that got a command id, the first error, any line denied).
    pub fn outcome(&self) -> (usize, Option<String>, bool) {
        let lines = self.lines.borrow();
        (
            lines.len(),
            lines.values().find_map(|l| l.0.clone()),
            lines.values().any(|l| l.1),
        )
    }
}

fn cmd_id(serial: u64) -> String {
    format!("c_{serial:012}")
}

impl EngineEvents for Events {
    fn safety_started(&self, serial: u64, target: Option<(i64, i64)>, frame: &Frame) {
        let mut data = json!({"cmd_id": cmd_id(serial)});
        if let Some(at) = target {
            data["target"] = point_on(at, frame);
            data["frame_seq"] = frame.seq.into();
        }
        self.s.emit("computer.safety.started", data);
    }

    fn safety_finished(&self, serial: u64, verdict: &Verdict) {
        let outcome = match verdict.action {
            Action::Allow => "allow",
            Action::Confirm => "confirm",
            Action::Deny => "block",
        };
        self.s.emit(
            "computer.safety.finished",
            json!({"cmd_id": cmd_id(serial), "outcome": outcome, "risk": verdict.risk, "reason": verdict.reason}),
        );
    }

    fn withdrawn(&self, serial: u64) {
        self.s.emit(
            "computer.safety.finished",
            json!({"cmd_id": cmd_id(serial), "withdrawn": true}),
        );
    }

    fn clocks(&self, timing: &ActionTiming) {
        let Some(serial) = timing.serial else {
            return; // refused before it got a command id: nothing to time
        };
        self.lines
            .borrow_mut()
            .insert(serial, (timing.error.clone(), timing.verdict == Some(Action::Deny)));
        let c = timing.clocks();
        self.s.emit(
            "clock.report",
            json!({
                "cmd_id": cmd_id(serial), "obs": c.observation, "net": c.transport, "inf": c.inference,
                "line": c.line, "disp": c.dispatch, "app": c.app_response, "fb": c.feedback,
            }),
        );
    }

    fn tasks_changed(&self) {
        self.s.publish_tasks();
    }
}

/// Ask the user about a line. No answer in time is a no.
pub(crate) fn confirm(session: &Rc<Session>) -> Confirm {
    // The gate is the session's newest; it is not captured, which would tie
    // it to itself.
    let s = Rc::downgrade(session);
    Rc::new(move |cmd: Command, verdict: Verdict| {
        let s = s.upgrade();
        Box::pin(async move {
            let Some(s) = s else { return false };
            let key = Session::confirm_id();
            s.label("Waiting for you");
            // A floor on the target names what the line lands on.
            let reason = &verdict.reason;
            let target = match reason.strip_prefix("target is ") {
                Some(t) => t,
                None if reason.starts_with("the focused element") => reason,
                None => "",
            };
            let mut what = if target.is_empty() {
                describe_command(&cmd)
            } else {
                format!("{} ({target})", cmd.raw)
            };
            if verdict.force && reason != target {
                what.push_str(&format!(" ({reason})"));
            }
            let held: Vec<String> =
                s.st.borrow()
                    .gate
                    .as_ref()
                    .map(|g| g.held.borrow().iter().cloned().collect())
                    .unwrap_or_default();
            if !held.is_empty() {
                what.push_str(&format!(" (held: {})", held.join(", ")));
            }
            let data = json!({
                "confirm_id": key, "cmd_id": s.current_cmd_id(), "summary": what, "countdown_s": CONFIRM_S,
            });
            // Why it asks, without what is typed.
            crate::session::log(&format!("asks before {}: {}", cmd.verb, verdict.reason));
            s.st.borrow_mut().confirming = Some(key.clone());
            let answer = s
                .request(&key, "confirm.request", Duration::from_secs(CONFIRM_S), data)
                .await;
            s.st.borrow_mut().confirming = None;
            s.label("Working");
            answer == Some(Value::Bool(true))
        })
    })
}
