//! What the brain does with a failed model call (`providers/base.py`).
//!
//! A network failure is a [`ProviderError`] whose message starts with the
//! httpx exception name Python would show (`ConnectError: ...`).

use freefall_brain_api::ProviderError;

const BLIP_WAIT_S: f64 = 1.0;
const BLIP_MAX_WAIT_S: f64 = 5.0;
pub(crate) const NETWORK_KINDS: [&str; 5] = [
    "ConnectError: ",
    "ConnectTimeout: ",
    "ReadError: ",
    "ReadTimeout: ",
    "RemoteProtocolError: ",
];

/// Retry-After in seconds (the delta form; an HTTP date is ignored).
pub fn parse_retry_after(value: Option<&str>) -> Option<f64> {
    let s: f64 = value.unwrap_or("").trim().parse().ok()?;
    (s >= 0.0 && s.is_finite()).then_some(s)
}

fn status(e: &ProviderError) -> Option<u16> {
    e.status.or_else(|| {
        // Adapters that raise "HTTP 503 from host: ...".
        e.message.match_indices("HTTP ").find_map(|(i, _)| {
            let before_ok = e.message[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            let rest = &e.message[i + 5..];
            let digits = rest.get(..3)?;
            let after_ok = rest[3..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            (before_ok && after_ok && digits.bytes().all(|b| b.is_ascii_digit()))
                .then(|| digits.parse().ok())
                .flatten()
        })
    })
}

fn blip_status(s: Option<u16>) -> bool {
    matches!(s, Some(429 | 500 | 502 | 503 | 504))
}

fn network(e: &ProviderError) -> bool {
    NETWORK_KINDS.iter().any(|k| e.message.starts_with(k))
}

/// Seconds to wait before planning the turn once more, or None when the
/// failure is not a blip.
pub fn blip_delay(e: &ProviderError) -> Option<f64> {
    if blip_status(status(e)) {
        return Some(e.retry_after.map_or(BLIP_WAIT_S, |w| w.min(BLIP_MAX_WAIT_S)));
    }
    network(e).then_some(BLIP_WAIT_S)
}

/// What the user can do about a failed model call, in one sentence.
pub fn next_step(e: &ProviderError) -> Option<&'static str> {
    let s = status(e);
    if matches!(s, Some(401 | 403)) {
        Some("Re-enter the key in Settings > Models (or check the key variable for the command line).")
    } else if s == Some(429) {
        Some("Wait a minute or pick another model.")
    } else if blip_status(s) {
        Some("Try again in a minute or pick another model.")
    } else if network(e) {
        Some("Check your connection or proxy, then try again.")
    } else {
        None
    }
}

/// The model server could not parse the model's own reply: planning the turn
/// once more can work.
pub fn unreadable_reply(e: &ProviderError) -> bool {
    let text = e.message.to_lowercase();
    text.contains("xml syntax error") || text.contains("tool call parsing failed")
}
