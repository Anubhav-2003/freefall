//! Anthropic Messages API, streamed (`anthropic.py`).

use std::sync::{Arc, LazyLock};

use freefall_brain_api::{BoxFuture, Provider, ProviderError, ReplyStream, Request, Role};
use freefall_pycompat::re::{PyRe, group};
use serde_json::Value;

use crate::body::{Body, turns};
use crate::config::{Config, ConfigError};
use crate::http::{Events, Http, Sink, spawn_reply};

const API_VERSION: &str = "2023-06-01";
const THINKING_HEADROOM: u32 = 2048;
const MAX_OUTPUT_CAP: u32 = 128_000;

/// max_tokens for a reply of `max_tokens` visible tokens: Claude 5 models
/// count their thinking against it.
pub(crate) fn output_budget(model: &str, max_tokens: u32) -> u32 {
    static GENERATION: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"claude-(?:[a-z]+-)?(\d+)"));
    if !model.contains("claude") {
        return max_tokens;
    }
    let old = GENERATION
        .search(model)
        .and_then(|c| freefall_pycompat::text::int(group(&c, 1)))
        .is_some_and(|major| major < 5);
    if old {
        return max_tokens;
    }
    max_tokens.max(max_tokens.saturating_add(THINKING_HEADROOM).min(MAX_OUTPUT_CAP))
}

struct Inner {
    model: String,
    name: String,
    key: String,
    base_url: String,
    http: Http,
}

pub(crate) struct Anthropic(Arc<Inner>);

impl Anthropic {
    pub fn new(model: &str, cfg: &Config) -> Result<Anthropic, ConfigError> {
        Ok(Anthropic(Arc::new(Inner {
            model: model.into(),
            name: format!("anthropic:{model}"),
            key: cfg.require_key("anthropic")?,
            base_url: cfg.base_url("anthropic")?,
            http: Http::new(cfg),
        })))
    }
}

impl Inner {
    fn body(&self, req: &Request) -> Vec<u8> {
        let mut b = Body::for_request(req);
        b.raw("{\"model\":").string(&self.model).raw(",\"max_tokens\":");
        b.raw(&output_budget(&self.model, req.max_tokens).to_string());
        b.raw(",\"stream\":true");
        let system: Vec<&str> = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.content.as_str())
            .collect();
        let system = system.join("\n\n");
        if !system.is_empty() {
            b.raw(",\"system\":").string(&system);
        }
        b.raw(",\"messages\":[");
        let convo: Vec<_> = req.messages.iter().filter(|m| m.role != Role::System).collect();
        for (role, content, images) in turns(&convo, !req.images.is_empty()) {
            b.sep().raw("{\"role\":").string(role).raw(",\"content\":[");
            if images {
                // Images before the text, as Anthropic recommends.
                for f in &req.images {
                    b.sep()
                        .raw("{\"type\":\"image\",\"source\":{\"type\":\"base64\",\"media_type\":\"image/jpeg\",\"data\":\"")
                        .base64(&f.jpeg)
                        .raw("\"}}");
                }
            }
            if let Some(text) = content {
                b.sep().raw("{\"type\":\"text\",\"text\":").string(text).raw("}");
            }
            b.raw("]}");
        }
        b.raw("]}");
        b.0
    }

    async fn run(&self, req: Request, mut sink: Sink) -> Result<(), ProviderError> {
        let url = format!("{}/messages", self.base_url);
        let headers = [
            ("x-api-key", self.key.clone()),
            ("anthropic-version", API_VERSION.to_string()),
        ];
        let sse = self
            .http
            .sse(&url, &headers, self.body(&req), &mut sink, &self.name, 400)
            .await?;
        drop(req);
        let mut events = Events::new(sse);
        while let Some(ev) = events.next().await? {
            match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                "content_block_delta" => {
                    let invalid = || self.http.error("Anthropic sent an invalid content block delta");
                    let delta = ev.get("delta").and_then(Value::as_object).ok_or_else(invalid)?;
                    if delta.get("type").and_then(Value::as_str) != Some("text_delta") {
                        continue;
                    }
                    let text = delta.get("text").and_then(Value::as_str).ok_or_else(invalid)?;
                    sink.text(text).await;
                }
                "message_start" => {
                    let n = ev
                        .get("message")
                        .and_then(|m| m.pointer("/usage/input_tokens"))
                        .and_then(Value::as_u64);
                    sink.mark(|t| t.input_tokens = n);
                }
                "message_delta" => {
                    let n = ev
                        .get("usage")
                        .and_then(|u| u.get("output_tokens"))
                        .and_then(Value::as_u64);
                    let cut = ev
                        .get("delta")
                        .and_then(|d| d.get("stop_reason"))
                        .and_then(Value::as_str)
                        == Some("max_tokens");
                    sink.mark(|t| {
                        t.output_tokens = n;
                        t.truncated |= cut;
                    });
                }
                "error" => {
                    let kind = ev
                        .get("error")
                        .and_then(|e| e.get("type"))
                        .map_or_else(|| "unknown".to_string(), crate::http::plain);
                    return Err(self.http.error(format!("Anthropic error: {kind}")));
                }
                "message_stop" => {
                    sink.done();
                    events.finish();
                    return Ok(());
                }
                _ => {}
            }
        }
        Err(self.http.error("Anthropic stream ended before message_stop"))
    }
}

impl Provider for Anthropic {
    fn name(&self) -> &str {
        &self.0.name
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
    use super::output_budget;

    #[test]
    fn budgets() {
        assert_eq!(output_budget("claude-haiku-5-5", 600), 2648);
        assert_eq!(output_budget("claude-3-5-haiku-20241022", 600), 600);
        assert_eq!(output_budget("claude-next", 600), 2648);
        assert_eq!(output_budget("llama", 600), 600);
    }
}
