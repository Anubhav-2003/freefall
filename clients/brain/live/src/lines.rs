//! Targets in command lines (`@"search field"`, `@t1`), and reading what a
//! line became.

use freefall_lines::commands::VERB_ALIASES;

/// The verb of a line, past list markers, as the parser reads it.
pub(crate) fn verb(line: &str) -> (String, usize) {
    let mut s = line.trim_start();
    let marked = s.trim_start_matches(['-', '*', '•', '>']);
    let numbered = s.trim_start_matches(|c: char| c.is_ascii_digit());
    if marked.len() < s.len() && marked.starts_with(char::is_whitespace) {
        s = marked.trim_start();
    } else if numbered.len() < s.len()
        && let Some(rest) = numbered.strip_prefix(['.', ')'])
        && rest.starts_with(char::is_whitespace)
    {
        s = rest.trim_start();
    } else {
        s = s.trim_start_matches('`');
    }
    let end = s
        .find(|c: char| !(c.is_ascii_alphabetic() || c == '_'))
        .unwrap_or(s.len());
    let word = s[..end].to_ascii_lowercase();
    let word = VERB_ALIASES
        .iter()
        .find(|(a, _)| *a == word)
        .map_or(word, |(_, b)| (*b).to_string());
    (word, line.len() - s.len() + end)
}

#[derive(Debug, PartialEq)]
pub(crate) enum Target<'a> {
    Described(&'a str),
    Ref(&'a str),
}

/// The next `@target` at or after `from`: (start, end, target). `@` counts at
/// the start or after a space, `(` or `,`.
pub(crate) fn next_target(line: &str, from: usize) -> Option<(usize, usize, Target<'_>)> {
    for (at, _) in line.match_indices('@').filter(|(at, _)| *at >= from) {
        let before = line[..at].chars().next_back();
        if before.is_some_and(|c| !(c.is_whitespace() || c == '(' || c == ',')) {
            continue;
        }
        let rest = &line[at + 1..];
        if let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            if let Some(end) = rest[1..].find(quote).filter(|end| *end > 0) {
                return Some((at, at + 3 + end, Target::Described(&rest[1..=end])));
            }
        } else if let Some(digits) = rest.strip_prefix('t') {
            let n = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
            let word = digits[n..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            if n > 0 && !word {
                return Some((at, at + 2 + n, Target::Ref(&rest[..=n])));
            }
        }
    }
    None
}

/// Whether the quote at `i` is escaped: an odd run of backslashes before it.
fn escaped(text: &[u8], i: usize) -> bool {
    text[..i].iter().rev().take_while(|&&c| c == b'\\').count() % 2 == 1
}

/// The text inside the last balanced parenthesis group at the end of `text`.
/// Parentheses inside double-quoted text do not count.
fn trailing_group(text: &str) -> Option<&str> {
    if !text.ends_with(')') {
        return None;
    }
    let bytes = text.as_bytes();
    let (mut depth, mut quoted) = (0, false);
    for i in (0..bytes.len()).rev() {
        let c = bytes[i];
        if c == b'"' && !escaped(bytes, i) {
            quoted = !quoted;
        } else if quoted {
        } else if c == b')' {
            depth += 1;
        } else if c == b'(' {
            depth -= 1;
            if depth == 0 {
                return Some(&text[i + 1..text.len() - 1]);
            }
        }
    }
    None
}

/// The safety gate or the user denied that line.
pub(crate) fn act_denied(status: &str) -> bool {
    let text = status.trim();
    text.starts_with("denied") || trailing_group(text).is_some_and(|g| g.starts_with("denied"))
}

/// That line did not run. Only the outcome the brain appends is read, never
/// the command, which may quote any word.
pub(crate) fn act_failed(status: &str) -> bool {
    const FAIL: [&str; 5] = ["denied", "error", "skipped", "busy", "refused"];
    let text = status.trim();
    if text.is_empty() || text == "no result" {
        return true;
    }
    let outcome = trailing_group(text).filter(|o| FAIL.iter().chain(&["ok", "pointer "]).any(|w| o.starts_with(w)));
    // No outcome group the brain wrote: fail closed.
    let Some(outcome) = outcome else {
        return !text.ends_with("(ok)");
    };
    if outcome.starts_with("ok") {
        return false;
    }
    if outcome.starts_with("pointer ") {
        let kind = outcome
            .split_whitespace()
            .nth(1)
            .map_or("", |k| k.trim_end_matches(','));
        return !matches!(kind, "done" | "pressed");
    }
    FAIL.iter().any(|w| outcome.starts_with(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_and_targets_are_read_from_the_right_place() {
        assert!(!act_failed("type \"busy (denied)\" (ok)"));
        assert!(act_failed("click 1 2 (denied: risk 1.00 (not confirmed))"));
        assert!(act_denied("click 1 2 (denied: button \"Send (ok)\")"));
        assert!(act_failed("click 1 2 (denied: button \"Send (ok)\")"));
        assert!(act_failed("busy: another action is running"));
        assert_eq!(verb("- Click @\"x\"").0, "click");
        assert_eq!(
            next_target("click @\"a b\"", 0),
            Some((6, 12, Target::Described("a b")))
        );
        assert_eq!(next_target("arrow 1 2 @t12", 0).map(|t| t.2), Some(Target::Ref("t12")));
        assert_eq!(next_target("type \"me@t1x\"", 0), None);
    }
}
