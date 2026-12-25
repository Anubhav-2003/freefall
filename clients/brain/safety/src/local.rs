//! The risk half of the offline decider (`freefall/decide/local.py`): the
//! risk words in every language of the lists, read four ways. The patterns
//! are generated from Python (`patterns.rs`).

use freefall_pycompat::pattern::Flags;
use freefall_pycompat::re::PyRe;

use crate::unicode::{alpha_script, casefold, is_mn, nfc, nfd, nfkc};

/// Longer than this (in bytes) is not searched: it counts as a match, so a
/// text no engine limit can cover asks. Only a task text gets near it.
pub(crate) const MAX_SEARCH: usize = 50_000;

/// A Python pattern in three forms, each compiled when first used. The
/// translation of `\b` into look-around makes every search backtrack (about
/// 50 times slower), and on text where Rust's word characters are Python's
/// the engine's own word edges say the same. ASCII text, nearly every name on
/// a screen, needs only the small ASCII classes.
pub(crate) struct Pattern {
    ascii: PyRe,
    exact: PyRe,
    fast: Option<PyRe>,
}

/// ASCII, letters and common punctuation: a word character for Python
/// exactly when it is one for the regex engine.
fn plain_words(text: &str) -> bool {
    text.chars().all(|c| {
        c.is_ascii()
            || alpha_script(c).is_some()
            || matches!(c, '\u{a0}'..='\u{b1}' | '\u{bf}' | '\u{2010}'..='\u{2027}' | '\u{3000}'..='\u{3002}')
    })
}

impl Pattern {
    pub(crate) fn new(p: (&str, bool)) -> Pattern {
        let flags = Flags {
            ignore_case: p.1,
            ..Flags::default()
        };
        Pattern {
            ascii: PyRe::new(p.0, Flags { ascii: true, ..flags }),
            exact: PyRe::new(p.0, flags),
            // No pattern of the gate has `\b` inside a class or a `\\b`.
            fast: p
                .0
                .contains(r"\b")
                .then(|| PyRe::new(&p.0.replace(r"\b", r"(?:\<|\>)"), flags)),
        }
    }

    fn on(&self, text: &str) -> &PyRe {
        if text.is_ascii() {
            return &self.ascii;
        }
        match &self.fast {
            Some(fast) if plain_words(text) => fast,
            _ => &self.exact,
        }
    }

    pub(crate) fn is_search(&self, text: &str) -> bool {
        text.len() > MAX_SEARCH || self.on(text).is_search(text)
    }

    /// `pattern.match(text)`.
    pub(crate) fn is_match(&self, text: &str) -> bool {
        self.on(text).match_(text).is_some()
    }

    pub(crate) fn full_groups<'t>(&self, text: &'t str) -> Option<[&'t str; 2]> {
        let c = self.on(text).fullmatch(text)?;
        Some([c.get(1)?.as_str(), c.get(2)?.as_str()])
    }

    /// `pattern.sub(with, text)`.
    pub(crate) fn sub(&self, text: &str, with: &str) -> String {
        self.on(text).sub(text, 0, |_| with.to_string())
    }
}

macro_rules! pattern {
    ($name:ident) => {
        pub(crate) static $name: std::sync::LazyLock<$crate::local::Pattern> =
            std::sync::LazyLock::new(|| $crate::local::Pattern::new($crate::patterns::$name));
    };
}
pub(crate) use pattern;

pattern!(RISKY);
pattern!(RISKY_I18N);
pattern!(RISKY_HINGLISH);
pattern!(RISKY_I18N_PLAIN);
pattern!(MILD);
pattern!(NEGATED);
pattern!(MARKED_SAFE);
pattern!(BACKS_OUT);
pattern!(INVISIBLE);

/// The text as a reader sees it: compatibility forms folded, invisible
/// characters dropped, case folded.
pub fn normalize(text: &str) -> String {
    let t = nfkc(text);
    if t.is_ascii() {
        return casefold(&t);
    }
    casefold(&INVISIBLE.sub(&t, ""))
}

/// The text without combining marks.
fn strip_marks(text: &str) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    nfc(&nfd(text).chars().filter(|&c| !is_mn(c)).collect::<String>())
}

/// Cyrillic and Greek letters drawn like Latin ones.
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
            'у' => 'y',
            'х' | 'χ' => 'x',
            'ѕ' => 's',
            'ԁ' => 'd',
            'ԛ' => 'q',
            'ԝ' => 'w',
            'һ' => 'h',
            'ӏ' => 'l',
            'η' => 'n',
            'ν' => 'v',
            'υ' => 'u',
            c => c,
        })
        .collect()
}

/// `text` the four ways `risky` reads it.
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

fn risky_with(text: &str, hinglish: bool) -> bool {
    if text.len() > MAX_SEARCH {
        return true;
    }
    let n = normalize(text).replace('_', " ");
    let stripped = strip_marks(&MARKED_SAFE.sub(&n, " "));
    [n, stripped]
        .iter()
        .any(|t| matches(t, hinglish) || (!t.is_ascii() && matches(&lookalikes(t), hinglish)))
}

/// A risk word in `text`, however it is dressed up.
pub fn risky(text: &str) -> bool {
    risky_with(text, true)
}

/// 0 .. levels-1.
pub(crate) fn risk_level(text: &str, levels: u32) -> f64 {
    let top = i64::from(levels) - 1;
    let negated = || NEGATED.sub(&normalize(text), " ");
    if risky_with(text, false) || risky(&negated()) {
        return top as f64;
    }
    if MILD.is_search(text) {
        return (top.div_euclid(2)).max(1) as f64;
    }
    0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ASCII form says what the full one says, on every ASCII pair around
    /// a word and for every pattern feature the ASCII mode changes.
    #[test]
    fn the_ascii_form_equals_the_full_one() {
        for p in [
            r"\bpay\b|\ba\b",
            r"^\w+\s\d",
            r"[\w.-]+@[^\w\s]",
            r"\S\s+[a-z]i",
            r"\W\D",
        ] {
            for fold in [false, true] {
                let pattern = Pattern::new((p, fold));
                for a in 0..128u8 {
                    for b in 0..128u8 {
                        let (a, b) = (char::from(a), char::from(b));
                        for text in [format!("{a}pay{b}"), format!("{a}{b}1"), format!("i{a}{b}I@#")] {
                            assert_eq!(
                                pattern.ascii.search(&text).map(|c| c.get(0).unwrap().range()),
                                pattern.exact.search(&text).map(|c| c.get(0).unwrap().range()),
                                "{p} {fold} {text:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Where the fast pattern is used, its word edges are Python's.
    #[test]
    fn fast_word_edges_equal_pythons() {
        let pattern = Pattern::new((r"\bpay\b|\ba\b", true));
        let fast = pattern.fast.as_ref().unwrap();
        for c in (0..0x11_0000).filter_map(char::from_u32) {
            if !plain_words(c.encode_utf8(&mut [0; 4])) {
                continue;
            }
            for text in [format!("{c}pay"), format!("pay{c}"), format!("x{c}a")] {
                assert_eq!(fast.is_search(&text), pattern.exact.is_search(&text), "{text:?}");
            }
        }
    }
}
