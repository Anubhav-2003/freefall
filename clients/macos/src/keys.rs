//! Key names to macOS virtual key codes, modifier flags, the chords that are
//! never sent, and the layout table. Mirrors the Swift client's `Keys`.

use std::collections::HashMap;

pub const ESCAPE_CODE: u16 = 53;

pub const SHIFT: u64 = 0x0002_0000;
pub const CONTROL: u64 = 0x0004_0000;
pub const OPTION: u64 = 0x0008_0000;
pub const CMD: u64 = 0x0010_0000;
pub const FN: u64 = 0x0080_0000;

/// Virtual key codes on the ANSI layout.
const CODES: &[(&str, u16)] = &[
    ("a", 0),
    ("s", 1),
    ("d", 2),
    ("f", 3),
    ("h", 4),
    ("g", 5),
    ("z", 6),
    ("x", 7),
    ("c", 8),
    ("v", 9),
    ("b", 11),
    ("q", 12),
    ("w", 13),
    ("e", 14),
    ("r", 15),
    ("y", 16),
    ("t", 17),
    ("1", 18),
    ("2", 19),
    ("3", 20),
    ("4", 21),
    ("6", 22),
    ("5", 23),
    ("=", 24),
    ("+", 24),
    ("9", 25),
    ("7", 26),
    ("-", 27),
    ("8", 28),
    ("0", 29),
    ("]", 30),
    ("o", 31),
    ("u", 32),
    ("[", 33),
    ("i", 34),
    ("p", 35),
    ("return", 36),
    ("l", 37),
    ("j", 38),
    ("'", 39),
    ("k", 40),
    (";", 41),
    ("\\", 42),
    (",", 43),
    ("/", 44),
    ("n", 45),
    ("m", 46),
    (".", 47),
    ("tab", 48),
    ("space", 49),
    ("`", 50),
    ("delete", 51),
    ("backspace", 51),
    ("escape", ESCAPE_CODE),
    ("rightcmd", 54),
    ("cmd", 55),
    ("shift", 56),
    ("capslock", 57),
    ("option", 58),
    ("control", 59),
    ("rightshift", 60),
    ("rightoption", 61),
    ("rightcontrol", 62),
    ("fn", 63),
    ("volumeup", 72),
    ("volumedown", 73),
    ("mute", 74),
    ("f5", 96),
    ("f6", 97),
    ("f7", 98),
    ("f3", 99),
    ("f8", 100),
    ("f9", 101),
    ("f11", 103),
    ("f10", 109),
    ("f12", 111),
    ("help", 114),
    ("home", 115),
    ("pageup", 116),
    ("forwarddelete", 117),
    ("f4", 118),
    ("end", 119),
    ("f2", 120),
    ("pagedown", 121),
    ("f1", 122),
    ("left", 123),
    ("right", 124),
    ("down", 125),
    ("up", 126),
];

pub fn modifier_flag(key: &str) -> Option<u64> {
    Some(match key {
        "shift" | "rightshift" => SHIFT,
        "control" | "rightcontrol" => CONTROL,
        "option" | "rightoption" => OPTION,
        "cmd" | "rightcmd" => CMD,
        "fn" => FN,
        _ => return None,
    })
}

pub fn flags_for<S: AsRef<str>>(keys: &[S]) -> u64 {
    keys.iter()
        .filter_map(|k| modifier_flag(k.as_ref()))
        .fold(0, |a, b| a | b)
}

/// A virtual key code plus the modifier flags the layout needs for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stroke {
    pub code: u16,
    pub flags: u64,
}

/// A key name as the current layout types it: single characters go through
/// `layout` (code 0 is "q" on AZERTY), named keys keep their fixed codes. A
/// character the layout has no key for is refused, never guessed from ANSI.
pub fn stroke(key: &str, layout: &HashMap<String, Stroke>) -> Result<Stroke, String> {
    let k = key.to_lowercase();
    let unsupported = || format!("bad_command: unsupported macOS key: {key}");
    if k.chars().count() == 1 && !layout.is_empty() {
        return layout.get(&k).copied().ok_or_else(unsupported);
    }
    CODES
        .iter()
        .find(|(n, _)| *n == k)
        .map(|(_, code)| Stroke { code: *code, flags: 0 })
        .ok_or_else(unsupported)
}

/// Build the layout table from a probe `(key code, Carbon modifier state)` to
/// the text that key types. Main keys across the plain, Shift and Option
/// layers come before the keypad, so keypad keys never shadow punctuation.
pub fn layout_table(mut probe: impl FnMut(u16, u32) -> Option<String>) -> HashMap<String, Stroke> {
    const CARBON_SHIFT: u32 = 2;
    const CARBON_OPTION: u32 = 8;
    let layers = [
        (0, 0),
        (CARBON_SHIFT, SHIFT),
        (CARBON_OPTION, OPTION),
        (CARBON_SHIFT | CARBON_OPTION, SHIFT | OPTION),
    ];
    let main: Vec<u16> = (0..=50).chain([93, 94]).collect();
    let aux: Vec<u16> = (65..128).collect();
    let mut out = HashMap::new();
    for codes in [main, aux] {
        for (state, flags) in layers {
            for &code in &codes {
                let Some(s) = probe(code, state).map(|s| s.to_lowercase()) else {
                    continue;
                };
                let mut chars = s.chars();
                if let (Some(c), None) = (chars.next(), chars.next())
                    && c >= ' '
                {
                    out.entry(s).or_insert(Stroke { code, flags });
                }
            }
        }
    }
    out
}

pub const SESSION_CHORD_REFUSED: &str = "bad_command: system chord (lock, log out or Force Quit) is never sent";
pub const APP_CHORD_REFUSED: &str = "bad_command: system shortcut (app search, app switcher, screenshot, Dock, \
     VoiceOver or a focus key) is not sent while keys go only to the shared app";
pub const MODIFIED_TYPE_REFUSED: &str = "bad_command: text is not typed while cmd or control is held (it would \
     run shortcuts); release them first";

/// Why these keys down together are never sent, or None. `app_only`: keys go
/// only to the shared app (Background, Private Drive).
pub fn refused_chord<S: AsRef<str>>(keys: &[S], app_only: bool) -> Option<&'static str> {
    let mut set: Vec<&str> = keys
        .iter()
        .map(|k| {
            let k = k.as_ref();
            match k.strip_prefix("right") {
                Some(base) if !base.is_empty() => base,
                _ => k,
            }
        })
        .filter(|k| *k != "fn" && *k != "globe")
        .collect();
    set.sort_unstable();
    set.dedup();
    let is = |chord: &[&str]| {
        let mut c = chord.to_vec();
        c.sort_unstable();
        c == set
    };
    let session: [&[&str]; 5] = [
        &["control", "cmd", "q"],
        &["cmd", "shift", "q"],
        &["cmd", "option", "shift", "q"],
        &["cmd", "option", "escape"],
        &["cmd", "option", "shift", "escape"],
    ];
    if session.iter().any(|c| is(c)) {
        return Some(SESSION_CHORD_REFUSED);
    }
    let app: [&[&str]; 10] = [
        &["cmd", "space"],
        &["cmd", "option", "space"],
        &["cmd", "tab"],
        &["cmd", "shift", "tab"],
        &["cmd", "option", "d"],
        &["cmd", "f5"],
        &["cmd", "option", "f5"],
        &["control", "f2"],
        &["control", "f3"],
        &["control", "f8"],
    ];
    let shot = ["3", "4", "5"]
        .iter()
        .any(|k| is(&["cmd", "shift", k]) || is(&["cmd", "shift", "control", k]));
    (app_only && (shot || app.iter().any(|c| is(c)))).then_some(APP_CHORD_REFUSED)
}

/// Text in pieces of at most 20 UTF-16 units (the CGEvent limit), never
/// splitting a character.
pub fn unicode_chunks(text: &str) -> Vec<Vec<u16>> {
    let mut out = Vec::new();
    let mut chunk: Vec<u16> = Vec::new();
    for c in text.chars() {
        if chunk.len() + c.len_utf16() > 20 {
            out.push(std::mem::take(&mut chunk));
        }
        let mut buf = [0u16; 2];
        chunk.extend_from_slice(c.encode_utf16(&mut buf));
    }
    if !chunk.is_empty() {
        out.push(chunk);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_keys_and_the_layout() {
        let none = HashMap::new();
        assert_eq!(stroke("return", &none).unwrap().code, 36);
        assert_eq!(stroke("Delete", &none).unwrap().code, 51);
        assert_eq!(stroke("forwarddelete", &none).unwrap().code, 117);
        assert_eq!(stroke("a", &none).unwrap().code, 0);
        assert!(stroke("hyper", &none).is_err());
        // AZERTY: the key at code 0 types "q"; "1" needs Shift.
        let table = layout_table(|code, state| match (code, state) {
            (0, 0) => Some("q".into()),
            (12, 0) => Some("a".into()),
            (18, 2) => Some("1".into()),
            (83, 0) => Some("1".into()),
            _ => None,
        });
        assert_eq!(stroke("a", &table).unwrap().code, 12);
        assert_eq!(stroke("1", &table).unwrap(), Stroke { code: 18, flags: SHIFT });
        assert!(stroke("z", &table).is_err(), "never guessed from ANSI");
        assert_eq!(stroke("tab", &table).unwrap().code, 48);
    }

    #[test]
    fn dangerous_chords() {
        assert_eq!(
            refused_chord(&["rightcmd", "control", "q"], false),
            Some(SESSION_CHORD_REFUSED)
        );
        assert_eq!(refused_chord(&["cmd", "tab"], false), None);
        assert_eq!(refused_chord(&["cmd", "tab"], true), Some(APP_CHORD_REFUSED));
        assert_eq!(refused_chord(&["shift", "cmd", "4"], true), Some(APP_CHORD_REFUSED));
        assert_eq!(refused_chord(&["cmd", "t"], true), None);
        assert_eq!(refused_chord(&["right"], true), None);
        assert_eq!(flags_for(&["cmd", "rightshift", "a"]), CMD | SHIFT);
    }

    #[test]
    fn chunks_hold_whole_characters() {
        let text = format!("{}😀b", "a".repeat(19));
        let c = unicode_chunks(&text);
        assert_eq!((c[0].len(), c[1].len()), (19, 3));
        assert_eq!(String::from_utf16(&c.concat()).unwrap(), text);
        assert!(unicode_chunks("").is_empty());
    }
}
