//! Act or wait: one decision per step in place of fixed waits. Port of
//! `freefall/brain/settle.py`. A step waits while the screen still changes
//! (not a caret, not an area that was changing before the action), while a
//! page loads or a sheet opens; it acts otherwise. Hard upper bounds end
//! every wait.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{Answer, Decider, Frame, Question, questions};
use freefall_lines::Command;
use serde_json::Value;

use crate::clock::SessionClock;
use crate::deps::ClientState;
use crate::frames::{FrameSource, changed, shows_after};
use crate::signals::Signals;
use crate::table::Table;

/// No real change for this long: the screen stopped moving.
const QUIET_S: f64 = 0.3;
/// A window or sheet that appeared this recently may still be sliding in.
const OPEN_S: f64 = 0.35;
/// After a turn, at most this long past the reaction window to settle.
const SETTLE_EXTRA_S: f64 = 1.0;
/// A probability at or above this means wait; below UNSURE means no.
const WAIT_THRESHOLD: f64 = 0.7;
const UNSURE: f64 = 0.3;
const CARET_PX: f64 = 4.0;
const SPINNER_SHARE: f64 = 0.01;
const SPINNER_REPEATS: usize = 3;
const BUSY_ROLES: &[&str] = &[
    "AXBusyIndicator",
    "AXProgressIndicator",
    "progress bar",
    "progressbar",
    "busy",
];
const WAIT_LINE_QUIET_S: f64 = 0.6;
/// Re-plans one step may make while the early check says "not ready".
pub(crate) const MAX_EARLY_WAITS: u32 = 2;

type Rect = [f64; 4];

/// Loading, opening, another agent acting: a probability each, None when the
/// judge cannot tell.
type Looks = [Option<f64>; 3];
const REASONS: [&str; 3] = ["loading", "opening", "other_acting"];
const UNSURE_REASONS: [&str; 3] = ["unsure:loading", "unsure:opening", "unsure:other_acting"];

struct View<'a> {
    since: f64,
    now: f64,
    client_t: Option<f64>,
    deadline: f64,
    frames: Vec<Arc<Frame>>,
    table: Option<Rc<Table>>,
    /// Read once when the step starts: the ring keeps only a few frames.
    churn: &'a [Rect],
    before: Option<&'a Arc<Frame>>,
}

impl View<'_> {
    fn after(&self, f: &Frame) -> bool {
        shows_after(f, self.since, self.client_t)
    }
    /// Changed after the action, in the last second, with a known area.
    fn recent(&self) -> impl DoubleEndedIterator<Item = (&Arc<Frame>, Rect)> {
        self.frames
            .iter()
            .filter(|f| changed(f) && f.t > self.now - 1.0 && self.after(f))
            .filter_map(|f| Some((f, rect(f)?)))
    }
}

/// The changed area the client reported; None when it is empty or unknown.
fn rect(f: &Frame) -> Option<Rect> {
    let a = f.meta.get("changed_rect")?.as_array()?;
    let mut out = [0.0; 4];
    if a.len() != 4 {
        return None;
    }
    for (o, v) in out.iter_mut().zip(a) {
        *o = v.as_f64()?;
    }
    Some(out)
}
fn inside([x, y, w, h]: Rect, [ax, ay, aw, ah]: Rect) -> bool {
    const M: f64 = 8.0;
    x >= ax - M && y >= ay - M && x + w <= ax + aw + M && y + h <= ay + ah + M
}
fn caret(r: Rect) -> bool {
    r[2].min(r[3]) <= CARET_PX
}
fn area(f: &Frame) -> f64 {
    f64::from(f.width) * f64::from(f.height)
}

/// Areas that kept changing on their own before the action (a video, a
/// ticker): they changed at least twice at the same place and cover less
/// than half the frame.
fn churn_areas(frames: &[Arc<Frame>], since: f64, client_t: Option<f64>) -> Vec<Rect> {
    let rects: Vec<Rect> = frames
        .iter()
        .filter(|f| !shows_after(f, since, client_t) && changed(f))
        .filter_map(|f| rect(f).filter(|r| !caret(*r) && r[2] * r[3] < 0.5 * area(f)))
        .collect();
    (0..rects.len())
        .filter(|&i| rects[..i].iter().any(|o| inside(rects[i], *o) || inside(*o, rects[i])))
        .map(|i| rects[i])
        .collect()
}

/// Changed frames after the action that move the screen. A frame without a
/// reported area always counts.
fn real_changes<'v>(v: &'v View) -> Vec<&'v Arc<Frame>> {
    v.frames
        .iter()
        .filter(|f| changed(f) && v.after(f))
        .filter(|f| rect(f).is_none_or(|r| !caret(r) && !v.churn.iter().any(|a| inside(r, *a))))
        .collect()
}

fn small_square(f: &Frame, r: Rect) -> bool {
    !caret(r) && r[2] * r[3] <= SPINNER_SHARE * area(f) && (0.5..=2.0).contains(&(r[2] / r[3]))
}
/// The newest change is a small square that changed at the same place
/// SPINNER_REPEATS times in the last second.
fn spinner(v: &View) -> bool {
    let Some((f, r)) = v.recent().next_back() else {
        return false;
    };
    small_square(f, r)
        && v.recent()
            .filter(|(f, o)| small_square(f, *o) && (inside(*o, r) || inside(r, *o)))
            .count()
            >= SPINNER_REPEATS
}

/// A busy or progress indicator in the table that is moving: the screen
/// changed where it is.
fn busy_table(v: &View) -> bool {
    let (Some(table), Some(newest)) = (&v.table, v.frames.last()) else {
        return false;
    };
    if table.frame_seq.get() < newest.seq {
        return false;
    }
    table
        .screen
        .iter()
        .filter(|el| BUSY_ROLES.contains(&crate::cmd::role(el)))
        .any(|el| {
            let n = |k: &str| el.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            let (x, y, w, h) = (n("x"), n("y"), n("w"), n("h"));
            v.recent()
                .any(|(_, r)| x < r[0] + r[2] && r[0] < x + w && y < r[1] + r[3] && r[1] < y + h)
        })
}

/// Another window count than before the step, on a frame under OPEN_S old.
fn window_opened(v: &View) -> bool {
    let (Some(before), Some(newest)) = (v.before, v.frames.last()) else {
        return false;
    };
    let count = |f: &Frame| f.meta.get("windows").filter(|w| !w.is_null()).cloned();
    match (count(before), count(newest)) {
        (Some(a), Some(b)) => a != b && v.after(newest) && v.now - newest.t < OPEN_S,
        _ => false,
    }
}

/// Who judges whether the screen is ready.
pub(crate) enum Judge<'a> {
    /// Signals the brain already has, no model call.
    Local,
    /// Three typed questions in one decider request, once per frame.
    Decision {
        decider: &'a Rc<dyn Decider>,
        asked: Option<(u64, Looks)>,
    },
}

fn looks_of(answers: &[Answer]) -> Looks {
    ["page_loading", "sheet_opening", "agent_acting"]
        .map(|n| answers.iter().find(|a| a.name == n).and_then(|a| a.probability))
}

impl Judge<'_> {
    pub fn seeded<'a>(decider: &'a Rc<dyn Decider>, frame: &Frame, answers: &[Answer]) -> Judge<'a> {
        Judge::Decision {
            decider,
            asked: Some((frame.seq, looks_of(answers))),
        }
    }
    async fn look(&mut self, v: &View<'_>) -> Looks {
        let yes = |b: bool| Some(if b { 1.0 } else { 0.0 });
        match self {
            Judge::Local => [yes(busy_table(v) || spinner(v)), yes(window_opened(v)), Some(0.0)],
            Judge::Decision { decider, asked } => {
                let Some(frame) = v.frames.last() else {
                    return [None; 3];
                };
                if let Some((_, l)) = asked.as_ref().filter(|(seq, _)| *seq == frame.seq) {
                    return *l;
                }
                let budget = Duration::from_secs_f64((v.deadline - v.now).max(0.01));
                let (qs, images) = (wait_questions(), [frame.clone()]);
                let looks = match tokio::time::timeout(budget, decider.decide(&qs, "", &images)).await {
                    Ok(Ok(a)) => looks_of(&a),
                    // Unknown is not "no": wait for a new frame or the cap.
                    _ => [Some(1.0), None, None],
                };
                *asked = Some((frame.seq, looks));
                looks
            }
        }
    }
}

/// The three judgments, for a request that already sends the frame.
pub(crate) fn wait_questions() -> [Question; 3] {
    [
        questions::page_loading(),
        questions::sheet_opening(),
        questions::agent_acting(),
    ]
}

/// The first of the three answered at or above the threshold.
pub(crate) fn wait_reason(answers: &[Answer]) -> Option<&'static str> {
    let l = looks_of(answers);
    (0..3)
        .find(|&i| l[i].is_some_and(|p| p >= WAIT_THRESHOLD))
        .map(|i| REASONS[i])
}

/// A `wait MS` line may end before MS: every line after it is known and none
/// aims at a screen point or a key.
pub(crate) fn may_end_early(after: &[Command]) -> bool {
    const OK: &[&str] = &[
        "el_press",
        "el_type",
        "el_focus",
        "say",
        "answer",
        "el_answer",
        "done",
        "note",
        "task",
        "wait",
    ];
    !after.is_empty() && after.iter().all(|c| OK.contains(&c.verb.as_str()))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Rule {
    react_s: f64,
    cap_s: f64,
    need_reaction: bool,
    /// The frame that shows the reaction is judged at once.
    trust_first: bool,
    /// Real changes needed before a still screen may end the step.
    min_changes: usize,
    quiet_s: f64,
}

impl Rule {
    /// After a turn.
    pub fn settle(react_s: f64) -> Rule {
        Rule {
            react_s,
            cap_s: react_s + SETTLE_EXTRA_S,
            need_reaction: true,
            trust_first: true,
            min_changes: 1,
            quiet_s: QUIET_S,
        }
    }
    /// The check made alongside the next turn said the screen is not ready.
    pub fn early_wait() -> Rule {
        Rule {
            react_s: 0.0,
            cap_s: SETTLE_EXTRA_S + QUIET_S,
            need_reaction: false,
            trust_first: false,
            min_changes: 0,
            quiet_s: QUIET_S,
        }
    }
    /// A planner's `wait MS` line: ends early only after two changes and a
    /// still screen.
    pub fn wait_line(cap_s: f64) -> Rule {
        Rule {
            react_s: cap_s,
            cap_s,
            need_reaction: false,
            trust_first: false,
            min_changes: 2,
            quiet_s: QUIET_S.max(WAIT_LINE_QUIET_S.min(cap_s / 4.0)),
        }
    }
}

/// How one step's wait ended.
#[derive(Debug, Clone)]
pub(crate) struct StepWait {
    pub waited_s: f64,
    /// settled | no_change | cap | stopped
    pub reason: &'static str,
    /// The first frame that showed a reaction.
    pub changed: Option<Arc<Frame>>,
    pub looks: u32,
    /// Each "wait" reason, in order.
    pub waits: Vec<&'static str>,
}

pub(crate) struct Waiter<'a> {
    pub frames: &'a dyn FrameSource,
    pub client: &'a dyn ClientState,
    pub clock: SessionClock,
    pub signals: &'a Signals,
}

impl Waiter<'_> {
    /// Return on a new frame, a stop, or at `at`.
    async fn next_frame_or(&self, seq: u64, at: f64) {
        // Never 0 for a time still ahead: a remainder under a nanosecond would
        // return at once, again and again, until the clock moves.
        let left = Duration::from_secs_f64((at - self.clock.now()).max(0.001));
        tokio::task::yield_now().await;
        let newer = |f: &Frame| f.seq > seq;
        tokio::select! {
            biased;
            _ = self.signals.wait_stop() => {}
            _ = self.frames.wait_for(&newer, left) => {}
        }
    }

    /// One step's wait. `since`: when its last action was posted (session
    /// time; `client_t` on the client's clock). At most `react_s` for a
    /// first reaction, then until the screen settles, `cap_s` in all.
    pub async fn wait(&self, judge: &mut Judge<'_>, since: f64, client_t: Option<f64>, rule: Rule) -> StepWait {
        let t0 = self.clock.now();
        let deadline = t0 + rule.cap_s;
        let frames = self.frames.latest(usize::MAX);
        let churn = churn_areas(&frames, since, client_t);
        let before = frames.iter().rfind(|f| !shows_after(f, since, client_t)).cloned();
        let mut out = StepWait {
            waited_s: 0.0,
            reason: "settled",
            changed: None,
            looks: 0,
            waits: vec![],
        };
        let react = Duration::from_secs_f64(rule.react_s.min(rule.cap_s).max(0.0));
        if !react.is_zero() {
            out.changed = tokio::select! {
                biased;
                _ = self.signals.wait_stop() => None,
                f = self.frames.wait_change_after(since, react, client_t) => f,
            };
        }
        if !self.signals.stopped() && out.changed.is_none() && rule.need_reaction {
            out.reason = "no_change";
            out.waited_s = self.clock.now() - t0;
            return out;
        }
        let mut rechecked = [false; 3];
        let mut first = rule.trust_first && out.changed.is_some();
        let again = |out: &mut StepWait, why| {
            if out.waits.last() != Some(&why) {
                out.waits.push(why);
            }
        };
        loop {
            if self.signals.stopped() {
                out.reason = "stopped";
                break;
            }
            let now = self.clock.now();
            if now >= deadline {
                out.reason = "cap";
                break;
            }
            let frames = self.frames.latest(usize::MAX);
            let newest = frames.last().cloned();
            let view = View {
                since,
                now,
                client_t,
                deadline,
                table: newest
                    .as_ref()
                    .and_then(|f| self.client.elements()?.for_frame(f.width, f.height)),
                frames,
                churn: &churn,
                before: before.as_ref(),
            };
            let seq = newest.as_ref().map_or(0, |f| f.seq);
            let changes = real_changes(&view);
            // The reaction the step already saw always counts.
            let seen = out
                .changed
                .as_ref()
                .is_some_and(|c| !changes.iter().any(|f| f.seq == c.seq));
            if changes.len() + usize::from(seen) < rule.min_changes {
                again(&mut out, "reaction");
                self.next_frame_or(seq, deadline).await;
                continue;
            }
            if !first && let Some(at) = changes.last().map(|f| f.t + rule.quiet_s).filter(|at| *at > now) {
                again(&mut out, "changing");
                self.next_frame_or(seq, at.min(deadline)).await;
                continue;
            }
            let looks = judge.look(&view).await;
            out.looks += 1;
            let mut wake = now + QUIET_S;
            let why = if let Some(i) = (0..3).find(|&i| looks[i].is_some_and(|p| p >= WAIT_THRESHOLD)) {
                if let Some(n) = newest.filter(|n| i == 1 && n.t + OPEN_S > now) {
                    wake = wake.min(n.t + OPEN_S);
                }
                REASONS[i]
            } else if let Some(i) = (0..3).find(|&i| looks[i].is_some_and(|p| p >= UNSURE) && !rechecked[i]) {
                rechecked[i] = true;
                UNSURE_REASONS[i]
            } else {
                break;
            };
            first = false;
            out.waits.push(why);
            self.next_frame_or(seq, wake.min(deadline)).await;
        }
        out.waited_s = self.clock.now() - t0;
        out
    }
}
