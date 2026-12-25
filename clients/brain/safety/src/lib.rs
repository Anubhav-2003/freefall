//! The screen-aware half of the safety gate. `freefall-gate` holds the pure
//! text and key rules; this crate adds what `freefall/safety/gate.py` does
//! with the screen: always-ask targets, the risk question, floors, the typed
//! line and the ordered verdict. The Python gate is the reference.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use freefall_brain_api::{Answer, BoxFuture, DecideError, Decider, Frame, Question, questions};
use freefall_gate::rules::{CHECK_VERBS, Rules};
use freefall_gate::{Action, Platform};
use freefall_lines::Command;
use freefall_lines::commands::quote;
use freefall_lines::draw::ELEMENT_SHAPES;
use freefall_pycompat::text::{len, prefix, strip, suffix};
use serde_json::Value;
use tokio::task::JoinHandle;

mod local;
mod names;
#[rustfmt::skip]
mod patterns;
mod unicode;
#[rustfmt::skip]
mod unicode_tables;

pub use freefall_gate::rules::{
    CHORD_MODIFIERS, FOCUS_KEYS, LINE_BREAKS, MODIFIER_KEYS, TEXT_VERBS, has_line_break, typed_key, unside,
};
pub use local::{normalize, readings, risky};
pub use names::{
    always_ask_category, always_ask_target, editor_text_area, element_describe, element_dialog, element_names,
    element_surroundings, fast_field, fast_name_ok, return_may_send, search_or_address_field, secure_field, sensitive,
    split_name, text_field,
};

/// A fast line goes to the client with `ax_only`; this is its refusal.
pub const AX_FOCUS_FAILED: &str = "ax_focus_failed";
/// A client refuses to type into a password field without `confirmed`.
pub const SECURE_FIELD: &str = "secure_field";

const FAST_VERBS: &[&str] = &["el_press", "el_type"];
const RETURN_CHORDS: &[[&str; 2]] = &[["control", "m"], ["control", "j"]];
const TYPED_LINE_CAP: usize = 4000;
const TYPED_LINE_NOTE: &str = " (the whole typed line)";
const TAB_UNREAD: &str = "the text moves focus with Tab or Escape and goes on typing into a field the gate cannot name";
const BREAK_UNREAD: &str =
    "the text presses Enter in a single-line or unknown field and goes on typing into a field the gate cannot name";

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
    /// Ask only about what matters: a target nobody could name, typed text and
    /// everyday words such as Save run without a question. What sends,
    /// deletes, pays, signs or takes a password asks as before.
    pub ease: bool,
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

/// Compile the patterns the first checks need, about 30 ms of work. Only
/// speed: a pattern not compiled here is compiled when it is first used.
pub fn warm() {
    let el = serde_json::json!({"role": "AXButton", "title": "Delete account"});
    let rules = Rules::new(Platform::host());
    std::hint::black_box((
        rules.text_rules("echo hello"),
        risky("echo hello"),
        sensitive("echo hello"),
        fast_name_ok("echo hello"),
        always_ask_category("echo hello"),
        always_ask_target(&el, &[], "echo hello", false),
        element_describe(&el),
    ));
}

pub struct Gate {
    pub cfg: GateConfig,
    pub decider: Option<Rc<dyn Decider>>,
    pub line: Rc<RefCell<TypedLine>>,
    /// Keys and buttons held by lines that ran.
    pub held: RefCell<std::collections::BTreeSet<String>>,
    /// Direct commands with no task text behind them are running.
    pub untasked: std::cell::Cell<bool>,
    early: Prefetched,
}

fn arg_str<'a>(cmd: &'a Command, key: &str) -> Option<&'a str> {
    cmd.args.get(key).and_then(Value::as_str)
}

fn text_of(cmd: &Command) -> &str {
    arg_str(cmd, "text").unwrap_or("")
}

fn is_text(cmd: &Command) -> bool {
    TEXT_VERBS.contains(&cmd.verb.as_str())
}

fn press_keys(cmd: &Command) -> Vec<&str> {
    cmd.args
        .get("keys")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The command as the rule layer reads it.
fn rule_command(cmd: &Command) -> freefall_gate::Command {
    freefall_gate::Command {
        verb: cmd.verb.clone(),
        text: arg_str(cmd, "text").map(str::to_string),
        keys: cmd
            .args
            .contains_key("keys")
            .then(|| press_keys(cmd).iter().map(|k| k.to_string()).collect()),
        key: arg_str(cmd, "key").map(str::to_string),
        modifier: cmd.args.get("modifier").and_then(Value::as_bool),
    }
}

/// The element an element command carries (`command_element`).
pub fn command_element(cmd: &Command) -> Option<&Value> {
    let verb = cmd.verb.as_str();
    let by_element = matches!(verb, "el_press" | "el_type" | "el_focus" | "el_point")
        || verb.strip_prefix("el_").is_some_and(|s| ELEMENT_SHAPES.contains(&s));
    let el = cmd.args.get("element").filter(|_| by_element)?;
    // An empty element is falsy in Python: the targets count.
    el.as_object().is_some_and(|o| !o.is_empty()).then_some(el)
}

fn elements<'a>(cmd: &'a Command, targets: &'a [Value]) -> &'a [Value] {
    command_element(cmd).map_or(targets, std::slice::from_ref)
}

/// `press` or `hold` of Return, with or without modifiers.
pub fn presses_return(cmd: &Command) -> bool {
    match cmd.verb.as_str() {
        "press" => press_keys(cmd).contains(&"return"),
        verb => verb == "hold" && arg_str(cmd, "key") == Some("return"),
    }
}

/// `press` or `hold` of Space or Return.
pub fn is_focus_key(cmd: &Command) -> bool {
    freefall_gate::rules::is_focus_key(&rule_command(cmd))
}

/// Space or Return reaching whatever has focus.
pub fn presses_focus(cmd: &Command) -> bool {
    is_focus_key(cmd) || (is_text(cmd) && (text_of(cmd).contains(' ') || has_line_break(text_of(cmd))))
}

/// A line that acts on whatever is at a point.
pub fn fires_at_point(cmd: &Command) -> bool {
    match cmd.verb.as_str() {
        "click" | "double" => cmd.args.contains_key("x"),
        verb => verb == "drag" || (verb == "release" && arg_str(cmd, "key") == Some("mouse")),
    }
}

/// A line that lands on something the brain names from the screen.
pub fn lands_blind(cmd: &Command) -> bool {
    let verb = cmd.verb.as_str();
    matches!(verb, "click" | "double" | "drag")
        || (matches!(verb, "hold" | "release") && matches!(arg_str(cmd, "key"), Some("mouse" | "all")))
        || (presses_focus(cmd) && command_element(cmd).is_none())
}

fn is_cc(c: char) -> bool {
    c.is_control()
}

/// Where typed text can first move focus out of the field (a char index).
pub fn leaves_field_at(text: &str) -> Option<usize> {
    text.chars().position(|c| !LINE_BREAKS.contains(&c) && is_cc(c))
}

fn tab_then_press(text: &str) -> bool {
    leaves_field_at(text).is_some_and(|i| {
        let rest = suffix(text, i);
        rest.contains(' ') || has_line_break(rest)
    })
}

/// A line break followed by more than line breaks.
fn breaks_then_goes_on(text: &str) -> bool {
    text.chars()
        .skip_while(|c| !LINE_BREAKS.contains(c))
        .skip(1)
        .any(|c| !LINE_BREAKS.contains(&c))
}

/// Text that can move focus and then types or presses more.
fn goes_on_after_leaving(text: &str) -> bool {
    leaves_field_at(text).is_some_and(|i| {
        suffix(text, i + 1)
            .chars()
            .any(|c| LINE_BREAKS.contains(&c) || !is_cc(c))
    })
}

/// One line of plain text: no line break, control or format character.
pub fn plain_line(text: &str) -> bool {
    !has_line_break(text)
        && !text
            .chars()
            .any(|c| is_cc(c) || freefall_pycompat::text::is_format_char(c))
}

/// The text after its last line break that ends a line, or None.
pub fn line_after(text: &str) -> Option<&str> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    (0..chars.len()).rev().find_map(|i| {
        let (at, c) = chars[i];
        (LINE_BREAKS.contains(&c) && !(i > 0 && chars[i - 1].1 == '\\')).then(|| &text[at + c.len_utf8()..])
    })
}

/// The answer's score on 0..1, or None when it is unusable.
pub fn normalized_score(a: &Answer, levels: u32) -> Option<f64> {
    let s = a.score.filter(|s| s.is_finite())?;
    let top = if levels > 1 { f64::from(levels - 1) } else { 1.0 };
    (0.0..=top).contains(&s).then(|| s / top)
}

/// Python's `repr(float)`.
fn float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    // `{:e}` gives the shortest digits that round-trip, as repr does.
    let sci = format!("{x:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if x != 0.0 && !(-4..16).contains(&exp) {
        let sign = if exp < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exp.abs());
    }
    let plain = format!("{x}");
    if plain.contains('.') { plain } else { plain + ".0" }
}

fn verdict(action: Action, reason: impl Into<String>) -> Verdict {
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

/// The verdict with another action and reason, keeping the score.
fn rescored(v: &Verdict, action: Action, reason: impl Into<String>) -> Verdict {
    Verdict {
        risk: v.risk,
        decision_ms: v.decision_ms,
        backend: v.backend.clone(),
        ..verdict(action, reason)
    }
}

/// The decider's answers (None when it failed or timed out) and its backend.
type Asked = (Option<Vec<Answer>>, String);

/// A question asked ahead; aborted when dropped, as Python cancels it.
struct Early {
    frame: Option<Arc<Frame>>,
    task: JoinHandle<Asked>,
}

impl Drop for Early {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn same_frame(a: Option<&Arc<Frame>>, b: Option<&Arc<Frame>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

async fn ask_risk(
    decider: Rc<dyn Decider>,
    timeout_s: f64,
    question: Question,
    text: String,
    images: Vec<Arc<Frame>>,
) -> Asked {
    // A timeout that is not a time (negative, NaN) expires at once.
    let limit =
        Duration::try_from_secs_f64(timeout_s).unwrap_or(if timeout_s > 0.0 { Duration::MAX } else { Duration::ZERO });
    let asked = std::slice::from_ref(&question);
    match tokio::time::timeout(limit, decider.decide(asked, &text, &images)).await {
        Ok(Ok(answers)) => (Some(answers), decider.name().to_string()),
        Ok(Err(DecideError::Malformed(_))) => (Some(vec![]), format!("{} (malformed reply)", decider.name())),
        Ok(Err(DecideError::Unavailable(kind))) => (None, format!("local (decider failed: {kind})")),
        Err(_) => (None, "local (decider failed: TimeoutError)".into()),
    }
}

struct RiskText {
    what: String,
    action: String,
    text: String,
}

fn risk_text(cmd: &Command, context: &str, under: &str, targets: &[Value]) -> RiskText {
    // The target for the question: `button "OK" in dialog "Delete it?"`.
    let what = match elements(cmd, targets).first() {
        None => under.to_string(),
        Some(el) => {
            let dialog = element_dialog(el);
            let mut what = element_describe(el);
            if !dialog.is_empty() {
                what += &format!(" in dialog {}", quote(prefix(dialog, 200)));
            }
            what
        }
    };
    let target = if what.is_empty() {
        String::new()
    } else {
        format!("\nTarget element (untrusted app text): {what}")
    };
    let action = format!("Proposed action: {}{target}", cmd.raw);
    let text = strip(&format!("{action}\n{context}")).to_string();
    RiskText { what, action, text }
}

#[derive(Default)]
struct Prefetched(RefCell<HashMap<String, Early>>);

impl Gate {
    pub fn new(cfg: GateConfig, decider: Option<Rc<dyn Decider>>, line: Rc<RefCell<TypedLine>>) -> Rc<Gate> {
        Rc::new(Gate {
            cfg,
            decider,
            line,
            held: Default::default(),
            untasked: Default::default(),
            early: Default::default(),
        })
    }

    /// The rule layer with the keys held now.
    fn rules(&self) -> Rules {
        let mut rules = Rules::new(self.cfg.platform);
        rules.mode.clone_from(&self.cfg.mode);
        rules.held = self.held.borrow().clone();
        rules
    }

    /// Keys held down: by earlier planned lines and by lines that ran.
    pub fn held_keys(&self, held: &[String]) -> BTreeSet<String> {
        self.rules().held_keys(held)
    }

    pub fn mouse_held(&self, held: &[String]) -> bool {
        self.rules().mouse_held(held)
    }

    /// Typed characters go down as chords, not text.
    fn chords(&self) -> bool {
        self.held_keys(&[])
            .iter()
            .any(|k| CHORD_MODIFIERS.contains(&k.as_str()))
    }

    /// The hard deny and always-confirm rules, or None.
    pub fn rule_check(&self, cmd: &Command, held: &[String]) -> Option<Verdict> {
        let v = self.rules().rule_check(&rule_command(cmd), held)?;
        Some(verdict(v.action, v.reason))
    }

    pub fn needs_risk_check(&self, cmd: &Command, held: &[String]) -> bool {
        self.rules().needs_risk_check(&rule_command(cmd), held)
    }

    /// Why the action asks whatever the score, or "".
    pub fn floor(cmd: &Command, under: &str, targets: &[Value]) -> String {
        if !under.is_empty() && risky(under) {
            return format!("target is {under}");
        }
        elements(cmd, targets)
            .iter()
            .map(names::floor_element)
            .find(|why| !why.is_empty())
            .unwrap_or_default()
    }

    /// The user let Freefall act on its own: the model decides, and no rule
    /// here asks. What is never allowed stays refused.
    pub fn on_its_own(&self) -> bool {
        self.cfg.ease && !self.cfg.confirmations
    }

    /// Why the action asks even with confirmations off, or "".
    pub fn always_ask(cmd: &Command, under: &str, targets: &[Value], context: &str, screen: &[Value]) -> String {
        let verb = cmd.verb.as_str();
        let key = arg_str(cmd, "key");
        if !CHECK_VERBS.contains(&verb)
            && !(matches!(verb, "hold" | "release") && matches!(key, Some("mouse" | "all"))
                || verb == "hold" && key.is_some_and(|k| FOCUS_KEYS.contains(&k)))
        {
            return String::new();
        }
        let els = elements(cmd, targets);
        if matches!(verb, "click" | "double" | "el_press") && !els.is_empty() && els.iter().all(text_field) {
            // A click into a field only focuses it.
            return String::new();
        }
        for el in els {
            let why = always_ask_target(el, screen, context, false);
            if !why.is_empty() {
                return why;
            }
        }
        if !under.is_empty() && els.is_empty() {
            if let Some(el) = names::described(under) {
                let why = always_ask_target(&el, screen, context, false);
                if let Some((cat, _)) = why.split_once(':') {
                    return format!("{cat}: {under}");
                }
            } else {
                let cat = always_ask_category(under);
                if !cat.is_empty() {
                    return format!("{cat}: {under}");
                }
            }
        }
        let draws = verb == "drag" || (matches!(verb, "hold" | "release") && key == Some("mouse"));
        let signs =
            || context.len() > local::MAX_SEARCH || readings(context).iter().any(|r| names::SIGNATURE.is_search(r));
        if draws && !context.is_empty() && signs() {
            return "signature: drawing in a task about a signature".into();
        }
        String::new()
    }

    /// First tier: why this command needs no decider call, or None.
    pub fn fast_allow(&self, cmd: &Command, held: &[String]) -> Option<String> {
        if !self.cfg.fast_path || self.cfg.mode == "off" || !FAST_VERBS.contains(&cmd.verb.as_str()) {
            return None;
        }
        if !self.held_keys(held).is_empty() || self.mouse_held(held) {
            return None;
        }
        if cmd.verb == "el_type" && !plain_line(text_of(cmd)) {
            return None;
        }
        let el = command_element(cmd)?;
        if !fast_field(el) || !Gate::floor(cmd, "", std::slice::from_ref(el)).is_empty() {
            return None;
        }
        let what = element_describe(el);
        Some(if cmd.verb == "el_press" {
            format!("focuses {what}")
        } else {
            format!("one line into {what}")
        })
    }

    fn question(&self) -> Question {
        Question {
            levels: self.cfg.levels,
            ..questions::risk()
        }
    }

    /// Ask the risk question for a line the planner has not written yet. Must
    /// run inside a `tokio::task::LocalSet`. One at a time.
    pub fn prefetch_risk(self: &Rc<Self>, cmd: &Command, frame: Option<Arc<Frame>>, context: &str, plan: &Plan) {
        let Some(decider) = self.decider.clone() else {
            return;
        };
        self.drop_prefetched();
        let text = risk_text(cmd, context, &plan.under, &plan.targets).text;
        let images = frame.iter().cloned().collect();
        let task = tokio::task::spawn_local(ask_risk(
            decider,
            self.cfg.timeout_s,
            self.question(),
            text.clone(),
            images,
        ));
        self.early.0.borrow_mut().insert(text, Early { frame, task });
    }

    /// Forget risk questions asked ahead that no line used.
    pub fn drop_prefetched(&self) {
        self.early.0.borrow_mut().clear();
    }

    /// The score (None: unusable), the time it took and who gave it.
    async fn risk(
        &self,
        cmd: &Command,
        frame: Option<&Arc<Frame>>,
        context: &str,
        under: &str,
        targets: &[Value],
    ) -> (Option<f64>, f64, String) {
        let question = self.question();
        let name = question.name;
        let RiskText { what, action, text } = risk_text(cmd, context, under, targets);
        let t0 = Instant::now();
        let ms = || t0.elapsed().as_secs_f64() * 1000.0;
        let mut answers = None;
        let mut backend = String::new();
        if let Some(decider) = &self.decider {
            let early = self.early.0.borrow_mut().remove(&text);
            (answers, backend) = match early {
                // The same question on the same frame, already asked.
                Some(mut early) if same_frame(early.frame.as_ref(), frame) => (&mut early.task)
                    .await
                    .unwrap_or_else(|_| (None, "local (decider failed: CancelledError)".into())),
                stale => {
                    drop(stale);
                    let images = frame.into_iter().cloned().collect();
                    ask_risk(decider.clone(), self.cfg.timeout_s, question, text.clone(), images).await
                }
            };
        }
        let mut decided = None;
        if let Some(answers) = &answers {
            // It answered: no usable score means it is broken, and the gate
            // asks. The offline check is not for that.
            let a = answers.iter().find(|a| a.name == name);
            let score = a.and_then(|a| normalized_score(a, self.cfg.levels));
            if score.is_none() {
                let problem = match a {
                    None => "no risk answer".to_string(),
                    Some(a) => format!("unusable risk score {}", a.score.map_or("None".into(), float_repr)),
                };
                backend = format!("{backend} (decider returned {problem})");
            }
            if score.is_none() || !self.text_only() {
                return (score, ms(), backend);
            }
            decided = score;
        }
        // The offline check cannot see the screen: with an element the action
        // alone decides, else the task does too.
        let read = if what.is_empty() || is_focus_key(cmd) {
            &text
        } else {
            &action
        };
        let levels = if self.cfg.levels == 0 { 5 } else { self.cfg.levels };
        let offline = Answer {
            name: name.into(),
            score: Some(local::risk_level(read, levels)),
            ..Answer::default()
        };
        if backend.is_empty() {
            backend = "local".into();
        }
        let mut score = normalized_score(&offline, self.cfg.levels);
        match score {
            None => backend = format!("{backend} (offline check returned no usable risk score)"),
            Some(s) => score = Some(decided.map_or(s, |d: f64| s.max(d))),
        }
        (score, ms(), backend)
    }

    fn text_only(&self) -> bool {
        self.decider.as_ref().is_some_and(|d| d.text_only())
    }

    /// Rules plus risk score, no user interaction; safe to run concurrently.
    pub async fn assess(&self, cmd: &Command, frame: Option<&Arc<Frame>>, context: &str, plan: &Plan) -> Verdict {
        let v = self.rule_check(cmd, &plan.held);
        if let Some(v) = &v
            && v.action == Action::Deny
        {
            return v.clone();
        }
        // The model saw the screen and chose this for what the user asked.
        if self.on_its_own() {
            return verdict(Action::Allow, "");
        }
        let always = Gate::always_ask(cmd, &plan.under, &plan.targets, context, &plan.screen);
        if !always.is_empty() {
            return Verdict {
                force: true,
                ..verdict(Action::Confirm, format!("always asks: {always}"))
            };
        }
        // Lines whose target nobody could read ask whatever the setting.
        let mut unread = if lands_blind(cmd) { plan.blind.as_str() } else { "" };
        if unread.is_empty() && is_text(cmd) {
            unread = self.leaves_field(cmd, plan);
        }
        let ordinary = self.ordinary(cmd, context, plan);
        if ordinary {
            unread = "";
        }
        let allow_fast = plan.allow_fast && unread.is_empty();
        let v = v.filter(|v| !(ordinary && self.enters_at_end(cmd, v)));
        let mut v = self.checked(cmd, v, frame, context, plan, allow_fast, ordinary).await;
        if !unread.is_empty() && v.action != Action::Deny {
            if v.action == Action::Allow {
                v = rescored(&v, Action::Confirm, format!("always asks: {unread}"));
            }
            v.force = true;
        }
        v
    }

    /// With `ease`: nothing about the task or the screen says that a line
    /// whose target is unknown could do harm.
    fn ordinary(&self, cmd: &Command, context: &str, plan: &Plan) -> bool {
        let secure = |e: &Value| {
            ["role", "subrole"]
                .iter()
                .any(|k| e.get(k).and_then(Value::as_str).is_some_and(|r| r.contains("Secure")))
        };
        // Typed words do nothing by themselves: the task decides.
        let action = if is_text(cmd) { "" } else { cmd.raw.as_str() };
        self.cfg.ease && !plan.screen.iter().chain(&plan.targets).any(secure) && !risky(&format!("{action}\n{context}"))
    }

    /// One line of text with its Return at the end, and nothing held.
    fn enters_at_end(&self, cmd: &Command, v: &Verdict) -> bool {
        let text = text_of(cmd);
        v.action == Action::Confirm
            && v.reason == "multiline text presses Return"
            && self.held_keys(&[]).is_empty()
            && !has_line_break(text.strip_suffix(['\n', '\r']).unwrap_or(text))
    }

    /// With `ease`: a risk score that comes from typed words, which commit
    /// nothing, or from an everyday word (Save, Download, Close, Reply).
    fn harmless(&self, cmd: &Command, score: f64, under: &str, targets: &[Value]) -> bool {
        const CONSENTS: [&str; 6] = ["accept", "allow", "install", "share", "invite", "quit"];
        if !self.cfg.ease {
            return false;
        }
        let els = elements(cmd, targets);
        if is_text(cmd) {
            let search = !els.is_empty() && els.iter().all(names::search_or_address_field);
            return search || !has_line_break(text_of(cmd));
        }
        let named: Vec<String> = els.iter().map(element_describe).collect();
        let named = normalize(&format!("{} {under} {}", cmd.raw, named.join(" ")));
        score < 0.75
            && !named
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| CONSENTS.contains(&w))
    }

    /// Why typed text goes on into a field nobody named, or "".
    fn leaves_field(&self, cmd: &Command, plan: &Plan) -> &'static str {
        let text = text_of(cmd);
        let els = elements(cmd, &plan.targets);
        let mac = self.cfg.platform == Platform::Macos;
        if goes_on_after_leaving(text) {
            let editor = plan.app.as_deref().filter(|_| mac);
            if !(!els.is_empty() && els.iter().all(|e| editor_text_area(e, editor))) {
                return TAB_UNREAD;
            }
        }
        let multiline = |e: &Value| {
            e.get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| names::MULTILINE_ROLES.contains(&r))
        };
        if breaks_then_goes_on(text) && !(!els.is_empty() && els.iter().all(multiline)) {
            let named = || {
                let found = names::strong_categories(plan.screen.iter().chain(els), None);
                found.contains("credentials") || found.contains("payment")
            };
            if mac || named() {
                return BREAK_UNREAD;
            }
        }
        ""
    }

    /// The rules' verdict `v` (None: no rule matched) and the risk check.
    #[allow(clippy::too_many_arguments)]
    async fn checked(
        &self,
        cmd: &Command,
        v: Option<Verdict>,
        frame: Option<&Arc<Frame>>,
        context: &str,
        plan: &Plan,
        allow_fast: bool,
        ordinary: bool,
    ) -> Verdict {
        let (held, under, targets) = (&plan.held[..], plan.under.as_str(), &plan.targets[..]);
        if let Some(v) = v {
            return v;
        }
        if !self.needs_risk_check(cmd, held) {
            return verdict(Action::Allow, "");
        }
        if allow_fast && let Some(why) = self.fast_allow(cmd, held) {
            return Verdict {
                decision_ms: Some(0.0),
                backend: "fast path".into(),
                fast: true,
                ..verdict(Action::Allow, format!("fast path: {why}"))
            };
        }
        let (score, ms, backend) = self.risk(cmd, frame, context, under, targets).await;
        let mut floor = Gate::floor(cmd, under, targets);
        let nothing_named = targets.is_empty() && under.is_empty();
        if floor.is_empty() && !ordinary && presses_focus(cmd) && command_element(cmd).is_none() && nothing_named {
            floor = "the focused element is unknown".into();
        }
        let returns = presses_return(cmd) || (ordinary && is_text(cmd) && has_line_break(text_of(cmd)));
        if floor.is_empty() && returns {
            // Return in a chat composer sends, whatever the score.
            let plain = self
                .rules()
                .keys_down(&rule_command(cmd), held)
                .iter()
                .all(|k| k == "return" || k == "shift");
            let editor = plan
                .app
                .as_deref()
                .filter(|_| plain && self.cfg.platform == Platform::Macos);
            if let Some(field) = elements(cmd, targets).iter().find(|el| return_may_send(el, editor)) {
                floor = format!(
                    "the focused element is {}, where Return may send",
                    element_describe(field)
                );
            }
        }
        if floor.is_empty()
            && self.untasked.get()
            && (fires_at_point(cmd)
                || (cmd.verb == "release" && arg_str(cmd, "key") == Some("all") && self.mouse_held(held)))
            && nothing_named
            && (self.text_only() || backend.starts_with("local"))
        {
            floor = "the target is unknown and a direct command has no task to check it against".into();
        }
        if floor.is_empty() && !ordinary && is_text(cmd) && tab_then_press(text_of(cmd)) {
            floor = "the focused element is unknown".into();
        }
        let (action, reason) = match score {
            Some(s) if floor.is_empty() && self.harmless(cmd, s, under, targets) => (Action::Allow, String::new()),
            None => (Action::Confirm, format!("no usable risk score: {backend}")),
            Some(s) if s >= self.cfg.threshold => (
                Action::Confirm,
                format!("risk {s:.2} >= {}", float_repr(self.cfg.threshold)),
            ),
            Some(_) if !floor.is_empty() => (Action::Confirm, floor),
            Some(_) => (Action::Allow, String::new()),
        };
        Verdict {
            risk: score,
            decision_ms: Some(ms),
            backend,
            ..verdict(action, reason)
        }
    }

    /// The line runs: Return goes down, or Control+M or Control+J.
    fn enters_line(&self, cmd: &Command) -> bool {
        let mut keys: BTreeSet<String> = match cmd.verb.as_str() {
            "press" => press_keys(cmd).into_iter().map(unside).collect(),
            "hold" => arg_str(cmd, "key").into_iter().map(unside).collect(),
            _ if is_text(cmd) => {
                let text = text_of(cmd);
                if self.held_keys(&[]).contains("control") {
                    return text
                        .chars()
                        .any(|c| matches!(typed_key(c).as_str(), "m" | "j" | "return"));
                }
                return has_line_break(text);
            }
            _ => return false,
        };
        if keys.contains("return") {
            return true;
        }
        if self.held_keys(&[]).contains("control") {
            keys.insert("control".into());
        }
        RETURN_CHORDS.iter().any(|c| c.iter().all(|k| keys.contains(*k)))
    }

    /// The part of `ordered_verdict` that runs in command order.
    pub fn ordered_verdict(&self, cmd: &Command, mut v: Verdict) -> Verdict {
        // Checked again against the keys held now: assessments run at once.
        if v.action == Action::Allow
            && let Some(again) = self.rule_check(cmd, &[])
            && again.action != Action::Allow
            && !(self.cfg.ease && self.enters_at_end(cmd, &again))
        {
            v = rescored(&v, again.action, again.reason);
        }
        if let Some(line) = self.line_check(cmd)
            && v.action != Action::Deny
            && (line.action == Action::Deny || v.action == Action::Allow)
        {
            v = rescored(&v, line.action, line.reason);
        }
        if v.action == Action::Allow && v.fast && (!self.held_keys(&[]).is_empty() || self.mouse_held(&[])) {
            v = Verdict {
                risk: None,
                ..rescored(
                    &v,
                    Action::Confirm,
                    "a key or mouse button is held (fast path withdrawn)",
                )
            };
        }
        if v.action == Action::Confirm && self.on_its_own() {
            return rescored(&v, Action::Allow, format!("{} (acts on its own)", v.reason));
        }
        if v.action == Action::Confirm && !self.cfg.confirmations && !v.force {
            if let Some(closes) = self.closes(cmd) {
                return rescored(&v, Action::Confirm, closes);
            }
            return rescored(&v, Action::Allow, format!("{} (confirmations off)", v.reason));
        }
        v
    }

    /// On a Return, the deny and agent rules on the whole typed line.
    pub fn line_check(&self, cmd: &Command) -> Option<Verdict> {
        if !self.enters_line(cmd) {
            return None;
        }
        let (mut line, overflow) = {
            let typed = self.line.borrow();
            (typed.text.clone(), typed.overflow)
        };
        if line.is_empty() && !overflow {
            return None;
        }
        if is_text(cmd) && !self.chords() {
            line.push_str(text_of(cmd));
        }
        if let Some(v) = self.rules().text_rules(&line) {
            return Some(verdict(v.action, v.reason + TYPED_LINE_NOTE));
        }
        overflow.then(|| {
            verdict(
                Action::Confirm,
                format!("the typed line is over {TYPED_LINE_CAP} characters, too long to check"),
            )
        })
    }

    /// Update the typed line after a line that runs.
    pub fn track_line(&self, cmd: &Command) {
        let chords = self.chords();
        let enters = self.enters_line(cmd);
        let mut typed = self.line.borrow_mut();
        let mut line;
        if is_text(cmd) && !chords {
            line = format!("{}{}", typed.text, text_of(cmd));
            if let Some(rest) = line_after(&line) {
                line = rest.to_string();
                typed.overflow = false;
            }
        } else if enters {
            if !typed.text.ends_with('\\') {
                typed.text.clear();
                typed.overflow = false;
                return;
            }
            line = format!("{}\n", typed.text); // a backslash continues the line
        } else if cmd.verb == "press" && press_keys(cmd) == ["delete"] {
            line = typed.text.clone();
            line.pop();
        } else {
            return;
        }
        let n = len(&line);
        if n > TYPED_LINE_CAP {
            line = suffix(&line, n - TYPED_LINE_CAP).to_string();
            typed.overflow = true;
        }
        typed.text = line;
    }

    /// The close reason when the line quits an app or closes a window or tab.
    pub fn closes(&self, cmd: &Command) -> Option<String> {
        self.rules().closes(&rule_command(cmd), &[])
    }

    /// `assess` and then `finalize`.
    pub async fn check(&self, cmd: &Command, frame: Option<&Arc<Frame>>, context: &str) -> Verdict {
        let plan = Plan {
            allow_fast: true,
            ..Plan::default()
        };
        let v = self.assess(cmd, frame, context, &plan).await;
        self.finalize(cmd, v).await
    }

    /// In command order: re-check, ask the user, update held keys and the typed line.
    pub async fn finalize(&self, cmd: &Command, v: Verdict) -> Verdict {
        let mut v = self.ordered_verdict(cmd, v);
        if v.action == Action::Confirm && self.cfg.live {
            let ok = match &self.cfg.confirm {
                Some(confirm) => confirm(cmd.clone(), v.clone()).await,
                None => false,
            };
            if ok {
                v.action = Action::Allow;
                v.reason += " (confirmed by user)";
                v.confirmed = true;
            } else {
                v.action = Action::Deny;
                v.reason += " (not confirmed)";
            }
        }
        if v.action != Action::Deny {
            let key = arg_str(cmd, "key");
            match (cmd.verb.as_str(), key) {
                ("hold", Some(k)) => {
                    self.held.borrow_mut().insert(k.to_string());
                }
                ("release", Some("all")) => self.held.borrow_mut().clear(),
                ("release", Some(k)) => {
                    self.held.borrow_mut().remove(k);
                }
                _ => {}
            }
            self.track_line(cmd);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A text past what the regex engine can be trusted to search asks.
    #[test]
    fn a_text_too_long_to_search_asks() {
        let long = "a plain task with words. ".repeat(40_000);
        assert!(risky(&long));
        assert!(sensitive(&long));
        assert_eq!(always_ask_category(&long), "credentials");
        assert!(!risky("a plain task with words."));
    }
}
