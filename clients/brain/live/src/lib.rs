//! Live mode: one realtime multimodal model hears the user and watches the
//! screen; its function calls become Freefall command lines. Port of
//! `src/freefall/live/` (without Qwen).
//!
//! The host (the server) owns the turn, the safety gate and the client; this
//! crate owns the model connection and what to do with its events.
//! Everything runs on a current-thread runtime inside a `LocalSet`.

mod agent;
mod audio;
mod duplex;
mod fake;
mod gemini;
mod lines;
mod openai;
mod resolve;
mod screen;
mod ws;

use std::rc::Rc;

use freefall_brain_api::{BoxFuture, Frame};
use freefall_providers::{Config, split_spec};
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub use agent::{Agent, Delegated, Host, TurnHeld};
pub use audio::{resample, voiced};
pub use duplex::Duplex;
pub use fake::{Fake, Script};
pub use gemini::Gemini;
pub use openai::OpenAi;
pub use resolve::{Found, Resolver, match_ax};

/// The client's microphone and the agent's voice, PCM16 mono.
pub const RATE: u32 = 24_000;

/// Token counts by modality.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub in_text: u64,
    pub in_audio: u64,
    pub in_image: u64,
    pub out_text: u64,
    pub out_audio: u64,
}

impl Usage {
    pub fn add(&mut self, o: Usage) {
        self.in_text += o.in_text;
        self.in_audio += o.in_audio;
        self.in_image += o.in_image;
        self.out_text += o.out_text;
        self.out_audio += o.out_audio;
    }
}

/// One thing that happened in the live session.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The user's words: a piece, or with `fin` the whole utterance.
    Heard {
        text: String,
        fin: bool,
        /// The last piece with words in it, checked for a spoken stop.
        last: String,
    },
    /// The agent's words, a piece.
    Said(String),
    /// The agent's voice, PCM16 24 kHz.
    Voice(Vec<u8>),
    ToolCall {
        id: String,
        name: String,
        args: Value,
    },
    ToolCancel(Vec<String>),
    /// The user started or stopped talking.
    Activity(bool),
    Interrupted,
    TurnComplete,
    Usage(Usage),
    Error(String),
    Closed,
}

pub type Events = mpsc::Receiver<Event>;

/// A function the live model may call.
#[derive(Debug, Clone)]
pub struct Tool {
    pub name: &'static str,
    pub description: String,
    pub parameters: Value,
}

/// One persistent realtime session with a multimodal model.
pub trait Backend {
    /// `openai-realtime:gpt-realtime-2.1`
    fn name(&self) -> &str;
    /// Frames per second the provider accepts.
    fn max_fps(&self) -> f64;
    /// Changed frames per second right after an act.
    fn burst_fps(&self) -> f64 {
        self.max_fps()
    }
    /// Each image is a separate, billed item: send changed regions.
    fn prefers_crops(&self) -> bool {
        false
    }
    /// It keeps listening while it talks and reports no interruption.
    fn full_duplex(&self) -> bool {
        false
    }
    /// Seconds since anything was sent, when a quiet socket gets closed.
    fn idle_s(&self) -> f64 {
        0.0
    }
    fn connect<'a>(&'a self, system: &'a str, tools: &'a [Tool]) -> BoxFuture<'a, Result<Events, String>>;
    /// Microphone PCM16 at [`RATE`].
    fn send_audio<'a>(&'a self, pcm: &'a [u8]) -> BoxFuture<'a, Result<(), String>>;
    /// False: not sent (rate cap, or a crop it cannot use).
    fn send_frame<'a>(&'a self, frame: &'a Frame, note: &'a str) -> BoxFuture<'a, Result<bool, String>>;
    fn send_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<(), String>>;
    fn send_tool_result<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        result: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn close(&self) -> BoxFuture<'_, ()>;
}

pub const DEFAULT_LIVE: &str = "gemini-live:gemini-live-1";

/// The company behind a live vendor name.
fn family(vendor: &str) -> Option<&'static str> {
    Some(match vendor {
        "gemini-live" | "gemini" => "gemini",
        "gemini-duplex" => "duplex",
        "openai-realtime" | "realtime" | "openai" => "openai",
        "fake" => "fake",
        _ => return None,
    })
}

/// Specs to try, in order, after `spec` fails to connect: the same company
/// only, since the app named that company to the user before Live started.
pub fn fallbacks(spec: &str) -> &'static [&'static str] {
    let (vendor, model) = split_spec(spec);
    match (family(&vendor), model.as_str()) {
        (Some("gemini"), "gemini-live-1") => &["gemini-live:gemini-4-live"],
        (Some("duplex"), "gemini-live-duplex-1") => &["gemini-live:gemini-live-1", "gemini-live:gemini-4-live"],
        _ => &[],
    }
}

/// The backend of a live spec. The error reads as Python's ("no openai API key").
pub fn make_backend(spec: &str, cfg: &Config, silence_ms: u32) -> Result<Rc<dyn Backend>, String> {
    let (vendor, model) = split_spec(if spec.is_empty() { DEFAULT_LIVE } else { spec });
    let Some(family) = family(&vendor) else {
        return Err(format!(
            "unknown live provider '{vendor}'; known: fake, gemini, gemini-duplex, gemini-live, openai, openai-realtime, realtime"
        ));
    };
    let base = |vendor: &str| cfg.base_url(vendor).map_err(|e| e.to_string());
    let key = |vendor: &str, none: &str| cfg.api_key(vendor).map(str::to_string).ok_or_else(|| none.to_string());
    let net = ws::Net::new(cfg);
    let no_gemini = "no Gemini API key (set GEMINI_API_KEY)";
    Ok(match family {
        "openai" => Rc::new(OpenAi::new(
            &model,
            key("openai", "no openai API key")?,
            &base("openai")?,
            silence_ms,
            net,
        )),
        "gemini" => Rc::new(Gemini::new(
            &model,
            key("gemini", no_gemini)?,
            &base("gemini")?,
            silence_ms,
            net,
        )),
        "duplex" => Rc::new(Duplex::new(&model, key("gemini", no_gemini)?, &base("gemini")?, net)),
        _ => Rc::new(Fake::new(&model, Script::fixture(), silence_ms)),
    })
}

/// The tools every backend declares.
pub fn tools() -> Vec<Tool> {
    let lines = |description: String| {
        json!({"type": "object", "properties": {"lines": {"type": "array", "items": {"type": "string"},
               "description": description}}, "required": ["lines"]})
    };
    let text = |key: &str| json!({"type": "object", "properties": {key: {"type": "string"}}, "required": [key]});
    let tool = |name, description: &str, parameters| Tool {
        name,
        description: description.into(),
        parameters,
    };
    vec![
        tool(
            "act",
            "Run Freefall command lines in order (click @\"target\", type \"text\", press KEY, scroll, wait; on a Mac open \"App Name\" \
             to launch or switch apps). Use @\"description\" or a find ref instead of coordinates.",
            lines(format!("One command per item, at most {ACT_LINE_LIMIT} per call.")),
        ),
        tool(
            "find",
            "Locate a visible UI element by description. Returns a ref (t1, t2...) for act, or found=false.",
            text("target"),
        ),
        tool(
            "check",
            "Ask a fast verifier a yes/no question about the current screen, e.g. 'Does the result list show Jev?'.",
            text("question"),
        ),
        tool("say", "Show a short message to the user on screen.", text("text")),
        tool(
            "draw",
            "Draw on the user's screen to show where (circle, arrow, step badge, label, answer card, clear). Never acts. Use @\"description\" for a place.",
            lines(format!("One draw line per item, at most {DRAW_LINE_LIMIT} per call.")),
        ),
        tool(
            "task",
            "Task list and delegation. op: delegate (planner runs a long job in the background), add, status, stop.",
            json!({"type": "object", "properties": {"op": {"type": "string", "enum": ["delegate", "add", "status", "stop"]},
                   "text": {"type": "string"}}, "required": ["op"]}),
        ),
    ]
}

/// The shared act batch cap: the engine refuses a bigger batch too.
pub const ACT_LINE_LIMIT: usize = freefall_engine::MAX_ACT_LINES;
pub const DRAW_LINE_LIMIT: usize = 12;

/// The system prompt.
pub fn prompt(windows: bool) -> String {
    let computer = if windows { "Windows PC" } else { "Mac" };
    let modifier = if windows { "ctrl" } else { "cmd" };
    let open = if windows {
        ""
    } else {
        "\n  To launch an app or bring it to the front: open \"App Name\" (open \"Notes\"). Never press cmd+space or cmd+tab: app search and the app switcher are refused in Background mode."
    };
    format!(
        r#"You are Freefall, a voice and screen assistant on the user's {computer}. You hear the user live and see their screen as a video (about one frame per second; the newest frame is the current screen).

Act with tools as soon as the request is clear, even mid-sentence; harmless steps need no permission. Keep spoken replies to a few words and never read out coordinates.

Tools:
- act(lines): run Freefall command lines in order, one per item:
    click @"target"    double @"target"    move @"target"    scroll @"target" 0 5
    type "text"        press enter         press {modifier}+a       wait 300
  @"target" is a short description of a visible element ("search field", "Search button", "second result"); Freefall locates it. A ref from find (@t1) also works. Never write pixel coordinates.
  To fill a field: click @"the field", then type "text", then press enter if it should submit.{open}
- find(target): check whether an element exists and where; returns a ref like t1.
- check(question): yes/no question about the current screen, answered by a fast verifier. Use it to confirm an outcome instead of guessing.
- say(text): show a short message on screen (for things the user must read).
- draw(lines): draw on the user's screen to show where, never acting, one line per item:
    circle @"target" 30    step 1 @"target" "Type here"    label @"target" "This one"    arrow 40 40 @"target"
    answer "a written answer with details"    clear
  @"target" becomes the target's centre. Drawings fade after a few seconds; Esc clears them.
- task(op, text): op "delegate" hands long or multi-app jobs to the planner (it works while you keep talking; you get a note when it ends), "add" notes a task for later, "status" lists tasks, "stop" stops the delegated job.

If a tool fails, fix it or tell the user in a few words. If the user corrects you, follow the correction. Spelled letters ("J E V") mean that exact word."#
    )
}
