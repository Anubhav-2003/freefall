//! One planner turn: the request, the reply as it streams, and the watch for
//! a screen that changes under the plan. The reader, the dispatcher and the
//! watch are one future: dropping it ends all three and the model request.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{Frame, Message, ProviderError, Request, Role, questions};
use freefall_gate::Action;
use freefall_lines::elements::MAX_ELEMENTS;
use freefall_lines::{LineParser, Parsed};
use freefall_pycompat::text::{prefix, repr, strip};
use freefall_safety::Gate;
use serde_json::{Value, json};

use crate::clock::ActionTiming;
use crate::cmd;
use crate::engine::{After, Assessment, Engine, Line, Owned, Queue};
use crate::frames::{changed, finite};
use crate::guard::StreamGuard;
use crate::prompt::{Context, PromptOptions, build_context, system_prompt};
use crate::signals::Hold;
use crate::state::{Confirmed, State};
use crate::table::Table;

/// How long a turn waits for the element table read for its frame.
pub(crate) const TABLE_WAIT: Duration = Duration::from_millis(300);
/// Later than any run lasts.
const FOREVER: Duration = Duration::from_secs(86_400);

/// Whatever ends the turn, no line of it is known any more and no risk
/// question asked ahead stays.
struct TurnEnd<'a>(&'a Engine);
impl Drop for TurnEnd<'_> {
    fn drop(&mut self) {
        *self.0.after.borrow_mut() = After::Unknown;
        self.0.env.deps.gate.drop_prefetched();
    }
}

/// How the reply ended.
struct Reply {
    commands: usize,
    /// Cut short by a stop, an interrupt or a reply that is not trusted.
    stopped: bool,
}

struct Asked {
    turn: u32,
    frame: Arc<Frame>,
    table: Option<Rc<Table>>,
    obs_t: f64,
    request_t: f64,
}

/// The lines of one reply as they are parsed.
#[derive(Default)]
struct Intake {
    commands: usize,
    done: bool,
    /// A rejected line stops the rest of its reply: the lines after it were
    /// written on the assumption that it ran.
    rejected: bool,
    skipped: Vec<String>,
}

impl Engine {
    /// Run one turn; its lines wait for `hold`. (commands, stopped early)
    pub(crate) async fn turn(&self, turn: u32, hold: Option<&Hold>) -> Result<(usize, bool), ProviderError> {
        let deps = &self.env.deps;
        let _end = TurnEnd(self);
        let frames = deps.frames.latest(self.env.cfg.frames_per_turn.max(1));
        let Some(frame) = frames.last().cloned() else {
            return Err(ProviderError::new("no frame to plan on"));
        };
        let table = match deps.client.elements() {
            Some(e) => e.wait_for(frame.seq, frame.width, frame.height, TABLE_WAIT).await,
            None => None,
        };
        let request_t = self.env.now();
        let verified = finite(frame.meta.get("verified_t")).unwrap_or(frame.t);
        let asked = Asked {
            turn,
            obs_t: frame.t.max(verified),
            frame: frame.clone(),
            table: table.clone(),
            request_t,
        };
        let request = self.request(&asked, frames);
        self.prefetch_first_press(&asked);
        let queue = Rc::new(Queue::default());
        *self.after.borrow_mut() = After::Reply(queue.clone());
        let work = async {
            tokio::try_join!(self.read(request, &asked, &queue), async {
                self.run_queue(&queue, &frame, hold).await;
                Ok(())
            })
        };
        let reply = tokio::select! {
            biased;
            r = work => r?.0,
            never = self.replan_watch(request_t) => match never {},
        };
        Ok((reply.commands, reply.stopped || self.signals.stopped()))
    }

    /// The state a turn starts with, and its request.
    fn request(&self, a: &Asked, frames: Vec<Arc<Frame>>) -> Request {
        let (env, frame) = (&self.env, &a.frame);
        let deps = &env.deps;
        let mut s = self.st.borrow_mut();
        let s = &mut *s;
        // Zooms are shown again only if the retry still sees the same frame.
        if let Some((_, zooms)) = s.retry_zoom.take().filter(|(f, _)| f.seq == frame.seq) {
            s.extra_images = zooms;
        }
        s.draw_budget.new_turn();
        s.table.clone_from(&a.table);
        s.table_for = Some(frame.seq);
        s.client_stale = false;
        s.planned_held = deps.gate.held.borrow().clone();
        s.plan_app = env.front_bundle();
        for t in &s.timings {
            // This request includes the frames that showed earlier effects.
            let mut t = t.borrow_mut();
            if t.app_response_t.is_some() && t.feedback_t.is_none() && t.app_frame_seq.is_some_and(|q| q <= frame.seq) {
                t.feedback_t = Some(a.request_t);
            }
        }
        if !s.extra_images.is_empty() {
            let zooms: Vec<String> = s
                .extra_images
                .iter()
                .zip(frames.len() + 1..)
                .map(|(crop, i)| format!("Image {i} shows {}", crop.label))
                .collect();
            s.feedback.push(format!(
                "Use image {} for screen coordinates. Zooms from the previous turn use pixel bounds (left, top, \
                 right, bottom). {}.",
                frames.len(),
                zooms.join(". ")
            ));
        }
        let space = env.cfg.space.unwrap_or_else(|| deps.provider.space());
        let recent = &s.confirmed[s.confirmed.len().saturating_sub(12)..];
        let shown = |c: &Confirmed| c.named.as_ref().unwrap_or(&c.line).clone();
        let confirmed: Vec<String> = recent.iter().map(shown).collect();
        let notes = deps
            .tasks
            .active()
            .map(|t| deps.tasks.notes(Some(t.id)))
            .unwrap_or_default();
        let app_notes = deps.app_notes.as_ref().and_then(|n| n.for_app(&env.notes_app()?));
        let elements = a
            .table
            .as_ref()
            .map(|t| t.table.lines(space.as_str(), MAX_ELEMENTS))
            .unwrap_or_default();
        let has_table = a.table.as_ref().is_some_and(|t| !t.table.is_empty());
        let (held, tasks) = (deps.sink.held(), deps.tasks.summary());
        let context = Context {
            task: &s.task,
            turn: a.turn,
            max_turns: env.cfg.max_turns,
            held: &held,
            confirmed: &confirmed,
            confirmed_names: recent.iter().any(|c| c.named.is_some()),
            feedback: &s.feedback,
            tasks_summary: &tasks,
            notes: &notes,
            transcript: &s.transcript,
            hints: &s.hints.iter().map(|h| h.text.as_str()).collect::<Vec<_>>(),
            dry_run: env.cfg.dry_run(),
            space,
            elements: &elements,
            elements_truncated: a.table.as_ref().is_some_and(|t| t.table.truncated),
            guide: env.cfg.guide(),
            app_notes: app_notes.as_ref().map(|(app, lines)| (app.as_str(), &lines[..])),
        };
        let user = build_context(&context, frame);
        // Private hints and per-app notes reach the model, never the run log.
        env.log("turn", || {
            let public = s.hints.iter().filter(|h| !h.private);
            let logged = Context {
                hints: &public.map(|h| h.text.as_str()).collect::<Vec<_>>(),
                app_notes: None,
                ..context.clone()
            };
            json!({
                "turn": a.turn,
                "frame_seq": frame.seq,
                "frame_t": frame.t,
                "request_t": a.request_t,
                "context": build_context(&logged, frame),
                "elements": elements.len(),
                "grab_ms": frame.meta.get("grab_ms"),
                "encode_ms": frame.meta.get("encode_ms"),
            })
        });
        let system = system_prompt(&PromptOptions {
            space,
            pointer: false,
            elements: has_table,
            guide: env.cfg.guide(),
            platform: env.cfg.platform,
            language: &env.cfg.language,
            app_client: env.cfg.app_client,
            draw: env.cfg.draw,
            draw_visible: env.cfg.draw_visible,
        });
        s.feedback.clear();
        let mut images = frames;
        images.append(&mut s.extra_images);
        let message = |role, content| Message { role, content };
        Request {
            messages: vec![message(Role::System, system), message(Role::User, user)],
            images,
            max_tokens: env.cfg.max_tokens,
        }
    }

    /// Guess the first press of a task from the table and have the gate ask
    /// its risk question while the planner writes: only for a line the gate
    /// would ask the decider about.
    fn prefetch_first_press(&self, a: &Asked) {
        let (Some(table), 1, false) = (&a.table, a.turn, self.env.cfg.guide()) else {
            return;
        };
        let s = self.st.borrow();
        let Some(c) = crate::first_press::guess(&s.task, table)
            .and_then(|n| self.env.parse(&format!("press #{n}"), Some(&a.frame), 0, Some(table)))
        else {
            return;
        };
        let gate = &self.env.deps.gate;
        let mut held: Vec<String> = s.planned_held.iter().cloned().collect();
        held.extend(self.env.reported_held());
        let context = s.context();
        if gate.rule_check(&c, &held).is_some()
            || !Gate::always_ask(&c, "", &[], &context, &table.screen).is_empty()
            || !gate.needs_risk_check(&c, &held)
            || gate.fast_allow(&c, &held).is_some()
        {
            return;
        }
        gate.prefetch_risk(&c, Some(a.frame.clone()), &context, &Default::default());
    }

    /// Read the reply: every complete line goes to the queue as its newline
    /// arrives. A stop or an interrupt drops the stream at once.
    async fn read(&self, request: Request, a: &Asked, queue: &Rc<Queue>) -> Result<Reply, ProviderError> {
        let env = &self.env;
        let space = env.cfg.space.unwrap_or_else(|| env.deps.provider.space());
        let mut parser = LineParser::new(
            Some(a.frame.width.into()),
            Some(a.frame.height.into()),
            space.as_str(),
            a.table
                .as_ref()
                .filter(|t| !t.table.is_empty())
                .map(|t| t.items.clone()),
            env.cfg.platform == freefall_gate::Platform::Windows,
        )
        .map_err(ProviderError::new)?;
        let mut stream = env.deps.provider.stream(request);
        let mut guard = StreamGuard::default();
        let mut intake = Intake::default();
        let mut line_start: Option<f64> = None;
        let mut stopped = false;
        let mut cut = false;
        loop {
            let item = tokio::select! {
                biased;
                _ = self.signals.wait_any() => {
                    stopped = true;
                    break;
                }
                item = stream.next() => item,
            };
            let Some(delta) = item else { break };
            let chunk = guard.feed(delta?);
            if let Some(why) = guard.diverged {
                env.log("stream_diverged", || json!({"turn": a.turn, "why": why}));
                self.st.borrow_mut().feedback.push(
                    "Your reply started over with different lines after some had already run. Look at the new \
                     screenshot and plan from there."
                        .into(),
                );
                stopped = true;
                break;
            }
            if chunk.is_empty() {
                continue;
            }
            let now = env.now();
            if line_start.is_none() && !strip(&chunk).is_empty() {
                line_start = Some(now);
            }
            let parsed = parser.feed(&chunk);
            if chunk.contains('\n') {
                let headers_t = stream.timing().headers_at.map(|at| env.deps.clock.from_mono(at));
                self.take(&mut intake, parsed, a, headers_t, line_start.unwrap_or(now), queue);
                line_start = (!strip(&parser.buffer).is_empty()).then_some(now);
            }
        }
        let timing = stream.timing();
        // Closes the request when the reply was cut short.
        drop(stream);
        if !stopped {
            let headers_t = timing.headers_at.map(|at| env.deps.clock.from_mono(at));
            let rest = strip(&parser.buffer).to_string();
            if guard.missing() > 0 {
                env.log("stream_gap", || json!({"turn": a.turn, "waiting": guard.missing()}));
                self.st
                    .borrow_mut()
                    .feedback
                    .push("Part of your reply was lost in transit; the lines after it did not run.".into());
            } else if strip(guard.text()).is_empty() {
                return Err(ProviderError::new("the planner returned no text"));
            } else if timing.truncated && !rest.is_empty() {
                // `click 640 300` cut to `click 640 3` is a valid command the
                // model never meant. The finished lines ran.
                cut = true;
                parser.buffer.clear();
                env.log("reply_cut", || json!({"turn": a.turn, "raw": rest}));
                self.st.borrow_mut().feedback.push(format!(
                    "Your reply was cut off at the token limit, so its last line {} did not run. Resend that \
                     command, and keep replies shorter.",
                    repr(prefix(&rest, 80))
                ));
            } else {
                let now = env.now();
                let parsed = parser.flush();
                self.take(&mut intake, parsed, a, headers_t, line_start.unwrap_or(now), queue);
            }
        }
        queue.close();
        env.log("turn_done", || {
            let ttft = timing
                .first_token_at
                .map(|t| t.saturating_duration_since(timing.request_start).as_secs_f64() * 1000.0);
            json!({
                "turn": a.turn,
                "commands": intake.commands,
                "text": guard.text(),
                "prose": &parser.prose[parser.prose.len().saturating_sub(5)..],
                "ttft_ms": ttft,
                "input_tokens": timing.input_tokens,
                "output_tokens": timing.output_tokens,
                "repeated_chunks": guard.repeats,
                "reordered_chunks": guard.reordered,
                "restarts": guard.restarts,
            })
        });
        let mut s = self.st.borrow_mut();
        let n = intake.skipped.len();
        if n > 0 {
            let shown: Vec<String> = intake.skipped.iter().take(5).map(|r| repr(prefix(r, 80))).collect();
            s.feedback.push(format!(
                "The {n} line(s) after the rejected line did not run: {}{}. Look at the new screenshot and plan \
                 from there.",
                shown.join("; "),
                if n > 5 { "; ..." } else { "" }
            ));
        } else if intake.commands == 0 && !cut && !stopped {
            s.feedback
                .push("Your last reply had no valid command lines. Reply with commands only.".into());
        }
        Ok(Reply {
            commands: intake.commands,
            stopped,
        })
    }

    /// Parsed lines: plan each, start its risk assessment, queue it.
    fn take(
        &self,
        intake: &mut Intake,
        parsed: Vec<Parsed>,
        a: &Asked,
        headers_t: Option<f64>,
        line_start: f64,
        queue: &Rc<Queue>,
    ) {
        let env = &self.env;
        for p in parsed {
            let raw = match &p {
                Parsed::Command(c) => &c.raw,
                Parsed::Rejected(r) => &r.raw,
            };
            if intake.done {
                env.log("after_done", || json!({"turn": a.turn, "raw": raw}));
                continue;
            }
            if intake.rejected {
                env.log("after_rejected", || json!({"turn": a.turn, "raw": raw}));
                intake.skipped.push(raw.clone());
                continue;
            }
            let mut s = self.st.borrow_mut();
            let c = match p {
                Parsed::Rejected(r) => {
                    env.log("rejected", || json!({"raw": r.raw, "reason": r.reason}));
                    s.feedback.push(format!("rejected {}: {}", repr(&r.raw), r.reason));
                    intake.rejected = true;
                    continue;
                }
                Parsed::Command(c) => Rc::new(c),
            };
            intake.commands += 1;
            intake.done = c.verb == "done";
            s.turn_commands = intake.commands; // this turn is never planned again
            if ["type", "el_type"].contains(&c.verb.as_str()) {
                crate::typed::remember(cmd::text(&c), crate::typed::Kind::Text);
            }
            let timing = ActionTiming {
                turn: a.turn,
                index: intake.commands,
                command: c.raw.clone(),
                frame_t: Some(a.obs_t),
                request_t: Some(a.request_t),
                headers_t,
                line_start_t: Some(line_start),
                line_done_t: Some(env.now()),
                ..ActionTiming::default()
            };
            let context = s.context();
            let planned = s.plan(env, &c);
            drop(s);
            let (gate, cmd, frame, plan) = (env.deps.gate.clone(), c.clone(), a.frame.clone(), planned.plan.clone());
            let task = Owned::spawn(async move { gate.assess(&cmd, Some(&frame), &context, &plan).await });
            queue.push(Line {
                cmd: c,
                timing: Rc::new(RefCell::new(timing)),
                planned: Some(planned),
                assessment: Assessment::Task(task),
            });
        }
    }

    /// Run the queued lines, one at a time and in order.
    async fn run_queue(&self, queue: &Queue, frame: &Arc<Frame>, hold: Option<&Hold>) {
        while let Some(line) = queue.next().await {
            if let Some(h) = hold {
                h.wait().await; // an overlapped step_done may still end the task
            }
            let (c, t) = (line.cmd.clone(), line.timing.clone());
            self.dispatch(line, frame).await;
            let (denied, skipped) = {
                let t = t.borrow();
                (t.verdict.is_none_or(|v| v == Action::Deny), t.skipped)
            };
            if self.signals.stopped() || skipped || denied || !cmd::is_mutating(&c.verb) {
                continue;
            }
            self.st.borrow_mut().turn_mutated = true;
            if !self.env.cfg.dry_run() {
                self.watch_app_response(t);
            }
        }
    }

    /// Fill in when the screen first reacted to a line. Runs on into the next
    /// turn: it only fills in clocks.
    fn watch_app_response(&self, t: crate::state::Timing) {
        let Some(at) = t.borrow().dispatched_t else {
            return;
        };
        let frames = self.env.deps.frames.clone();
        let timeout = Duration::from_secs_f64(self.env.cfg.app_response_timeout_s);
        let watch = Owned::spawn(async move {
            if let Some(f) = frames.wait_change_after(at, timeout, None).await {
                let mut t = t.borrow_mut();
                t.app_response_t = Some(f.t);
                t.app_frame_seq = Some(f.seq);
            }
        });
        self.watchers.borrow_mut().push(watch);
    }

    /// An unexpected screen change (not right after our own action) asks
    /// whether the plan still holds. Never returns.
    async fn replan_watch(&self, request_t: f64) -> std::convert::Infallible {
        let cfg = &self.env.cfg;
        if !cfg.replan_check.unwrap_or(!cfg.dry_run()) || cfg.guide() {
            return std::future::pending().await;
        }
        let frames = &self.env.deps.frames;
        let base = frames.newest(); // what the planner was shown
        let mut checked = 0;
        loop {
            let new = |f: &Frame| f.seq > checked && f.t > request_t && changed(f);
            if frames.wait_for(&new, FOREVER).await.is_none() {
                continue;
            }
            let Some(f) = frames.latest(usize::MAX).into_iter().rfind(|f| new(f)) else {
                continue;
            };
            checked = f.seq;
            let own = |s: &State| s.last_dispatch.is_some_and(|(at, _)| f.t - at < 1.0);
            if own(&self.st.borrow()) {
                continue;
            }
            // The client sends a frame's metadata just after its pixels.
            let told = |g: &Frame| {
                g.seq == f.seq && (g.meta.contains_key("changed_rect") || g.meta.contains_key("meta_received"))
            };
            let f = frames.wait_for(&told, Duration::from_millis(100)).await.unwrap_or(f);
            // `base` as the ring knows it now, with its metadata.
            let base = base.as_ref().map(|b| {
                let kept = frames.latest(usize::MAX);
                kept.into_iter().find(|g| g.seq == b.seq).unwrap_or_else(|| b.clone())
            });
            if small_change(&f, base.as_deref(), cfg.replan_min_area) {
                continue; // a caret, a counter, the pointer
            }
            if self.already_changing(&f) && self.same_elements(&f, base.as_deref()).await {
                self.env.log(
                    "replan_skipped",
                    || json!({"frame_seq": f.seq, "why": "same elements, area already changing"}),
                );
                continue;
            }
            let text = {
                let s = self.st.borrow();
                let from = s.confirmed.len().saturating_sub(6);
                let plan: Vec<&str> = s.confirmed[from..].iter().map(|c| c.line.as_str()).collect();
                let plan = if plan.is_empty() {
                    s.task.clone()
                } else {
                    plan.join("; ")
                };
                format!("Task: {}\nPlan so far: {plan}", s.task)
            };
            let answers = self.decide(&[questions::needs_replan()], &text, &f).await;
            let p = answers.ok().and_then(|a| a.first()?.probability);
            if p.is_some_and(|p| p >= 0.6) {
                self.st
                    .borrow_mut()
                    .feedback
                    .push("The screen changed unexpectedly; re-plan from the new screenshot.".into());
                self.interrupt("needs_replan");
                return std::future::pending().await;
            }
        }
    }

    /// The area that changed was already changing on its own in this task (a
    /// video, a ticker). Records it either way.
    fn already_changing(&self, f: &Frame) -> bool {
        const MARGIN: f64 = 8.0;
        let Some([x, y, w, h]) = rect(f) else {
            return false;
        };
        let areas = &mut self.st.borrow_mut().changing_areas;
        let known = areas.iter().any(|[ax, ay, aw, ah]| {
            x >= ax - MARGIN && y >= ay - MARGIN && x + w <= ax + aw + MARGIN && y + h <= ay + ah + MARGIN
        });
        if !known {
            areas.push([x, y, w, h]);
            if areas.len() > 16 {
                areas.remove(0);
            }
        }
        known
    }

    /// The table read for this frame is the one the turn planned on. False
    /// whenever it cannot tell.
    async fn same_elements(&self, f: &Frame, base: Option<&Frame>) -> bool {
        let planned = self.st.borrow().table.clone();
        let (Some(planned), Some(feed), Some(base)) = (planned, self.env.deps.client.elements(), base) else {
            return false;
        };
        if !same_windows(f, base) {
            return false;
        }
        let now = feed
            .wait_for(f.seq, f.width, f.height, Duration::from_millis(200))
            .await;
        now.is_some_and(|now| {
            now.frame_seq.get() >= f.seq
                && (Rc::ptr_eq(&now, &planned)
                    || now.table.table == planned.table.table
                    || now.items.items == planned.items.items)
        })
    }
}

fn rect(f: &Frame) -> Option<[f64; 4]> {
    let a: Vec<f64> = f
        .meta
        .get("changed_rect")?
        .as_array()?
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    a.try_into().ok()
}

fn same_windows(f: &Frame, base: &Frame) -> bool {
    f.meta.get("windows") == base.meta.get("windows") && (f.width, f.height) == (base.width, base.height)
}

/// Only a small region changed ([] = none). Never small when a window
/// appeared or closed or the captured area changed size.
fn small_change(f: &Frame, base: Option<&Frame>, min_area: f64) -> bool {
    if base.is_some_and(|b| !same_windows(f, b)) {
        return false;
    }
    if f.meta
        .get("changed_rect")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        return true;
    }
    rect(f).is_some_and(|r| r[2] * r[3] < min_area * f64::from(f.width) * f64::from(f.height))
}
