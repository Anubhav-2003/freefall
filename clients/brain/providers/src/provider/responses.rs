//! OpenAI Responses SSE (`openai_responses.py`).

use std::sync::Arc;

use freefall_brain_api::{BoxFuture, Provider, ProviderError, ReplyStream, Request};
use serde_json::{Map, Value};

use crate::body::{Body, turns};
use crate::config::{Config, ConfigError};
use crate::http::{Http, Sink, spawn_reply};
use crate::provider::chat::record_usage;

struct Inner {
    model: String,
    name: String,
    key: String,
    base_url: String,
    http: Http,
}

pub(crate) struct Responses(Arc<Inner>);

pub(crate) fn image_part(b: &mut Body, f: &freefall_brain_api::Frame) {
    b.raw("{\"type\":\"input_image\",\"image_url\":").data_url(f).raw("}");
}

impl Responses {
    pub fn new(model: &str, cfg: &Config) -> Result<Responses, ConfigError> {
        let key = cfg.require_key("openai")?;
        let mut base_url = cfg.base_url("openai")?;
        if base_url.is_empty() {
            base_url = "https://api.openai.com/v1".into();
        }
        Ok(Responses(Arc::new(Inner {
            model: model.into(),
            name: format!("openai:{model}"),
            key,
            base_url,
            http: Http::new(cfg),
        })))
    }
}

impl Inner {
    fn body(&self, req: &Request) -> Vec<u8> {
        let mut b = Body::for_request(req);
        b.raw("{\"model\":").string(&self.model).raw(",\"input\":[");
        let messages: Vec<_> = req.messages.iter().collect();
        for (role, content, images) in turns(&messages, !req.images.is_empty()) {
            b.sep().raw("{\"role\":").string(role).raw(",\"content\":");
            if images {
                b.raw("[");
                if let Some(text) = content.filter(|t| !t.is_empty()) {
                    b.raw("{\"type\":\"input_text\",\"text\":").string(text).raw("}");
                }
                for f in &req.images {
                    b.sep();
                    image_part(&mut b, f);
                }
                b.raw("]}");
            } else {
                b.string(content.unwrap_or("")).raw("}");
            }
        }
        b.raw("],\"stream\":true,\"store\":false,\"max_output_tokens\":")
            .raw(&req.max_tokens.to_string())
            .raw("}");
        b.0
    }

    /// ": <message> (<code>)" of an error event, scrubbed, or "".
    fn reason(&self, event: &Value) -> String {
        let err = match event.get("error") {
            Some(e @ Value::Object(_)) => Some(e),
            _ => event.get("response").and_then(|r| {
                r.get("error")
                    .filter(|e| !e.is_null())
                    .or_else(|| r.get("incomplete_details"))
            }),
        };
        let Some(err @ Value::Object(_)) = err else {
            return String::new();
        };
        let mut wrap = Map::new();
        wrap.insert("error".into(), err.clone());
        let body = Value::Object(wrap).to_string();
        let text = self.http.safe_error_text(body.as_bytes(), 200);
        if text.is_empty() { text } else { format!(": {text}") }
    }

    async fn run(&self, req: Request, mut sink: Sink) -> Result<(), ProviderError> {
        let url = format!("{}/responses", self.base_url);
        let headers = [("authorization", format!("Bearer {}", self.key))];
        let mut sse = self
            .http
            .sse(&url, &headers, self.body(&req), &mut sink, "", 200)
            .await?;
        drop(req);
        let mut saw_event = false;
        while let Some(line) = sse.line().await? {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = freefall_pycompat::text::strip(data);
            if data == "[DONE]" {
                sink.done();
                sse.finish();
                return Ok(());
            }
            let event: Value = serde_json::from_str(data).map_err(|_| {
                self.http
                    .error(format!("{} sent a reply that is not valid JSON", sse.host()))
            })?;
            saw_event = true;
            match event.get("type").and_then(Value::as_str).unwrap_or("") {
                "response.output_text.delta" => {
                    let Some(text) = event.get("delta").and_then(Value::as_str) else {
                        return Err(self.http.error("OpenAI Responses: invalid text delta"));
                    };
                    sink.text(text).await;
                }
                "response.completed" => {
                    sink.done();
                    if let Some(usage) = event.pointer("/response/usage").and_then(Value::as_object) {
                        record_usage(&sink, usage, "input_tokens", "output_tokens");
                    }
                    sse.finish();
                    return Ok(());
                }
                kind @ ("error" | "response.failed" | "response.incomplete" | "response.refusal.done") => {
                    let why = self.reason(&event);
                    return Err(self.http.error(format!("OpenAI Responses: {kind}{why}")));
                }
                _ => {}
            }
        }
        if !saw_event {
            return Err(sse.no_events());
        }
        Err(self.http.error("Responses stream ended prematurely"))
    }
}

impl Provider for Responses {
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
