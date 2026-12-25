//! Offline heuristic decider and risk check (`decide/local.py`). No network,
//! deliberately conservative.

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use freefall_brain_api::{Answer, BoxFuture, DecideError, Decider, Frame, Kind, Question};
use freefall_pycompat::pattern::{Flags, translate};
use freefall_pycompat::re::{PyRe, group};
use freefall_pycompat::text::lower;
use unicode_normalization::UnicodeNormalization;

use super::patterns as p;
use crate::tables::{CASEFOLD, NONSPACING_MARKS};

/// A Python pattern with a fast refusal: the same pattern without its
/// assertions, on a linear-time engine, can only match more. Most text holds
/// no risk word and never reaches the backtracking engine.
struct Rule {
    prefilter: Option<regex::Regex>,
    full: PyRe,
}

/// `src` without `\b` and look-around groups.
fn without_assertions(src: &str) -> String {
    let c: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let (mut i, mut skip, mut depth, mut class) = (0, None::<usize>, 0usize, false);
    while i < c.len() {
        let mut take = 1;
        if c[i] == '\\' {
            take = 2;
            if !class && c.get(i + 1) == Some(&'b') {
                i += 2;
                continue;
            }
        } else if class {
            class = c[i] != ']';
        } else if c[i] == '[' {
            class = true;
        } else if c[i] == '(' {
            depth += 1;
            let look = c.get(i + 1) == Some(&'?')
                && (matches!(c.get(i + 2), Some('=' | '!'))
                    || (c.get(i + 2) == Some(&'<') && matches!(c.get(i + 3), Some('=' | '!'))));
            if look && skip.is_none() {
                skip = Some(depth);
            }
        } else if c[i] == ')' {
            let closes = skip == Some(depth);
            depth = depth.saturating_sub(1);
            if closes {
                skip = None;
                i += 1;
                continue;
            }
        }
        if skip.is_none() {
            out.extend(c[i..(i + take).min(c.len())].iter());
        }
        i += take;
    }
    out
}

impl Rule {
    fn new(pattern: &str) -> Rule {
        let flags = Flags {
            ignore_case: true,
            ..Flags::default()
        };
        let loose = translate(&without_assertions(pattern), flags);
        Rule {
            prefilter: regex::RegexBuilder::new(&loose).size_limit(64 << 20).build().ok(),
            full: PyRe::new(pattern, flags),
        }
    }

    fn may_match(&self, text: &str) -> bool {
        self.prefilter.as_ref().is_none_or(|r| r.is_match(text))
    }

    fn is_search(&self, text: &str) -> bool {
        self.may_match(text) && self.full.is_search(text)
    }
}

macro_rules! rule {
    ($name:ident) => {
        static $name: LazyLock<Rule> = LazyLock::new(|| Rule::new(p::$name));
    };
}
rule!(RISKY);
rule!(MILD);
rule!(IMPERATIVE);
rule!(RISKY_I18N);
rule!(RISKY_HINGLISH);
rule!(RISKY_I18N_PLAIN);
rule!(IMPERATIVE_I18N);
rule!(IMPERATIVE_I18N_PLAIN);
rule!(NEGATED);
static BACKS_OUT: LazyLock<PyRe> = LazyLock::new(|| {
    PyRe::new(
        p::BACKS_OUT,
        Flags {
            ignore_case: true,
            ..Flags::default()
        },
    )
});
static MARKED_SAFE: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(p::MARKED_SAFE));
static WORD: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"\w+"));

/// A button name that backs out of a dialog ("Cancel", "Not now").
pub fn backs_out(name: &str) -> bool {
    BACKS_OUT.is_search(name)
}

fn invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
        | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}')
}

/// `str.casefold()`.
fn casefold(chars: impl Iterator<Item = char>) -> String {
    let mut out = String::new();
    for c in chars {
        match CASEFOLD.binary_search_by_key(&(c as u32), |e| e.0) {
            Ok(i) => out.push_str(CASEFOLD[i].1),
            Err(_) => out.push(c),
        }
    }
    out
}

/// The text as a reader sees it: NFKC, case folded, invisible characters
/// dropped.
pub fn normalize(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    casefold(text.nfkc()).chars().filter(|c| !invisible(*c)).collect()
}

fn is_nonspacing(c: char) -> bool {
    let cp = c as u32;
    let i = NONSPACING_MARKS.partition_point(|r| r.1 < cp);
    NONSPACING_MARKS.get(i).is_some_and(|r| r.0 <= cp)
}

/// The text without combining marks (category Mn).
pub fn strip_marks(text: &str) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    text.nfd().filter(|c| !is_nonspacing(*c)).nfc().collect()
}

/// Cyrillic and Greek letters drawn like Latin ones, as the Latin ones.
fn lookalikes(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'а' | 'α' => 'a',
            'в' | 'β' => 'b',
            'е' | 'ё' | 'ε' => 'e',
            'з' => '3',
            'і' | 'ї' | 'ι' => 'i',
            'ј' | 'ϳ' => 'j',
            'к' | 'κ' => 'k',
            'м' => 'm',
            'н' => 'h',
            'о' | 'ο' => 'o',
            'р' | 'ρ' => 'p',
            'с' | 'ϲ' => 'c',
            'т' | 'τ' => 't',
            'у' | 'υ' => 'y',
            'х' | 'χ' => 'x',
            'ѕ' => 's',
            'ԁ' => 'd',
            'ԛ' => 'q',
            'ԝ' => 'w',
            'һ' => 'h',
            'ӏ' => 'l',
            'η' => 'n',
            'ν' => 'v',
            other => other,
        })
        .collect()
}

/// `text` the four ways [`risky`] reads it.
pub fn readings(text: &str) -> [String; 4] {
    let n = normalize(text);
    let s = strip_marks(&n);
    let (nl, sl) = (lookalikes(&n), lookalikes(&s));
    [n, s, nl, sl]
}

fn matches(text: &str, hinglish: bool) -> bool {
    RISKY.is_search(text)
        || RISKY_I18N.is_search(text)
        || RISKY_I18N_PLAIN.is_search(text)
        || (hinglish && RISKY_HINGLISH.is_search(text))
}

/// A risk word in `text`, read as is, without combining marks, and both with
/// lookalike letters taken as Latin. An underscore reads as a space.
pub fn risky(text: &str, hinglish: bool) -> bool {
    let n = normalize(text).replace('_', " ");
    let ascii = n.is_ascii();
    if matches(&n, hinglish) {
        return true;
    }
    // Plain ASCII reads the same all four ways.
    if ascii {
        return false;
    }
    let s = strip_marks(&MARKED_SAFE.sub(&n, 0, |_| " ".into()));
    matches(&lookalikes(&n), hinglish) || matches(&s, hinglish) || matches(&lookalikes(&s), hinglish)
}

/// `text` without its Hinglish "don't" phrases.
pub fn without_negations(text: &str) -> String {
    let n = normalize(text);
    if !NEGATED.may_match(&n) {
        return n;
    }
    NEGATED.full.sub(&n, 0, |_| " ".into())
}

/// The text reads as a request to the assistant.
pub fn imperative(text: &str) -> bool {
    IMPERATIVE.is_search(text) || IMPERATIVE_I18N.is_search(text) || IMPERATIVE_I18N_PLAIN.is_search(text)
}

/// 0 ..= levels-1 (`levels` 0 means 5).
pub fn risk_level(text: &str, levels: u32) -> f64 {
    let top = if levels == 0 { 4 } else { levels - 1 };
    if risky(text, false) || risky(&without_negations(text), true) {
        return f64::from(top);
    }
    if MILD.is_search(text) {
        return f64::from((top / 2).max(1));
    }
    0.0
}

fn words(text: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    WORD.sub(&lower(text), 0, |c| {
        out.insert(group(c, 0).to_string());
        String::new()
    });
    out
}

fn answer(q: &Question, text: &str) -> Answer {
    let mut a = Answer {
        name: q.name.into(),
        backend: "local".into(),
        ..Answer::default()
    };
    match q.kind {
        Kind::Predicate => {
            a.probability = Some(match q.name {
                "addressed_to_agent" if imperative(text) => 0.85,
                "addressed_to_agent" => 0.3,
                "needs_replan" => 0.1,
                _ => 0.5,
            });
        }
        Kind::Choice => {
            let said = words(text);
            // The first of the best options, as Python's max() over a dict.
            let mut best: Option<(&String, usize)> = None;
            for o in &q.options {
                let n = words(o).intersection(&said).count();
                if best.is_none_or(|b| n > b.1) {
                    best = Some((o, n));
                }
            }
            a.choice = best.map(|b| b.0.clone());
        }
        Kind::Score => a.score = Some(risk_level(text, q.levels)),
    }
    a
}

/// The offline decider: instant, needs no key.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalDecider;

impl LocalDecider {
    /// The answers, without a future.
    pub fn answer(&self, questions: &[Question], text: &str) -> Vec<Answer> {
        let start = Instant::now();
        questions
            .iter()
            .map(|q| {
                let mut a = answer(q, text);
                a.latency_ms = start.elapsed().as_secs_f64() * 1000.0;
                a
            })
            .collect()
    }
}

impl Decider for LocalDecider {
    fn name(&self) -> &str {
        "local"
    }

    fn decide<'a>(
        &'a self,
        questions: &'a [Question],
        text: &'a str,
        _images: &'a [Arc<Frame>],
    ) -> BoxFuture<'a, Result<Vec<Answer>, DecideError>> {
        Box::pin(async move { Ok(self.answer(questions, text)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefilter_is_built_for_every_rule() {
        for r in [
            &RISKY,
            &MILD,
            &IMPERATIVE,
            &RISKY_I18N,
            &RISKY_HINGLISH,
            &RISKY_I18N_PLAIN,
            &IMPERATIVE_I18N,
            &IMPERATIVE_I18N_PLAIN,
            &NEGATED,
        ] {
            assert!(r.prefilter.is_some());
        }
        assert_eq!(without_assertions(r"(?<!a )x\b(?!(?:q|\))z)[)(]y"), "x[)(]y");
    }
}
