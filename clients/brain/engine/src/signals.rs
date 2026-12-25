//! Stop, interrupt and the other wake-ups. One notifier per engine: nothing
//! in the loop polls for a flag.

use std::cell::{Cell, RefCell};

use tokio::sync::Notify;

/// Wait until `ready` returns Some, checking again on every notification.
/// The waiter registers before each check, so no wake-up is lost.
pub(crate) async fn until<T>(n: &Notify, mut ready: impl FnMut() -> Option<T>) -> T {
    loop {
        let wake = n.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        if let Some(v) = ready() {
            return v;
        }
        wake.await;
    }
}

#[derive(Default)]
pub(crate) struct Signals {
    stop: RefCell<Option<String>>,
    interrupted: Cell<bool>,
    /// Why each pending interrupt was raised, in order.
    reasons: RefCell<Vec<String>>,
    notify: Notify,
}

impl Signals {
    /// The first reason stays: it is why the run stopped.
    pub fn stop(&self, reason: &str) {
        self.stop.borrow_mut().get_or_insert_with(|| reason.to_string());
        self.notify.notify_waiters();
    }
    pub fn stopped(&self) -> bool {
        self.stop.borrow().is_some()
    }
    pub fn stop_reason(&self) -> String {
        match self.stop.borrow().as_deref() {
            Some(r) if !r.is_empty() => r.to_string(),
            _ => "stopped".into(),
        }
    }
    pub fn interrupt(&self, reason: &str) {
        let mut r = self.reasons.borrow_mut();
        if !self.interrupted.replace(true) {
            r.clear(); // a fresh interrupt: only its own reasons count
        }
        r.push(reason.to_string());
        let extra = r.len().saturating_sub(8);
        r.drain(..extra);
        drop(r);
        self.notify.notify_waiters();
    }
    pub fn interrupted(&self) -> bool {
        self.interrupted.get()
    }
    pub fn reasons(&self) -> Vec<String> {
        self.reasons.borrow().clone()
    }
    pub fn clear_interrupt(&self) {
        self.interrupted.set(false);
        self.reasons.borrow_mut().clear();
    }
    pub async fn wait_stop(&self) {
        until(&self.notify, || self.stopped().then_some(())).await
    }
    pub async fn wait_any(&self) {
        until(&self.notify, || (self.stopped() || self.interrupted()).then_some(())).await
    }
}

/// Closed until opened once: an overlapped step_done holds the next turn's
/// lines behind it.
#[derive(Default)]
pub(crate) struct Hold {
    open: Cell<bool>,
    notify: Notify,
}

impl Hold {
    pub fn open(&self) {
        self.open.set(true);
        self.notify.notify_waiters();
    }
    pub async fn wait(&self) {
        until(&self.notify, || self.open.get().then_some(())).await
    }
}
