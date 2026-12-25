//! The guards against doing it twice: repeated turns, the same line again and
//! again, an address opened again, and a message sent again.

use std::sync::LazyLock;

use freefall_gate::rules::{CHORD_MODIFIERS, FOCUS_KEYS, LINE_BREAKS, has_line_break, unside};
use freefall_gate::{Action, Platform};
use freefall_lines::Command;
use freefall_lines::draw::is_draw_verb;
use freefall_pycompat::re::{PyRe, group};
use freefall_pycompat::text::{len, lower, prefix, strip, suffix};
use freefall_safety::{Verdict, element_describe, element_names, leaves_field_at};
use serde_json::{Value, json};

use crate::cmd::{self, RETURN_KEYS, has_key, key, keys, role, text};
use crate::config::{RunResult, Status};
use crate::sends::{
    CHAT_APPS, MAIL_APP_FIELD_NAME, MAIL_APPS, MAIL_FIELD_NAME, MAIL_ONLY_APPS, QUESTION_TASK, SEND_TARGET, SEND_TASK,
    is_app_search, is_message_field, is_search_field, norm_send, show_task, takes_text,
};
use crate::shortcuts::{chord_keys, is, is_any};
use crate::state::{Env, Opener, SendKey, State, ask};

/// Turns in a row whose every line was refused before a run is stuck.
const REFUSED_TURNS_LIMIT: u32 = 3;
/// An address opened again this soon is skipped: each open makes a new tab.
const OPEN_AGAIN_S: f64 = 30.0;
/// One reply may run the same pointer line this often in a row while the
/// screen shows no change for SAME_LINE_QUIET_S.
pub(crate) const SAME_LINE_LIMIT: u32 = 8;
const SAME_LINE_QUIET_S: f64 = 1.0;
const TYPED_KEPT: usize = 500;

/// An `open` address as one key: scheme and host are case insensitive and one
/// trailing slash is dropped. None: a plain app or folder name.
pub(crate) fn open_address(text: &str) -> Option<String> {
    static URL: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"^([a-zA-Z][a-zA-Z0-9+.-]*:(?://)?)([^/?#]*)(.*)$"));
    let t = strip(text);
    let c = URL.match_(t)?;
    let rest = group(&c, 3);
    Some(lower(group(&c, 1)) + &lower(group(&c, 2)) + if rest == "/" { "" } else { rest })
}

fn is_typing(c: &Command) -> bool {
    ["type", "el_type"].contains(&c.verb.as_str())
}
/// Return (or Enter) as a pressed or held key.
fn returns(c: &Command) -> bool {
    (c.verb == "press" && has_key(c, RETURN_KEYS)) || (c.verb == "hold" && RETURN_KEYS.contains(&key(c)))
}
fn typed_into<'a>(c: &'a Command, focused: &'a [Value]) -> &'a [Value] {
    match c.args.get("element").filter(|e| c.verb == "el_type" && e.is_object()) {
        Some(el) => std::slice::from_ref(el),
        None => focused,
    }
}

impl State {
    /// Record an action line; true when it should not run: the last two turns
    /// ran these same actions and this turn starts a third copy.
    pub fn repeats(&mut self, env: &Env, c: &Command) -> bool {
        self.turn_actions.push(c.as_written().into());
        if is_typing(c) {
            self.turn_typed = true;
            self.turn_submits = has_line_break(text(c)) || text(c).contains(['\t', '\u{19}']);
        } else if self.turn_typed && c.verb == "press" && (has_key(c, RETURN_KEYS) || has_key(c, &["tab"])) {
            self.turn_submits = true;
        }
        if self.opens_app_search(env, c) {
            self.turn_launches = true;
        }
        let n = self.turn_actions.len();
        self.repeat_streak >= 1
            && (self.prev_actions.get(..n) == Some(&self.turn_actions[..])
                || self.repeat_tail.as_deref() == Some(c.as_written()))
    }

    /// Seconds since this address opened, when that was the last acting line
    /// that ran and under OPEN_AGAIN_S ago.
    pub fn opened_again(&self, env: &Env, c: &Command) -> Option<f64> {
        if c.verb != "open" || env.cfg.dry_run() {
            return None;
        }
        let (url, at) = self.last_open_url.as_ref()?;
        let ago = env.now() - at;
        (open_address(text(c)).as_ref() == Some(url) && (0.0..OPEN_AGAIN_S).contains(&ago)).then_some(ago)
    }

    /// One more copy of the line this reply has run SAME_LINE_LIMIT times in
    /// a row while the screen showed no change.
    pub fn same_line_stuck(&mut self, env: &Env, c: &Command) -> bool {
        if !["click", "double", "drag", "scroll", "open", "el_press"].contains(&c.verb.as_str())
            || !State::mode_is_acting(env)
            || self.turn_no < 1
        {
            return false;
        }
        let (changes, now) = (env.deps.frames.changes(), env.now());
        if self.same_line.as_deref() != Some(c.as_written()) || changes != self.same_changes {
            self.same_line = Some(c.as_written().into());
            self.same_changes = changes;
            self.same_since = now;
            self.same_count = 0;
        }
        if self.same_count >= SAME_LINE_LIMIT && now - self.same_since >= SAME_LINE_QUIET_S {
            return true;
        }
        self.same_count += 1;
        false
    }

    /// This turn types exactly what the last turn that acted typed: a field
    /// that keeps its text holds it once more, which is no progress.
    pub fn repeats_typing(&self) -> bool {
        self.turn_typed && !self.turn_submits && self.turn_actions == self.prev_actions
    }

    /// A press of this platform's app search shortcut.
    pub fn opens_app_search(&self, env: &Env, c: &Command) -> bool {
        c.verb == "press" && env.deps.gate.held.borrow().is_empty() && app_search_chord(env, c)
    }

    fn apps(&self, env: &Env) -> Vec<String> {
        [env.notes_app(), env.deps.client.frontmost_app(), self.opened.clone()]
            .into_iter()
            .flatten()
            .collect()
    }

    /// Return or a Send button here may send a message.
    fn chat_context(&self, env: &Env) -> bool {
        self.apps(env).iter().any(|a| CHAT_APPS.is_search(a)) || SEND_TASK.is_search(&self.task)
    }

    /// After this line, keys may go to the app search or an address bar: its
    /// shortcut was pressed and nothing but typing, picking a result or
    /// editing came since. Only a hint: `opener_seen` decides.
    fn opener_after(&self, env: &Env, c: &Command) -> Opener {
        match c.verb.as_str() {
            "type" if has_line_break(text(c)) || leaves_field_at(text(c)).is_some() => return Opener::None,
            "press" => {}
            v if v != "type" && cmd::is_mutating(v) => return Opener::None,
            _ => return self.in_opener,
        }
        if !env.deps.gate.held.borrow().is_empty() {
            return Opener::None;
        }
        if app_search_chord(env, c) {
            return if self.in_opener == Opener::None {
                Opener::AppSearch
            } else {
                Opener::None
            };
        }
        let chord = chord_keys(keys(c));
        let address: &[&[&str]] = match env.cfg.platform {
            Platform::Macos => &[&["cmd", "l"], &["cmd", "t"]],
            _ => &[&["control", "l"], &["control", "t"], &["option", "d"]],
        };
        if is_any(&chord, address) {
            let apps = self.apps(env);
            let known = apps.iter().any(|a| !a.is_empty());
            return if known && !apps.iter().any(|a| CHAT_APPS.is_search(a)) {
                Opener::AddressBar
            } else {
                Opener::None
            };
        }
        // Keys that pick a result or edit what was typed: focus stays.
        const STAY: &[&str] = &["up", "down", "left", "right", "home", "end", "delete", "forwarddelete"];
        const EDIT: &[&[&str]] = &[&["cmd", "a"], &["cmd", "v"], &["control", "a"], &["control", "v"]];
        if chord.iter().all(|k| STAY.contains(&k.as_str())) || is_any(&chord, EDIT) {
            self.in_opener
        } else {
            Opener::None
        }
    }

    /// Is the app search or address bar a shortcut opened on screen now? Only
    /// when it can be seen: a search field has focus, or the launcher itself
    /// is in front.
    fn opener_seen(&self, env: &Env, focused: &[Value]) -> bool {
        if self.in_opener == Opener::None {
            return false;
        }
        if focused.iter().chain(&self.focused(env)).any(is_search_field) {
            return true;
        }
        self.in_opener == Opener::AppSearch
            && env
                .deps
                .client
                .frontmost_app()
                .is_some_and(|f| is_app_search(env.cfg.platform, strip(&f)))
    }

    /// For a Return, pressed, held or typed: the text typed before it and the
    /// field it lands in.
    fn return_send<'a>(&self, c: &'a Command, focused: &'a [Value]) -> Option<(String, &'a [Value])> {
        if returns(c) {
            return Some((self.typed.clone(), focused));
        }
        if !is_typing(c) || !has_line_break(text(c)) {
            return None;
        }
        let before = text(c).split(['\r', '\n']).next().unwrap_or("");
        Some((format!("{}{before}", self.typed), typed_into(c, focused)))
    }

    /// This line may send a message: a control named Send, Submit, Post or
    /// Reply in any app; Return after typing in a field named for a message;
    /// in a chat context any Return outside a search field, the app search,
    /// an address bar and an email's fields, and a click right after typing
    /// on something the brain cannot name.
    pub fn sends(&self, env: &Env, c: &Command, focused: &[Value]) -> bool {
        let v = c.verb.as_str();
        let send_named = |el: &Value| element_names(el).iter().any(|n| SEND_TARGET.is_search(n));
        if presses_focused(c) && focused.iter().any(|f| !takes_text(Some(f)) && send_named(f)) {
            return true;
        }
        if let Some((before, fields)) = self.return_send(c, focused) {
            if !fields.is_empty() && fields.iter().all(is_search_field) {
                return false;
            }
            let chord = keys(c).any(|k| CHORD_MODIFIERS.contains(&unside(k).as_str()))
                || env
                    .deps
                    .gate
                    .held
                    .borrow()
                    .iter()
                    .any(|k| CHORD_MODIFIERS.contains(&k.as_str()));
            let message = fields.iter().any(is_message_field);
            if !chord && v != "el_type" && !message && self.opener_seen(env, fields) {
                return false; // opens an app or a page
            }
            if !chord && self.in_mail_field(env, fields) {
                return false;
            }
            return self.chat_context(env) || (!strip(&before).is_empty() && message);
        }
        match v {
            "click" | "double" | "el_press" => {
                let el = self.acts_on(c);
                if el.as_ref().is_some_and(send_named) {
                    return true;
                }
                el.is_none_or(|e| element_names(&e).is_empty())
                    && !strip(&self.typed_since_click).is_empty()
                    && self.chat_context(env)
            }
            "press" => self.mail_send_shortcut(env, c),
            _ => false,
        }
    }

    fn mail_apps(&self, env: &Env) -> Vec<String> {
        [env.notes_app(), env.deps.client.frontmost_app()]
            .into_iter()
            .flatten()
            .map(|a| strip(&a).to_string())
            .filter(|a| !a.is_empty())
            .collect()
    }

    /// Every focused field is one of an email's, where a plain Return sends
    /// nothing. Never while a chat app is known here. No field is no, so the
    /// Return still counts as a send.
    fn in_mail_field(&self, env: &Env, fields: &[Value]) -> bool {
        let apps = self.mail_apps(env);
        if fields.is_empty()
            || apps
                .iter()
                .chain(&self.opened)
                .any(|a| CHAT_APPS.is_search(&MAIL_APPS.sub(a, 0, |_| String::new())))
        {
            return false;
        }
        let all = |re: &PyRe| !apps.is_empty() && apps.iter().all(|a| re.is_search(a));
        let (in_mail, mail_only) = (all(&MAIL_APPS), all(&MAIL_ONLY_APPS));
        fields.iter().all(|f| {
            let names = cmd::shown_names(f);
            if !names.is_empty() && names.iter().all(|n| MAIL_FIELD_NAME.is_search(n)) {
                return true;
            }
            if !in_mail || is_message_field(f) {
                return false;
            }
            if names.is_empty() {
                return mail_only && ["AXTextArea", "AXWebArea", "document", "Document"].contains(&role(f));
            }
            names.iter().all(|n| MAIL_APP_FIELD_NAME.is_search(n))
        })
    }

    /// Mail's Cmd+Shift+D or Outlook's Alt+S while a mail app is in front.
    fn mail_send_shortcut(&self, env: &Env, c: &Command) -> bool {
        let held = env.deps.gate.held.borrow().clone();
        let pressed = chord_keys(keys(c).chain(held.iter().map(String::as_str)));
        let send: &[&str] = match env.cfg.platform {
            Platform::Macos => &["cmd", "shift", "d"],
            _ => &["option", "s"],
        };
        let apps = self.mail_apps(env);
        is(&pressed, send) && !apps.is_empty() && apps.iter().all(|a| MAIL_APPS.is_search(a))
    }

    /// After a line ran: keep the text typed since the last Return and since
    /// the last click.
    pub fn note_typed(&mut self, env: &Env, c: &Command, focused: &[Value], sent: bool) {
        if is_typing(c) {
            let t = text(c);
            match t.rsplit_once(['\r', '\n']) {
                Some((_, last)) => self.typed = last.into(),
                None => push_kept(&mut self.typed, t),
            }
            let fields = typed_into(c, focused);
            let searching = !fields.is_empty() && fields.iter().all(is_search_field);
            if !searching && !(c.verb == "type" && self.opener_seen(env, fields)) {
                push_kept(&mut self.typed_since_click, t);
            }
        } else if returns(c) {
            self.typed.clear();
        } else if ["click", "double", "el_press"].contains(&c.verb.as_str()) {
            self.typed_since_click.clear();
        }
        if sent {
            self.typed.clear();
            self.typed_since_click.clear();
        }
        self.in_opener = self.opener_after(env, c);
    }

    /// What a send sends. Every Return is one Return, however it is pressed.
    pub fn send_key(&self, env: &Env, c: &Command, focused: &[Value]) -> SendKey {
        let app = self.apps(env).into_iter().next().unwrap_or_default();
        let (how, typed, els) = match self.return_send(c, focused) {
            Some((typed, els)) => ("return", typed, els.to_vec()),
            None => (
                c.as_written(),
                self.typed_since_click.clone(),
                self.acts_on(c).into_iter().collect(),
            ),
        };
        let place: Vec<String> = els.iter().map(element_describe).collect();
        [
            norm_send(how),
            norm_send(&format!("{app}: {}", place.join(" "))),
            norm_send(&typed),
        ]
    }

    /// A send asks the user first, even with confirmations off, when an
    /// earlier turn already sent, or when the same send to the same target
    /// already ran in this task.
    pub fn resend_verdict(&self, v: Verdict, sends: Option<&SendKey>) -> Verdict {
        let Some(key) = sends.filter(|_| v.action != Action::Deny) else {
            return v;
        };
        let turn = |f: &dyn Fn(&(u32, SendKey)) -> bool| self.sent.iter().find(|s| f(s)).map(|(t, _)| *t);
        let reason = if let Some(t) = turn(&|(_, k)| k == key) {
            format!("sends again: the same message to the same place was already sent in turn {t}")
        } else if let Some(t) = turn(&|(t, _)| *t < self.turn_no) {
            format!("sends again: a message was already sent in turn {t} of this task")
        } else {
            return v;
        };
        if v.force {
            // It already always asks: the stronger reason stays first.
            return Verdict {
                action: Action::Confirm,
                reason: format!("{}; {reason}", v.reason),
                ..v
            };
        }
        ask(reason, v)
    }

    /// Only drawings ran, and the task asks for an action.
    pub fn draw_only_done(&self, env: &Env) -> bool {
        State::mode_is_acting(env)
            && self.drew
            && !self.ran_action
            && !show_task(&self.task)
            && !(self.draw_refused && self.answered)
            && !(self.spoke && QUESTION_TASK.is_search(&self.task))
    }

    /// This turn said something and did nothing else.
    pub fn asked(&self) -> bool {
        self.turn_verbs.contains("say")
            && self
                .turn_verbs
                .iter()
                .all(|v| ["say", "note", "task"].contains(&v.as_str()))
    }

    /// After a turn: update the repeat streak and warn on the first repeat.
    /// True when the run is stuck. A repeat counts only when the screen did
    /// not change, except for typing the same text or launching the same app
    /// again, which change it every time.
    pub fn after_repeat(&mut self, env: &Env, changes0: u64, result: &mut RunResult) -> bool {
        self.retyped = false;
        let n = self.turn_actions.len();
        if n == 0 {
            if self.refused_turn && !env.cfg.guide() {
                self.refused_streak += 1;
                if self.refused_streak >= REFUSED_TURNS_LIMIT {
                    result.status = Status::Stuck;
                    result.error = Some(format!(
                        "every line was refused in {} turns in a row, so nothing ran",
                        self.refused_streak
                    ));
                    return true;
                }
            }
            return false; // say or wait neither repeats nor resets
        }
        self.refused_streak = 0;
        let acts = self.turn_actions.join("; ");
        if self.open_again_skips == n {
            self.open_again_streak += 1;
            if self.open_again_streak < 2 {
                return false;
            }
            let why =
                format!("the page was already open, and opening it again was skipped in 2 turns in a row: {acts}");
            result.status = Status::Stuck;
            result.error = Some(prefix(&why, 300).into());
            result.stuck_reason =
                "the page was already open, and the model kept asking to open it again instead of finishing.".into();
            return true;
        }
        self.open_again_streak = 0;
        let moved = env.deps.frames.changes() > changes0;
        let done = self.done.is_some();
        let drawn_only = self.turn_actions.iter().all(|a| {
            let verb = a.split(' ').next().unwrap_or("");
            is_draw_verb(verb) || freefall_lines::draw::DRAW_ALIASES.iter().any(|(from, _)| *from == verb)
        });
        self.retyped = self.repeats_typing();
        let same = self.turn_actions == self.prev_actions
            && (!moved || (self.prev_done && done) || drawn_only || self.retyped || self.turn_launches);
        self.repeat_streak = if same { self.repeat_streak + 1 } else { 0 };
        self.prev_actions.clone_from(&self.turn_actions);
        self.prev_done = done;
        if self.repeat_blocked.len() == n {
            let why = format!(
                "skipped a third attempt at the same actions: {}",
                self.repeat_blocked.join("; ")
            );
            result.status = Status::Stuck;
            result.error = Some(prefix(&why, 300).into());
            if self.turn_typed {
                result.stuck_reason = "the same text was typed in 2 turns in a row without finishing the task, so it \
                                       was not typed a third time (the field may now hold it twice). Check the field."
                    .into();
            }
            env.log(
                "repeat_stuck",
                || json!({"typed": self.turn_typed, "turn": self.turn_no}),
            );
            return true;
        }
        if self.repeat_streak == 1 {
            self.feedback.push(format!(
                "You wrote exactly the same actions as last turn: {acts}. They did not finish the task. Do something \
                 different, or say what is blocking you. The same actions again will be skipped."
            ));
        }
        false
    }
}

fn push_kept(kept: &mut String, t: &str) {
    kept.push_str(t);
    let over = len(kept).saturating_sub(TYPED_KEPT);
    if over > 0 {
        *kept = suffix(kept, over).to_string();
    }
}

fn app_search_chord(env: &Env, c: &Command) -> bool {
    let combos: &[&[&str]] = match env.cfg.platform {
        Platform::Macos => &[&["cmd", "space"]],
        Platform::Windows => &[&["cmd"], &["cmd", "s"], &["control", "escape"]],
        Platform::Linux if env.cfg.linux_launcher => &[&["cmd"], &["cmd", "space"], &["option", "f2"]],
        Platform::Linux => &[],
    };
    is_any(&chord_keys(keys(c)), combos)
}

/// Space or Return reaching what has focus: pressed or held (Space with Shift
/// at most), or typed.
fn presses_focused(c: &Command) -> bool {
    match c.verb.as_str() {
        "press" => has_key(c, RETURN_KEYS) || (has_key(c, &["space"]) && keys(c).all(|k| k == "space" || k == "shift")),
        "hold" => FOCUS_KEYS.contains(&key(c)) || RETURN_KEYS.contains(&key(c)),
        "type" => text(c).contains(' ') || text(c).contains(LINE_BREAKS),
        _ => false,
    }
}
