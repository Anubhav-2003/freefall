//! OpenAI-compatible Chat Completions: Ollama, LM Studio, vLLM and other
//! servers, and OpenRouter, DeepSeek and Vercel AI Gateway on top of it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use freefall_brain_api::{BoxFuture, Provider, ProviderError, ReplyStream, Request, Space};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::{Map, Value};

use crate::body::{Body, turns};
use crate::config::{Config, ConfigError, is_loopback, url_parts};
use crate::http::{Events, Http, Sink, spawn_reply};

const REASONING_HEADROOM: u32 = 2048;

#[derive(Clone, Copy, PartialEq)]
enum Flavor {
    Compatible,
    OpenRouter,
    DeepSeek,
    Vercel,
}

struct Inner {
    flavor: Flavor,
    vendor: String,
    model: String,
    name: String,
    key: Option<String>,
    base_url: String,
    think_off: bool,
    reasoning_effort: String,
    /// OpenRouter said reasoning cannot be turned off for this model.
    reasoning_required: AtomicBool,
    http: Http,
}

pub(crate) struct Chat {
    inner: Arc<Inner>,
    space: Space,
}

fn is_ollama(vendor: &str, base_url: &str) -> bool {
    vendor == "ollama" || url_parts(base_url).is_ok_and(|p| p.port == Some(11434) && is_loopback(&p.host))
}

impl Chat {
    fn build(flavor: Flavor, vendor: &str, model: &str, cfg: &Config, key: Option<String>, base_url: String) -> Chat {
        let think_off = flavor == Flavor::Compatible && is_ollama(vendor, &base_url) && !cfg.ollama_think(model);
        let effort = if flavor == Flavor::Compatible {
            cfg.reasoning_effort.trim().to_string()
        } else {
            String::new()
        };
        let space = if flavor == Flavor::DeepSeek {
            Space::Norm1000
        } else {
            super::model_space(model)
        };
        Chat {
            inner: Arc::new(Inner {
                flavor,
                vendor: vendor.into(),
                model: model.into(),
                name: format!("{vendor}:{model}"),
                key,
                base_url,
                think_off,
                reasoning_effort: effort,
                reasoning_required: AtomicBool::new(false),
                http: Http::new(cfg),
            }),
            space,
        }
    }

    pub fn compatible(vendor: &str, model: &str, cfg: &Config) -> Result<Chat, ConfigError> {
        let key_vendor = if cfg.key_envs.contains_key(vendor) {
            vendor
        } else {
            "openai-compatible"
        };
        let key = cfg.api_key(key_vendor).map(str::to_string);
        let url = cfg.base_url(vendor)?;
        Ok(Chat::build(Flavor::Compatible, vendor, model, cfg, key, url))
    }

    fn keyed(flavor: Flavor, vendor: &str, model: &str, cfg: &Config) -> Result<Chat, ConfigError> {
        let key = cfg.require_key(vendor)?;
        let url = cfg.base_url(vendor)?;
        Ok(Chat::build(flavor, vendor, model, cfg, Some(key), url))
    }

    pub fn openrouter(model: &str, cfg: &Config) -> Result<Chat, ConfigError> {
        Chat::keyed(Flavor::OpenRouter, "openrouter", model, cfg)
    }

    pub fn deepseek(model: &str, cfg: &Config) -> Result<Chat, ConfigError> {
        Chat::keyed(Flavor::DeepSeek, "deepseek", model, cfg)
    }

    pub fn vercel(model: &str, cfg: &Config) -> Result<Chat, ConfigError> {
        Chat::keyed(Flavor::Vercel, "vercel", model, cfg)
    }
}

impl Inner {
    fn body(&self, req: &Request) -> Vec<u8> {
        let mut b = Body::for_request(req);
        b.raw("{\"model\":").string(&self.model).raw(",\"messages\":[");
        let messages: Vec<_> = req.messages.iter().collect();
        for (role, content, images) in turns(&messages, !req.images.is_empty()) {
            b.sep().raw("{\"role\":").string(role).raw(",\"content\":");
            if images {
                b.raw("[");
                for f in &req.images {
                    b.sep()
                        .raw("{\"type\":\"image_url\",\"image_url\":{\"url\":")
                        .data_url(f)
                        .raw("}}");
                }
                if let Some(text) = content.filter(|t| !t.is_empty()) {
                    b.sep().raw("{\"type\":\"text\",\"text\":").string(text).raw("}");
                }
                b.raw("]}");
            } else {
                b.string(content.unwrap_or("")).raw("}");
            }
        }
        let mut max_tokens = req.max_tokens;
        let required = self.reasoning_required.load(Ordering::Relaxed);
        if required {
            max_tokens = max_tokens.saturating_add(REASONING_HEADROOM);
        }
        b.raw("],\"stream\":true,\"temperature\":0.2,\"stream_options\":{\"include_usage\":true},\"max_tokens\":");
        b.raw(&max_tokens.to_string());
        match self.flavor {
            Flavor::Compatible => {
                if self.think_off {
                    b.raw(",\"reasoning_effort\":\"none\",\"think\":false");
                } else if !self.reasoning_effort.is_empty() {
                    b.raw(",\"reasoning_effort\":").string(&self.reasoning_effort);
                }
            }
            Flavor::OpenRouter => {
                if required {
                    b.raw(",\"reasoning\":{\"effort\":\"low\",\"exclude\":true}");
                } else {
                    b.raw(",\"reasoning\":{\"enabled\":false}");
                }
                b.raw(",\"usage\":{\"include\":true}");
            }
            Flavor::DeepSeek => {
                b.raw(",\"thinking\":{\"type\":\"disabled\"}");
            }
            Flavor::Vercel => {}
        }
        b.raw("}");
        b.0
    }

    async fn once(&self, req: &Request, sink: &mut Sink) -> Result<(), ProviderError> {
        if self.base_url.is_empty() {
            return Err(self.http.error(format!("no base URL for {}", self.vendor)));
        }
        let mut headers = Vec::new();
        if let Some(key) = &self.key {
            headers.push(("authorization", format!("Bearer {key}")));
        }
        if self.flavor == Flavor::OpenRouter {
            headers.push(("x-title", "Freefall".to_string()));
        }
        let url = format!("{}/chat/completions", self.base_url);
        let sse = self
            .http
            .sse(&url, &headers, self.body(req), sink, &self.name, 400)
            .await?;
        let mut events = Events::new(sse);
        // Vercel: index -> (name, arguments) of streamed tool calls.
        let mut calls: BTreeMap<u64, (String, String)> = BTreeMap::new();
        while let Some(ev) = events.next().await? {
            if let Some(err) = ev.get("error") {
                let msg = match err {
                    Value::Object(o) => o.get("message").map(crate::http::plain).unwrap_or_default(),
                    other => crate::http::plain(other),
                };
                let msg = self.http.secrets.redact_provider(&msg);
                let msg = freefall_pycompat::text::prefix(&msg, 200);
                return Err(self.http.error(format!("{} error: {msg}", self.vendor)));
            }
            for choice in ev.get("choices").and_then(Value::as_array).into_iter().flatten() {
                let delta = choice.get("delta");
                if let Some(text) = delta.and_then(|d| d.get("content")).and_then(Value::as_str) {
                    sink.text(text).await;
                }
                if self.flavor == Flavor::Vercel {
                    let tool_calls = delta.and_then(|d| d.get("tool_calls")).and_then(Value::as_array);
                    for tc in tool_calls.into_iter().flatten() {
                        let index = tc.get("index").and_then(Value::as_u64).unwrap_or(calls.len() as u64);
                        let slot = calls.entry(index).or_default();
                        let part = |k: &str| tc.get("function").and_then(|f| f.get(k)).and_then(Value::as_str);
                        slot.0.push_str(part("name").unwrap_or(""));
                        slot.1.push_str(part("arguments").unwrap_or(""));
                    }
                }
                if choice.get("finish_reason").and_then(Value::as_str) == Some("length") {
                    sink.mark(|t| t.truncated = true);
                }
            }
            if let Some(usage) = ev.get("usage").and_then(Value::as_object).filter(|u| !u.is_empty()) {
                record_usage(sink, usage, "prompt_tokens", "completion_tokens");
            }
        }
        events.finish();
        for (name, args) in calls.values() {
            if !name.is_empty() {
                sink.text(&format!("\n{}\n", tool_call_line(name, args))).await;
            }
        }
        sink.done();
        Ok(())
    }
}

pub(crate) fn record_usage(sink: &Sink, usage: &Map<String, Value>, input: &str, output: &str) {
    let get = |k: &str| usage.get(k).and_then(Value::as_u64);
    sink.mark(|t| {
        t.input_tokens = get(input);
        t.output_tokens = get(output);
    });
}

impl Provider for Chat {
    fn name(&self) -> &str {
        &self.inner.name
    }

    fn space(&self) -> Space {
        self.space
    }

    fn stream(&self, req: Request) -> ReplyStream {
        let me = self.inner.clone();
        spawn_reply(move |mut sink| async move {
            let retryable = me.flavor == Flavor::OpenRouter && !me.reasoning_required.load(Ordering::Relaxed);
            match me.once(&req, &mut sink).await {
                // An HTTP 400 comes before any text.
                Err(e)
                    if retryable
                        && e.message.starts_with("HTTP 400 from ")
                        && e.message.to_lowercase().contains("reasoning is mandatory") =>
                {
                    me.reasoning_required.store(true, Ordering::Relaxed);
                    sink.restart();
                    me.once(&req, &mut sink).await
                }
                other => other,
            }
        })
    }

    fn warm(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            self.inner.http.warm(&self.inner.base_url).await;
        })
    }
}

/// Object members in the order the JSON has them.
struct Ordered(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Ordered, A::Error> {
                let mut out: Vec<(String, Value)> = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, Value>()? {
                    match out.iter_mut().find(|e| e.0 == k) {
                        Some(e) => e.1 = v,
                        None => out.push((k, v)),
                    }
                }
                Ok(Ordered(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// One command line for a function call: the verb, then its arguments
/// (numbers bare, text quoted).
fn tool_call_line(name: &str, arguments: &str) -> String {
    use freefall_pycompat::text::strip;
    let name = strip(name);
    let args = serde_json::from_str::<Ordered>(arguments)
        .map(|o| o.0)
        .unwrap_or_default();
    match args.as_slice() {
        [(k, Value::String(line))] if k == "line" || k == "command" => return strip(line).to_string(),
        _ => {}
    }
    let mut out = name.to_string();
    for (_, v) in &args {
        out.push(' ');
        match v {
            Value::Null => {
                out.pop();
            }
            Value::Bool(b) => out.push_str(&b.to_string()),
            Value::Number(n) => match n.as_f64().filter(|f| n.is_f64() && f.fract() == 0.0) {
                Some(f) => out.push_str(&format!("{f:.0}")),
                None => out.push_str(&n.to_string()),
            },
            other => {
                let s = crate::http::plain(other)
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
                    .replace('\t', "\\t");
                out.push_str(&format!("\"{s}\""));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn tool_lines() {
        let line = super::tool_call_line;
        assert_eq!(line("click", r#"{"y":1.0,"x":2,"b":"l\"r"}"#), r#"click 1 2 "l\"r""#);
        assert_eq!(line("run", r#"{"command":" wait 5 "}"#), "wait 5");
        assert_eq!(line(" done ", "nonsense"), "done");
    }
}
