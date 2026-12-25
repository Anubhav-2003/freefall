//! The element tables of a session and the waits on them (`ElementStore` of
//! `freefall/elements.py`; parsing is `freefall_lines::elements`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use freefall_lines::Elements;
use freefall_lines::elements::{ElementStore, ElementTable};
use serde_json::{Map, Value};
use tokio::sync::Notify;
use tokio::time::Instant;

/// One table, shared by reference. `frame_seq` moves on when the client says
/// the table still holds for a newer frame.
#[derive(Debug)]
pub struct Table {
    pub table: ElementTable,
    pub frame_seq: Cell<u64>,
    /// By number, as the line parser reads them.
    pub items: Elements,
    /// In the client's order.
    pub screen: Vec<Value>,
}

impl Table {
    pub fn new(table: ElementTable) -> Table {
        let screen: Vec<Value> = table.elements.iter().map(|(_, e)| Value::Object(e.clone())).collect();
        Table {
            frame_seq: Cell::new(table.frame_seq.max(0) as u64),
            items: Elements {
                table: Value::String(table.table.clone()),
                items: table
                    .elements
                    .iter()
                    .map(|(n, _)| *n)
                    .zip(screen.iter().cloned())
                    .collect(),
            },
            screen,
            table,
        }
    }

    /// The smallest element under a point, the lowest number on a tie.
    pub fn hit(&self, x: i64, y: i64) -> Option<(i64, &Value)> {
        self.items
            .items
            .iter()
            .filter_map(|(n, el)| {
                let v = |k: &str| el.get(k).and_then(Value::as_i64).unwrap_or(0);
                let (ex, ey, w, h) = (v("x"), v("y"), v("w"), v("h"));
                (ex <= x && x < ex + w && ey <= y && y < ey + h).then_some((w * h, *n, el))
            })
            .min_by_key(|&(area, n, _)| (area, n))
            .map(|(_, n, el)| (n, el))
    }
}

/// The newest table from the client, and a way to wait for the one read at a
/// frame (the client reads accessibility right after it sends the frame).
#[derive(Default)]
pub struct ElementFeed {
    store: RefCell<ElementStore>,
    latest: RefCell<Option<Rc<Table>>>,
    notify: Notify,
}

impl ElementFeed {
    /// An `ax.elements` payload; the error is Python's ValueError text.
    pub fn receive(&self, data: &Map<String, Value>) -> Result<(), &'static str> {
        let mut store = self.store.borrow_mut();
        store.receive(data)?;
        let unchanged = data.get("unchanged") == Some(&Value::Bool(true));
        let mut latest = self.latest.borrow_mut();
        match (&store.latest, &*latest) {
            (Some(t), Some(l)) if unchanged => l.frame_seq.set(t.frame_seq.max(0) as u64),
            (Some(t), _) => *latest = Some(Rc::new(Table::new(t.clone()))),
            (None, _) => *latest = None,
        }
        drop((store, latest));
        self.notify.notify_waiters();
        Ok(())
    }
    pub fn clear(&self) {
        self.store.borrow_mut().clear();
        *self.latest.borrow_mut() = None;
    }
    /// The client has sent tables: a frame without one is a failed read.
    pub fn reads_tables(&self) -> bool {
        self.store.borrow().received > 0
    }
    /// Newest table of this frame size, without waiting.
    pub fn for_frame(&self, width: u32, height: u32) -> Option<Rc<Table>> {
        self.latest
            .borrow()
            .clone()
            .filter(|t| t.table.fits(i64::from(width), i64::from(height)))
    }
    /// The newest table for this frame size, waiting (bounded) for one read
    /// at or after frame `seq`.
    pub async fn wait_for(&self, seq: u64, width: u32, height: u32, timeout: Duration) -> Option<Rc<Table>> {
        let deadline = Instant::now() + timeout;
        loop {
            let wake = self.notify.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            let fresh = self.latest.borrow().as_ref().is_some_and(|t| t.frame_seq.get() >= seq);
            if fresh || !self.reads_tables() || tokio::time::timeout_at(deadline, wake).await.is_err() {
                return self.for_frame(width, height);
            }
        }
    }
}
