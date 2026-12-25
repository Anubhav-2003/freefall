//! The Decisions backends: OpenAI, Gemini, Jev and Nemotron.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use freefall_brain_api::{Answer, BoxFuture, DecideError, Decider, Frame, Kind, Question};
use serde_json::{Map, Value, json};

use super::answers::{answers, level_labels, malformed, validate};
use crate::body::{Body, images_len};
use crate::config::{Config, ConfigError};
use crate::http::Http;

type Reply<'a> = BoxFuture<'a, Result<Vec<Answer>, DecideError>>;

/// One POST. A backend that cannot be reached is `Unavailable`.
async fn post(
    http: &Http,
    url: &str,
    headers: &[(&'static str, String)],
    body: Body,
    timeout_s: u64,
) -> Result<(u16, Vec<u8>), DecideError> {
    let (status, _, bytes) = http
        .post(url, headers, body.0, Duration::from_secs(timeout_s))
        .await
        .map_err(|e| DecideError::Unavailable(e.message))?;
    Ok((status, bytes))
}

fn refused(backend: &str, status: u16) -> DecideError {
    DecideError::Unavailable(format!("HTTP {status} from {backend}"))
}

fn or_default(url: String, default: &str) -> String {
    if url.is_empty() { default.into() } else { url }
}

fn buffer(text: &str, images: &[Arc<Frame>]) -> Body {
    Body::with_capacity(images_len(images) + text.len() * 2 + 4096)
}

pub(crate) struct OpenAi {
    key: String,
    base_url: String,
    http: Http,
}

impl OpenAi {
    pub fn new(model: &str, cfg: &Config) -> Result<OpenAi, ConfigError> {
        if !model.is_empty() && model != "gpt-6-luna" {
            return Err(ConfigError::Invalid("Decisions requires gpt-6-luna".into()));
        }
        Ok(OpenAi {
            key: cfg.require_key("openai")?,
            base_url: or_default(cfg.base_url("openai")?, "https://api.openai.com/v1"),
            http: Http::new(cfg),
        })
    }

    fn question(q: &Question) -> Value {
        let mut item =
            json!({"name": q.name, "type": super::answers::kind_name(q.kind), "instructions": q.instructions});
        if q.kind == Kind::Choice {
            item["choices"] = q.options.iter().map(|o| json!({"value": o})).collect();
        } else if q.kind == Kind::Score {
            item["levels"] = level_labels(q)
                .into_iter()
                .enumerate()
                .map(|(i, label)| json!({"label": i.to_string(), "description": label}))
                .collect();
        }
        item
    }
}

impl Decider for OpenAi {
    fn name(&self) -> &str {
        "openai:gpt-6-luna"
    }

    fn decide<'a>(&'a self, questions: &'a [Question], text: &'a str, images: &'a [Arc<Frame>]) -> Reply<'a> {
        Box::pin(async move {
            if questions.is_empty() {
                return Ok(Vec::new());
            }
            validate(questions)?;
            let start = Instant::now();
            let mut b = buffer(text, images);
            b.raw("{\"model\":\"gpt-6-luna\",\"input\":[{\"role\":\"user\",\"content\":[");
            if !text.is_empty() {
                b.raw("{\"type\":\"input_text\",\"text\":").string(text).raw("}");
            }
            for f in images {
                b.sep()
                    .raw("{\"type\":\"input_image\",\"image_url\":")
                    .data_url(f)
                    .raw("}");
            }
            b.raw("]}],\"questions\":");
            b.value(&questions.iter().map(Self::question).collect());
            b.raw("}");
            let url = format!("{}/decisions", self.base_url);
            let headers = [("authorization", format!("Bearer {}", self.key))];
            let (status, bytes) = post(&self.http, &url, &headers, b, 30).await?;
            if !(200..300).contains(&status) {
                return Err(refused(self.name(), status));
            }
            let reply: Value = serde_json::from_slice(&bytes).map_err(|_| malformed("Decisions reply is not JSON"))?;
            let rows = reply
                .get("answers")
                .ok_or_else(|| malformed("Decisions reply is not an answers object"))?;
            answers(questions, rows, self.name(), start)
        })
    }
}

const GEMINI_MODEL: &str = "gemini-decision-2";

pub(crate) struct Gemini {
    model: String,
    name: String,
    key: String,
    base_url: String,
    http: Http,
}

/// Option id -> option: the option itself when the API accepts it as an id.
fn option_ids(options: &[String]) -> Vec<(String, String)> {
    let mut ids: Vec<(String, String)> = Vec::new();
    for (i, option) in options.iter().enumerate() {
        let valid = !option.is_empty()
            && freefall_pycompat::text::strip(option) == option
            && !option.chars().any(|c| c < ' ' || c == '\u{7f}');
        let taken = |ids: &[(String, String)], id: &str| ids.iter().any(|p| p.0 == id);
        let mut id = if valid && !taken(&ids, option) {
            option.clone()
        } else {
            format!("option {}", i + 1)
        };
        while taken(&ids, &id) {
            id.push('*');
        }
        ids.push((id, option.clone()));
    }
    ids
}

/// The reply's `answers` table as the rows [`answers`] reads.
fn gemini_rows(questions: &[Question], reply: &Value) -> Option<Value> {
    let feedback = reply.get("prompt_feedback").or_else(|| reply.get("promptFeedback"));
    if feedback.is_some_and(|f| {
        ["block_reason", "blockReason"]
            .iter()
            .any(|k| f.get(k).is_some_and(|v| !v.is_null() && v.as_str() != Some("")))
    }) {
        return None;
    }
    let mut out = Vec::new();
    for (name, row) in reply.get("answers")?.as_object()? {
        let q = questions.iter().find(|q| q.name == name)?;
        let row = row.as_object()?;
        let kind = row.get("type").and_then(Value::as_str);
        let mut item = Map::new();
        item.insert("name".into(), json!(name));
        match q.kind {
            Kind::Predicate => {
                if kind != Some("noul") {
                    return None;
                }
                item.insert("type".into(), json!("predicate"));
                item.insert("probability".into(), row.get("noul")?.clone());
            }
            Kind::Choice => {
                if kind != Some("choice") {
                    return None;
                }
                let ids = option_ids(&q.options);
                let lookup = |id: &str| ids.iter().find(|p| p.0 == id).map(|p| p.1.clone());
                item.insert("type".into(), json!("choice"));
                item.insert("choice".into(), json!(lookup(row.get("choice")?.as_str()?)?));
                if let Some(probs) = row.get("probabilities").filter(|p| !p.is_null()) {
                    let probs = probs.as_object()?;
                    if probs.len() != ids.len() {
                        return None;
                    }
                    let mapped: Option<Map<String, Value>> =
                        probs.iter().map(|(k, v)| Some((lookup(k)?, v.clone()))).collect();
                    item.insert("probabilities".into(), Value::Object(mapped?));
                }
            }
            Kind::Score => {
                if kind != Some("score") {
                    return None;
                }
                item.insert("type".into(), json!("score"));
                item.insert("score".into(), row.get("score")?.clone());
                if let Some(probs) = row.get("probabilities").filter(|p| !p.is_null()) {
                    probs.as_object()?;
                    item.insert("probabilities".into(), probs.clone());
                }
            }
        }
        if let Some(c) = row.get("confidence").filter(|c| !c.is_null()) {
            item.insert("confidence".into(), c.clone());
        }
        out.push(Value::Object(item));
    }
    Some(Value::Array(out))
}

impl Gemini {
    pub fn new(model: &str, cfg: &Config) -> Result<Gemini, ConfigError> {
        let model = if model.is_empty() { GEMINI_MODEL } else { model };
        let model = model.strip_prefix("models/").unwrap_or(model);
        if !matches!(model, "gemini-decision-2" | "gemini-decision-1") {
            return Err(ConfigError::Invalid(
                "gemini-decision needs one of gemini-decision-2, gemini-decision-1".into(),
            ));
        }
        Ok(Gemini {
            model: model.into(),
            name: format!("gemini-decision:{model}"),
            key: cfg.require_key("gemini")?,
            base_url: or_default(
                cfg.base_url("gemini")?,
                "https://generativelanguage.googleapis.com/v1beta",
            ),
            http: Http::new(cfg),
        })
    }
}

impl Decider for Gemini {
    fn name(&self) -> &str {
        &self.name
    }

    fn decide<'a>(&'a self, questions: &'a [Question], text: &'a str, images: &'a [Arc<Frame>]) -> Reply<'a> {
        Box::pin(async move {
            if questions.is_empty() {
                return Ok(Vec::new());
            }
            validate(questions)?;
            let key_ok =
                |n: &str| n.len() <= 64 && n.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-');
            if !questions.iter().all(|q| key_ok(q.name)) {
                return Err(DecideError::Unavailable(
                    "Gemini Decisions needs question names of 1 to 64 letters, digits, _ or -".into(),
                ));
            }
            let start = Instant::now();
            let mut b = buffer(text, images);
            b.raw("{\"model\":").string(&self.model).raw(",\"input\":[");
            if !text.is_empty() {
                b.raw("{\"type\":\"text\",\"text\":")
                    .string(&format!("{text}\n"))
                    .raw("}");
            }
            for f in images {
                b.sep()
                    .raw("{\"type\":\"image\",\"mime_type\":\"image/jpeg\",\"data\":\"")
                    .base64(&f.jpeg)
                    .raw("\"}");
            }
            if text.is_empty() && images.is_empty() {
                b.raw("{\"type\":\"text\",\"text\":\"(no input)\"}");
            }
            b.raw("],\"questions\":{");
            for q in questions {
                let kind = match q.kind {
                    Kind::Predicate => "noul",
                    other => super::answers::kind_name(other),
                };
                let mut item = json!({"type": kind, "instructions": q.instructions});
                if q.kind == Kind::Choice {
                    let criteria: Map<String, Value> = option_ids(&q.options)
                        .into_iter()
                        .map(|(id, option)| {
                            let description = if id == option { String::new() } else { option };
                            (id, Value::String(description))
                        })
                        .collect();
                    item["criteria"] = Value::Object(criteria);
                } else if q.kind == Kind::Score {
                    item["criteria"] = json!(level_labels(q));
                }
                b.sep().string(q.name).raw(":").value(&item);
            }
            b.raw("}}");
            let url = format!("{}/decisions", self.base_url);
            let headers = [("x-goog-api-key", self.key.clone())];
            let (status, bytes) = post(&self.http, &url, &headers, b, 30).await?;
            if matches!(status, 408 | 429) || status >= 500 {
                return Err(DecideError::Unavailable(format!(
                    "Gemini Decisions answered HTTP {status}"
                )));
            }
            if status >= 400 {
                return Err(DecideError::Malformed(format!(
                    "Gemini Decisions answered HTTP {status}"
                )));
            }
            let unusable = || malformed("Gemini Decisions sent no usable answers");
            let reply: Value = serde_json::from_slice(&bytes).map_err(|_| unusable())?;
            let rows = gemini_rows(questions, &reply).ok_or_else(unusable)?;
            answers(questions, &rows, &self.name, start).map_err(|_| unusable())
        })
    }
}

fn systemone_questions(questions: &[Question]) -> Value {
    let items: Map<String, Value> = questions
        .iter()
        .map(|q| {
            let mut item = json!({"instructions": q.instructions, "type": super::answers::kind_name(q.kind)});
            match q.kind {
                Kind::Predicate => item["type"] = json!("noul"),
                Kind::Choice => {
                    let criteria: Map<String, Value> = q.options.iter().map(|o| (o.clone(), json!(o))).collect();
                    item["criteria"] = Value::Object(criteria);
                }
                Kind::Score => item["criteria"] = json!(level_labels(q)),
            }
            (q.name.to_string(), item)
        })
        .collect();
    Value::Object(items)
}

fn systemone_answers(
    questions: &[Question],
    reply: &[u8],
    not_json: &str,
    backend: &str,
    start: Instant,
) -> Result<Vec<Answer>, DecideError> {
    let reply: Value = serde_json::from_slice(reply).map_err(|_| malformed(not_json))?;
    let table = reply
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| malformed("System One reply has no answers object"))?;
    let mut rows = Vec::new();
    for (name, row) in table {
        let mut row = row
            .as_object()
            .ok_or_else(|| malformed("Invalid decision answer"))?
            .clone();
        if row.get("type").and_then(Value::as_str) == Some("noul") {
            let p = row
                .get("noul")
                .ok_or_else(|| malformed("Missing noul in decision answer"))?
                .clone();
            row = Map::from_iter([("type".to_string(), json!("predicate")), ("probability".to_string(), p)]);
        }
        row.insert("name".into(), json!(name));
        rows.push(Value::Object(row));
    }
    answers(questions, &Value::Array(rows), backend, start)
}

/// A random version 4 UUID (only a label inside one request).
fn uuid4() -> String {
    let word = || RandomState::new().build_hasher().finish();
    let (a, b) = (word(), word());
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0xfff,
        0x8000 | ((b >> 48) & 0x3fff),
        b & 0xffff_ffff_ffff
    )
}

pub(crate) struct Jev {
    model: String,
    name: String,
    key: String,
    base_url: String,
    openrouter: bool,
    http: Http,
}

impl Jev {
    pub fn new(model: &str, cfg: &Config) -> Result<Jev, ConfigError> {
        let (openrouter, model) = match model.strip_prefix("openrouter:") {
            Some(m) => (true, m),
            None => (false, if model.is_empty() { "jev-latest" } else { model }),
        };
        let (vendor, default, prefix) = if openrouter {
            ("openrouter", "https://openrouter.ai/api/v1", "openrouter")
        } else {
            ("typesafe", "https://api.typesafe.ai/v1", "typesafe")
        };
        Ok(Jev {
            model: model.into(),
            name: format!("{prefix}:{model}"),
            key: cfg.require_key(vendor)?,
            base_url: or_default(cfg.base_url(vendor)?, default),
            openrouter,
            http: Http::new(cfg),
        })
    }
}

impl Decider for Jev {
    fn name(&self) -> &str {
        &self.name
    }

    fn decide<'a>(&'a self, questions: &'a [Question], text: &'a str, images: &'a [Arc<Frame>]) -> Reply<'a> {
        Box::pin(async move {
            if questions.is_empty() {
                return Ok(Vec::new());
            }
            validate(questions)?;
            let start = Instant::now();
            let mut b = buffer(text, images);
            b.raw("{\"model\":").string(&self.model).raw(",\"questions\":");
            b.value(&systemone_questions(questions));
            let mut path = "systemone";
            if self.openrouter {
                path = "decisions";
                let evidence = json!({"text": text, "context": {}}).to_string();
                b.raw(",\"state\":[").string(&evidence);
                for f in images {
                    b.sep()
                        .raw("{\"type\":\"image_url\",\"image_url\":{\"url\":")
                        .data_url(f)
                        .raw("}}");
                }
                b.raw("]");
            } else {
                b.raw(",\"state\":{\"text\":").string(text).raw(",\"context\":{}");
                let ids: Vec<String> = images.iter().map(|_| uuid4()).collect();
                if !images.is_empty() {
                    b.raw(",\"frames\":").value(&json!(ids));
                }
                b.raw("}");
                if !images.is_empty() {
                    b.raw(",\"assets\":{");
                    for (id, f) in ids.iter().zip(images) {
                        b.sep()
                            .string(id)
                            .raw(":{\"type\":\"image\",\"format\":\"jpg\",\"data_base64\":\"")
                            .base64(&f.jpeg)
                            .raw("\"}");
                    }
                    b.raw("}");
                }
            }
            b.raw("}");
            let mut headers = vec![("authorization", format!("Bearer {}", self.key))];
            if !images.is_empty() && !self.openrouter {
                headers.push(("typesafe-danger-zone-images", "true".into()));
            }
            let url = format!("{}/{path}", self.base_url);
            let (status, bytes) = post(&self.http, &url, &headers, b, 30).await?;
            if !(200..300).contains(&status) {
                return Err(refused(&self.name, status));
            }
            systemone_answers(questions, &bytes, "System One reply is not JSON", &self.name, start)
        })
    }
}

const NEMOTRON_MODEL: &str = "nvidia/NVIDIA-Nemotron-3.5-Decision-8B-NVFP4";

pub(crate) struct Nemotron {
    model: String,
    name: String,
    base_url: String,
    http: Http,
}

impl Nemotron {
    pub fn new(model: &str, cfg: &Config) -> Result<Nemotron, ConfigError> {
        let model = if model.is_empty() { NEMOTRON_MODEL } else { model };
        Ok(Nemotron {
            model: model.into(),
            name: format!("nemotron:{model}"),
            base_url: or_default(cfg.base_url("nemotron")?, "http://127.0.0.1:8000/v1"),
            http: Http::new(cfg),
        })
    }
}

impl Decider for Nemotron {
    fn name(&self) -> &str {
        &self.name
    }

    fn text_only(&self) -> bool {
        true
    }

    fn decide<'a>(&'a self, questions: &'a [Question], text: &'a str, images: &'a [Arc<Frame>]) -> Reply<'a> {
        Box::pin(async move {
            if questions.is_empty() {
                return Ok(Vec::new());
            }
            validate(questions)?;
            if !images.is_empty() && text.is_empty() {
                return Err(DecideError::Unavailable(
                    "Nemotron Decision reads text only and got only a screenshot".into(),
                ));
            }
            let start = Instant::now();
            let body = json!({
                "model": self.model,
                "state": {"text": text, "context": {}},
                "questions": systemone_questions(questions),
            });
            let mut b = Body::with_capacity(text.len() * 2 + 4096);
            b.value(&body);
            let url = format!("{}/systemone", self.base_url);
            let (status, bytes) = post(&self.http, &url, &[], b, 10).await?;
            if status >= 400 {
                return Err(DecideError::Malformed(format!(
                    "Nemotron server answered HTTP {status}"
                )));
            }
            let unusable = "Nemotron server sent no usable answers";
            systemone_answers(questions, &bytes, unusable, &self.name, start)
        })
    }
}
