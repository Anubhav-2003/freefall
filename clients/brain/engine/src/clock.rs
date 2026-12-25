//! The session clock and the per-action clocks (`freefall/clock.py`).

use std::time::Instant as StdInstant;

use freefall_gate::Action;
use tokio::time::Instant;

/// Seconds since session start on the monotonic clock. Copies share the start.
#[derive(Debug, Clone, Copy)]
pub struct SessionClock {
    t0: Instant,
}

impl Default for SessionClock {
    fn default() -> Self {
        SessionClock { t0: Instant::now() }
    }
}

impl SessionClock {
    pub fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }
    pub fn from_mono(&self, at: StdInstant) -> f64 {
        let t0 = self.t0.into_std();
        match at.checked_duration_since(t0) {
            Some(d) => d.as_secs_f64(),
            None => -t0.duration_since(at).as_secs_f64(),
        }
    }
}

/// Session-clock marks (seconds) for one command, and what became of it.
#[derive(Debug, Clone, Default)]
pub struct ActionTiming {
    pub turn: u32,
    pub index: usize,
    pub command: String,
    pub frame_t: Option<f64>,
    pub request_t: Option<f64>,
    pub headers_t: Option<f64>,
    pub line_start_t: Option<f64>,
    pub line_done_t: Option<f64>,
    pub dispatched_t: Option<f64>,
    pub app_response_t: Option<f64>,
    pub feedback_t: Option<f64>,
    /// The command id's number (`c_000000000012` is 12); None when the line
    /// was refused before it got one.
    pub serial: Option<u64>,
    pub verdict: Option<Action>,
    pub risk: Option<f64>,
    pub risk_ms: Option<f64>,
    pub risk_backend: Option<String>,
    pub error: Option<String>,
    /// Denied without stopping a batch (a drawing over its limits).
    pub soft: bool,
    /// A stop or interrupt landed before the line was sent.
    pub skipped: bool,
    pub repeat_skipped: bool,
    pub stop_reason: Option<String>,
    /// The user was asked about it.
    pub asked: bool,
    pub(crate) app_frame_seq: Option<u64>,
    pub(crate) reported: Option<(Option<f64>, Option<f64>)>,
}

/// The clocks in milliseconds, one decimal.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Clocks {
    pub observation: Option<f64>,
    pub transport: Option<f64>,
    pub inference: Option<f64>,
    pub dispatch: Option<f64>,
    pub app_response: Option<f64>,
    pub feedback: Option<f64>,
    pub line: Option<f64>,
    pub total: Option<f64>,
}

fn ms(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    Some(((b? - a?) * 10_000.0).round_ties_even() / 10.0)
}

impl ActionTiming {
    /// A line the engine or the caller wrote: every mark up to now is `now`.
    pub(crate) fn at(turn: u32, index: usize, command: String, frame_t: f64, now: f64) -> ActionTiming {
        ActionTiming {
            turn,
            index,
            command,
            frame_t: Some(frame_t),
            request_t: Some(now),
            headers_t: Some(now),
            line_start_t: Some(now),
            line_done_t: Some(now),
            ..ActionTiming::default()
        }
    }

    pub fn clocks(&self) -> Clocks {
        let headers = self.headers_t.or(self.request_t);
        Clocks {
            observation: ms(self.frame_t, self.request_t),
            transport: ms(self.request_t, self.headers_t),
            inference: ms(headers, self.line_start_t),
            dispatch: ms(self.line_done_t, self.dispatched_t),
            app_response: ms(self.dispatched_t, self.app_response_t),
            feedback: ms(self.app_response_t, self.feedback_t),
            line: ms(self.line_start_t, self.line_done_t),
            total: ms(self.frame_t, self.dispatched_t),
        }
    }
}
