//! Typed text never reaches a log: only its length and a kind. Port of
//! `freefall/typed_text.py`. The values are held in this thread's memory
//! only, the newest MAX_VALUES, and are never written.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::OnceLock;

use freefall_pycompat::pattern::Flags;
use freefall_pycompat::re::{PyRe, group};
use freefall_pycompat::text::{len, strip};
use serde_json::Value;

const MAX_VALUES: usize = 512;
/// Shorter values are scrubbed only inside type lines.
const MIN_VALUE_CHARS: usize = 3;
/// Shorter values are scrubbed only as a whole word.
const WORD_ONLY_BELOW: usize = 6;

/// Weakest first: a stronger kind replaces a weaker one for the same value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Text,
    Payment,
    Credential,
    Password,
    CardNumber,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Payment => "payment",
            Kind::Credential => "credential",
            Kind::Password => "password",
            Kind::CardNumber => "card number",
        }
    }
    /// The kind of a typed value, from the reason the gate gave for its line.
    pub fn from_reason(reason: &str) -> Kind {
        if reason.contains("password field") {
            Kind::Password
        } else if reason.contains("credentials") {
            Kind::Credential
        } else if reason.contains("payment") {
            Kind::Payment
        } else {
            Kind::Text
        }
    }
}

thread_local! {
    static VALUES: RefCell<VecDeque<(String, Kind)>> = const { RefCell::new(VecDeque::new()) };
}

struct Res {
    line: PyRe,
    bare: PyRe,
    placeholder: PyRe,
}

fn res() -> &'static Res {
    static R: OnceLock<Res> = OnceLock::new();
    R.get_or_init(|| Res {
        line: PyRe::new(
            r#"\b(type|write)(\s*#\s*\d+)?(?:\s+|\s*:\s*)(["'“”‘’`])([^\r\n]*)"#,
            Flags {
                ignore_case: true,
                ..Flags::default()
            },
        ),
        bare: PyRe::new(
            r#"(?:^|(?<=: )|(?<=  ))([\s>*`-]*)(type|write)(\s*#\s*\d+)?(?:\s*:\s*|\s+)(?![\[#"'“”‘’`])([^\r\n]+)"#,
            Flags {
                multiline: true,
                ..Flags::default()
            },
        ),
        placeholder: PyRe::plain(r"\[typed \d+ chars?: [a-z ]+\]"),
    })
}

fn is_card(value: &str) -> bool {
    let digits: Vec<u32> = value
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_digit(10).unwrap_or(99))
        .collect();
    (13..=19).contains(&digits.len())
        && digits.iter().all(|d| *d < 10)
        && digits
            .iter()
            .rev()
            .enumerate()
            .map(|(i, &d)| {
                if i % 2 == 0 {
                    d
                } else if d > 4 {
                    d * 2 - 9
                } else {
                    d * 2
                }
            })
            .sum::<u32>()
            % 10
            == 0
}

/// `[typed 12 chars: text]`: what is kept of a typed value.
fn placeholder(value: &str) -> String {
    let kind = if is_card(value) {
        Kind::CardNumber
    } else {
        VALUES.with_borrow(|v| v.iter().find(|(s, _)| s == value).map_or(Kind::Text, |(_, k)| *k))
    };
    let n = len(value);
    format!("[typed {n} char{}: {}]", if n == 1 { "" } else { "s" }, kind.as_str())
}

/// Scrub `value` from everything logged from now on.
pub fn remember(value: &str, kind: Kind) {
    if value.is_empty() {
        return;
    }
    VALUES.with_borrow_mut(|v| {
        let old = v.iter().position(|(s, _)| s == value).and_then(|i| v.remove(i));
        let kind = old.as_ref().map_or(kind, |(_, k)| kind.max(*k));
        v.push_back((value.to_string(), kind));
        if v.len() > MAX_VALUES {
            v.pop_front();
        }
    });
}

fn word(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// `text` with every typed value replaced by its placeholder.
pub fn scrub(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let r = res();
    let out = r.line.sub(text, 0, |c| {
        let (q, body) = (group(c, 3), group(c, 4));
        let close = match q {
            "“" => "”",
            "‘" => "’",
            q => q,
        };
        let (value, tail) = match body.rfind(close) {
            Some(i) => (&body[..i], &body[i + close.len()..]),
            None => (body, ""),
        };
        if r.placeholder.is_full(strip(value)) {
            return group(c, 0).to_string();
        }
        format!("{}{} {}{tail}", group(c, 1), group(c, 2), placeholder(value))
    });
    let out = r.bare.sub(&out, 0, |c| {
        format!(
            "{}{}{} {}",
            group(c, 1),
            group(c, 2),
            group(c, 3),
            placeholder(group(c, 4))
        )
    });
    let mut values: Vec<String> = VALUES.with_borrow(|v| {
        v.iter()
            .map(|(s, _)| s)
            .filter(|s| len(s) >= MIN_VALUE_CHARS && out.contains(s.as_str()))
            .cloned()
            .collect()
    });
    if values.is_empty() {
        return out;
    }
    // Longest first, so a value that holds a shorter one goes whole.
    values.sort_by_key(|v| std::cmp::Reverse(len(v)));
    let mut done = String::with_capacity(out.len());
    let mut rest = out.as_str();
    let mut before = None;
    'scan: while let Some(c) = rest.chars().next() {
        for v in &values {
            if let Some(after) = rest.strip_prefix(v.as_str())
                && (len(v) >= WORD_ONLY_BELOW || (!word(before) && !word(after.chars().next())))
            {
                done += &placeholder(v);
                before = v.chars().last();
                rest = after;
                continue 'scan;
            }
        }
        done.push(c);
        before = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    done
}

/// `scrub` on every string in a JSON value (keys stay).
pub fn scrub_value(v: &mut Value) {
    match v {
        Value::String(s) => *s = scrub(s),
        Value::Array(a) => a.iter_mut().for_each(scrub_value),
        Value::Object(o) => o.values_mut().for_each(scrub_value),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_values_become_their_length_and_kind() {
        remember("hunter2hunter2", Kind::Password);
        remember("hunter2hunter2", Kind::Text);
        remember("done", Kind::Text);
        assert_eq!(scrub(r#"type "ab" then"#), "type [typed 2 chars: text] then");
        assert_eq!(scrub("type #3 'a b'"), "type #3 [typed 3 chars: text]");
        assert_eq!(scrub("error: type hello"), "error: type [typed 5 chars: text]");
        assert_eq!(scrub("I set hunter2hunter2."), "I set [typed 14 chars: password].");
        assert_eq!(scrub("done undone"), "[typed 4 chars: text] undone");
        assert_eq!(
            scrub(r#"type "4111 1111 1111 1111""#),
            "type [typed 19 chars: card number]"
        );
        assert_eq!(scrub(r#"{"type": "object"}"#), r#"{"type": "object"}"#);
    }
}
