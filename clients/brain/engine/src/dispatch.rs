//! One line at a time, in order: refusals, the gate, the client, and what its
//! answer means for the lines after it.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{BoxFuture, Frame};
use freefall_gate::{Action, Platform};
use freefall_lines::Command;
use freefall_lines::commands::{MAX_LABEL_CHARS, element_name, quote};
use freefall_lines::draw::is_any_draw_verb;
use freefall_pycompat::text::{prefix, round};
use freefall_safety::{AX_FOCUS_FAILED, Gate, SECURE_FIELD, Verdict, leaves_field_at};
use serde_json::{Map, Value, json};

use crate::clock::ActionTiming;
use crate::cmd::{self, key, text};
use crate::config::Mode;
use crate::deps::{Call, ExecResult, NO_ACKNOWLEDGEMENT, STALE_TARGET, STOPPED_BEFORE_SEND};
use crate::engine::{Assessment, Engine, Line};
use crate::refusal::{MAX_RECOVERIES, covered, held_back, in_parts, posted_nothing, recoverable, type_too_long};
use crate::repeat::{SAME_LINE_LIMIT, open_address};
use crate::settle::{Judge, Rule, may_end_early};
use crate::state::{Mutation, Point, State, Timing, secure_field_question, verdict};
use crate::typed::{self, Kind};

/// How long a run that ends waits for the move back and release that let go
/// of the mouse.
const LET_GO_TIMEOUT: Duration = Duration::from_secs(3);
const REJECTED: &str = "command rejected";
const FAILED: &str = "command failed or denied";

/// The gate's held keys and typed line before a line's finalize, put back
/// when the line never ran.
struct GateState {
    held: BTreeSet<String>,
    typed: (String, bool),
}

/// Keys only the client reports down count as held while the gate decides.
struct ReportedHeld<'a> {
    gate: &'a Gate,
    extra: Vec<String>,
}

impl<'a> ReportedHeld<'a> {
    fn new(gate: &'a Gate, reported: Vec<String>, c: &Command) -> ReportedHeld<'a> {
        let mut held = gate.held.borrow_mut();
        let mut extra: Vec<String> = reported.into_iter().filter(|k| held.insert(k.clone())).collect();
        if c.verb == "hold" {
            extra.retain(|k| k != key(c)); // the line itself holds it from now on
        }
        ReportedHeld { gate, extra }
    }
}
impl Drop for ReportedHeld<'_> {
    fn drop(&mut self) {
        let mut held = self.gate.held.borrow_mut();
        for k in &self.extra {
            held.remove(k);
        }
    }
}

struct Flag<'a>(&'a Cell<bool>);
impl<'a> Flag<'a> {
    fn set(c: &'a Cell<bool>) -> Flag<'a> {
        c.set(true);
        Flag(c)
    }
}
impl Drop for Flag<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// The command id a line goes out under now (a retry gets a new one).
struct Ids {
    serial: Cell<u64>,
    /// It showed the user where it will act.
    preview: Cell<bool>,
    sent: Cell<bool>,
}

fn is_mutating(c: &Command) -> bool {
    cmd::is_mutating(&c.verb)
}
fn is_draw(c: &Command) -> bool {
    is_any_draw_verb(&c.verb)
}

impl Engine {
    /// Gate and run one line.
    pub(crate) fn dispatch<'a>(&'a self, mut line: Line, frame: &'a Arc<Frame>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let c = line.cmd.clone();
            let t = line.timing.clone();
            let refused = self.st.borrow().refuses(&self.env, &c, self.releasing.get());
            if c.verb == "point" || refused {
                // Never sent to the client: it gets no command id.
                return self.refused_or_point(&c, &t, frame, refused).await;
            }
            if self.stopping() {
                self.st.borrow_mut().not_run(&c);
                return;
            }
            if self.refuses_draw(&c, &t) || self.past_stroke_limit(&c, &t) || self.refuses_long_type(&c, &t) {
                return;
            }
            let ids = Ids {
                serial: Cell::new(0),
                preview: Cell::new(false),
                sent: Cell::new(false),
            };
            self.start_cmd(&c, frame, &ids);
            self.run_line(&mut line, frame, &ids).await;
            if ids.preview.get() && !ids.sent.get() {
                self.env.deps.events.withdrawn(ids.serial.get());
            }
            t.borrow_mut().serial = Some(ids.serial.get());
            self.env.deps.events.clocks(&t.borrow());
            self.after_line(&c, &t, frame).await;
        })
    }

    async fn refused_or_point(&self, c: &Command, t: &Timing, frame: &Arc<Frame>, refused: bool) {
        if self.stopping() {
            let mut s = self.st.borrow_mut();
            s.not_run(c);
            s.note(c, "skipped: interrupted");
            return;
        }
        self.st.borrow_mut().turn_verbs.insert(c.verb.clone());
        if refused {
            let first = !self.st.borrow().refused_turn && !self.env.cfg.guide();
            self.refuse(c, t);
            if first {
                self.release_held_keys(t, frame).await;
            }
            return;
        }
        // No pointer lane here: the planner clicks and drags itself.
        let mut s = self.st.borrow_mut();
        s.repeat_tail = None;
        s.showed = true;
        s.confirmed.push(crate::state::Confirmed {
            line: format!("{} (error: no pointer lane)", c.raw),
            named: None,
        });
        s.feedback.push(
            "point is unavailable here: it needs FREEFALL_POINTER and a client with a target app. Use \
             click/move/scroll lines instead."
                .into(),
        );
        t.borrow_mut().error = Some("no_pointer".into());
        self.finish(&mut s, t, Action::Allow);
    }

    /// Close a line's clocks with what became of it.
    fn finish(&self, s: &mut State, t: &Timing, action: Action) {
        let mut timing = t.borrow_mut();
        timing.dispatched_t.get_or_insert(self.env.now());
        timing.verdict = Some(action);
        s.timings.push(t.clone());
    }

    fn refuse(&self, c: &Command, t: &Timing) {
        let env = &self.env;
        let mut s = self.st.borrow_mut();
        s.not_run(c);
        let line = c.as_written();
        if env.cfg.guide() {
            s.note(c, "refused: guide mode never acts");
            s.feedback.push(format!(
                "{line} refused: Guide mode never acts. Show it with point, circle or arrow and let the user do it."
            ));
            env.log("guide_refused", || json!({"line": c.raw}));
        } else if s.refused_turn {
            s.note(c, "skipped: an earlier line was refused");
        } else if env.cfg.private_drive() {
            s.refused_turn = true;
            s.note(c, "refused: private mode");
            let why = if env.cfg.platform == Platform::Macos {
                "in Private mode keys go only to the shared app, so system shortcuts (app search, the app switcher) \
                 and screenshots do nothing"
            } else {
                "in Private mode system shortcuts and screenshots are not sent"
            };
            s.feedback.push(format!(
                "{line} refused: {why}. Work inside the shared app. The rest of that turn was skipped."
            ));
            env.log("private_refused", || json!({"line": c.raw}));
        } else {
            s.refused_turn = true;
            s.note(c, "refused: background mode");
            let how = if env.cfg.app_client && env.cfg.platform == Platform::Macos {
                "To launch or switch to an app write open \"App Name\"."
            } else {
                "Work inside the app you are given, or click inside one of its windows."
            };
            s.feedback.push(format!(
                "{line} refused: in Background mode keys reach only the app in front, so system shortcuts (app \
                 search, the app switcher) do nothing. {how} The rest of that turn was skipped."
            ));
            env.log("background_refused", || json!({"line": c.raw}));
        }
        self.finish(&mut s, t, Action::Deny);
    }

    /// A draw line this client cannot show or that is past a limit. The run
    /// goes on: a drawing is not an action.
    fn refuses_draw(&self, c: &Command, t: &Timing) -> bool {
        if !is_draw(c) {
            return false;
        }
        let mut s = self.st.borrow_mut();
        let Some(why) = s.draw_refusal(&self.env, c) else {
            return false;
        };
        s.note(c, &format!("not drawn: {why}"));
        s.feedback.push(format!("{} not drawn: {why}", c.as_written()));
        self.env.log("draw_refused", || json!({"line": c.raw, "reason": why}));
        t.borrow_mut().soft = true;
        self.finish(&mut s, t, Action::Deny);
        true
    }

    /// Past this turn's mouse-drawing limits. Not a denial: the model
    /// finishes the drawing on the next turn.
    fn past_stroke_limit(&self, c: &Command, t: &Timing) -> bool {
        let mut s = self.st.borrow_mut();
        let Some(why) = s.stroke_limit(&self.env, c) else {
            return false;
        };
        let first = !std::mem::replace(&mut s.stroke_capped, true);
        s.not_run(c);
        if c.verb == "hold" && key(c) == "mouse" {
            s.planned_held.remove("mouse"); // the button never goes down
        }
        s.note(c, &format!("skipped: {why}"));
        if first {
            s.feedback.push(format!(
                "{} and the rest of that turn were skipped: {why}. One turn draws at most {} strokes and {} move \
                 points in one stroke; look at the new screenshot and draw the rest now.",
                c.as_written(),
                cmd::MAX_STROKES_PER_TURN,
                cmd::MAX_STROKE_POINTS
            ));
            self.env.log("stroke_limit", || json!({"line": c.raw, "reason": why}));
        }
        t.borrow_mut().soft = true;
        self.finish(&mut s, t, Action::Deny);
        true
    }

    /// A Windows Drive `type` line that is too long: the model splits it. The
    /// rest of the turn is skipped, so a Return never submits half a text.
    fn refuses_long_type(&self, c: &Command, t: &Timing) -> bool {
        let Some((n, why)) = type_too_long(&self.env, c) else {
            return false;
        };
        let mut s = self.st.borrow_mut();
        s.not_run(c);
        s.confirmed.push(crate::state::Confirmed {
            line: format!("type ({n} characters) (refused: too long for Windows Drive)"),
            named: None,
        });
        self.env.log("type_too_long", || json!({"chars": n}));
        self.finish(&mut s, t, Action::Deny);
        s.done = None;
        s.refused_turn = true;
        let recovers = s.recoveries < MAX_RECOVERIES;
        if recovers {
            s.recoveries += 1;
            s.feedback.push(why);
        }
        drop(s);
        self.interrupt(REJECTED);
        if !recovers {
            self.stop(FAILED);
        }
        true
    }

    /// Give the line a command id and show where it will act. Nothing is
    /// posted before the gate allows it.
    fn start_cmd(&self, c: &Command, frame: &Arc<Frame>, ids: &Ids) {
        let shows = is_mutating(c) && c.verb != "copy" && !self.env.cfg.guide();
        let at = if shows { cmd::target(c) } else { None };
        ids.serial.set(self.env.deps.session.next());
        ids.preview.set(at.is_some());
        ids.sent.set(false);
        self.env.deps.events.safety_started(ids.serial.get(), at, frame);
    }

    /// The line is not run at all: tell the host so without asking the user.
    fn skip_repeated(&self, s: &mut State, c: &Command, t: &Timing, ids: &Ids, why: &str) {
        s.not_run(c);
        self.env
            .deps
            .events
            .safety_finished(ids.serial.get(), &verdict(Action::Deny, "repeated action"));
        t.borrow_mut().repeat_skipped = true;
        s.note_element(c, why);
        self.finish(s, t, Action::Deny);
    }

    /// The repeat guards. Some(true): skipped, and it is the turn's first
    /// refusal, so held keys are let go.
    fn repeated(&self, c: &Command, t: &Timing, ids: &Ids) -> Option<bool> {
        let env = &self.env;
        let releasing = self.releasing.get();
        let mut s = self.st.borrow_mut();
        let s = &mut *s;
        if !releasing && (is_mutating(c) || is_draw(c)) && s.repeats(env, c) {
            if is_draw(c) {
                s.draw_budget.release(&c.verb, &c.args);
            }
            s.repeat_blocked
                .push(if ["type", "el_type"].contains(&c.verb.as_str()) {
                    "type [redacted]".into()
                } else {
                    c.as_written().into()
                });
            s.repeat_tail = Some(c.as_written().into());
            // The lines after a skipped launch were planned for the app search
            // it would have opened: the rest of the turn is refused.
            let launch = s.opens_app_search(env, c);
            let first = launch && !s.refused_turn;
            s.refused_turn |= launch;
            let rest = if launch {
                "; the rest of the reply was skipped"
            } else {
                ""
            };
            let why = format!("skipped: the same action already ran in the last two turns{rest}");
            self.skip_repeated(s, c, t, ids, &why);
            env.log("repeat_skipped", || json!({"line": c.raw}));
            return Some(first);
        }
        if let Some(ago) = s.opened_again(env, c) {
            let ago_s = ago.round_ties_even();
            let why = format!("skipped: this address already opened {ago_s} s ago in this task");
            self.skip_repeated(s, c, t, ids, &why);
            s.open_again_skips += 1;
            s.feedback.push(format!(
                "{} already ran {ago_s} s ago, so it was not opened again: each open makes a new tab. The page is \
                 open (in Background mode it may be behind the window in front) and may still be loading. If opening \
                 it was the task, write done; otherwise go on with the next step.",
                c.as_written()
            ));
            env.log("open_again_skipped", || json!({"seconds": ago}));
            return Some(false);
        }
        if !releasing && s.same_line_stuck(env, c) {
            let first = !std::mem::replace(&mut s.refused_turn, true);
            s.same_skipped.push(c.as_written().into());
            let why = format!(
                "skipped: it already ran {SAME_LINE_LIMIT} times in a row in this reply and the screen did not \
                 change; the rest of the reply was skipped"
            );
            self.skip_repeated(s, c, t, ids, &why);
            env.log("same_line_skipped", || json!({"line": c.raw, "turn": s.turn_no}));
            return Some(first);
        }
        None
    }

    /// `point X Y` on an element of this turn's table becomes `point #N`: the
    /// client flies to the element's exact frame.
    fn snap(&self, c: &Rc<Command>) -> Rc<Command> {
        let s = self.st.borrow();
        let hit = |t: &crate::table::Table| {
            t.hit(c.int("x"), c.int("y"))
                .map(|(n, el)| (n, el.clone(), t.table.table.clone()))
        };
        let Some((n, el, table)) = s.table.as_deref().filter(|_| c.verb == "point_at").and_then(hit) else {
            return c.clone();
        };
        let own = c.args.get("label").and_then(Value::as_str).filter(|l| !l.is_empty());
        let label = own.map_or_else(
            || prefix(&element_name(&el), MAX_LABEL_CHARS).to_string(),
            str::to_string,
        );
        let raw = match own {
            Some(l) => format!("point #{n} {}", quote(l)),
            None => format!("point #{n}"),
        };
        let mut args = Map::new();
        args.insert("el".into(), n.into());
        args.insert("element".into(), el);
        args.insert("table".into(), table.into());
        args.insert("label".into(), label.into());
        let mut snapped = Command::new("el_point", args, &raw, c.index);
        snapped.source = Some(c.as_written().into());
        Rc::new(snapped)
    }

    fn gate_state(&self) -> GateState {
        let gate = &self.env.deps.gate;
        let line = gate.line.borrow();
        GateState {
            held: gate.held.borrow().clone(),
            typed: (line.text.clone(), line.overflow),
        }
    }
    fn restore_gate(&self, was: &GateState) {
        let gate = &self.env.deps.gate;
        gate.held.borrow_mut().clone_from(&was.held);
        let mut line = gate.line.borrow_mut();
        line.text.clone_from(&was.typed.0);
        line.overflow = was.typed.1;
    }

    /// The run stopped while this line waited for the gate or the user: it is
    /// not sent. Not a failure or a denial, so an interrupt stays one.
    fn skip_stopped(&self, c: &Command, t: &Timing, was: &GateState) {
        self.restore_gate(was);
        let mut s = self.st.borrow_mut();
        if is_mutating(c) && s.turn_actions.last().is_some_and(|a| a == c.as_written()) {
            s.turn_actions.pop(); // `repeats` recorded a line that never ran
        }
        if is_draw(c) {
            s.draw_budget.release(&c.verb, &c.args);
        }
        if c.verb == "hold" && key(c) == "mouse" {
            s.planned_held.remove("mouse");
        }
        s.not_run(c);
        s.note(c, "skipped: interrupted");
        self.env.log("stop_skipped", || json!({"line": c.raw}));
        let mut timing = t.borrow_mut();
        timing.dispatched_t = Some(self.env.now());
        timing.skipped = true;
        drop(timing);
        s.timings.push(t.clone());
    }

    /// The gate's last word, in command order; it asks the user when needed.
    /// None: the run stopped meanwhile.
    async fn finalize(&self, c: &Command, v: Verdict, ids: &Ids) -> Option<Verdict> {
        let gate = &self.env.deps.gate;
        let _held = ReportedHeld::new(gate, self.env.reported_held(), c);
        let v = gate.ordered_verdict(c, v);
        self.env.deps.events.safety_finished(ids.serial.get(), &v);
        if self.releasing.get() {
            return Some(gate.finalize(c, v).await);
        }
        tokio::select! {
            biased;
            _ = self.signals.wait_stop() => None,
            v = gate.finalize(c, v) => Some(v),
        }
    }

    async fn execute(&self, c: &Command, v: &Verdict, frame: &Arc<Frame>, ids: &Ids) -> ExecResult {
        let res = self
            .env
            .deps
            .sink
            .execute(Call {
                cmd: c,
                frame,
                verdict: v,
                serial: ids.serial.get(),
                stopping: &|| self.stopping(),
                releasing: self.releasing.get(),
            })
            .await;
        ids.sent.set(ids.sent.get() || res.sent);
        res
    }

    /// `wait MS`, the planner's own wait. In full, unless every line after it
    /// is known and none aims at a screen point or a key: then it may end
    /// early once the screen changed twice and stayed still.
    async fn wait_line(&self, c: &Command, v: &Verdict, frame: &Arc<Frame>, ids: &Ids) -> ExecResult {
        if !self.lines_after().is_some_and(|a| may_end_early(&a)) {
            return self.execute(c, v, frame, ids).await;
        }
        // The client's own checks run as for any wait; only the time is ours.
        let mut args = Map::new();
        args.insert("ms".into(), 0.into());
        let zero = Command::new("wait", args, "wait 0", c.index);
        let mut res = self.execute(&zero, v, frame, ids).await;
        if res.error.is_some() {
            return res;
        }
        let now = self.env.now();
        let (since, client_t) = {
            let s = self.st.borrow();
            s.last_dispatch
                .filter(|(at, _)| *at >= s.step_start_t)
                .unwrap_or((now, None))
        };
        let rule = Rule::wait_line(c.int("ms") as f64 / 1000.0);
        let step = self.waiter().wait(&mut Judge::Local, since, client_t, rule).await;
        self.note_wait("wait_line", &step);
        if step.reason == "stopped" {
            res.error = Some("stopped by kill switch".into());
        }
        res.posted_t = Some(self.env.now());
        res
    }

    pub(crate) fn note_wait(&self, kind: &str, step: &crate::settle::StepWait) {
        self.env.log("act_or_wait", || {
            json!({
                "step": kind,
                "waited_ms": round(step.waited_s * 1000.0),
                "reason": step.reason,
                "waits": step.waits.iter().take(8).collect::<Vec<_>>(),
                "looks": step.looks,
            })
        });
    }

    /// What a line does in the brain itself, before the client sees it.
    fn local_part(&self, c: &Command, frame: &Arc<Frame>) {
        match c.verb.as_str() {
            "task" => self.task_line(c),
            "say" | "answer" | "el_answer" => {
                let mut s = self.st.borrow_mut();
                s.said.push(text(c).into());
                s.spoke = true;
                s.answered |= c.verb != "say";
            }
            "inspect" => self.inspect(c, frame),
            "done" => {
                let said = text(c);
                self.st.borrow_mut().done = Some(if said.is_empty() { "done" } else { said }.into());
            }
            _ => {}
        }
    }

    fn task_line(&self, c: &Command) {
        let tasks = &self.env.deps.tasks;
        let id = c.int("id");
        let said = match c.args.get("op").and_then(Value::as_str).unwrap_or("") {
            "add" => {
                let t = tasks.add(text(c), false);
                format!("task #{} added ({})", t.id, t.status.as_str())
            }
            "activate" if tasks.activate(id).is_some() => format!("task #{id} activated"),
            "done" if tasks.done(id).is_some() => format!("task #{id} done"),
            _ => format!("task #{id} not found"),
        };
        self.st.borrow_mut().feedback.push(said);
        self.env.deps.events.tasks_changed();
    }

    /// Crop the region from the turn's frame for the next turn.
    fn inspect(&self, c: &Command, frame: &Arc<Frame>) {
        let (x, y) = (c.int("x"), c.int("y"));
        let (left, top) = (x.max(0), y.max(0));
        let right = i64::from(frame.width).min(x + c.int("w"));
        let bottom = i64::from(frame.height).min(y + c.int("h"));
        let crop = if right <= left || bottom <= top {
            Err("region outside the screenshot".to_string())
        } else {
            match &self.env.deps.imaging {
                Some(i) => i.crop(frame, [left, top, right, bottom]),
                None => Err("zooming is not available here".into()),
            }
        };
        let mut s = self.st.borrow_mut();
        match crop {
            Ok(mut f) => {
                f.t = frame.t;
                f.label = format!("inspect ({left}, {top}, {right}, {bottom})");
                s.inspect_source = Some(frame.clone());
                s.extra_images.push(Arc::new(f));
            }
            Err(why) => s.feedback.push(format!("inspect failed: {why}")),
        }
    }

    /// The gate, the client and the bookkeeping of one line that has an id.
    async fn run_line(&self, line: &mut Line, frame: &Arc<Frame>, ids: &Ids) {
        let env = &self.env;
        let t = line.timing.clone();
        self.st.borrow_mut().turn_verbs.insert(line.cmd.verb.clone());
        if let Some(first) = self.repeated(&line.cmd, &t, ids) {
            line.assessment = Assessment::None;
            if first {
                self.release_held_keys(&t, frame).await;
            }
            return;
        }
        let planned = line.planned.take();
        // Focus as planned when this line streamed in, not after the lines
        // planned since.
        let focused = match planned.as_ref().and_then(|p| p.focus_at.clone()) {
            Some(f) => f,
            None => self.st.borrow().focused(env),
        };
        {
            let mut s = self.st.borrow_mut();
            s.repeat_tail = None;
            s.showed = true;
            s.inspected |= line.cmd.verb == "inspect";
        }
        let c = self.snap(&line.cmd);
        let sends = {
            let s = self.st.borrow();
            s.sends(env, &c, &focused).then(|| s.send_key(env, &c, &focused))
        };
        // A note belongs to the task at dispatch, even if the active task
        // changes while the client accepts the command.
        let note_task = env.deps.tasks.active().map(|t| t.id);
        self.local_part(&c, frame);
        let planned = match planned {
            Some(p) => p,
            None => self.st.borrow_mut().plan(env, &c),
        };
        let was = self.gate_state();
        let hold_mouse = c.verb == "hold" && key(&c) == "mouse";
        let v = if hold_mouse && planned.hold_at.is_none() {
            // With no known point, a refused release could not move back to
            // where the button went down.
            self.st.borrow_mut().feedback.push(format!(
                "{} refused: move the pointer to the start point first (move X Y), then hold mouse.",
                c.as_written()
            ));
            verdict(
                Action::Deny,
                "hold mouse needs a move or click first, so a refused release can let go safely",
            )
        } else {
            let assessed = match std::mem::replace(&mut line.assessment, Assessment::None) {
                Assessment::Given(v) => Some(v),
                Assessment::Task(mut a) => self.or_stop(a.join()).await.map(|v| {
                    v.unwrap_or_else(|| {
                        crate::state::ask("the safety check failed".into(), verdict(Action::Confirm, ""))
                    })
                }),
                Assessment::None => {
                    let context = self.st.borrow().context();
                    self.or_stop(env.deps.gate.assess(&c, Some(frame), &context, &planned.plan))
                        .await
                }
            };
            let asked = assessed.map(|v| {
                let s = self.st.borrow();
                s.resend_verdict(s.secure_focus_asks(&c, v), sends.as_ref())
            });
            let last = match asked {
                Some(v) => self.finalize(&c, v, ids).await,
                None => None,
            };
            let Some(v) = last else {
                return self.skip_stopped(&c, &t, &was);
            };
            v
        };
        self.note_verdict(&t, &v);
        if ["type", "el_type"].contains(&c.verb.as_str()) {
            typed::remember(text(&c), Kind::from_reason(&v.reason));
        }
        if v.action == Action::Deny {
            return self.denied(&c, &t, frame, &v).await;
        }
        if self.stopping() {
            return self.skip_stopped(&c, &t, &was);
        }
        let changes0 = env.deps.frames.changes();
        let seq0 = env.deps.frames.newest().map_or(0, |f| f.seq);
        let mut v = v;
        let mut res = if c.verb == "wait" {
            self.wait_line(&c, &v, frame, ids).await
        } else {
            self.execute(&c, &v, frame, ids).await
        };
        let starts = |res: &ExecResult, code: &str| res.error.as_deref().is_some_and(|e| e.starts_with(code));
        if v.fast && starts(&res, AX_FOCUS_FAILED) {
            // The fast path assumed AX focus and the field refused it: check
            // the line the normal way, then send it without the flag.
            env.log("fast_path_fallback", || json!({"line": c.raw}));
            let mut plan = planned.plan;
            plan.allow_fast = false;
            let context = self.st.borrow().context();
            self.restore_gate(&was);
            self.start_cmd(&c, frame, ids);
            let again = self
                .or_stop(env.deps.gate.assess(&c, Some(frame), &context, &plan))
                .await
                .map(|v| {
                    let s = self.st.borrow();
                    s.resend_verdict(s.secure_focus_asks(&c, v), sends.as_ref())
                });
            let Some(again) = again else {
                return self.skip_stopped(&c, &t, &was);
            };
            match self.send_again(&c, again, frame, ids, &t).await {
                Some(sent) => (v, res) = sent,
                None => return self.skip_stopped(&c, &t, &was),
            }
        }
        if starts(&res, SECURE_FIELD) && !v.confirmed {
            // The client found a password field the brain could not name and
            // posted nothing. Ask the user, whatever the setting, then send
            // the line again with the yes.
            typed::remember(text(&c), Kind::Password);
            env.log("secure_field_ask", || json!({"line": c.raw}));
            self.st.borrow_mut().secure_focus = true;
            self.restore_gate(&was);
            self.start_cmd(&c, frame, ids);
            match self.send_again(&c, secure_field_question(), frame, ids, &t).await {
                Some(sent) => (v, res) = sent,
                None => return self.skip_stopped(&c, &t, &was),
            }
        }
        if starts(&res, STOPPED_BEFORE_SEND) {
            return self.skip_stopped(&c, &t, &was);
        }
        let mut s = self.st.borrow_mut();
        let ran = Ran {
            verdict: &v,
            focused: &focused,
            sends,
            hold_at: planned.hold_at,
            changes0,
            seq0,
            note_task,
        };
        self.record(&mut s, &c, &t, res, ran);
    }

    /// Finalize and send a line the client refused once. None: stopped.
    async fn send_again(
        &self,
        c: &Command,
        v: Verdict,
        frame: &Arc<Frame>,
        ids: &Ids,
        t: &Timing,
    ) -> Option<(Verdict, ExecResult)> {
        let v = self.finalize(c, v, ids).await?;
        self.note_verdict(t, &v);
        if ["type", "el_type"].contains(&c.verb.as_str()) {
            typed::remember(text(c), Kind::from_reason(&v.reason));
        }
        if v.action == Action::Deny {
            let res = ExecResult::not_sent(format!("denied: {}", v.reason));
            return Some((v, res));
        }
        if self.stopping() {
            return None;
        }
        let res = self.execute(c, &v, frame, ids).await;
        Some((v, res))
    }

    /// `work`, unless a stop or an interrupt comes first.
    async fn or_stop<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        if self.releasing.get() {
            return Some(work.await);
        }
        tokio::select! {
            biased;
            _ = self.signals.wait_any() => None,
            v = work => Some(v),
        }
    }

    fn note_verdict(&self, t: &Timing, v: &Verdict) {
        let mut t = t.borrow_mut();
        t.verdict = Some(v.action);
        t.asked |= v.confirmed || v.reason.ends_with(" (not confirmed)");
        if v.fast || v.risk.is_some() {
            t.risk_backend = Some(v.backend.clone());
        }
        if v.risk.is_some() {
            t.risk = v.risk;
            t.risk_ms = v.decision_ms;
        }
    }

    async fn denied(&self, c: &Command, t: &Timing, frame: &Arc<Frame>, v: &Verdict) {
        let mouse = cmd::is_mouse(c);
        let lets_go = {
            let mut s = self.st.borrow_mut();
            if is_draw(c) {
                s.draw_budget.release(&c.verb, &c.args);
            }
            if v.reason.contains("sends again: ") {
                s.feedback.push(format!(
                    "{} was not run: it would send again, and the user did not confirm. A message was already sent \
                     in this task. Do not send it again: write done if it went through, or say what went wrong.",
                    c.as_written()
                ));
                self.env
                    .log("resend_refused", || json!({"line": c.verb, "turn": s.turn_no}));
                t.borrow_mut().stop_reason = Some("not sent again: the user did not confirm a second send".into());
            }
            s.note_element(c, &format!("denied: {}", v.reason));
            self.finish(&mut s, t, Action::Deny);
            c.verb == "release" && (mouse || (key(c) == "all" && s.held_at.is_some()))
        };
        if lets_go {
            self.release_where_pressed(c, t, frame).await;
        } else if mouse {
            self.st.borrow_mut().planned_held.remove("mouse");
        }
        self.st.borrow_mut().not_run(c);
    }

    /// Everything a line that went to the client leaves behind.
    fn record(&self, s: &mut State, c: &Rc<Command>, t: &Timing, res: ExecResult, ran: Ran<'_>) {
        let env = &self.env;
        let now = res.posted_t.unwrap_or_else(|| env.now());
        t.borrow_mut().dispatched_t = Some(now);
        let ok = res.error.is_none();
        let typing = ["type", "el_type"].contains(&c.verb.as_str());
        if cmd::moves_focus(c) {
            // Older focus reports from the client no longer count.
            let session = &env.deps.session;
            session.focus_moved.set((env.now(), session.serial.get()));
            if ok && !(typing && leaves_field_at(text(c)).is_none()) {
                s.secure_focus = false;
            }
        }
        if ok && cmd::is_mouse(c) {
            s.held_at = if c.verb == "hold" { ran.hold_at } else { None };
        } else if ok && c.verb == "release" && key(c) == "all" {
            s.held_at = None;
        }
        let error = res.error.as_deref();
        if is_mutating(c) && error.is_none_or(|e| !posted_nothing(env, e, c)) {
            // The settle wait is for the last line sent, failed or not; the
            // no-change check is for the last line that succeeded.
            s.last_dispatch = Some((now, res.posted_client_t));
            if ok {
                s.last_action = Some(Mutation {
                    cmd: c.clone(),
                    changes: ran.changes0,
                    seq: ran.seq0,
                    client_t: res.posted_client_t,
                });
                s.last_post = Some((ran.changes0, ran.seq0, res.posted_client_t));
            }
        }
        if ok {
            s.ran_action |= is_mutating(c);
            s.drew |= is_draw(c);
            s.note_typed(env, c, ran.focused, ran.sends.is_some());
        } else {
            s.in_opener = Default::default(); // it may have moved focus: the next Return counts
        }
        let may_have_sent =
            error.is_none_or(|e| e == NO_ACKNOWLEDGEMENT || (covered(env, e, c).is_some() && in_parts(c)));
        if let Some(what) = ran.sends.filter(|_| may_have_sent) {
            let turn = s.turn_no;
            s.sent.push((turn, what));
        }
        let mut status = match error {
            _ if env.cfg.dry_run() && res.simulated => "ok, simulated".to_string(),
            None => "ok".into(),
            Some(NO_ACKNOWLEDGEMENT) => "sent, no acknowledgement: it may have run".into(),
            Some(e) => format!("error: {e}"),
        };
        if ran.verdict.action == Action::Confirm && env.cfg.dry_run() {
            status += ", would ask user";
        }
        s.note_element(c, &status);
        if ok && is_mutating(c) {
            s.last_open_url = None;
        }
        if ok && c.verb == "note" {
            env.deps.tasks.note_for(ran.note_task, text(c));
        }
        if ok && c.verb == "open" {
            if let Some(url) = open_address(text(c)) {
                // A URL names a resource, not the app that handles it.
                s.opened = None;
                s.last_open_url = Some((url, env.now()));
            } else {
                s.opened = Some(res.opened_app.clone().unwrap_or_else(|| text(c).into()));
            }
            if env.cfg.background() && res.opened_kind.as_deref() == Some("app") {
                s.feedback.push(format!(
                    "{} ran. In Background mode the app opens but stays behind the window in front, so the \
                     screenshot may still show another app in front: that is expected. Keys and typing now go to it. \
                     Do not open it again to bring it forward; carry on with the task, or write done if opening it \
                     was the task.",
                    c.as_written()
                ));
            }
        }
        if let Some(e) = error {
            s.not_run(c);
            if is_draw(c) {
                s.draw_budget.release(&c.verb, &c.args); // not on screen: its kept slot is free
            }
            s.feedback.push(if e == NO_ACKNOWLEDGEMENT {
                format!(
                    "{} was sent but the app did not acknowledge it, so it may have run. Check the screen before \
                     repeating it.",
                    c.as_written()
                )
            } else {
                format!("{} failed: {e}", c.as_written())
            });
        }
        t.borrow_mut().error = res.error;
        self.finish(s, t, ran.verdict.action);
    }

    /// What a line's outcome means for the run: recover, wait or stop.
    async fn after_line(&self, c: &Command, t: &Timing, frame: &Arc<Frame>) {
        let env = &self.env;
        let (error, denied, asked, stop_reason) = {
            let t = t.borrow();
            if t.repeat_skipped {
                let mut s = self.st.borrow_mut();
                if s.refused_line.as_deref() == Some(c.as_written()) {
                    // The app refused this same line last time: a `done` after
                    // it would end the task as if it had run.
                    s.done = None;
                    drop(s);
                    self.stop(FAILED);
                }
                return;
            }
            if t.skipped {
                return; // the stop or interrupt in force decides what happens next
            }
            (
                t.error.clone(),
                t.verdict == Some(Action::Deny),
                t.asked,
                t.stop_reason.clone(),
            )
        };
        if error.is_some() && (is_draw(c) || c.verb == "inspect") {
            return; // the model gets the feedback line; nothing was acted on
        }
        if error.is_none() && !denied {
            return self.ran(c);
        }
        let e = error.as_deref().unwrap_or("");
        let hint = recoverable(env, e);
        let why = covered(env, e, c);
        {
            let mut s = self.st.borrow_mut();
            // A previous click may have succeeded. Its screen cannot verify
            // the refused step.
            s.done = None;
            s.refused_turn = true;
            s.refused_line = Some(c.as_written().into());
            if s.turn_actions.last().is_some_and(|a| a == c.as_written()) && !asked && posted_nothing(env, e, c) {
                s.turn_actions.pop(); // trying it again is no repeat
            }
        }
        self.interrupt(REJECTED);
        if held_back(env, e, Some(frame)) {
            return; // the next turn waits for the pictures
        }
        if e == STALE_TARGET {
            return self.fresh_frame(frame.seq).await;
        }
        if why.is_some() || hint.is_some() {
            let partly = why.is_some() && in_parts(c);
            {
                let mut s = self.st.borrow_mut();
                if s.count_refusal() < MAX_RECOVERIES {
                    s.recoveries += 1;
                    s.refused_may_have_run |= partly;
                    s.feedback.push(why.unwrap_or_else(|| {
                        let code = e.split(':').next().unwrap_or("");
                        format!("{} did not run ({code}): {}", c.raw, hint.unwrap_or(""))
                    }));
                } else if !s.repeat_blocked.is_empty() {
                    return; // the turn ends as stuck with its reason
                } else {
                    drop(s);
                    return self.stop(FAILED);
                }
            }
            if partly {
                let seen = env.deps.frames.newest().map_or(0, |f| f.seq);
                self.fresh_frame(seen).await;
            }
            return;
        }
        self.stop(stop_reason.as_deref().unwrap_or(FAILED));
    }

    async fn fresh_frame(&self, seq: u64) {
        let newer = |f: &Frame| f.seq > seq;
        let fresh = tokio::select! {
            biased;
            _ = self.signals.wait_stop() => return,
            f = self.env.deps.frames.wait_for(&newer, Duration::from_secs(5)) => f,
        };
        if fresh.is_none() {
            self.stop("no fresh frame");
        }
    }

    fn ran(&self, c: &Command) {
        if c.verb == "note" {
            self.env.deps.events.tasks_changed();
        }
        if !is_mutating(c) {
            return;
        }
        let hit = {
            let mut s = self.st.borrow_mut();
            if s.turn_no >= 1 {
                s.ended_unrefused();
                s.ran_turn_no = Some(s.turn_no);
            } else {
                s.recoveries = 0;
            }
            s.refused_line = None;
            cmd::target(c)
                .filter(|_| cmd::element(c).is_none())
                .and_then(|at| s.hit(at))
        };
        self.env.deps.events.ran(c, hit.as_ref());
    }

    fn own_line(&self, c: Command, t: &Timing, note: &str, why: &str) -> Line {
        let t = t.borrow();
        let command = format!("{}  [{note}]", c.raw);
        let frame_t = t.frame_t.unwrap_or(0.0);
        Line {
            cmd: Rc::new(c),
            timing: Rc::new(std::cell::RefCell::new(ActionTiming::at(
                t.turn,
                t.index,
                command,
                frame_t,
                self.env.now(),
            ))),
            planned: None,
            assessment: Assessment::Given(verdict(Action::Allow, why)),
        }
    }

    /// Release the keys the agent holds after a refused line ends the turn, so
    /// `hold cmd` and a refused `press space` never leave a modifier down. A
    /// held mouse button is left alone: letting go could click.
    async fn release_held_keys(&self, t: &Timing, frame: &Arc<Frame>) {
        let keys: Vec<String> = self.env.deps.gate.held.borrow().iter().cloned().collect();
        let _releasing = Flag::set(&self.releasing);
        for k in keys.into_iter().filter(|k| k != "mouse") {
            let Some(c) = self.env.parse(&format!("release {k}"), None, 0, None) else {
                continue;
            };
            let line = self.own_line(c, t, "refused shortcut", "release held key after refused shortcut");
            self.dispatch(line, frame).await;
            self.st.borrow_mut().planned_held.remove(&k);
        }
    }

    /// Move back to where the button went down and let go there: letting go
    /// where the pointer is would fire the control under it. Both lines skip
    /// the gate: they undo a press the gate allowed.
    async fn release_where_pressed(&self, release: &Command, t: &Timing, frame: &Arc<Frame>) {
        let Some((x, y)) = self.st.borrow_mut().held_at.take() else {
            return;
        };
        let Some(back) = self.env.parse(&format!("move {x} {y}"), Some(frame), 0, None) else {
            return;
        };
        self.st.borrow_mut().pointer_at = Some((x, y));
        for (c, moving) in [(back, true), (release.clone(), false)] {
            let why = "release where pressed (the release was refused)";
            let line = self.own_line(c, t, "release where pressed", why);
            let own = line.timing.clone();
            self.moving_back.set(moving); // stays set if the move stalls and is dropped
            self.dispatch(line, frame).await;
            self.moving_back.set(false);
            let own = own.borrow();
            if own.verdict != Some(Action::Allow) || own.error.is_some() {
                return; // the sink takes the button back when it releases held input
            }
        }
    }

    /// A run or batch is ending with the mouse button still down: take it back
    /// to where it went down, even after a stop. Best effort, bounded.
    pub(crate) async fn let_go(&self, why: &str) {
        if self.st.borrow().held_at.is_none() {
            return;
        }
        let Some(frame) = self.env.deps.frames.newest() else {
            return;
        };
        let Some(release) = self.env.parse("release mouse", None, 0, None) else {
            return;
        };
        let t = ActionTiming::at(0, 0, format!("release mouse  [{why}]"), frame.t, self.env.now());
        let t = Rc::new(std::cell::RefCell::new(t));
        let work = async {
            let _releasing = Flag::set(&self.releasing);
            self.release_where_pressed(&release, &t, &frame).await;
        };
        let _ = tokio::time::timeout(LET_GO_TIMEOUT, work).await;
        if self.moving_back.replace(false) && self.env.cfg.mode != Mode::DryRun {
            // The move back stalled: the release goes out after it, and the
            // client runs lines in order.
            self.env.deps.sink.post_release(self.env.deps.session.next(), &frame);
        }
    }
}

/// What `record` needs of the moment before a line ran.
struct Ran<'a> {
    verdict: &'a Verdict,
    focused: &'a [Value],
    sends: Option<crate::state::SendKey>,
    hold_at: Option<Point>,
    changes0: u64,
    seq0: u64,
    note_task: Option<i64>,
}

impl State {
    /// The refusals in a row start over once an earlier turn ran a line and
    /// ended without a refusal after the last refused one.
    fn ended_unrefused(&mut self) {
        if self
            .ran_turn_no
            .is_some_and(|r| self.refused_turn_no < r && r < self.turn_no)
        {
            self.recoveries = 0;
        }
    }
    /// The refusals in a row before this one.
    fn count_refusal(&mut self) -> u32 {
        if self.turn_no >= 1 {
            self.ended_unrefused();
            self.refused_turn_no = self.turn_no;
        }
        self.recoveries
    }
}
