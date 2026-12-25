//! A described target ("the search field", "the second result") to a point,
//! cheapest first: the client's accessibility tree, a choice question over
//! it, then a grounding model on the newest frame.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use freefall_brain_api::{Decider, Frame, Kind, Message, Provider, Question, Request, Role, Space};
use freefall_engine::FrameSource;
use freefall_lines::commands::{POINTER, Parsed, grid_to_frame, parse_line};
use serde_json::Value;
use tokio::time::Instant;

use crate::agent::Host;

const TEXT_ROLES: &[&str] = &[
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "AXSecureTextField",
];
const BUTTON_ROLES: &[&str] = &[
    "AXButton",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXCheckBox",
    "AXRadioButton",
    "AXTab",
    "AXMenuItem",
];
const OTHER_INTERACTIVE: &[&str] = &[
    "AXCell",
    "AXRow",
    "AXMenuBarItem",
    "AXDisclosureTriangle",
    "AXImage",
    "AXStaticText",
];
const ORDINALS: &[(&str, i32)] = &[
    ("first", 1),
    ("1st", 1),
    ("second", 2),
    ("2nd", 2),
    ("third", 3),
    ("3rd", 3),
    ("fourth", 4),
    ("4th", 4),
    ("fifth", 5),
    ("5th", 5),
    ("sixth", 6),
    ("6th", 6),
    ("seventh", 7),
    ("eighth", 8),
    ("ninth", 9),
    ("tenth", 10),
    ("last", -1),
];
const STOP: &str = "the a an on in of to at for please that this it one item element named called labeled with \
                    list page screen window click open press tap";
const AX_POLL: Duration = Duration::from_millis(250);
const MAX_CHOICES: usize = 40;

fn role_words(word: &str) -> &'static [&'static str] {
    match word {
        "field" | "box" | "input" | "textbox" | "searchbox" | "bar" => TEXT_ROLES,
        "button" => BUTTON_ROLES,
        "password" => &["AXSecureTextField"],
        "link" => &["AXLink"],
        "checkbox" => &["AXCheckBox"],
        "tab" => &["AXTab", "AXRadioButton"],
        "menu" => &["AXMenuItem", "AXMenuButton", "AXPopUpButton", "AXMenuBarItem"],
        _ => &[],
    }
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let plural = w.len() > 3 && w.ends_with('s') && !w.ends_with("ss");
            w[..w.len() - usize::from(plural)].to_string()
        })
        .collect()
}

fn field<'a>(c: &'a Value, key: &str) -> &'a str {
    c.get(key).and_then(Value::as_str).unwrap_or("")
}

fn number(c: &Value, key: &str, or: f64) -> f64 {
    c.get(key).and_then(Value::as_f64).unwrap_or(or)
}

fn describe(c: &Value) -> String {
    let name = ["title", "label", "placeholder", "id"]
        .iter()
        .map(|k| field(c, k))
        .find(|v| !v.is_empty())
        .unwrap_or("");
    format!("{} '{name}'", field(c, "role")).trim().to_string()
}

fn score(target: &[&String], roles: &[&str], c: &Value) -> f64 {
    let text = ["title", "label", "placeholder", "id", "value"]
        .map(|k| field(c, k))
        .join(" ");
    let have = words(&text);
    let mut s = if target.is_empty() {
        if roles.is_empty() { 0.0 } else { 0.6 }
    } else {
        let hit = target
            .iter()
            .filter(|w| {
                have.iter()
                    .any(|x| x == **w || (x.len() > 2 && (x.starts_with(w.as_str()) || w.starts_with(x.as_str()))))
            })
            .count();
        hit as f64 / target.len() as f64
    };
    let role = field(c, "role");
    if !roles.is_empty() {
        s = if roles.contains(&role) { s + 0.3 } else { s * 0.5 };
    }
    if role == "AXStaticText" {
        s *= 0.8;
    } else if !interactive(role) {
        s *= 0.6;
    }
    if number(c, "w", 1.0) <= 0.0 || number(c, "h", 1.0) <= 0.0 {
        s = 0.0;
    }
    s.min(1.0)
}

fn interactive(role: &str) -> bool {
    [TEXT_ROLES, BUTTON_ROLES, OTHER_INTERACTIVE]
        .iter()
        .any(|r| r.contains(&role))
}

/// Reading order: rows of 8 px, then left to right.
fn reading(c: &Value) -> (i64, i64) {
    (
        (number(c, "y", 0.0) / 8.0).round_ties_even() as i64,
        number(c, "x", 0.0) as i64,
    )
}

/// The best accessibility candidate for a description, with ordinals.
pub fn match_ax<'a>(target: &str, candidates: &'a [Value]) -> Option<(&'a Value, f64)> {
    let toks = words(target);
    let ordinal = toks
        .iter()
        .find_map(|t| ORDINALS.iter().find(|(w, _)| w == t).map(|o| o.1));
    let roles: Vec<&str> = toks.iter().flat_map(|t| role_words(t)).copied().collect();
    let content: Vec<&String> = toks
        .iter()
        .filter(|t| {
            !STOP.split_whitespace().any(|s| s == t.as_str())
                && !ORDINALS.iter().any(|(w, _)| w == t)
                && role_words(t).is_empty()
        })
        .collect();
    let scored: Vec<(f64, &Value)> = candidates
        .iter()
        .map(|c| (score(&content, &roles, c), c))
        .filter(|s| s.0 > 0.0)
        .collect();
    let best = scored.iter().map(|s| s.0).fold(0.0, f64::max);
    if best < 0.5 {
        return None;
    }
    let Some(ordinal) = ordinal else {
        // Equal matches: what is in an open menu or dialog wins (it is on
        // top), then the higher one, then the first.
        let key = |s: &(f64, &Value)| (s.0, truthy(&s.1["layer"]), -number(s.1, "y", 0.0));
        let top = scored.iter().rev().max_by(|a, b| {
            let (a, b) = (key(a), key(b));
            a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.total_cmp(&b.2))
        })?;
        return Some((top.1, top.0));
    };
    // Among good matches keep the most common role (rows of results rather
    // than the heading that says "results"), then count in reading order.
    let group: Vec<&Value> = scored.iter().filter(|s| s.0 >= best - 0.15).map(|s| s.1).collect();
    let weight = |role: &str| {
        let n = group.iter().filter(|c| field(c, "role") == role).count();
        (n, interactive(role) && role != "AXStaticText")
    };
    let role = group.iter().map(|c| field(c, "role")).rev().max_by_key(|r| weight(r))?;
    let mut rows: Vec<&Value> = group.iter().copied().filter(|c| field(c, "role") == role).collect();
    rows.sort_by_key(|c| reading(c));
    let i = if ordinal == -1 {
        rows.len().checked_sub(1)?
    } else {
        ordinal as usize - 1
    };
    rows.get(i).map(|c| (*c, best))
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false)) && v != 0 && v != ""
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub x: i64,
    pub y: i64,
    pub label: String,
    /// `ax`, `ax+choice` or `grounder:<name>`.
    pub via: String,
}

fn found(c: &Value, via: &str) -> Found {
    Found {
        x: (number(c, "x", 0.0) + number(c, "w", 0.0) / 2.0) as i64,
        y: (number(c, "y", 0.0) + number(c, "h", 0.0) / 2.0) as i64,
        label: describe(c),
        via: via.into(),
    }
}

/// The grounding model and the choice model; either may be missing.
#[derive(Default)]
pub struct Resolver {
    pub grounder: Option<Rc<dyn Provider>>,
    pub chooser: Option<Rc<dyn Decider>>,
    pub(crate) asked: Cell<bool>,
}

impl Resolver {
    pub fn new(grounder: Option<Rc<dyn Provider>>, chooser: Option<Rc<dyn Decider>>) -> Resolver {
        Resolver {
            grounder,
            chooser,
            asked: Cell::new(false),
        }
    }

    /// Accessibility first (again on a changed screen until `wait`: the
    /// element may be about to appear), then the models.
    pub async fn find(&self, host: &dyn Host, target: &str, wait: Duration) -> Option<Found> {
        let deadline = Instant::now() + wait;
        let candidates = loop {
            // A frame during the query wakes the retry.
            let seq = host.ring().newest().map_or(0, |f| f.seq);
            let Some(list) = host.ax_query().await else {
                break None; // the client cannot answer
            };
            if let Some((c, _)) = match_ax(target, &list) {
                return Some(found(c, "ax"));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break Some(list);
            }
            let changed = |f: &Frame| f.seq > seq && f.meta.get("changed") != Some(&Value::Bool(false));
            host.ring().wait_for(&changed, left.min(AX_POLL)).await;
        };
        if let Some(c) = self.choose(target, candidates.as_deref().unwrap_or_default()).await {
            return Some(found(c, "ax+choice"));
        }
        let grounder = self.grounder.as_ref()?;
        let frame = host.ring().newest()?;
        if host.held(Some(&frame)) {
            return None; // the picture may be stale
        }
        self.asked.set(true);
        let locate = locate(grounder.as_ref(), target, frame);
        let (x, y) = tokio::time::timeout(Duration::from_secs(15), locate).await.ok()??;
        Some(Found {
            x,
            y,
            label: target.into(),
            via: format!("grounder:{}", grounder.name()),
        })
    }

    async fn choose<'a>(&self, target: &str, candidates: &'a [Value]) -> Option<&'a Value> {
        let chooser = self.chooser.as_ref()?;
        let mut usable: Vec<&Value> = candidates
            .iter()
            .filter(|c| number(c, "w", 0.0) > 0.0 && number(c, "h", 0.0) > 0.0)
            .take(MAX_CHOICES)
            .collect();
        if usable.is_empty() {
            return None;
        }
        // Reading order, numbered, so "second" and "below X" are answerable.
        usable.sort_by_key(|c| reading(c));
        let mut options: Vec<String> = usable
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let value: String = field(c, "value").chars().take(40).collect();
                let value = if value.is_empty() {
                    value
                } else {
                    format!(" = '{value}'")
                };
                format!("{}. {}{value}", i + 1, describe(c))
            })
            .collect();
        options.push("none of these".into());
        let q = Question {
            name: "target",
            kind: Kind::Choice,
            instructions: "Elements of the app on screen, in reading order (top to bottom). Which one does the user \
                           mean by the target in the text?",
            options,
            levels: 0,
        };
        let text = format!("target: {target}");
        let asked = chooser.decide(std::slice::from_ref(&q), &text, &[]);
        let answer = tokio::time::timeout(Duration::from_secs(6), asked).await.ok()?.ok()?;
        let answer = answer.first()?;
        let choice = answer.choice.as_deref()?;
        if answer.probability.is_some_and(|p| p < 0.4) {
            return None;
        }
        let i = q.options.iter().position(|o| o == choice)?;
        usable.get(i).copied()
    }
}

/// Ask a vision model for one `click X Y` line on the frame.
async fn locate(model: &dyn Provider, target: &str, frame: std::sync::Arc<Frame>) -> Option<(i64, i64)> {
    let grid = model.space() == Space::Norm1000;
    let (width, height) = (i64::from(frame.width), i64::from(frame.height));
    let units = if grid {
        "on a 0-1000 grid (0 0 top-left, 1000 1000 bottom-right)".into()
    } else {
        format!("in screenshot pixels (the screenshot is {width}x{height})")
    };
    let prompt = format!(
        "Click the center of: {target}.\nReply with exactly one line `click X Y` {units}, or `say \"not found\"` if \
         it is not visible."
    );
    let message = |role, content| Message { role, content };
    let mut reply = model.stream(Request {
        messages: vec![
            message(
                Role::System,
                "You are a GUI grounding model. Output one command line only.".into(),
            ),
            message(Role::User, prompt),
        ],
        images: vec![frame],
        max_tokens: 200,
    });
    let (mut text, mut attempt) = (String::new(), 0);
    while let Some(delta) = reply.next().await {
        let delta = delta.ok()?;
        if delta.attempt != attempt {
            attempt = delta.attempt;
            text.clear();
        }
        text.push_str(&delta.text);
    }
    let (w, h) = if grid { (1001, 1001) } else { (width, height) };
    text.lines().find_map(|line| {
        let parsed = match parse_line(line, Some(w), Some(h), 0, None, false)? {
            Parsed::Command(c) if grid => grid_to_frame(c, width, height),
            other => other,
        };
        match parsed {
            Parsed::Command(c) if POINTER.contains(&c.verb.as_str()) && c.args.contains_key("x") => {
                Some((c.int("x"), c.int("y")))
            }
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_names_roles_and_ordinals() {
        let el = |role, title, y| json!({"role": role, "title": title, "x": 0, "y": y, "w": 100, "h": 20});
        let tree = [
            el("AXStaticText", "Results", 10),
            el("AXTextField", "Search", 40),
            el("AXButton", "Search", 70),
            el("AXRow", "Result one", 100),
            el("AXRow", "Result two", 130),
        ];
        let title = |t| match_ax(t, &tree).map(|(c, _)| (field(c, "role"), field(c, "title")));
        assert_eq!(title("search field"), Some(("AXTextField", "Search")));
        assert_eq!(title("the Search button"), Some(("AXButton", "Search")));
        assert_eq!(title("second result"), Some(("AXRow", "Result two")));
        assert_eq!(title("the last result"), Some(("AXRow", "Result two")));
        assert_eq!(title("trash"), None);
    }
}
