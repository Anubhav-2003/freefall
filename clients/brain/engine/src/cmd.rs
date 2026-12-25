//! What the loop reads from a parsed line: verb sets and element names
//! (the rest of `freefall/commands.py`; the grammar is `freefall_lines`).

use freefall_lines::Command;
use freefall_lines::commands::{ELEMENT_VERBS, is_coord_verb};
use freefall_lines::draw::{is_any_draw_verb, is_draw_verb};
use freefall_pycompat::text::strip;
use freefall_safety::element_describe;
use serde_json::Value;

pub const MAX_STROKES_PER_TURN: u32 = 6;
pub const MAX_STROKE_POINTS: u32 = 40;
/// How many lines one direct batch may carry.
pub const MAX_ACT_LINES: usize = 12;
pub const RETURN_KEYS: &[&str] = &["return", "enter"];

/// Roles that keep keyboard focus once clicked or pressed.
pub const TEXT_ROLES: &[&str] = &[
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "AXSecureTextField",
    "field",
    "combobox",
    "password",
];

pub fn is_mutating(v: &str) -> bool {
    [
        "click", "double", "drag", "type", "press", "hold", "scroll", "open", "copy",
    ]
    .contains(&v)
        || ELEMENT_VERBS.contains(&v)
}
/// Element-id lines the client resolves in its table (acting or not).
pub fn is_element_ref(v: &str) -> bool {
    ELEMENT_VERBS.contains(&v) || v == "el_point" || (is_any_draw_verb(v) && !is_draw_verb(v))
}
/// Everything Guide mode lets through.
pub fn guide_allows(v: &str) -> bool {
    ["say", "done", "note", "task", "wait", "inspect", "point_at", "el_point"].contains(&v) || is_any_draw_verb(v)
}
/// The four v1 ink lines with nothing new on them: every client draws these.
pub fn is_legacy_ink(cmd: &Command) -> bool {
    let keys: &[&str] = match cmd.verb.as_str() {
        "circle" => &["x", "y", "r"],
        "arrow" => &["x1", "y1", "x2", "y2"],
        "highlight" => &["x", "y", "w", "h"],
        "clear" => &[],
        _ => return false,
    };
    cmd.args.keys().all(|k| keys.contains(&k.as_str()))
}

pub fn text(cmd: &Command) -> &str {
    str_arg(cmd, "text")
}
pub fn key(cmd: &Command) -> &str {
    str_arg(cmd, "key")
}
fn str_arg<'a>(cmd: &'a Command, k: &str) -> &'a str {
    cmd.args.get(k).and_then(Value::as_str).unwrap_or("")
}
pub fn keys(cmd: &Command) -> impl Iterator<Item = &str> {
    cmd.args
        .get("keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}
pub fn has_key(cmd: &Command, any: &[&str]) -> bool {
    keys(cmd).any(|k| any.contains(&k))
}
pub fn xy(cmd: &Command) -> Option<(i64, i64)> {
    cmd.args.contains_key("x").then(|| (cmd.int("x"), cmd.int("y")))
}
/// `hold mouse` or `release mouse`.
pub fn is_mouse(cmd: &Command) -> bool {
    key(cmd) == "mouse" && matches!(cmd.verb.as_str(), "hold" | "release")
}

/// The element a line names by its number.
pub fn element(cmd: &Command) -> Option<&Value> {
    if !is_element_ref(&cmd.verb) {
        return None;
    }
    cmd.args.get("element").filter(|e| e.is_object())
}

pub fn role(el: &Value) -> &str {
    el.get("role").and_then(Value::as_str).unwrap_or("")
}

/// The names a user sees: title, label, placeholder.
pub fn shown_names(el: &Value) -> Vec<&str> {
    ["title", "label", "placeholder"]
        .iter()
        .filter_map(|k| el.get(k).and_then(Value::as_str).map(strip))
        .filter(|v| !v.is_empty())
        .collect()
}

/// The line plus what an element id stands for: `press #12 (button "Send")`.
/// The confirmation shows it.
pub fn describe_command(cmd: &Command) -> String {
    match element(cmd) {
        Some(el) => format!("{} ({})", cmd.raw, element_describe(el)),
        None => cmd.raw.clone(),
    }
}

/// Where a line acts, in the frame's pixels: an element's centre, or the
/// line's own (first) point.
pub fn target(cmd: &Command) -> Option<(i64, i64)> {
    if let Some(el) = element(cmd) {
        let n = |k: &str| el.get(k).and_then(Value::as_i64).unwrap_or(0);
        return Some((n("x") + n("w").div_euclid(2), n("y") + n("h").div_euclid(2)));
    }
    if !is_coord_verb(&cmd.verb) {
        return None;
    }
    xy(cmd).or_else(|| Some((cmd.int("x1"), cmd.int("y1"))))
}

/// A line after which keyboard focus may be somewhere else.
pub fn moves_focus(cmd: &Command) -> bool {
    use freefall_gate::rules::MODIFIER_KEYS;
    match cmd.verb.as_str() {
        "el_focus" | "el_type" | "el_press" | "click" | "double" | "drag" | "open" | "type" => true,
        "hold" | "release" => !MODIFIER_KEYS.contains(&key(cmd)),
        "press" => keys(cmd).any(|k| !MODIFIER_KEYS.contains(&k)),
        _ => false,
    }
}
