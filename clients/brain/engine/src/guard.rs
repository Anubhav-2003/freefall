//! Run each streamed line once: port of `freefall/brain/stream_guard.py`.
//! Repeated, reordered and restarted chunks become the reply's text, in
//! order and once. A reply that starts over with other lines after some ran
//! is a different plan: `diverged` says so and the turn stops.

use std::collections::BTreeMap;

use freefall_brain_api::Delta;

/// Chunks waiting for a gap; beyond this the stream is broken.
const MAX_PENDING: usize = 256;
const OTHER_TEXT: &str = "the same part of the reply arrived with different text";
const OTHER_LINES: &str = "the model started its reply over with different lines";

/// Text with its length in characters (offsets count characters).
#[derive(Default)]
struct Text {
    s: String,
    chars: usize,
    /// Holds multi-byte characters: a character index is not a byte index.
    wide: bool,
}

impl Text {
    fn push(&mut self, t: &str) {
        self.wide |= !t.is_ascii();
        self.chars += t.chars().count();
        self.s.push_str(t);
    }
    fn byte(&self, i: usize) -> usize {
        if !self.wide {
            return i.min(self.s.len());
        }
        self.s.char_indices().nth(i).map_or(self.s.len(), |(b, _)| b)
    }
    fn from(&self, i: usize) -> &str {
        &self.s[self.byte(i)..]
    }
}

#[derive(Default)]
pub struct StreamGuard {
    attempt: u32,
    /// What was passed on: the reply as the parser sees it.
    passed: String,
    /// This attempt's text, contiguous from offset 0.
    got: Text,
    pending: BTreeMap<usize, String>,
    pub repeats: u32,
    pub reordered: u32,
    pub restarts: u32,
    pub diverged: Option<&'static str>,
}

impl StreamGuard {
    /// Chunks still waiting for a gap that was never filled.
    pub fn missing(&self) -> usize {
        self.pending.len()
    }
    pub fn text(&self) -> &str {
        &self.passed
    }

    /// The new text to pass on ("" when the chunk adds nothing yet).
    pub fn feed(&mut self, d: Delta) -> String {
        if self.diverged.is_some() {
            return String::new();
        }
        if d.attempt < self.attempt {
            self.repeats += 1; // a late chunk from an attempt that was replaced
            return String::new();
        }
        if d.attempt > self.attempt {
            self.attempt = d.attempt;
            self.restarts += 1;
            self.got = Text::default();
            self.pending.clear();
        }
        if d.offset > self.got.chars {
            if let Some(old) = self.pending.get(&d.offset) {
                if *old != d.text {
                    return self.stop(OTHER_TEXT);
                }
                self.repeats += 1;
                return String::new();
            }
            if self.pending.len() >= MAX_PENDING {
                return self.stop("too many chunks out of order");
            }
            self.pending.insert(d.offset, d.text);
            self.reordered += 1;
            return String::new();
        }
        match self.join(d.offset, &d.text) {
            None => return self.stop(OTHER_TEXT),
            Some(false) => {
                self.repeats += 1;
                return String::new();
            }
            Some(true) => {}
        }
        while let Some((&o, _)) = self.pending.first_key_value() {
            if o > self.got.chars {
                break;
            }
            let s = self.pending.remove(&o).unwrap_or_default();
            if self.join(o, &s).is_none() {
                return self.stop(OTHER_TEXT);
            }
        }
        self.emit()
    }

    /// Add text at `o`, at or before the end. None: it disagrees with what is
    /// there; Some(false): nothing new.
    fn join(&mut self, o: usize, s: &str) -> Option<bool> {
        let have = self.got.from(o);
        if have.starts_with(s) {
            return Some(false);
        }
        let new = s.strip_prefix(have)?.to_string();
        self.got.push(&new);
        Some(true)
    }

    fn emit(&mut self) -> String {
        if let Some(new) = self.got.s.strip_prefix(self.passed.as_str()) {
            let new = new.to_string();
            self.passed.push_str(&new);
            return new;
        }
        if self.passed.starts_with(&self.got.s) {
            return String::new();
        }
        self.stop(OTHER_LINES)
    }

    fn stop(&mut self, why: &'static str) -> String {
        self.diverged = Some(why);
        self.pending.clear();
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[(&str, usize, u32)]) -> (String, StreamGuard) {
        let mut g = StreamGuard::default();
        let out = chunks
            .iter()
            .map(|&(t, offset, attempt)| {
                g.feed(Delta {
                    text: t.into(),
                    offset,
                    attempt,
                })
            })
            .collect();
        (out, g)
    }

    #[test]
    fn repeats_and_reorders_pass_once() {
        let (out, g) = run(&[
            ("ab", 0, 0),
            ("ab", 0, 0),
            ("ef", 4, 0),
            ("ef", 4, 0),
            ("cd", 2, 0),
            ("def", 3, 0),
        ]);
        assert_eq!((out.as_str(), g.repeats, g.reordered, g.missing()), ("abcdef", 3, 1, 0));
    }

    #[test]
    fn a_restart_passes_only_what_is_new() {
        let (out, g) = run(&[
            ("click 1 1\n", 0, 0),
            ("click", 0, 1),
            (" 1 1\nwait 5\n", 5, 1),
            ("late", 10, 0),
        ]);
        assert_eq!((out.as_str(), g.restarts, g.diverged), ("click 1 1\nwait 5\n", 1, None));
    }

    #[test]
    fn a_restart_with_other_lines_diverges() {
        let (out, g) = run(&[("click 1 1\n", 0, 0), ("click 2 2\n", 0, 1), ("x", 10, 1)]);
        assert_eq!((out.as_str(), g.diverged), ("click 1 1\n", Some(OTHER_LINES)));
    }

    #[test]
    fn offsets_count_characters() {
        let (out, g) = run(&[("é日", 0, 0), ("x", 2, 0), ("日xy", 1, 0)]);
        assert_eq!((out.as_str(), g.diverged), ("é日xy", None));
        assert_eq!(run(&[("é日", 0, 0), ("本", 1, 0)]).1.diverged, Some(OTHER_TEXT));
    }

    #[test]
    fn a_gap_never_filled_is_missing() {
        assert_eq!(run(&[("a", 0, 0), ("c", 2, 0)]).1.missing(), 1);
    }
}
