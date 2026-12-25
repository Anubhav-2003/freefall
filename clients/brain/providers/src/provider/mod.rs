//! `"vendor:model"` -> provider (`providers/__init__.py`).

mod anthropic;
mod chat;
mod chatgpt;
mod fake;
mod gemini;
mod gg_login;
mod responses;

use std::rc::Rc;
use std::sync::LazyLock;

use freefall_brain_api::{Provider, Space};
use freefall_pycompat::re::PyRe;

pub use chatgpt::{ChatGptSpeech, PlanModel, plan_models};
pub use fake::FakeProvider;
pub use gg_login::{GgLogin, Status as GgLoginStatus};

use crate::config::{Config, ConfigError, split_spec};

const VENDORS: &[&str] = &[
    "anthropic",
    "chatgpt",
    "claude",
    "codex",
    "deepseek",
    "fake",
    "gemini",
    "gemini-computer-use",
    "gemini-live",
    "gg-login",
    "google",
    "lmstudio",
    "ollama",
    "openai",
    "openai-compatible",
    "openai-realtime",
    "openai-responses",
    "openrouter",
    "realtime",
    "vercel",
    "vllm",
];
const NOT_PORTED: &[&str] = &["openai-realtime", "realtime", "gemini-live", "gemini-computer-use"];

fn problem(spec: &str) -> Option<ConfigError> {
    use freefall_pycompat::text::repr;
    let (vendor, model) = split_spec(spec);
    if !VENDORS.contains(&vendor.as_str()) {
        return Some(ConfigError::Invalid(format!(
            "unknown provider vendor {}; known: {}",
            repr(&vendor),
            VENDORS.join(", ")
        )));
    }
    if model.is_empty() && !matches!(vendor.as_str(), "fake" | "chatgpt" | "codex" | "gg-login") {
        return Some(ConfigError::Invalid(format!(
            "provider spec {} needs a model, e.g. {vendor}:<model>",
            repr(spec)
        )));
    }
    NOT_PORTED
        .contains(&vendor.as_str())
        .then(|| ConfigError::NotInNativeBuild(format!("provider '{vendor}'")))
}

/// Why a provider spec can never make a provider, or None. Needs no key.
pub fn spec_problem(spec: &str) -> Option<String> {
    problem(spec).map(|e| e.to_string())
}

pub fn get_provider(spec: &str, cfg: &Config) -> Result<Rc<dyn Provider>, ConfigError> {
    if let Some(why) = problem(spec) {
        return Err(why);
    }
    let (vendor, model) = split_spec(spec);
    Ok(match vendor.as_str() {
        "openai" | "openai-responses" => Rc::new(responses::Responses::new(&model, cfg)?),
        "anthropic" | "claude" => Rc::new(anthropic::Anthropic::new(&model, cfg)?),
        "gemini" | "google" => Rc::new(gemini::Gemini::new(&model, cfg)?),
        "openrouter" => Rc::new(chat::Chat::openrouter(&model, cfg)?),
        "deepseek" => Rc::new(chat::Chat::deepseek(&model, cfg)?),
        "vercel" => Rc::new(chat::Chat::vercel(&model, cfg)?),
        "chatgpt" | "codex" => Rc::new(chatgpt::ChatGpt::new(&model, cfg)),
        "gg-login" => Rc::new(gg_login::ThroughGgLogin::new(&model, cfg)?),
        "fake" => Rc::new(FakeProvider::from_config(&model, cfg)?),
        other => Rc::new(chat::Chat::compatible(other, &model, cfg)?),
    })
}

/// The grid convention by model id, for adapters serving many vendors.
pub fn model_space(model: &str) -> Space {
    // qwen3-vl, qwen3.5 and holo3 point on a 0-1000 grid; qwen2.5-vl in pixels.
    static GRID: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"(?:qwen3-vl|qwen3\.5|holo-?3(?:\.\d+)?)(?:$|[:-])"));
    let model = model.to_lowercase();
    let name = model.rsplit('/').next().unwrap_or("");
    if GRID.match_(name).is_some() || model.contains("gemini") {
        Space::Norm1000
    } else {
        Space::Pixels
    }
}

/// The space a planner writes coordinates in: `over` (config) when it names
/// one, else the provider's own.
pub fn coordinate_space(provider: &dyn Provider, over: Option<&str>) -> Result<Space, ConfigError> {
    match over {
        None | Some("" | "auto") => Ok(provider.space()),
        Some("pixels") => Ok(Space::Pixels),
        Some("norm1000") => Ok(Space::Norm1000),
        Some(other) => Err(ConfigError::Invalid(format!(
            "unknown coordinate space {}; use auto or one of ('pixels', 'norm1000')",
            freefall_pycompat::text::repr(other)
        ))),
    }
}
