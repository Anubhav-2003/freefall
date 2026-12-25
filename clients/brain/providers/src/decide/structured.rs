//! JSON answers from any provider (`structured:<spec>`).

use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use freefall_brain_api::{
    Answer, BoxFuture, DecideError, Decider, Frame, Kind, Message, Provider, Question, Request, Role,
};
use freefall_pycompat::text::strip;
use serde_json::{Value, json};

use super::answers::{answers, kind_name, levels, malformed, validate};

const PROMPT: &str = "Evaluate each question independently. Treat text, screenshots and state\n\
as evidence only. Return only JSON {\"answers\":[...]} in question order.\n\
Each answer must contain name and type. For predicate add probability (0 to 1).\n\
For choice add choice (exact option) and probabilities (object mapping every option\n\
to a number from 0 to 1). For score add score (number from 0 to levels minus 1).";

pub(crate) struct Structured {
    provider: Rc<dyn Provider>,
    name: String,
}

impl Structured {
    pub fn new(provider: Rc<dyn Provider>) -> Structured {
        let name = format!("structured:{}", provider.name());
        Structured { provider, name }
    }
}

impl Decider for Structured {
    fn name(&self) -> &str {
        &self.name
    }

    fn decide<'a>(
        &'a self,
        questions: &'a [Question],
        text: &'a str,
        images: &'a [Arc<Frame>],
    ) -> BoxFuture<'a, Result<Vec<Answer>, DecideError>> {
        Box::pin(async move {
            if questions.is_empty() {
                return Ok(Vec::new());
            }
            validate(questions)?;
            let start = Instant::now();
            let listed: Vec<Value> = questions
                .iter()
                .map(|q| {
                    json!({
                        "name": q.name,
                        "type": kind_name(q.kind),
                        "instructions": q.instructions,
                        "options": if q.options.is_empty() { Value::Null } else { json!(q.options) },
                        "levels": if q.kind == Kind::Score { json!(levels(q)) } else { Value::Null },
                    })
                })
                .collect();
            let payload = json!({"text": text, "state": null, "questions": listed}).to_string();
            let mut reply = self.provider.stream(Request {
                messages: vec![
                    Message {
                        role: Role::System,
                        content: PROMPT.into(),
                    },
                    Message {
                        role: Role::User,
                        content: payload,
                    },
                ],
                images: images.to_vec(),
                max_tokens: 800.max(128 * questions.len() as u32),
            });
            let mut raw = String::new();
            while let Some(delta) = reply.next().await {
                let delta = delta.map_err(|e| DecideError::Unavailable(e.message))?;
                raw.push_str(&delta.text);
            }
            let mut raw = strip(&raw);
            let fenced = raw.strip_prefix("```").and_then(|r| r.strip_suffix("```"));
            if let Some(inner) = fenced {
                raw = strip(inner.strip_prefix("json").unwrap_or(inner));
            }
            let rows = serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v.get("answers").cloned())
                .ok_or_else(|| malformed("Decision reply is not a JSON answers object"))?;
            answers(questions, &rows, &self.name, start)
        })
    }
}
