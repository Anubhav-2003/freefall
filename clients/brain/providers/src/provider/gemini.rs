//! Google Gemini `streamGenerateContent` (`gemini.py`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use freefall_brain_api::{BoxFuture, Provider, ProviderError, ReplyStream, Request, Role, Space};
use freefall_pycompat::re::{PyRe, group};
use freefall_pycompat::text;
use serde_json::{Map, Value};

use crate::body::{Body, turns};
use crate::config::{Config, ConfigError};
use crate::http::{Events, Http, Sink, spawn_reply};

const ERROR_TEXT_LIMIT: usize = 400;
const GENERIC_INVALID_ARGUMENT: &str = "request contains an invalid argument";
const THINKING_HEADROOM: u32 = 2048;
const MAX_OUTPUT_CAP: u32 = 32_768;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Thinking {
    Budget0,
    Low,
    Minimal,
}

/// The lowest-latency thinking setting each model accepts.
pub(crate) fn default_thinking(model: &str) -> Option<Thinking> {
    static VERSION: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"gemini-(\d+)(?:\.(\d+))?"));
    let number = |s: &str| text::int(s);
    let (major, minor) = match VERSION.search(model) {
        Some(c) => (
            number(group(&c, 1)).unwrap_or(i64::MAX),
            number(group(&c, 2)).unwrap_or(0),
        ),
        None => (2, 0),
    };
    if major >= 4 {
        let other = ["live", "image", "tts", "embedding", "decision"];
        return (!other.iter().any(|t| model.contains(t))).then_some(Thinking::Low);
    }
    if !model.contains("flash") {
        return None;
    }
    Some(if major < 3 {
        Thinking::Budget0
    } else if major == 3 && minor >= 8 {
        Thinking::Low
    } else {
        Thinking::Minimal
    })
}

pub(crate) fn output_budget(max_tokens: u32, thinking: Option<Thinking>) -> u32 {
    if matches!(thinking, Some(Thinking::Budget0 | Thinking::Minimal)) {
        return max_tokens;
    }
    max_tokens.max(max_tokens.saturating_add(THINKING_HEADROOM).min(MAX_OUTPUT_CAP))
}

/// An HTTP 400 that is about the thinking setting.
fn is_thinking_rejection(message: &str) -> bool {
    static CODE: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"\s*\([^()]*\)\s*$"));
    if !message.starts_with("HTTP 400 from ") {
        return false;
    }
    let lower = message.to_lowercase();
    let lower = CODE.sub(text::rstrip(&lower), 0, |_| String::new());
    lower.contains("think")
        || text::rstrip(&lower)
            .trim_end_matches('.')
            .ends_with(GENERIC_INVALID_ARGUMENT)
}

struct Inner {
    model: String,
    name: String,
    key: String,
    base_url: String,
    /// Set once a retry without the thinking setting worked.
    no_thinking: AtomicBool,
    http: Http,
}

pub(crate) struct Gemini(Arc<Inner>);

impl Gemini {
    pub fn new(model: &str, cfg: &Config) -> Result<Gemini, ConfigError> {
        let model = model.strip_prefix("models/").unwrap_or(model);
        Ok(Gemini(Arc::new(Inner {
            model: model.into(),
            name: format!("gemini:{model}"),
            key: cfg.require_key("gemini")?,
            base_url: cfg.base_url("gemini")?,
            no_thinking: AtomicBool::new(false),
            http: Http::new(cfg),
        })))
    }
}

struct Attempt {
    /// Output that rules out (or confirms) the fallback.
    yielded: bool,
    retried: bool,
}

impl Inner {
    fn body(&self, req: &Request, thinking: Option<Thinking>) -> Vec<u8> {
        let mut b = Body::for_request(req);
        b.raw("{\"contents\":[");
        let convo: Vec<_> = req.messages.iter().filter(|m| m.role != Role::System).collect();
        for (role, content, images) in turns(&convo, !req.images.is_empty()) {
            let role = if role == "assistant" { "model" } else { "user" };
            b.sep().raw("{\"role\":").string(role).raw(",\"parts\":[");
            if images {
                for f in &req.images {
                    b.sep()
                        .raw("{\"inline_data\":{\"mime_type\":\"image/jpeg\",\"data\":\"")
                        .base64(&f.jpeg)
                        .raw("\"}}");
                }
            }
            if let Some(text) = content {
                b.sep().raw("{\"text\":").string(text).raw("}");
            }
            b.raw("]}");
        }
        b.raw("],\"generationConfig\":{\"temperature\":0.2,\"maxOutputTokens\":");
        b.raw(&output_budget(req.max_tokens, thinking).to_string());
        match thinking {
            Some(Thinking::Budget0) => b.raw(",\"thinkingConfig\":{\"thinkingBudget\":0}"),
            Some(Thinking::Low) => b.raw(",\"thinkingConfig\":{\"thinkingLevel\":\"low\"}"),
            Some(Thinking::Minimal) => b.raw(",\"thinkingConfig\":{\"thinkingLevel\":\"minimal\"}"),
            None => &mut b,
        };
        b.raw("}");
        let system: Vec<&str> = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.content.as_str())
            .collect();
        let system = system.join("\n\n");
        if !system.is_empty() {
            b.raw(",\"systemInstruction\":{\"parts\":[{\"text\":")
                .string(&system)
                .raw("}]}");
        }
        b.raw("}");
        b.0
    }

    /// `STATUS: message` for an error object sent inside a stream.
    fn stream_error_text(&self, err: &Value) -> String {
        let text = match err {
            Value::Object(o) => {
                let field = |k: &str| {
                    o.get(k)
                        .map(crate::http::plain)
                        .filter(|s| !matches!(s.as_str(), "" | "null" | "0"))
                };
                let status = field("status")
                    .or_else(|| field("code"))
                    .unwrap_or_else(|| "unknown".into());
                let message = field("message")
                    .map(|m| text::strip(&m).to_string())
                    .unwrap_or_default();
                if !message.is_empty() && !message.contains(&status) {
                    format!("{status}: {message}")
                } else if !message.is_empty() {
                    message
                } else {
                    status
                }
            }
            other => crate::http::plain(other),
        };
        let text = self.http.secrets.redact_provider(&text);
        text::prefix(&text, ERROR_TEXT_LIMIT).to_string()
    }

    async fn once(&self, body: Vec<u8>, sink: &mut Sink, state: &mut Attempt) -> Result<(), ProviderError> {
        let url = format!("{}/models/{}:streamGenerateContent?alt=sse", self.base_url, self.model);
        let headers = [("x-goog-api-key", self.key.clone())];
        let sse = self.http.sse(&url, &headers, body, sink, &self.name, 400).await?;
        let mut events = Events::new(sse);
        while let Some(ev) = events.next().await? {
            if let Some(err) = ev.get("error") {
                return Err(self
                    .http
                    .error(format!("Gemini error: {}", self.stream_error_text(err))));
            }
            for cand in ev.get("candidates").and_then(Value::as_array).into_iter().flatten() {
                let parts = cand.pointer("/content/parts").and_then(Value::as_array);
                for part in parts.into_iter().flatten() {
                    let thought = part
                        .get("thought")
                        .is_some_and(|t| t.as_bool() != Some(false) && !t.is_null());
                    let t = part.get("text").and_then(Value::as_str);
                    if let Some(t) = t.filter(|t| !t.is_empty() && !thought) {
                        if !state.yielded {
                            state.yielded = !state.retried || !t.chars().all(text::is_space);
                        }
                        sink.text(t).await;
                    }
                }
                if cand.get("finishReason").and_then(Value::as_str) == Some("MAX_TOKENS") {
                    sink.mark(|t| t.truncated = true);
                }
            }
            if let Some(usage) = ev.get("usageMetadata").and_then(Value::as_object) {
                record(sink, usage);
            }
        }
        events.finish();
        Ok(())
    }

    async fn run(&self, req: Request, mut sink: Sink) -> Result<(), ProviderError> {
        let mut thinking = if self.no_thinking.load(Ordering::Relaxed) {
            None
        } else {
            default_thinking(&self.model)
        };
        let mut state = Attempt {
            yielded: false,
            retried: false,
        };
        loop {
            match self.once(self.body(&req, thinking), &mut sink, &mut state).await {
                Err(e)
                    if !state.yielded && !state.retried && thinking.is_some() && is_thinking_rejection(&e.message) =>
                {
                    thinking = None;
                    state.retried = true;
                    sink.restart();
                }
                Err(e) => return Err(e),
                Ok(()) => break,
            }
        }
        if state.retried && state.yielded {
            self.no_thinking.store(true, Ordering::Relaxed);
        }
        sink.done();
        Ok(())
    }
}

fn record(sink: &Sink, usage: &Map<String, Value>) {
    crate::provider::chat::record_usage(sink, usage, "promptTokenCount", "candidatesTokenCount");
}

impl Provider for Gemini {
    fn name(&self) -> &str {
        &self.0.name
    }

    /// Gemini writes points on a 0-1000 grid whatever the prompt asks.
    fn space(&self) -> Space {
        Space::Norm1000
    }

    fn stream(&self, req: Request) -> ReplyStream {
        let me = self.0.clone();
        spawn_reply(move |sink| async move { me.run(req, sink).await })
    }

    fn warm(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            self.0.http.warm(&self.0.base_url).await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking() {
        assert_eq!(default_thinking("gemini-2.5-flash"), Some(Thinking::Budget0));
        assert_eq!(default_thinking("gemini-3.5-flash-lite"), Some(Thinking::Minimal));
        assert_eq!(default_thinking("gemini-3.8-flash"), Some(Thinking::Low));
        assert_eq!(default_thinking("gemini-4-argon"), Some(Thinking::Low));
        assert_eq!(default_thinking("gemini-4-live"), None);
        assert_eq!(default_thinking("gemini-3-pro"), None);
        assert!(is_thinking_rejection(
            "HTTP 400 from x: Request contains an invalid argument. (400)"
        ));
        assert!(!is_thinking_rejection("HTTP 400 from x: API key not valid (400)"));
    }
}
