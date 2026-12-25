//! Shortcuts the system handles, not the app in front, per platform. Key
//! names are the parsed ones: win and super are `cmd`, alt is `option`, ctrl
//! is `control`.

use std::collections::BTreeSet;

use freefall_gate::Platform;
use freefall_gate::rules::{CHORD_MODIFIERS, TEXT_VERBS, typed_key, unside};
use freefall_lines::Command;

use crate::cmd::{key, keys, text};

type Combos = &'static [&'static [&'static str]];

/// An entry matches any chord that contains it, so an extra modifier cannot
/// slip past (ctrl+shift+esc, cmd+control+option+q), except EXACT's.
const MACOS: Combos = &[
    &["cmd", "space"],
    &["cmd", "option", "space"],
    &["cmd", "tab"],
    &["cmd", "shift", "tab"],
    // Handled by loginwindow even when posted to one process: lock, log out,
    // Force Quit, sleep, restart, shut down.
    &["control", "cmd", "q"],
    &["cmd", "shift", "q"],
    &["cmd", "option", "shift", "q"],
    &["cmd", "option", "escape"],
    &["cmd", "option", "shift", "escape"],
    // The Dock, VoiceOver and the keyboard focus keys.
    &["cmd", "option", "d"],
    &["cmd", "f5"],
    &["cmd", "option", "f5"],
    &["control", "f2"],
    &["control", "f3"],
    &["control", "f8"],
];
const WINDOWS: Combos = &[
    &["cmd"],
    &["cmd", "s"],
    &["cmd", "r"],
    &["cmd", "tab"],
    &["control", "escape"],
    &["option", "tab"],
    &["option", "shift", "tab"],
    &["cmd", "q"],
    &["cmd", "e"],
    &["cmd", "d"],
    &["cmd", "m"],
    &["cmd", "x"],
    &["cmd", "i"],
    &["cmd", "l"],
    &["cmd", "v"],
    &["cmd", "1"],
    &["cmd", "2"],
    &["cmd", "3"],
    &["cmd", "4"],
    &["cmd", "5"],
    &["cmd", "6"],
    &["cmd", "7"],
    &["cmd", "8"],
    &["cmd", "9"],
    &["option", "escape"],
];
const LINUX: Combos = &[
    &["cmd"],
    &["cmd", "space"],
    &["cmd", "tab"],
    &["cmd", "l"],
    &["cmd", "d"],
    &["option", "tab"],
    &["option", "shift", "tab"],
    &["option", "escape"],
    &["option", "f2"],
];
/// Entries that match only the chord itself: win+up is the app's.
const EXACT_MACOS: Combos = &[&["cmd", "space"], &["cmd", "option", "space"]];
const EXACT_OTHER: Combos = &[&["cmd"]];
const SCREENSHOT_MACOS: Combos = &[&["cmd", "shift", "3"], &["cmd", "shift", "4"], &["cmd", "shift", "5"]];
const SCREENSHOT_WINDOWS: Combos = &[&["cmd", "shift", "s"], &["cmd", "g"], &["cmd", "option", "r"]];

pub(crate) fn is(chord: &BTreeSet<String>, combo: &[&str]) -> bool {
    chord.len() == combo.len() && has(chord, combo)
}
fn has(chord: &BTreeSet<String>, combo: &[&str]) -> bool {
    combo.iter().all(|k| chord.contains(*k))
}
pub(crate) fn is_any(chord: &BTreeSet<String>, combos: &[&[&str]]) -> bool {
    combos.iter().any(|c| is(chord, c))
}

/// The keys of a chord as compared: fn and globe dropped.
pub(crate) fn chord_keys<'a>(keys: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    keys.into_iter()
        .map(unside)
        .filter(|k| k != "fn" && k != "globe")
        .collect()
}

/// The chords `cmd` puts down with the keys already held. Text typed while
/// cmd, control or option is held is one chord per character.
fn shortcut_chords(cmd: &Command, held: &BTreeSet<String>) -> Vec<BTreeSet<String>> {
    fn down(held: &BTreeSet<String>) -> impl Iterator<Item = &str> {
        held.iter().map(String::as_str).filter(|k| *k != "mouse")
    }
    match cmd.verb.as_str() {
        "press" => vec![chord_keys(keys(cmd).chain(down(held)))],
        "hold" if key(cmd) != "mouse" => vec![chord_keys(down(held).chain([key(cmd)]))],
        v if TEXT_VERBS.contains(&v) && down(held).any(|k| CHORD_MODIFIERS.contains(&unside(k).as_str())) => text(cmd)
            .chars()
            .map(|c| {
                let k = if c == '\u{1b}' {
                    "escape".to_string()
                } else {
                    typed_key(c)
                };
                chord_keys(down(held).chain([k.as_str()]))
            })
            .collect(),
        _ => vec![],
    }
}

/// A line that puts down a system-wide shortcut, such as cmd+space on macOS
/// or win or alt+tab on Windows, alone or with keys held by earlier lines.
pub(crate) fn global_shortcut(cmd: &Command, p: Platform, held: &BTreeSet<String>) -> bool {
    let (combos, exact) = match p {
        Platform::Macos => (MACOS, EXACT_MACOS),
        Platform::Windows => (WINDOWS, EXACT_OTHER),
        Platform::Linux => (LINUX, EXACT_OTHER),
    };
    shortcut_chords(cmd, held).iter().any(|chord| {
        combos
            .iter()
            .any(|c| if exact.contains(c) { is(chord, c) } else { has(chord, c) })
    })
}

/// A line Private Drive refuses: a system-wide shortcut or a screenshot chord.
pub(crate) fn private_drive_shortcut(cmd: &Command, p: Platform, held: &BTreeSet<String>) -> bool {
    let shots = match p {
        Platform::Macos => SCREENSHOT_MACOS,
        Platform::Windows => SCREENSHOT_WINDOWS,
        Platform::Linux => &[],
    };
    global_shortcut(cmd, p, held)
        || shortcut_chords(cmd, held)
            .iter()
            .any(|chord| shots.iter().any(|c| has(chord, c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(line: &str) -> Command {
        match freefall_lines::parse_line(line, Some(1000), Some(1000), 0, None, false) {
            Some(freefall_lines::Parsed::Command(c)) => c,
            other => panic!("{line}: {other:?}"),
        }
    }
    fn held(k: &[&str]) -> BTreeSet<String> {
        k.iter().map(|k| k.to_string()).collect()
    }

    #[test]
    fn system_shortcuts_are_found_however_they_are_built() {
        use Platform::*;
        for (line, down, p, global, private) in [
            ("press cmd+space", &[][..], Macos, true, true),
            ("press cmd+shift+space", &[], Macos, false, false),
            ("press cmd+control+option+q", &[], Macos, true, true),
            ("press space", &["rightcmd"], Macos, true, true),
            ("press cmd+shift+4", &[], Macos, false, true),
            ("press 3", &["cmd", "shift"], Macos, false, true),
            ("press cmd+c", &[], Macos, false, false),
            ("press win", &[], Windows, true, true),
            ("press win+up", &[], Windows, false, false),
            ("press alt+tab", &[], Windows, true, true),
            ("type \"l\"", &["cmd"], Windows, true, true),
            ("type \"l\"", &["shift"], Windows, false, false),
            ("press win+shift+s", &[], Windows, true, true),
            ("press alt+f2", &[], Linux, true, true),
            ("hold mouse", &["cmd"], Linux, false, false),
        ] {
            let (c, h) = (cmd(line), held(down));
            assert_eq!(global_shortcut(&c, p, &h), global, "{line} {down:?} {p:?}");
            assert_eq!(private_drive_shortcut(&c, p, &h), private, "{line} {down:?} {p:?}");
        }
    }
}
