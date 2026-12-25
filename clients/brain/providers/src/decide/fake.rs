//! Scripted decider for tests (`decide/fake.py`).

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{Answer, BoxFuture, DecideError, Decider, Frame, Kind, Question};
use serde_json::{Map, Value};

use crate::config::{Config, ConfigError};

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub questions: Vec<&'static str>,
    pub text: String,
    pub images: usize,
}

#[derive(Default)]
pub struct FakeDecider {
    /// name -> probability (predicate), option (choice) or score.
    pub answers: Map<String, Value>,
    pub delay: Duration,
    pub calls: RefCell<Vec<Call>>,
}

impl FakeDecider {
    /// `FREEFALL_FAKE_ANSWERS` and `FREEFALL_FAKE_DECIDE_MS`.
    pub fn from_config(cfg: &Config) -> Result<FakeDecider, ConfigError> {
        let var = |n: &str| cfg.env.get(n).map(String::as_str).filter(|v| !v.is_empty());
        let answers = match var("FREEFALL_FAKE_ANSWERS") {
            Some(v) => serde_json::from_str(v)
                .map_err(|_| ConfigError::Invalid("FREEFALL_FAKE_ANSWERS is not a JSON object".into()))?,
            None => Map::new(),
        };
        let ms: f64 = var("FREEFALL_FAKE_DECIDE_MS")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0.0);
        Ok(FakeDecider {
            answers,
            delay: Duration::try_from_secs_f64(ms / 1000.0).unwrap_or_default(),
            calls: RefCell::default(),
        })
    }
}

impl Decider for FakeDecider {
    fn name(&self) -> &str {
        "fake"
    }

    fn decide<'a>(
        &'a self,
        questions: &'a [Question],
        text: &'a str,
        images: &'a [Arc<Frame>],
    ) -> BoxFuture<'a, Result<Vec<Answer>, DecideError>> {
        Box::pin(async move {
            self.calls.borrow_mut().push(Call {
                questions: questions.iter().map(|q| q.name).collect(),
                text: text.into(),
                images: images.len(),
            });
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            Ok(questions
                .iter()
                .map(|q| {
                    let v = self.answers.get(q.name).filter(|v| !v.is_null());
                    let mut a = Answer {
                        name: q.name.into(),
                        backend: "fake".into(),
                        ..Answer::default()
                    };
                    match q.kind {
                        Kind::Predicate => a.probability = Some(v.and_then(Value::as_f64).unwrap_or(0.5)),
                        Kind::Choice => {
                            a.choice = v
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| q.options.first().cloned());
                        }
                        Kind::Score => a.score = Some(v.and_then(Value::as_f64).unwrap_or(0.0)),
                    }
                    a
                })
                .collect())
        })
    }
}
