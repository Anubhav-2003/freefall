//! What a client's refusal of a line means for the run
//! (`server/dispatch.py`): which ones the planner may work around, and the
//! hint it gets.

use std::sync::Arc;

use freefall_brain_api::Frame;
use freefall_gate::Platform;
use freefall_lines::Command;
use freefall_pycompat::text::len;

use crate::cmd::text;
use crate::config::Mode;
use crate::deps::STALE_TARGET;
use crate::state::Env;

/// Refusals in a row before the task stops.
pub(crate) const MAX_RECOVERIES: u32 = 2;
/// Windows Drive types 1,000 characters in about 15 s, inside the 30 s a
/// command may take.
const WINDOWS_DRIVE_TYPE_CHARS: usize = 1_000;

/// Nothing was posted for any of these, so another turn is safe.
const HINTS: &[(&str, &str)] = &[
    (
        "no_target_app",
        "no app is receiving input yet. Write open \"App name\" for the app you need, or click \
         inside one of its windows first; system-wide shortcuts such as Spotlight do not work here.",
    ),
    (
        "open_not_found",
        "no app or folder has that name on this computer. Use the exact app name, or do the job \
         in an app that is already open.",
    ),
    (
        "off_target_app",
        "this session is limited to one app, so another app or a folder cannot be opened. Do the \
         task inside the shared app, or tell the user with say what you need them to share.",
    ),
    (
        "element_disabled",
        "that element is disabled right now. Look at the screenshot for what must happen first.",
    ),
    (
        "off_target_element",
        "that element is not in the app you are working in. Use the elements listed this turn.",
    ),
    (
        "background_focus",
        "focusing that element would bring its app to the front, which Background mode never \
         does. Click it by its position, or type into it with type #N; for a password field, click it, then type \
         (type \"text\", not type #N); if it really needs focus, say so with say and ask the user to switch to Drive \
         mode.",
    ),
    ("element_no_press", NO_PRESS),
    ("element_read_only", READ_ONLY),
    ("background_drag", NO_DRAG),
    // The Windows client says these as bad_command, before it sends anything.
    ("bad_command: element has no press action", NO_PRESS),
    ("bad_command: the field is read-only", READ_ONLY),
    ("bad_command: could not read the current field value", READ_ONLY),
    ("bad_command: no point for the click", NO_DRAG),
];
const NO_PRESS: &str = "that control has no press action, so nothing was pressed. Click it by its position, use \
                        another listed element that leads to the same place, or say so with say.";
const READ_ONLY: &str = "that field cannot be written to, so nothing was typed. Look for another way to change it, \
                         or say so with say.";
const NO_DRAG: &str = "the mouse button cannot be held down in Background mode on Windows, so nothing was drawn, \
                       selected or moved. Use the listed elements, menus or single keys instead, or say so with say.";

/// The planner hint for a refusal it may recover from. Drive never recovers:
/// the real pointer and keyboard are in play.
pub(crate) fn recoverable(env: &Env, error: &str) -> Option<&'static str> {
    if ![Mode::Background, Mode::DryRun].contains(&env.cfg.mode) {
        return None;
    }
    let code = error.split(':').next().unwrap_or("").trim();
    HINTS
        .iter()
        .find(|(k, _)| {
            if k.contains(':') {
                error.starts_with(k)
            } else {
                code == *k
            }
        })
        .map(|(_, hint)| *hint)
}

/// The Windows app sends these as several messages, so a refused one may be
/// half done.
pub(crate) fn in_parts(c: &Command) -> bool {
    match c.verb.as_str() {
        "click" | "double" | "drag" => true,
        "scroll" => c.int("dx") != 0 && c.int("dy") != 0,
        "type" => text(c).contains(['\n', '\r', '\t']),
        _ => false,
    }
}

/// The feedback for a Background line the Windows app refused because another
/// window is in front there. Not for a drag, which may have let go in the
/// wrong place.
pub(crate) fn covered(env: &Env, error: &str, c: &Command) -> Option<String> {
    if error != "off_target_window"
        || !env.cfg.background()
        || env.cfg.platform != Platform::Windows
        || c.verb == "drag"
    {
        return None;
    }
    let instead = "Use a listed element (press #N, type #N) where there is one: that works behind other windows. \
                   If there is none, ask the user with say to bring the window back.";
    Some(if in_parts(c) {
        format!(
            "{} was refused: another window is over that place. It may have been partly done, so look at the new \
             screenshot before you try again. {instead}",
            c.raw
        )
    } else {
        format!(
            "{} did not run: another window is in front there, or the app's window is minimized. {instead}",
            c.raw
        )
    })
}

/// A line that did not run because the client holds its pictures.
pub(crate) fn held_back(env: &Env, error: &str, frame: Option<&Arc<Frame>>) -> bool {
    error.starts_with("held:") || ([STALE_TARGET, "off_target_window"].contains(&error) && env.frame_hold(frame))
}

/// A refusal after which the app has surely done nothing.
pub(crate) fn posted_nothing(env: &Env, error: &str, c: &Command) -> bool {
    !(error == "off_target_window" && in_parts(c))
        && (held_back(env, error, None) || covered(env, error, c).is_some() || recoverable(env, error).is_some())
}

/// The refusal for a Windows Drive `type` line that is too long.
pub(crate) fn type_too_long(env: &Env, c: &Command) -> Option<(usize, String)> {
    if c.verb != "type" || env.cfg.mode != Mode::Drive || env.cfg.platform != Platform::Windows {
        return None;
    }
    let n = len(text(c));
    (n > WINDOWS_DRIVE_TYPE_CHARS).then(|| {
        (
            n,
            format!(
                "type of {n} characters refused: Windows Drive types at most {WINDOWS_DRIVE_TYPE_CHARS} characters in \
                 one type line. Nothing was typed. Split the text into type lines of at most \
                 {WINDOWS_DRIVE_TYPE_CHARS} characters each."
            ),
        )
    })
}
