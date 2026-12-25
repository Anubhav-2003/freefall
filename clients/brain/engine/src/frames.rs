//! The frame ring and the waits on it (`freefall/capture/ring.py`). A wait
//! wakes on a push, on late metadata or on [`FrameRing::notify`], never on a
//! timer tick.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{BoxFuture, Frame};
use serde_json::{Map, Value};
use tokio::sync::Notify;
use tokio::time::Instant;

/// How long a wait gives a frame's metadata (and its `captured`) after the JPEG.
pub const META_GRACE: Duration = Duration::from_millis(50);

/// The frame passed the change gate (`meta.changed`, true when absent).
pub fn changed(f: &Frame) -> bool {
    f.meta.get("changed") != Some(&Value::Bool(false))
}

pub(crate) fn finite(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        _ => None,
    }
}

/// Frame `f` shows the screen after an action posted at `t` (session clock)
/// and, when the client said, at `client_t` on its own clock.
pub fn shows_after(f: &Frame, t: f64, client_t: Option<f64>) -> bool {
    if let Some(ct) = client_t {
        if let Some(captured) = finite(f.meta.get("captured")) {
            return captured > ct;
        }
        // The capture is never later than the envelope: an earlier envelope
        // cannot show the input, even before its metadata arrives.
        if finite(f.meta.get("client_ts")).is_some_and(|ts| ts < ct) {
            return false;
        }
    }
    f.t > t
}

pub trait FrameSource {
    fn newest(&self) -> Option<Arc<Frame>>;
    /// The last `n` frames, oldest first.
    fn latest(&self, n: usize) -> Vec<Arc<Frame>>;
    /// Frames marked changed since the source began. Counted, not timed: it
    /// never ties with a clock reading.
    fn changes(&self) -> u64;
    /// The first kept frame that matches, waiting up to `timeout` for one.
    /// `pred` runs again on every frame, metadata update and `notify`.
    fn wait_for<'a>(&'a self, pred: &'a dyn Fn(&Frame) -> bool, timeout: Duration)
    -> BoxFuture<'a, Option<Arc<Frame>>>;
    fn wait_first(&self, timeout: Duration) -> BoxFuture<'_, Option<Arc<Frame>>> {
        self.wait_for(&|_| true, timeout)
    }
    /// The first changed frame that shows the screen after an action.
    fn wait_change_after(&self, t: f64, timeout: Duration, client_t: Option<f64>) -> BoxFuture<'_, Option<Arc<Frame>>>;
}

/// The last few frames of a session.
pub struct FrameRing {
    frames: RefCell<VecDeque<Arc<Frame>>>,
    size: usize,
    seq: Cell<u64>,
    changes: Cell<u64>,
    notify: Notify,
}

impl Default for FrameRing {
    fn default() -> Self {
        FrameRing::new(8)
    }
}

impl FrameRing {
    pub fn new(size: usize) -> FrameRing {
        FrameRing {
            frames: RefCell::new(VecDeque::with_capacity(size)),
            size: size.max(1),
            seq: Cell::new(0),
            changes: Cell::new(0),
            notify: Notify::new(),
        }
    }

    /// Keep a frame. `seq`: the client's number; None counts on. Without a
    /// `changed` in its metadata it counts as changed unless its bytes are
    /// the newest frame's.
    pub fn push(&self, mut frame: Frame, seq: Option<u64>) -> Arc<Frame> {
        frame.seq = seq.unwrap_or(self.seq.get() + 1);
        self.seq.set(frame.seq);
        let mut frames = self.frames.borrow_mut();
        if !frame.meta.contains_key("changed")
            && frames
                .back()
                .is_some_and(|p| Arc::ptr_eq(&p.jpeg, &frame.jpeg) || p.jpeg == frame.jpeg)
        {
            frame.meta.insert("changed".into(), false.into());
        }
        if changed(&frame) {
            self.changes.set(self.changes.get() + 1);
        }
        let frame = Arc::new(frame);
        if frames.len() == self.size {
            frames.pop_front();
        }
        frames.push_back(frame.clone());
        drop(frames);
        self.notify.notify_waiters();
        frame
    }

    /// Metadata that arrived after the pixels (`media.frame.meta`). The JPEG
    /// is shared, not copied. The caller validates `captured`.
    pub fn update_meta(&self, seq: u64, update: impl Fn(&mut Map<String, Value>)) {
        for f in self.frames.borrow_mut().iter_mut().filter(|f| f.seq == seq) {
            let f = Arc::make_mut(f);
            update(&mut f.meta);
            f.meta.insert("meta_received".into(), true.into());
        }
        self.notify.notify_waiters();
    }

    /// Check every waiting predicate again (a hold on frames began or ended).
    pub fn notify(&self) {
        self.notify.notify_waiters();
    }

    /// `find` returns the match, or when to look again although nothing arrives.
    async fn scan(
        &self,
        timeout: Duration,
        find: impl Fn(&VecDeque<Arc<Frame>>) -> Result<Arc<Frame>, Option<Instant>>,
    ) -> Option<Arc<Frame>> {
        let deadline = Instant::now() + timeout;
        loop {
            let wake = self.notify.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            let again = match find(&self.frames.borrow()) {
                Ok(f) => return Some(f),
                Err(at) => at,
            };
            if Instant::now() >= deadline {
                return None;
            }
            let at = again.map_or(deadline, |a| a.min(deadline));
            let _ = tokio::time::timeout_at(at, wake).await;
        }
    }
}

impl FrameSource for FrameRing {
    fn newest(&self) -> Option<Arc<Frame>> {
        self.frames.borrow().back().cloned()
    }
    fn latest(&self, n: usize) -> Vec<Arc<Frame>> {
        let f = self.frames.borrow();
        f.iter().skip(f.len().saturating_sub(n)).cloned().collect()
    }
    fn changes(&self) -> u64 {
        self.changes.get()
    }
    fn wait_for<'a>(
        &'a self,
        pred: &'a dyn Fn(&Frame) -> bool,
        timeout: Duration,
    ) -> BoxFuture<'a, Option<Arc<Frame>>> {
        Box::pin(self.scan(timeout, move |fs| fs.iter().find(|f| pred(f)).cloned().ok_or(None)))
    }

    /// Clients send a frame's JPEG before its metadata. With `client_t`, a
    /// frame whose metadata has not arrived is not judged by its arrival
    /// time at once: it waits up to META_GRACE for `captured`.
    fn wait_change_after(&self, t: f64, timeout: Duration, client_t: Option<f64>) -> BoxFuture<'_, Option<Arc<Frame>>> {
        Box::pin(async move {
            let seen: RefCell<Vec<(u64, Instant)>> = RefCell::default();
            self.scan(timeout, |fs| {
                let now = Instant::now();
                let mut seen = seen.borrow_mut();
                let mut again: Option<Instant> = None;
                for f in fs.iter().filter(|f| changed(f) && shows_after(f, t, client_t)) {
                    if client_t.is_none() || f.meta.contains_key("captured") || f.meta.contains_key("meta_received") {
                        return Ok(f.clone());
                    }
                    let end = match seen.iter().find(|(s, _)| *s == f.seq) {
                        Some((_, end)) => *end,
                        None => {
                            seen.push((f.seq, now + META_GRACE));
                            now + META_GRACE
                        }
                    };
                    if now >= end {
                        return Ok(f.clone());
                    }
                    again = Some(again.map_or(end, |a| a.min(end)));
                }
                Err(again)
            })
            .await
        })
    }
}
