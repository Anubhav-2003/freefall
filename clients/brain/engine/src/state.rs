//! What one engine remembers, and what the safety gate needs to know about
//! where a line lands. All of it is synchronous: the async parts of the loop
//! borrow it briefly and never across an await.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use freefall_brain_api::Frame;
use freefall_gate::rules::{FOCUS_KEYS, has_line_break, reported_held};
use freefall_lines::Command;
use freefall_lines::draw::DrawBudget;
use freefall_lines::elements::clean_text;
use freefall_pycompat::text::prefix;
use freefall_safety::{Plan, Verdict, always_ask_target, element_describe, leaves_field_at, presses_focus};
use serde_json::{Value, json};

use crate::clock::ActionTiming;
use crate::cmd::{self, RETURN_KEYS, TEXT_ROLES, has_key, key, role, text};
use crate::config::{BrainConfig, Mode};
use crate::deps::Deps;
use crate::sends::is_search_field;
use crate::shortcuts::{global_shortcut, private_drive_shortcut};
use crate::table::Table;
use crate::typed::scrub_value;
use freefall_gate::rules::CHORD_MODIFIERS;

/// A client.state this long after a focus move reflects it.
const FOCUS_REPORT_LAG_S: f64 = 1.2;
const SECURE_FOCUS_REASON: &str =
    "always asks: credentials: the focused field is a password field, or could not be read";

pub(crate) type Timing = Rc<RefCell<ActionTiming>>;
pub(crate) type Point = (i64, i64);

/// The configuration, the host and what it says now.
pub(crate) struct Env {
    pub cfg: BrainConfig,
    pub deps: Deps,
}

/// c_000000000012 -> 12; 0 for anything else.
fn cmd_serial(id: Option<&Value>) -> u64 {
    id.and_then(Value::as_str)
        .filter(|s| s.len() <= 24)
        .and_then(|s| s.strip_prefix("c_"))
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

impl Env {
    pub fn now(&self) -> f64 {
        self.deps.clock.now()
    }
    pub fn log(&self, kind: &'static str, fields: impl FnOnce() -> Value) {
        if self.deps.events.wants_log() {
            let mut fields = fields();
            scrub_value(&mut fields);
            self.deps.events.log(kind, fields);
        }
    }
    fn windows_keys(&self) -> bool {
        self.cfg.platform == freefall_gate::Platform::Windows
    }
    pub fn parse(&self, line: &str, frame: Option<&Frame>, index: i64, table: Option<&Table>) -> Option<Command> {
        match self.parsed(line, frame, index, table) {
            Some(freefall_lines::Parsed::Command(c)) => Some(c),
            _ => None,
        }
    }
    fn parsed(
        &self,
        line: &str,
        frame: Option<&Frame>,
        index: i64,
        table: Option<&Table>,
    ) -> Option<freefall_lines::Parsed> {
        freefall_lines::parse_line(
            line,
            frame.map(|f| f.width.into()),
            frame.map(|f| f.height.into()),
            index,
            table.map(|t| &t.items),
            self.windows_keys(),
        )
    }

    /// Keys the client reports down, as the gate names them.
    pub fn reported_held(&self) -> Vec<String> {
        reported_held(self.deps.client.held().as_deref(), self.windows_keys())
            .into_iter()
            .collect()
    }
    pub fn held_keys(&self) -> BTreeSet<String> {
        self.deps.gate.held_keys(&self.reported_held())
    }
    pub fn mouse_held(&self) -> bool {
        self.deps.gate.mouse_held(&self.reported_held())
    }

    /// The target app when the session has one (input goes only there), else
    /// the app the client reports in front.
    pub fn notes_app(&self) -> Option<String> {
        match &self.cfg.target_app {
            Some(t) if !t.is_empty() => Some(t.clone()),
            _ => self.deps.client.frontmost_app(),
        }
    }

    fn focus_report(&self) -> Option<(Value, u64)> {
        let (report, received_t) = self.deps.client.focus()?;
        let (moved_t, moved_serial) = self.deps.session.focus_moved.get();
        if received_t < moved_t + FOCUS_REPORT_LAG_S || !report.is_object() {
            return None;
        }
        // Older than the last focus move, or naming a command this session
        // never sent: not a report to trust.
        let after = cmd_serial(report.get("after_cmd"));
        (moved_serial..=self.deps.session.serial.get())
            .contains(&after)
            .then_some((report, after))
    }

    /// The element with keyboard focus as the client last reported it, or
    /// None when the report may predate the last line that moved focus.
    /// Untrusted app text, read only by the gate.
    pub fn client_focus(&self) -> Option<Value> {
        let (report, _) = self.focus_report()?;
        let role = clean_text(report.get("role")).filter(|r| !r.is_empty())?;
        let mut el = json!({"role": prefix(&role, 64)});
        for (from, to) in [("title", "title"), ("context", "dialog")] {
            if let Some(v) = clean_text(report.get(from)).filter(|v| !v.is_empty()) {
                el[to] = v.into();
            }
        }
        Some(el)
    }

    /// Bundle id of the app keys go to, trusted only from a report read
    /// after the last command this session sent finished.
    pub fn front_bundle(&self) -> Option<String> {
        self.client_focus()?;
        let (_, after) = self.focus_report()?;
        self.deps
            .client
            .frontmost_bundle()
            .filter(|b| b.chars().count() <= 255 && after == self.deps.session.serial.get())
    }

    /// This session reads element tables, so a frame without one is a failed
    /// read.
    fn reads_tables(&self) -> bool {
        self.deps.client.elements().is_some_and(|e| e.reads_tables())
    }

    /// The client holds its pictures, or `frame` (None: the newest) is from
    /// before the hold ended.
    pub fn frame_hold(&self, frame: Option<&Arc<Frame>>) -> bool {
        let client = &self.deps.client;
        client.frames_held().is_some()
            || match frame.cloned().or_else(|| self.deps.frames.newest()) {
                Some(f) => !client.frame_ready(&f),
                None => false,
            }
    }
}

/// One command line, planned: what the gate is told and what the dispatcher
/// needs of the moment it streamed in.
#[derive(Default)]
pub(crate) struct Planned {
    pub plan: Plan,
    /// What had focus when the line was planned (lines that type or press).
    pub focus_at: Option<Vec<Value>>,
    /// Where a `hold mouse` line presses.
    pub hold_at: Option<Point>,
}

pub(crate) struct Confirmed {
    pub line: String,
    /// The planner's copy, naming the element: untrusted app text the safety
    /// checker never sees.
    pub named: Option<String>,
}

pub(crate) struct Hint {
    pub text: String,
    /// Kept out of the run log (the user's memory).
    pub private: bool,
}

/// The last line that acted and succeeded.
pub(crate) struct Mutation {
    pub cmd: Rc<Command>,
    pub changes: u64,
    pub seq: u64,
    pub client_t: Option<f64>,
}

#[derive(Default)]
pub(crate) struct State {
    pub task: String,
    pub task_from_partial: bool,
    pub confirmed: Vec<Confirmed>,
    pub feedback: Vec<String>,
    pub transcript: Vec<String>,
    pub hints: Vec<Hint>,
    pub said: Vec<String>,
    pub timings: Vec<Timing>,
    pub extra_images: Vec<Arc<Frame>>,
    pub inspect_source: Option<Arc<Frame>>,
    pub retry_zoom: Option<(Arc<Frame>, Vec<Arc<Frame>>)>,
    pub draw_budget: DrawBudget,

    /// The table shown to the model this turn, and the frame it should be for.
    pub table: Option<Rc<Table>>,
    pub table_for: Option<u64>,
    /// Where pointer and focus will be once the lines planned so far ran.
    pub pointer_at: Option<Point>,
    pub focus: Option<Value>,
    /// A line planned this turn moves focus: the client's report is old.
    pub client_stale: bool,
    pub planned_held: BTreeSet<String>,
    pub plan_app: Option<String>,
    /// Where the held mouse button went down.
    pub held_at: Option<Point>,
    /// The client found a password field the brain could not name.
    pub secure_focus: bool,

    pub done: Option<String>,
    pub last_dispatch: Option<(f64, Option<f64>)>,
    pub last_action: Option<Mutation>,
    /// The same, kept after a settle (`screen_moved`).
    pub last_post: Option<(u64, u64, Option<f64>)>,
    pub step_start_t: f64,

    pub turn_no: u32,
    pub turn_mutated: bool,
    pub turn_commands: usize,
    pub turn_verbs: BTreeSet<String>,
    pub turn_actions: Vec<String>,
    pub inspected: bool,
    pub showed: bool,
    pub refused_turn: bool,
    pub refused_may_have_run: bool,
    pub turn_strokes: u32,
    pub stroke_points: u32,
    pub stroke_capped: bool,
    pub turn_typed: bool,
    pub turn_submits: bool,
    pub turn_launches: bool,

    pub opened: Option<String>,
    pub last_open_url: Option<(String, f64)>,
    pub open_again_skips: usize,
    pub open_again_streak: u32,
    pub prev_actions: Vec<String>,
    pub prev_done: bool,
    pub repeat_streak: u32,
    pub refused_streak: u32,
    pub repeat_blocked: Vec<String>,
    pub repeat_tail: Option<String>,
    pub retyped: bool,
    pub same_line: Option<String>,
    pub same_count: u32,
    pub same_changes: u64,
    pub same_since: f64,
    pub same_skipped: Vec<String>,

    /// Sends that ran, as (turn, what).
    pub sent: Vec<(u32, SendKey)>,
    pub typed: String,
    pub typed_since_click: String,
    pub in_opener: Opener,
    pub spoke: bool,
    pub answered: bool,
    pub draw_refused: bool,
    pub ran_action: bool,
    pub drew: bool,

    /// Refusals in a row, and the turns of the last refused line and of the
    /// last line that ran.
    pub recoveries: u32,
    pub refused_line: Option<String>,
    pub refused_turn_no: u32,
    pub ran_turn_no: Option<u32>,

    pub changing_areas: Vec<[f64; 4]>,
    pub verify_held: Option<String>,
}

/// How a send goes out, where it lands and the text typed before it.
pub(crate) type SendKey = [String; 3];

/// What a shortcut may have opened: keys go there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Opener {
    #[default]
    None,
    AppSearch,
    AddressBar,
}

fn arg<'a>(cmd: &'a Command, k: &str) -> Option<&'a Value> {
    cmd.args.get(k).filter(|v| v.is_object())
}

impl State {
    pub fn context(&self) -> String {
        let from = self.confirmed.len().saturating_sub(4);
        let recent: Vec<&str> = self.confirmed[from..].iter().map(|c| c.line.as_str()).collect();
        format!("Task: {}\nRecent: {}", self.task, recent.join("; "))
    }
    pub fn note(&mut self, cmd: &Command, status: &str) {
        self.confirmed.push(Confirmed {
            line: format!("{} ({status})", cmd.as_written()),
            named: None,
        });
    }
    /// The same, naming the element an element line acted on: numbers belong
    /// to one turn's table.
    pub fn note_element(&mut self, cmd: &Command, status: &str) {
        self.note(cmd, status);
        if let (Some(el), Some(last)) = (cmd::element(cmd), self.confirmed.last_mut()) {
            last.named = Some(format!("{} on {} ({status})", cmd.as_written(), element_describe(el)));
        }
    }

    pub fn hit(&self, at: Point) -> Option<Value> {
        self.table.as_ref()?.hit(at.0, at.1).map(|(_, el)| el.clone())
    }
    /// The element a line acts on: its own, or the one under its point.
    pub fn acts_on(&self, cmd: &Command) -> Option<Value> {
        match arg(cmd, "element") {
            Some(el) => Some(el.clone()),
            None => self.hit(cmd::xy(cmd)?),
        }
    }

    /// What Space or Return would press: the planned focus and the client's
    /// report, unless a line planned since may have moved focus.
    pub fn focused(&self, env: &Env) -> Vec<Value> {
        let report = if self.client_stale { None } else { env.client_focus() };
        self.focus.iter().cloned().chain(report).collect()
    }

    /// A line that did not run was planned as if it would: drop the focus it
    /// planned.
    pub fn not_run(&mut self, cmd: &Command) {
        if cmd::moves_focus(cmd) {
            self.focus = None;
        }
    }

    /// What the gate needs about where a line lands. Once per command, in
    /// command order: it also advances the planned pointer, focus and held
    /// keys, which streamed lines are assessed against before the earlier
    /// lines have run.
    pub fn plan(&mut self, env: &Env, c: &Command) -> Planned {
        let v = c.verb.as_str();
        let k = key(c);
        let held = self.planned_held.clone();
        let app = self.plan_app.clone();
        let focus_before = self.focus.clone();
        let focus_key = (v == "press" && has_key(c, FOCUS_KEYS)) || (v == "hold" && FOCUS_KEYS.contains(&k));
        let presses = focus_key || (v == "type" && text(c).contains([' ', '\n', '\r']));
        let screen: &[Value] = self.table.as_ref().map_or(&[], |t| &t.screen);

        let focus_at = ["press", "hold", "type", "el_type"]
            .contains(&v)
            .then(|| self.focused(env));
        let under = |at: Option<Point>| at.and_then(|p| self.hit(p)).into_iter().collect::<Vec<_>>();
        let mouse = ["hold", "release"].contains(&v) && (k == "mouse" || (k == "all" && held.contains("mouse")));
        let targets = match v {
            "click" | "double" => under(cmd::xy(c)),
            "drag" => under(Some((c.int("x2"), c.int("y2")))),
            _ if mouse && self.pointer_at.is_some() => under(self.pointer_at),
            _ if presses => focus_at.clone().unwrap_or_default(),
            // One word typed into a password, sign-in, signature or card
            // field always asks, so that field is the target.
            "type" => focus_at
                .iter()
                .flatten()
                .filter(|f| !always_ask_target(f, screen, "", true).is_empty())
                .cloned()
                .collect(),
            _ => vec![],
        };
        let mut blind = "";
        if env.reads_tables() {
            if ["click", "double", "drag"].contains(&v)
                || (["hold", "release"].contains(&v) && ["mouse", "all"].contains(&k))
            {
                blind = self.table_blind();
            } else if presses && targets.is_empty() {
                blind = "the focused element is unknown";
            }
        }
        // Only acting lines are checked against the rest of the screen.
        let screen = if cmd::is_mutating(v) || v == "release" {
            screen.to_vec()
        } else {
            vec![]
        };

        // Planned state after this line.
        match v {
            "move" | "click" | "double" | "scroll" => self.pointer_at = cmd::xy(c).or(self.pointer_at),
            "drag" => self.pointer_at = Some((c.int("x2"), c.int("y2"))),
            "hold" => {
                self.planned_held.insert(k.into());
            }
            "release" if k == "all" => self.planned_held.clear(),
            "release" => {
                self.planned_held.remove(k);
            }
            _ => {}
        }
        if cmd::moves_focus(c) {
            self.client_stale = true;
            self.focus = self.focus_after(c, targets.first(), focus_key);
        }
        let hit = match v {
            "click" | "double" => targets.first().cloned(),
            "move" | "scroll" => cmd::xy(c).and_then(|p| self.hit(p)),
            _ => None,
        };
        if !keeps_app(c, hit.as_ref(), focus_before.as_ref(), &held, env.cfg.clicks_keep_app()) {
            self.plan_app = None;
        }
        let mut held: Vec<String> = held.into_iter().collect();
        held.extend(env.reported_held());
        Planned {
            plan: Plan {
                under: String::new(),
                targets,
                held,
                allow_fast: true,
                app,
                screen,
                blind: blind.into(),
            },
            focus_at,
            hold_at: if cmd::is_mouse(c) { self.pointer_at } else { None },
        }
    }

    fn focus_after(&self, c: &Command, target: Option<&Value>, focus_key: bool) -> Option<Value> {
        let v = c.verb.as_str();
        match v {
            // A typed Tab or Escape can move focus to a control nobody named.
            "el_type" | "type" if leaves_field_at(text(c)).is_some() => None,
            "el_focus" | "el_type" => arg(c, "element").cloned(),
            // Return in a search field opens what it found.
            "type" => self
                .focus
                .clone()
                .filter(|f| !(has_line_break(text(c)) && is_search_field(f))),
            _ if focus_key || ["el_press", "click", "double"].contains(&v) => {
                // A text field keeps focus once clicked; a button may open a
                // dialog whose default button takes it.
                let el = if v == "el_press" { arg(c, "element") } else { target }?;
                let returns = has_key(c, RETURN_KEYS) || (v == "hold" && RETURN_KEYS.contains(&key(c)));
                (TEXT_ROLES.contains(&role(el)) && !(returns && is_search_field(el))).then(|| el.clone())
            }
            _ => None,
        }
    }

    /// Why this turn's table cannot name what a pixel line lands on, or "".
    fn table_blind(&self) -> &'static str {
        match &self.table {
            None => "the element table for this frame could not be read",
            Some(t) if self.table_for.is_some_and(|seq| t.frame_seq.get() < seq) => {
                "the element table is older than the frame, so what the line lands on is unknown"
            }
            Some(_) => "",
        }
    }

    /// Space or Return into a password field the client found asks, whatever
    /// the confirmations setting.
    pub fn secure_focus_asks(&self, c: &Command, v: Verdict) -> Verdict {
        if self.secure_focus
            && v.action != freefall_gate::Action::Deny
            && !v.force
            && presses_focus(c)
            && cmd::element(c).is_none()
        {
            return ask(SECURE_FOCUS_REASON.into(), v);
        }
        v
    }

    /// Why Guide, Background, Private Drive or an earlier refusal keeps a
    /// line from running at all.
    pub fn refuses(&self, env: &Env, c: &Command, releasing: bool) -> bool {
        let cfg = &env.cfg;
        if cfg.guide() {
            return !cmd::guide_allows(&c.verb);
        }
        // Letting go of what is held always runs.
        if releasing || (self.refused_turn && self.lets_go(env, c)) {
            return false;
        }
        self.refused_turn
            || (cfg.background() && global_shortcut(c, cfg.platform, &env.held_keys()))
            || (cfg.private_drive() && private_drive_shortcut(c, cfg.platform, &env.held_keys()))
    }

    fn lets_go(&self, env: &Env, c: &Command) -> bool {
        c.verb == "release" && (key(c) != "mouse" || self.held_at.is_some() || env.mouse_held())
    }

    /// Why a line may not run under this turn's mouse-drawing limits. Counts
    /// it when it may.
    pub fn stroke_limit(&mut self, env: &Env, c: &Command) -> Option<String> {
        if self.stroke_capped {
            return (!self.lets_go(env, c)).then(|| "an earlier line went past the drawing limit".into());
        }
        if c.verb == "drag" || (c.verb == "hold" && key(c) == "mouse") {
            if self.turn_strokes >= cmd::MAX_STROKES_PER_TURN {
                return Some(format!("more than {} strokes in one turn", cmd::MAX_STROKES_PER_TURN));
            }
            self.turn_strokes += 1;
            if c.verb == "hold" {
                self.stroke_points = 0;
            }
        } else if c.verb == "move" && (self.held_at.is_some() || env.mouse_held()) {
            if self.stroke_points >= cmd::MAX_STROKE_POINTS {
                return Some(format!(
                    "more than {} move points in one stroke",
                    cmd::MAX_STROKE_POINTS
                ));
            }
            self.stroke_points += 1;
        }
        None
    }

    /// Why a draw line may not go out (capability, limits).
    pub fn draw_refusal(&mut self, env: &Env, c: &Command) -> Option<String> {
        if !env.cfg.draw && !cmd::is_legacy_ink(c) {
            return Some(
                "this client cannot draw that; use say, point, or plain circle, arrow and highlight \
                 lines without labels, ids or options"
                    .into(),
            );
        }
        self.draw_budget.check(&c.verb, &c.args, env.now())
    }

    /// Everything a new turn starts without.
    pub fn new_turn(&mut self, turn: u32, now: f64) {
        self.turn_mutated = false;
        self.inspected = false;
        self.showed = false;
        self.refused_turn = false;
        self.turn_strokes = 0;
        self.stroke_points = 0;
        self.stroke_capped = false;
        self.turn_verbs.clear();
        self.turn_actions.clear();
        self.repeat_blocked.clear();
        self.open_again_skips = 0;
        self.same_line = None;
        self.same_count = 0;
        self.repeat_tail = None;
        self.turn_typed = false;
        self.turn_submits = false;
        self.turn_launches = false;
        self.turn_no = turn;
        self.turn_commands = 0;
        self.step_start_t = now;
    }

    pub fn mode_is_acting(env: &Env) -> bool {
        !matches!(env.cfg.mode, Mode::DryRun | Mode::Guide)
    }
}

/// The verdict `v`, turned into a question whatever the setting.
pub(crate) fn ask(reason: String, v: Verdict) -> Verdict {
    Verdict {
        action: freefall_gate::Action::Confirm,
        reason,
        force: true,
        fast: false,
        confirmed: false,
        ..v
    }
}
pub(crate) fn verdict(action: freefall_gate::Action, reason: &str) -> Verdict {
    Verdict {
        action,
        reason: reason.into(),
        risk: None,
        decision_ms: None,
        backend: String::new(),
        fast: false,
        force: false,
        confirmed: false,
    }
}
pub(crate) fn secure_field_question() -> Verdict {
    ask(SECURE_FOCUS_REASON.into(), verdict(freefall_gate::Action::Confirm, ""))
}

/// A planned line after which keys surely still go to the same app: typing,
/// a move or scroll onto a known element, a click on a text input when clicks
/// cannot move the keys, or a plain key while the planned focus is a text
/// input.
fn keeps_app(
    c: &Command,
    hit: Option<&Value>,
    focus: Option<&Value>,
    held: &BTreeSet<String>,
    clicks_keep_app: bool,
) -> bool {
    let is_input = |el: Option<&Value>| el.is_some_and(|e| TEXT_ROLES.contains(&role(e)));
    if held.iter().any(|k| CHORD_MODIFIERS.contains(&k.as_str())) {
        return false;
    }
    match c.verb.as_str() {
        "move" | "scroll" => cmd::xy(c).is_none() || hit.is_some(),
        "wait" | "say" | "note" | "point" | "inspect" | "type" => true,
        "click" | "double" => clicks_keep_app && is_input(hit),
        "el_focus" | "el_type" | "el_press" => clicks_keep_app && is_input(arg(c, "element")),
        "press" => !has_key(c, CHORD_MODIFIERS) && is_input(focus),
        _ => false,
    }
}
