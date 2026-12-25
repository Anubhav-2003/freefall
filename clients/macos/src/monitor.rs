//! The user's input, watched without consuming it, for the core runner's
//! `RunHooks.user_events`. The OS side (a listen-only event tap on its own
//! thread) sends here through a channel.

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::Instant;

use freefall_client_core::safety::{UserEvent, UserEventKind};

use crate::keys::{CMD, CONTROL, ESCAPE_CODE, FN, OPTION, SHIFT};

// CGEventType values.
pub const LEFT_DOWN: u32 = 1;
pub const LEFT_UP: u32 = 2;
pub const RIGHT_DOWN: u32 = 3;
pub const RIGHT_UP: u32 = 4;
pub const MOVED: u32 = 5;
pub const LEFT_DRAGGED: u32 = 6;
pub const RIGHT_DRAGGED: u32 = 7;
pub const KEY_DOWN: u32 = 10;
pub const KEY_UP: u32 = 11;
pub const FLAGS_CHANGED: u32 = 12;
pub const SCROLL: u32 = 22;
pub const OTHER_DOWN: u32 = 25;
pub const OTHER_UP: u32 = 26;
pub const OTHER_DRAGGED: u32 = 27;

pub const TAPPED_TYPES: [u32; 14] = [
    LEFT_DOWN,
    LEFT_UP,
    RIGHT_DOWN,
    RIGHT_UP,
    MOVED,
    LEFT_DRAGGED,
    RIGHT_DRAGGED,
    KEY_DOWN,
    KEY_UP,
    FLAGS_CHANGED,
    SCROLL,
    OTHER_DOWN,
    OTHER_UP,
    OTHER_DRAGGED,
];

/// Caps lock, the modifiers and fn; side and coalescing bits are left out.
const MODIFIER_MASK: u64 = 0x0001_0000 | SHIFT | CONTROL | OPTION | CMD | FN;

/// One tapped event to a user event. `prev` is the modifier state, updated
/// here: a modifier that goes down is a key down, anything else a key up.
pub fn from_tap(kind: u32, keycode: i64, flags: u64, tag: i64, t: f64, prev: &mut u64) -> Option<UserEvent> {
    let kind = match kind {
        KEY_DOWN => UserEventKind::KeyDown {
            escape: keycode == i64::from(ESCAPE_CODE),
        },
        KEY_UP => UserEventKind::KeyUp,
        FLAGS_CHANGED => {
            let now = flags & MODIFIER_MASK;
            let added = now & !*prev != 0;
            *prev = now;
            if added {
                UserEventKind::KeyDown { escape: false }
            } else {
                UserEventKind::KeyUp
            }
        }
        LEFT_DOWN | RIGHT_DOWN | OTHER_DOWN => UserEventKind::MouseDown,
        LEFT_UP | RIGHT_UP | OTHER_UP => UserEventKind::MouseUp,
        MOVED | LEFT_DRAGGED | RIGHT_DRAGGED | OTHER_DRAGGED => UserEventKind::MouseMove,
        SCROLL => UserEventKind::Scroll,
        _ => return None,
    };
    Some(UserEvent { kind, tag, t })
}

/// Two Escape presses at the same instant: the core arbiter's "Esc twice".
pub fn stop_events(t: f64) -> [UserEvent; 2] {
    let esc = UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    };
    [esc, esc]
}

/// The session's end of the tap thread. A thread that dies is reported as a
/// stop, once.
pub struct ChannelMonitor {
    rx: Receiver<UserEvent>,
    dead: bool,
    start: Instant,
    _keep: Option<Sender<UserEvent>>,
}

impl ChannelMonitor {
    /// Events sent must be timed from `start`.
    pub fn new(start: Instant) -> (ChannelMonitor, Sender<UserEvent>) {
        let (tx, rx) = channel();
        let m = ChannelMonitor {
            rx,
            dead: false,
            start,
            _keep: None,
        };
        (m, tx)
    }

    /// No OS side, for modes that post nothing: never reports anything.
    pub fn idle() -> ChannelMonitor {
        let (mut m, tx) = ChannelMonitor::new(Instant::now());
        m._keep = Some(tx);
        m
    }

    pub fn drain(&mut self) -> Vec<UserEvent> {
        let mut out = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(e) => out.push(e),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !self.dead {
                        self.dead = true;
                        out.extend(stop_events(self.start.elapsed().as_secs_f64()));
                    }
                    break;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::safety::{Decision, EVENT_TAG, InputArbiter};

    #[test]
    fn tapped_events_map_and_esc_twice_kills() {
        let mut p = 0;
        let mut ev = |k, code, flags, tag, t| from_tap(k, code, flags, tag, t, &mut p).unwrap();
        let mut a = InputArbiter::new();
        assert_eq!(a.observe(ev(KEY_DOWN, 53, 0, 0, 0.0), false), Decision::Ignore);
        assert_eq!(a.observe(ev(KEY_DOWN, 53, 0, 0, 0.5), false), Decision::KillAll);
        assert_eq!(ev(MOVED, 0, 0, EVENT_TAG, 0.0).tag, EVENT_TAG);
        assert_eq!(
            ev(FLAGS_CHANGED, 0, SHIFT, 0, 0.0).kind,
            UserEventKind::KeyDown { escape: false }
        );
        assert_eq!(ev(FLAGS_CHANGED, 0, 0, 0, 0.0).kind, UserEventKind::KeyUp);
        assert_eq!(ev(LEFT_DRAGGED, 0, 0, 0, 0.0).kind, UserEventKind::MouseMove);
        assert!(from_tap(99, 0, 0, 0, 0.0, &mut p).is_none());
    }

    #[test]
    fn a_dead_tap_stops_once_and_idle_never() {
        let (mut m, tx) = ChannelMonitor::new(Instant::now());
        assert!(m.drain().is_empty());
        drop(tx);
        assert_eq!(m.drain().len(), 2);
        assert!(m.drain().is_empty());
        let mut idle = ChannelMonitor::idle();
        assert!(idle.drain().is_empty() && idle.drain().is_empty());
    }
}
