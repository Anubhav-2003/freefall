//! Freefall's planner loop: screen in, command lines out, each line run the
//! moment its newline arrives. Port of `src/freefall/brain/` with the
//! shipping app's session behaviour (`server/dispatch.py`) folded in.
//!
//! Make an [`Engine`] per task from a [`BrainConfig`] and [`Deps`], then
//! `run` it inside a `tokio::task::LocalSet` on a current-thread runtime.

mod app_notes;
mod blip;
mod clock;
mod cmd;
mod config;
mod deps;
mod dispatch;
mod engine;
mod first_press;
mod frames;
mod guard;
pub mod prompt;
pub mod prompt_text;
mod refusal;
mod repeat;
mod run;
mod sends;
mod settle;
mod shortcuts;
mod signals;
mod state;
mod table;
pub mod tasks;
mod turn;
pub mod typed;

pub use app_notes::{AppNotes, app_key};
pub use clock::{ActionTiming, Clocks, SessionClock};
pub use cmd::{MAX_ACT_LINES, describe_command, target};
pub use config::{BrainConfig, Mode, RunResult, Status, linux_desktop_has_launcher};
pub use deps::{
    Call, ClientState, Deps, Events, ExecResult, Imaging, NO_ACKNOWLEDGEMENT, NoEvents, STALE_TARGET,
    STOPPED_BEFORE_SEND, Session, Sink,
};
pub use engine::Engine;
pub use frames::{FrameRing, FrameSource, changed, shows_after};
pub use table::{ElementFeed, Table};
pub use tasks::TaskGraph;
