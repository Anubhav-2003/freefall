//! Model providers and deciders of the native brain, ported from
//! `src/freefall/providers` and `src/freefall/decide`.
//!
//! Everything runs on one tokio runtime: requests are spawned on it and share
//! one pooled hyper client per [`Config`].

mod body;
pub mod codex_cli;
mod config;
pub mod decide;
mod error;
mod http;
pub mod provider;
pub mod redact;
#[rustfmt::skip]
mod tables;

pub use config::{
    Config, ConfigError, UrlParts, check_base_url, is_loopback, normalize_language, split_spec, url_parts,
};
pub use decide::{FakeDecider, LocalDecider, get_decider};
pub use error::{blip_delay, next_step, parse_retry_after, unreadable_reply};
pub use freefall_brain_api as api;
pub use http::Http;
pub use provider::{
    ChatGptSpeech, FakeProvider, GgLogin, GgLoginStatus, coordinate_space, get_provider, model_space, spec_problem,
};
pub use provider::{PlanModel, plan_models};
