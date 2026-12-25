//! A whole task: turns until it is done, checked by the decision model, or
//! until something ends it.

use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{Answer, DecideError, Frame, ProviderError, Question, questions};
use freefall_gate::Action;
use freefall_lines::Command;
use freefall_pycompat::text::prefix;
use serde_json::json;

use crate::blip::{BLIP_WAIT_S, blip_delay, decider_blip, error_text, next_step, unreadable};
use crate::clock::ActionTiming;
use crate::cmd::{self, has_key};
use crate::config::{RunResult, Status};
use crate::engine::{After, Assessment, Engine, Line};
use crate::frames::{changed, finite};
use crate::repeat::SAME_LINE_LIMIT;
use crate::sends::same_app;
use crate::settle::{Judge, MAX_EARLY_WAITS, Rule, wait_questions, wait_reason};
use crate::signals::Hold;
use crate::turn::TABLE_WAIT;

/// The longest one question to the decision model may take.
const DECIDE_TIMEOUT_S: f64 = 8.0;
const REJECTED_FEEDBACK: &str = "Your last line was rejected and did not run; re-check the screen before acting.";

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s.max(0.0))
}

/// Held input never outlives a run, also when its future is dropped.
struct LetGo<'a>(&'a Engine);
impl Drop for LetGo<'_> {
    fn drop(&mut self) {
        self.0.watchers.borrow_mut().clear();
        self.0.env.deps.sink.release_all();
    }
}

/// step_done about the whole task, with the act-or-wait answers that came
/// along.
struct Early {
    p: Option<f64>,
    wait: Option<&'static str>,
    frame: Option<Arc<Frame>>,
    answers: Vec<Answer>,
}

/// What the loop does after a turn.
enum Next {
    Turn,
    End,
}

impl Engine {
    /// Run a task. Held keys and buttons are released however it ends. Drop
    /// the future to cancel at once; [`Engine::stop`] and waiting for the
    /// result also lets the mouse go where it went down.
    pub async fn run(&self, task: &str) -> RunResult {
        let _let_go = LetGo(self);
        let mut result = self.run_turns(task).await;
        let env = &self.env;
        if self.signals.interrupted() {
            // No turn was left to plan again: a takeover ends the run as the
            // user stopping it.
            if result.status == Status::MaxTurns && self.signals.reasons().iter().any(|r| r.starts_with("user")) {
                result.end(Status::Stopped, "the user took over");
                env.log("takeover", || json!({"turns": result.turns}));
            }
            self.signals.clear_interrupt();
        }
        // Clocks still waiting for a screen change are not worth waiting for.
        self.watchers.borrow_mut().clear();
        self.let_go(&format!("run ended: {}", result.status.as_str())).await;
        self.report_updates();
        result.timings.clone_from(&self.st.borrow().timings);
        env.log("run_done", || {
            json!({
                "status": result.status.as_str(),
                "summary": result.summary,
                "turns": result.turns,
                "commands": result.commands,
                "error": result.error,
            })
        });
        result
    }

    async fn run_turns(&self, task: &str) -> RunResult {
        let env = &self.env;
        let (cfg, deps) = (&env.cfg, &env.deps);
        self.st.borrow_mut().task = task.into();
        let start = env.now();
        let deadline = start + cfg.max_seconds;
        if deps.tasks.active().is_none() {
            deps.tasks.add(task, true);
        }
        let mut result = RunResult::new(Status::MaxTurns);
        let first = tokio::select! {
            biased;
            _ = self.signals.wait_stop() => None,
            f = deps.frames.wait_first(secs(5.0)) => f,
        };
        if first.is_none() && !self.signals.stopped() {
            result.status = Status::Error;
            result.error = Some(
                "no frames captured (Screen Recording permission? The Mac app also holds frames while Accessibility \
                 is off or a focused password field cannot be hidden)"
                    .into(),
            );
            return result;
        }
        // This turn was already planned again after an unreadable reply, after
        // a model blip, or because the screen was not ready.
        let (mut reread, mut blip_retried, mut early_waits) = (false, false, 0);
        while result.turns < cfg.max_turns {
            if self.stop_ends(&mut result) {
                break;
            }
            if env.now() > deadline {
                result.status = Status::Timeout;
                break;
            }
            if self.signals.interrupted() {
                self.after_interrupt().await;
                continue; // a stop meanwhile ends the run before a new turn
            }
            if let Some(why) = self.wait_frames().await {
                if !self.stop_ends(&mut result) {
                    result.status = Status::Error;
                    result.error = Some(format!("the app stopped sending the screen: {why}"));
                }
                break;
            }
            result.turns += 1;
            let turn = result.turns;
            let overlap = {
                let s = self.st.borrow();
                s.turn_mutated
                    && !s.refused_turn
                    && !s.stroke_capped
                    && !s.retyped
                    && cfg.early_done_threshold.is_some()
                    && deps.decider.is_some()
                    && !cfg.dry_run()
            };
            let changes0 = deps.frames.changes();
            // The request takes these; a turn planned again gets them back.
            let (feedback, images, source, focus, pointer) = {
                let mut s = self.st.borrow_mut();
                let s = &mut *s;
                for line in std::mem::take(&mut s.same_skipped) {
                    s.feedback.push(format!(
                        "Your last reply wrote {line} again and again. It ran {SAME_LINE_LIMIT} times in a row with \
                         no change on screen, so the next copy and the rest of that reply were skipped. Look at the \
                         screen and do something different, or say what is blocking you."
                    ));
                }
                s.new_turn(turn, env.now());
                (
                    s.feedback.clone(),
                    s.extra_images.clone(),
                    s.inspect_source.take(),
                    s.focus.clone(),
                    s.pointer_at,
                )
            };
            let give_back = || {
                let mut s = self.st.borrow_mut();
                let s = &mut *s;
                let new: Vec<String> = s.feedback.drain(..).filter(|f| !feedback.contains(f)).collect();
                s.feedback = feedback.iter().cloned().chain(new).collect();
                s.extra_images.splice(0..0, images.iter().cloned());
            };
            let hold = Hold::default();
            let mut running = Box::pin(self.turn(turn, overlap.then_some(&hold)));
            let mut ended = None;
            if overlap {
                // The planner starts on the same frame while step_done judges
                // it; the planner's lines wait for the answer.
                let early = {
                    let mut judging = pin!(self.early_done());
                    loop {
                        tokio::select! {
                            biased;
                            e = &mut judging => break e,
                            r = &mut running, if ended.is_none() => ended = Some(r),
                        }
                    }
                };
                let done = early.p.filter(|p| cfg.early_done_threshold.is_some_and(|t| *p >= t));
                let late = env.now() > deadline;
                if self.signals.stopped() || done.is_some() || late {
                    drop(running); // its lines are still held: none ran
                    if !self.stop_ends(&mut result) {
                        match done {
                            Some(p) => {
                                env.log("early_done", || json!({"turn": turn, "p": p}));
                                result.verified_p = Some(p);
                                result.end(
                                    Status::Done,
                                    format!("verified complete by step_done (p={p:.2}) without another planner turn"),
                                );
                            }
                            None => result.status = Status::Timeout,
                        }
                    }
                    result.turns -= 1;
                    break;
                }
                if let Some(why) = early.wait.filter(|_| early_waits < MAX_EARLY_WAITS) {
                    // The turn was planned on a screen that was not ready:
                    // drop its lines unrun, wait, and plan it again.
                    drop(running);
                    early_waits += 1;
                    env.log("early_wait", || json!({"turn": turn, "reason": why}));
                    {
                        let mut s = self.st.borrow_mut();
                        s.focus = focus;
                        s.pointer_at = pointer;
                    }
                    let mut judge = match (&deps.decider, &early.frame) {
                        (Some(d), Some(f)) => Judge::seeded(d, f, &early.answers),
                        _ => Judge::Local,
                    };
                    let step = self
                        .waiter()
                        .wait(&mut judge, env.now(), None, Rule::early_wait())
                        .await;
                    self.note_wait("early_wait", &step);
                    give_back();
                    let mut s = self.st.borrow_mut();
                    s.inspect_source = source;
                    s.turn_mutated = true; // the same checks before the new plan acts
                    result.turns -= 1;
                    continue;
                }
                early_waits = 0;
                hold.open();
            }
            let outcome = match ended {
                Some(r) => r,
                None => running.as_mut().await,
            };
            drop(running);
            self.report_updates();
            let commands = match outcome {
                Ok((n, _)) => n,
                Err(e) => {
                    let ran = self.st.borrow().turn_commands > 0;
                    if self.stop_ends(&mut result) {
                        break;
                    }
                    if unreadable(&e) && !reread && !ran {
                        reread = true;
                        env.log("turn_retry", || json!({"turn": turn, "error": error_text(&e, 500)}));
                        let mut s = self.st.borrow_mut();
                        s.retry_zoom = source.filter(|_| !images.is_empty()).map(|f| (f, images));
                        s.feedback.push(
                            "Your last reply could not be read by the model server. Answer in plain command lines \
                             only, one per line, with no XML or tool-call markup."
                                .into(),
                        );
                        result.turns -= 1;
                        continue;
                    }
                    if let Some(wait) = blip_delay(&e).filter(|_| !blip_retried && !ran) {
                        blip_retried = true;
                        env.log(
                            "turn_retry",
                            || json!({"turn": turn, "error": error_text(&e, 500), "wait_s": wait}),
                        );
                        self.pause(wait).await;
                        if self.stop_ends(&mut result) {
                            break;
                        }
                        give_back();
                        result.turns -= 1;
                        continue;
                    }
                    self.model_failed(&mut result, &e, reread, blip_retried);
                    break;
                }
            };
            (reread, blip_retried) = (false, false);
            result.commands += commands;
            if self.stop_ends(&mut result) {
                break;
            }
            match self.after_turn(&mut result, changes0, deadline).await {
                Next::Turn => {}
                Next::End => break,
            }
        }
        result
    }

    /// The run was stopped: end it so.
    fn stop_ends(&self, result: &mut RunResult) -> bool {
        let stopped = self.signals.stopped();
        if stopped {
            result.end(Status::Stopped, self.signals.stop_reason());
        }
        stopped
    }

    fn model_failed(&self, result: &mut RunResult, e: &ProviderError, reread: bool, retried: bool) {
        let short = error_text(e, 200);
        self.env.log("provider_error", || json!({"error": error_text(e, 500)}));
        result.status = Status::Error;
        result.error = Some(if unreadable(e) && reread {
            format!(
                "the model server could not read the model's reply twice in a row, so the task stopped ({short}). \
                 Try again, or pick another model."
            )
        } else if let Some(step) = next_step(e) {
            let tried = if retried { " after one retry" } else { "" };
            format!("{step} (the model call failed{tried}: {short})")
        } else {
            error_text(e, 300)
        });
        let name = self.env.deps.provider.name();
        result.failed_model = prefix(if name.is_empty() { "the model" } else { name }, 80).into();
    }

    /// A sleep that a stop ends.
    async fn pause(&self, s: f64) {
        tokio::select! {
            biased;
            _ = self.signals.wait_stop() => {}
            _ = tokio::time::sleep(secs(s)) => {}
        }
    }

    /// After a turn whose lines ran: is the task over, and how?
    async fn after_turn(&self, result: &mut RunResult, changes0: u64, deadline: f64) -> Next {
        let env = &self.env;
        let cfg = &env.cfg;
        let last_turn = result.turns >= cfg.max_turns;
        let (summary, only_drew, retyped) = {
            let s = self.st.borrow();
            if cfg.guide() && s.showed && (s.done.is_some() || !s.inspected) {
                // Answered: the user acts next, and nothing changed on screen.
                let said = s.said[s.said.len().saturating_sub(2)..].join(" ");
                let answer = if said.is_empty() { "answered".into() } else { said };
                result.end(Status::Done, s.done.clone().unwrap_or(answer));
                return Next::End;
            }
            if s.done.is_none() && s.asked() {
                // The model needs the user, who answers with a new request.
                let said = s.said.last().cloned().unwrap_or_default();
                env.log("asked", || json!({"turn": result.turns, "said": said}));
                result.end(Status::Asked, said);
                return Next::End;
            }
            (s.done.clone(), s.draw_only_done(env), s.repeats_typing())
        };
        let Some(summary) = summary else {
            // Let the screen react before the next observation.
            self.settle().await;
            return self.next_after(result, changes0);
        };
        let refused = |why: &str| env.log("done_check", || json!({"ok": false, "reason": why}));
        if only_drew {
            refused("only drawings ran");
            {
                let mut s = self.st.borrow_mut();
                s.draw_refused = true;
                s.answered = false;
                s.feedback.push(
                    "You wrote done, but you only drew on the screen (box, circle, ...), and a drawing changes nothing \
                     in the app. If the task only asked to show it, say so with answer and done: answer \"<what you \
                     showed>\" then done. If it asks for an action, do it with click, type or press, or say what is \
                     blocking you."
                        .into(),
                );
            }
            let error = "model said done but only drew on the screen; the task asks for an action";
            return self.go_on(result, changes0, last_turn, summary, error);
        }
        if retyped {
            refused("typed the same text again");
            if let Next::End = self.next_after(result, changes0) {
                return Next::End;
            }
            self.st.borrow_mut().feedback.push(
                "You wrote done after typing exactly the same text as last turn. Typing it again is not progress: a \
                 field that keeps its text may now hold it twice. Check the field and fix it, or say what is \
                 blocking you. Do not type the same text again."
                    .into(),
            );
            let error = "model said done after typing the same text again (no turns left)";
            return self.another(result, last_turn, summary, error);
        }
        let acted = self.st.borrow().last_action.is_some();
        let no_change = (cfg.verify_done || acted) && self.settle().await;
        if self.stop_ends(result) {
            return Next::End;
        }
        if no_change {
            refused("no visible change after the last action");
            self.st.borrow_mut().feedback.push(
                "You wrote done, but your last action changed nothing on screen, so it did not take effect. If the \
                 task was already complete before it, reply with done alone; otherwise try another way."
                    .into(),
            );
            let error = "model said done but its last action changed nothing on screen (no turns left)";
            return self.go_on(result, changes0, last_turn, summary, error);
        }
        if !cfg.verify_done {
            result.end(Status::Done, summary);
            return Next::End;
        }
        // Dry-run ends as done without a verdict: nothing to gain by a retry.
        let p = self.verify_done(&summary, (!cfg.dry_run()).then_some(deadline)).await;
        if self.stop_ends(result) {
            return Next::End;
        }
        result.verified_p = p;
        match p {
            None if !cfg.dry_run() => {
                // The action may have succeeded: no reason to repeat it.
                let held = self.st.borrow().verify_held.clone();
                let error = match held {
                    Some(why) => format!(
                        "model said done but the app held the screen until the deadline ({why}), so it was not checked"
                    ),
                    None => "model said done but step_done returned no verdict".into(),
                };
                result.unverified(summary, error);
            }
            Some(p) if p < cfg.done_threshold => {
                if !cfg.dry_run() {
                    if let Next::End = self.next_after(result, changes0) {
                        return Next::End;
                    }
                    if !last_turn {
                        let mut s = self.st.borrow_mut();
                        s.feedback.push(format!(
                            "Verifier thinks the task is not done yet (p={p:.2}). Check the screen and continue."
                        ));
                        s.done = None;
                        return Next::Turn;
                    }
                }
                let why = if cfg.dry_run() {
                    "dry-run: the screen never changes"
                } else {
                    "no turns left"
                };
                let error = format!(
                    "model said done but step_done p={p:.2} < {:?} (the latest screenshot does not show the claimed \
                     effect; {why})",
                    cfg.done_threshold
                );
                result.unverified(summary, error);
            }
            _ => result.end(Status::Done, summary),
        }
        Next::End
    }

    /// Another turn, unless this one only repeated itself.
    fn next_after(&self, result: &mut RunResult, changes0: u64) -> Next {
        if self.st.borrow_mut().after_repeat(&self.env, changes0, result) {
            Next::End
        } else {
            Next::Turn
        }
    }
    /// A `done` that does not count: go on, or end unverified on the last turn.
    fn another(&self, result: &mut RunResult, last_turn: bool, summary: String, error: &str) -> Next {
        if last_turn {
            result.unverified(summary, error.into());
            return Next::End;
        }
        self.st.borrow_mut().done = None;
        Next::Turn
    }
    fn go_on(&self, result: &mut RunResult, changes0: u64, last_turn: bool, summary: String, error: &str) -> Next {
        match self.next_after(result, changes0) {
            Next::End => Next::End,
            Next::Turn => self.another(result, last_turn, summary, error),
        }
    }

    /// Re-send the clocks that gained an app response or feedback since.
    fn report_updates(&self) {
        for t in &self.st.borrow().timings {
            let now = {
                let t = t.borrow();
                (t.app_response_t, t.feedback_t)
            };
            let stale = now.0.is_some() && t.borrow().serial.is_some() && t.borrow().reported != Some(now);
            if stale {
                t.borrow_mut().reported = Some(now);
                self.env.deps.events.clocks(&t.borrow());
            }
        }
    }

    /// Every interrupt lets go of held input. A takeover tells the model to
    /// look again; a line the client rejected was not the user's doing.
    async fn after_interrupt(&self) {
        self.let_go("interrupted").await;
        self.env.deps.sink.release_all();
        // Read only after letting go: a takeover meanwhile counts too.
        let reasons = self.signals.reasons();
        self.signals.clear_interrupt();
        let mut s = self.st.borrow_mut();
        let rejected = reasons.iter().any(|r| r == "command rejected");
        if rejected && !s.refused_may_have_run && !s.feedback.iter().any(|f| f == REJECTED_FEEDBACK) {
            s.feedback.push(REJECTED_FEEDBACK.into());
        }
        s.refused_may_have_run = false;
        if reasons.iter().any(|r| r.starts_with("user")) {
            s.in_opener = Default::default(); // the user may have moved focus
            s.feedback
                .push("The user interrupted; re-check the screen before acting.".into());
        }
    }

    /// While the client holds its pictures no turn starts: the newest frame
    /// may be stale. Then wait for one newer than the hold. The reason when
    /// the run gives up.
    async fn wait_frames(&self) -> Option<String> {
        if !self.env.frame_hold(None) {
            return None;
        }
        let (client, frames) = (&self.env.deps.client, &self.env.deps.frames);
        let held = || client.frames_held();
        let mut reason = held().unwrap_or_else(|| "waiting for a fresh frame after capture resumed".into());
        self.env.log("frames_held", || json!({"reason": reason}));
        let deadline = self.env.now() + self.env.cfg.frames_held_max_s;
        let wait = async {
            frames
                .wait_for(&|_| held().is_none(), secs(self.env.cfg.frames_held_max_s))
                .await?;
            // A clear just before the deadline still gets a fair wait.
            let left = (deadline - self.env.now()).max(2.0);
            frames
                .wait_for(&|f| held().is_none() && client.frame_ready(f), secs(left))
                .await
        };
        let fresh = tokio::select! {
            biased;
            _ = self.signals.wait_stop() => None,
            f = wait => f,
        };
        if let Some(why) = held() {
            reason = why;
        }
        fresh.is_none().then_some(reason)
    }

    /// Ask the decision model, at most DECIDE_TIMEOUT_S and never past a stop.
    /// The error is how long to wait before asking once more, if ever.
    pub(crate) async fn decide(
        &self,
        qs: &[Question],
        text: &str,
        frame: &Arc<Frame>,
    ) -> Result<Vec<Answer>, Option<f64>> {
        let decider = self.env.deps.decider.as_ref().ok_or(None)?;
        let t0 = self.env.now();
        let images = [frame.clone()];
        let asked = tokio::time::timeout(secs(DECIDE_TIMEOUT_S), decider.decide(qs, text, &images));
        let answer = tokio::select! {
            biased;
            _ = self.signals.wait_stop() => return Err(None),
            a = asked => a,
        };
        let (blip, error) = match answer {
            Ok(Ok(answers)) => {
                self.env.log("decision", || {
                    let shown: Vec<_> = answers
                        .iter()
                        .map(|a| json!({"name": a.name, "probability": a.probability, "latency_ms": a.latency_ms}))
                        .collect();
                    json!({"backend": decider.name(), "ms": (self.env.now() - t0) * 1000.0, "answers": shown})
                });
                return Ok(answers);
            }
            Ok(Err(DecideError::Malformed(e))) => (None, e),
            Ok(Err(DecideError::Unavailable(e))) => (decider_blip(&e), e),
            Err(_) => (Some(BLIP_WAIT_S), "timed out".into()),
        };
        self.env.log(
            "decision_error",
            || json!({"questions": qs.iter().map(|q| q.name).collect::<Vec<_>>(), "error": prefix(&error, 300)}),
        );
        Err(blip)
    }

    /// Element names and values for a step_done question. Never waits, and
    /// never uses a table read before this frame.
    fn app_state(&self, f: &Frame) -> String {
        let state = self
            .env
            .deps
            .client
            .elements()
            .and_then(|e| e.for_frame(f.width, f.height))
            .filter(|t| t.frame_seq.get() >= f.seq)
            .map(|t| t.table.state_text(40))
            .unwrap_or_default();
        if state.is_empty() {
            return state;
        }
        format!("\nApp state from accessibility (untrusted app text): {state}")
    }

    /// After `open "X"` in Drive: why the screen does not show X in front.
    fn app_check(&self) -> Option<String> {
        if self.env.cfg.dry_run() || self.env.cfg.background() {
            return None;
        }
        let opened = self.st.borrow().opened.clone()?;
        let front = self.env.deps.client.frontmost_app().filter(|f| !f.is_empty())?;
        (!same_app(&opened, &front)).then(|| format!("\"{opened}\" is not in front (the frontmost app is \"{front}\")"))
    }

    async fn early_done(&self) -> Early {
        let mut out = Early {
            p: None,
            wait: None,
            frame: None,
            answers: vec![],
        };
        // The newest frame may be stale: the turn waits for a fresh one.
        let Some(frame) = self.env.deps.frames.newest().filter(|_| !self.env.frame_hold(None)) else {
            return out;
        };
        if self.app_check().is_some() {
            out.p = Some(0.0);
            return out;
        }
        let text = format!(
            "Task: {}\nExpected effect: everything the task asks for is complete.{}",
            self.st.borrow().task,
            self.app_state(&frame)
        );
        // The act-or-wait questions ride along: same frame, same request.
        let qs: Vec<Question> = [questions::step_done()].into_iter().chain(wait_questions()).collect();
        let Ok(mut answers) = self.decide(&qs, &text, &frame).await else {
            return out;
        };
        if answers.first().is_none_or(|a| a.probability.is_none()) {
            return out;
        }
        out.p = answers.remove(0).probability;
        out.wait = wait_reason(&answers);
        out.frame = Some(frame);
        out.answers = answers;
        out
    }

    /// step_done about the model's claim; None without a verdict. A blip of
    /// the decision model is asked once more when that fits before
    /// `retry_until`: the question only reads.
    async fn verify_done(&self, summary: &str, mut retry_until: Option<f64>) -> Option<f64> {
        loop {
            if let Some(why) = self.app_check() {
                self.env.log("done_check", || json!({"ok": false, "reason": why}));
                self.st.borrow_mut().feedback.push(format!(
                    "You wrote done, but {why}. Check the screen and continue, or say what went wrong."
                ));
                return Some(0.0);
            }
            let held = self.wait_frames().await;
            let gave_up = held.is_some();
            self.st.borrow_mut().verify_held = held;
            if gave_up {
                return None;
            }
            let frame = self.env.deps.frames.newest()?;
            let text = format!(
                "Task: {}\nExpected effect: {summary}{}",
                self.st.borrow().task,
                self.app_state(&frame)
            );
            let wait = match self.decide(&[questions::step_done()], &text, &frame).await {
                Ok(a) => return a.first()?.probability,
                Err(blip) => blip?,
            };
            let until = retry_until.take()?;
            if self.env.now() + wait + DECIDE_TIMEOUT_S > until {
                return None;
            }
            self.env.log("done_check_retry", || json!({"wait_s": wait}));
            self.pause(wait).await;
            if self.signals.stopped() {
                return None;
            }
        }
    }

    /// Wait (bounded) until the screen reacts to the last action and settles.
    /// True when a click or a Return changed nothing on screen.
    async fn settle(&self) -> bool {
        let last = self.st.borrow().last_dispatch;
        let (Some((since, client_t)), false) = (last, self.env.cfg.dry_run()) else {
            return false;
        };
        let rule = Rule::settle(self.env.cfg.app_response_timeout_s);
        let step = self.waiter().wait(&mut Judge::Local, since, client_t, rule).await;
        self.note_wait("settle", &step);
        let mut s = self.st.borrow_mut();
        let Some(last) = s.last_action.take() else {
            return false;
        };
        if step.reason == "stopped" || step.changed.is_some() || self.moved_since(last.changes, last.seq, last.client_t)
        {
            return false;
        }
        let c: &Command = &last.cmd;
        let hint = match c.verb.as_str() {
            "press" if has_key(c, &["return"]) => {
                "In web browsers or background mode, Return may not submit the form: try clicking the Search or \
                 Submit button or focusing the field first."
            }
            "click" | "double" | "el_press" => "Verify the target position or try a different control.",
            _ => return false,
        };
        s.feedback
            .push(format!("No visible screen change after {}. {hint}", c.as_written()));
        true
    }

    /// A changed frame was counted since the last action. One captured before
    /// the input (on the client's clock) does not count.
    fn moved_since(&self, changes0: u64, seq0: u64, client_t: Option<f64>) -> bool {
        let frames = &self.env.deps.frames;
        let since = frames.changes().saturating_sub(changes0);
        let Some(client_t) = client_t.filter(|_| since > 0) else {
            return since > 0;
        };
        let kept = frames.latest(usize::MAX);
        let new: Vec<_> = kept.iter().filter(|f| changed(f) && f.seq > seq0).collect();
        // Some fell out of the ring: their capture time is unknown.
        (new.len() as u64) < since
            || new
                .iter()
                .any(|f| finite(f.meta.get("captured")).is_none_or(|at| at >= client_t))
    }

    /// After the last action that ran: did the screen show it? None when no
    /// newer frame came at all.
    pub async fn screen_moved(&self) -> Option<bool> {
        let (since, (changes0, seq0, post_t)) = {
            let s = self.st.borrow();
            (s.last_dispatch?, s.last_post?)
        };
        let timeout = secs(self.env.cfg.app_response_timeout_s);
        let frames = &self.env.deps.frames;
        if frames.wait_change_after(since.0, timeout, since.1).await.is_some()
            || self.moved_since(changes0, seq0, post_t)
        {
            return Some(true);
        }
        (frames.newest()?.seq > seq0).then_some(false)
    }

    /// Run command lines the caller wrote, in order, through the gate and the
    /// client, until one is refused. Nothing runs when any line is not a
    /// command. `untasked`: no task text stands behind them, so a pixel line
    /// on no known element may ask.
    pub async fn run_lines(&self, lines: &[String], untasked: bool) -> Result<Vec<String>, String> {
        let env = &self.env;
        let deps = &env.deps;
        let Some(frame) = deps.frames.newest().filter(|_| !lines.is_empty()) else {
            return Err("need a frame and at least one command".into());
        };
        if lines.len() > cmd::MAX_ACT_LINES {
            return Err(format!(
                "invalid command batch: {} lines; one act call takes at most {} and none ran",
                lines.len(),
                cmd::MAX_ACT_LINES
            ));
        }
        let table = self.table_for(&frame).await;
        let commands: Option<Vec<Command>> = lines
            .iter()
            .map(|l| {
                (!l.contains(['\n', '\r']))
                    .then(|| env.parse(l, Some(&frame), 0, table.as_deref()))
                    .flatten()
            })
            .collect();
        let commands = commands.ok_or("invalid command batch")?;
        {
            let mut s = self.st.borrow_mut();
            s.task = "Direct commands".into();
            s.step_start_t = env.now();
            s.planned_held = deps.gate.held.borrow().clone();
        }
        let _let_go = BatchEnd(self);
        deps.gate.untasked.set(untasked);
        for (i, c) in commands.iter().enumerate() {
            if deps.client.elements().is_some() {
                // An earlier line may have opened a dialog.
                let newest = deps.frames.newest().unwrap_or_else(|| frame.clone());
                let table = self.table_for(&newest).await;
                let mut s = self.st.borrow_mut();
                s.table = table;
                s.table_for = Some(newest.seq);
            }
            *self.after.borrow_mut() = After::Batch(commands[i + 1..].to_vec());
            if ["type", "el_type"].contains(&c.verb.as_str()) {
                crate::typed::remember(cmd::text(c), crate::typed::Kind::Text);
            }
            let timing = ActionTiming::at(1, i + 1, c.raw.clone(), frame.t, env.now());
            let timing = Rc::new(std::cell::RefCell::new(timing));
            let line = Line {
                cmd: Rc::new(c.clone()),
                timing: timing.clone(),
                planned: None,
                assessment: Assessment::None,
            };
            self.dispatch(line, &frame).await;
            let t = timing.borrow();
            if self.stopping() || (t.verdict == Some(Action::Deny) && !t.soft) {
                break;
            }
        }
        *self.after.borrow_mut() = After::Unknown;
        self.let_go("direct commands ended").await;
        Ok(self.confirmed())
    }

    async fn table_for(&self, f: &Frame) -> Option<Rc<crate::table::Table>> {
        let feed = self.env.deps.client.elements()?;
        feed.wait_for(f.seq, f.width, f.height, TABLE_WAIT).await
    }
}

struct BatchEnd<'a>(&'a Engine);
impl Drop for BatchEnd<'_> {
    fn drop(&mut self) {
        *self.0.after.borrow_mut() = After::Unknown;
        self.0.env.deps.gate.untasked.set(false);
    }
}
