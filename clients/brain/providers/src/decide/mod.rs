//! Decider registry (`decide/__init__.py`).

mod answers;
mod fake;
#[rustfmt::skip]
mod patterns;
pub mod local;
mod remote;
mod structured;

use std::rc::Rc;

use freefall_brain_api::Decider;

pub use fake::FakeDecider;
pub use local::{LocalDecider, risk_level};

use crate::config::{Config, ConfigError, split_spec};

const KINDS: &str = "decisions, fake, gemini, gemini-decision, heuristic, jev, local, nemotron, none, openai, \
                     openai-decisions, structured, typesafe";

pub fn get_decider(spec: &str, cfg: &Config) -> Result<Rc<dyn Decider>, ConfigError> {
    let (kind, rest) = split_spec(spec);
    Ok(match kind.as_str() {
        "local" | "heuristic" | "none" => Rc::new(LocalDecider),
        "fake" => Rc::new(FakeDecider::from_config(cfg)?),
        "openai" | "openai-decisions" | "decisions" => Rc::new(remote::OpenAi::new(&rest, cfg)?),
        "gemini-decision" | "gemini" => Rc::new(remote::Gemini::new(&rest, cfg)?),
        "structured" => Rc::new(structured::Structured::new(crate::provider::get_provider(&rest, cfg)?)),
        "jev" | "typesafe" => Rc::new(remote::Jev::new(&rest, cfg)?),
        "nemotron" => Rc::new(remote::Nemotron::new(&rest, cfg)?),
        _ => {
            return Err(ConfigError::Invalid(format!(
                "unknown decider {}; known: {KINDS}",
                freefall_pycompat::text::repr(&kind)
            )));
        }
    })
}
