//! What every session of one brain shares: the config, the owner token, task
//! ids and the nonces already used (`server/__init__.py`).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{LazyLock, Once};
use std::time::Duration;

use freefall_client_core::owner::{self, Role};
use serde_json::{Map, Value};
use tokio::sync::mpsc::{Receiver, UnboundedSender};

use crate::config::Config;
use crate::session::{Session, random_u64};
use crate::{Message, imaging};

/// The app that starts this brain puts a fresh random token here.
pub const OWNER_TOKEN_ENV: &str = owner::TOKEN_ENV;

/// Reads the owner token and removes it from the environment, so programs the
/// brain starts never inherit it.
///
/// # Safety
///
/// Changes the process environment: call it before any other thread starts
/// (first thing in `main`).
pub unsafe fn take_owner_token() -> Option<String> {
    let token = std::env::var(OWNER_TOKEN_ENV).ok();
    // SAFETY: the caller has no other thread yet.
    unsafe { std::env::remove_var(OWNER_TOKEN_ENV) };
    token.filter(|t| t.chars().count() >= 32)
}

/// Why a session never started: the WebSocket is closed with 1008 and this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub &'static str);

const BAD_CREATE: Refused = Refused("invalid session.create or missing consent");
const OWNER_ONLY: Refused = Refused("this brain serves only the app that started it");
const CREATE_TIMEOUT: Duration = Duration::from_secs(10);

/// Task ids fit a JSON safe integer and each brain process starts in its own
/// random block, so an id from before a restart never names a newer task.
const TASK_ID_BLOCK: i64 = 100_000;
static PROCESS_TASK_BASE: LazyLock<i64> = LazyLock::new(|| (random_u64() >> (64 - 35)) as i64 * TASK_ID_BLOCK);
static HUB_TASK_BLOCKS: AtomicI64 = AtomicI64::new(0);

pub struct Hub {
    pub(crate) cfg: Rc<Config>,
    owner_token: Option<String>,
    /// The last task id given out, shared by every session.
    task_ids: Rc<Cell<i64>>,
    nonces: RefCell<HashSet<String>>,
}

fn valid_nonce(nonce: &str) -> bool {
    (32..=128).contains(&nonce.len()) && nonce.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl Hub {
    /// `owner_token`: from [`take_owner_token`]; with one, the brain serves
    /// only the app that proves it.
    pub fn new(cfg: Config, owner_token: Option<String>) -> Rc<Hub> {
        // Off the session's thread, so the first command does not wait for it.
        static WARM: Once = Once::new();
        WARM.call_once(|| {
            // A failed start only means the first checks compile them.
            let _ = std::thread::Builder::new()
                .name("freefall-warm".into())
                .spawn(freefall_safety::warm);
        });
        let block = HUB_TASK_BLOCKS.fetch_add(1, Ordering::Relaxed);
        Rc::new(Hub {
            cfg: Rc::new(cfg),
            owner_token,
            task_ids: Rc::new(Cell::new(*PROCESS_TASK_BASE + block * TASK_ID_BLOCK)),
            nonces: RefCell::default(),
        })
    }

    /// The brain's answer when `data` proves the owner token. Takes the owner
    /// fields out so nothing after this sees them.
    fn owner_proof(&self, data: &mut Map<String, Value>) -> Option<String> {
        let nonce = data.remove("owner_nonce");
        let presented = data.remove("owner_proof");
        data.remove("owner_token");
        let token = self.owner_token.as_deref()?;
        let nonce = nonce.as_ref()?.as_str().filter(|n| valid_nonce(n))?;
        let presented = presented.as_ref()?.as_str()?;
        if self.nonces.borrow().contains(nonce) || !owner::matches(presented, &owner::proof(token, Role::App, nonce)) {
            return None;
        }
        self.nonces.borrow_mut().insert(nonce.into());
        Some(owner::proof(token, Role::Brain, nonce))
    }

    /// Run one session: the first message must be `session.create`. Returns
    /// when `rx` ends, with everything stopped, or at once when the session is
    /// refused. Must run inside a `tokio::task::LocalSet`.
    pub async fn session(&self, mut rx: Receiver<Message>, tx: UnboundedSender<Message>) -> Result<(), Refused> {
        let first = match tokio::time::timeout(CREATE_TIMEOUT, rx.recv()).await {
            Ok(Some(m)) => m,
            Ok(None) => return Ok(()),
            Err(_) => return Err(BAD_CREATE),
        };
        let Message::Text(raw) = first else {
            return Err(BAD_CREATE);
        };
        let mut first: Value = serde_json::from_str(&raw).map_err(|_| BAD_CREATE)?;
        if first["type"] != "session.create" {
            return Err(BAD_CREATE);
        }
        let Some(Value::Object(mut data)) = first.get_mut("data").map(Value::take) else {
            return Err(BAD_CREATE);
        };
        let proof = self.owner_proof(&mut data);
        if proof.is_none() && self.owner_token.is_some() {
            return Err(OWNER_ONLY);
        }
        let session = Session::new(
            self.cfg.clone(),
            tx,
            self.task_ids.clone(),
            Rc::new(imaging::Jpeg),
            proof,
        );
        // Also when this future is dropped: nothing outlives the session.
        let guard = session.guard();
        let created = session.create(&data);
        if created.is_ok() {
            while let Some(message) = rx.recv().await {
                session.receive(message).await;
            }
        }
        session.close().await;
        drop(guard);
        created.map_err(|_| BAD_CREATE)
    }
}
