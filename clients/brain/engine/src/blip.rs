//! Which failed model calls are worth one more try (`providers/base.py`). A
//! network failure is a message that starts with httpx's exception name, as
//! `freefall-providers` writes them.

use freefall_brain_api::ProviderError;
use freefall_pycompat::re::{PyRe, group};
use freefall_pycompat::text::{prefix, squash};
use std::sync::LazyLock;

pub(crate) const BLIP_WAIT_S: f64 = 1.0;
const BLIP_MAX_WAIT_S: f64 = 5.0;
const NETWORK: &[&str] = &[
    "ConnectError: ",
    "ConnectTimeout: ",
    "ReadError: ",
    "ReadTimeout: ",
    "RemoteProtocolError: ",
];

fn status_in(message: &str) -> Option<u16> {
    static HTTP: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"\bHTTP (\d{3})\b"));
    HTTP.search(message).and_then(|c| group(&c, 1).parse().ok())
}
fn status(e: &ProviderError) -> Option<u16> {
    e.status.or_else(|| status_in(&e.message))
}
fn is_blip(status: u16) -> bool {
    [429, 500, 502, 503, 504].contains(&status)
}
fn network(e: &ProviderError) -> bool {
    NETWORK.iter().any(|k| e.message.starts_with(k))
}

/// Seconds to wait before asking once more, or None when it is not a blip.
pub(crate) fn blip_delay(e: &ProviderError) -> Option<f64> {
    if status(e).is_some_and(is_blip) {
        return Some(e.retry_after.map_or(BLIP_WAIT_S, |w| w.clamp(0.0, BLIP_MAX_WAIT_S)));
    }
    network(e).then_some(BLIP_WAIT_S)
}

/// The same for a decision model that could not be reached.
pub(crate) fn decider_blip(message: &str) -> Option<f64> {
    status_in(message).is_none_or(is_blip).then_some(BLIP_WAIT_S)
}

/// What the user can do about a failed model call.
pub(crate) fn next_step(e: &ProviderError) -> Option<&'static str> {
    match status(e) {
        Some(401 | 403) => {
            Some("Re-enter the key in Settings > Models (or check the key variable for the command line).")
        }
        Some(429) => Some("Wait a minute or pick another model."),
        Some(s) if is_blip(s) => Some("Try again in a minute or pick another model."),
        _ => network(e).then_some("Check your connection or proxy, then try again."),
    }
}

/// The model server could not parse the model's own reply.
pub(crate) fn unreadable(e: &ProviderError) -> bool {
    let text = e.message.to_lowercase();
    text.contains("xml syntax error") || text.contains("tool call parsing failed")
}

/// One line that names what went wrong (adapters already redact it).
pub(crate) fn error_text(e: &ProviderError, limit: usize) -> String {
    prefix(&squash(&e.message), limit).to_string()
}
