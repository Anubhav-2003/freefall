//! Validation of questions and answers shared by the backends
//! (`decide/structured.py`).

use std::collections::HashSet;
use std::time::Instant;

use freefall_brain_api::{Answer, DecideError, Kind, Question};
use serde_json::Value;

pub(crate) fn malformed(why: &str) -> DecideError {
    DecideError::Malformed(why.into())
}

fn unavailable(why: &str) -> DecideError {
    DecideError::Unavailable(why.into())
}

/// Score levels; 0 means the default of 5.
pub(crate) fn levels(q: &Question) -> u32 {
    if q.levels == 0 { 5 } else { q.levels }
}

pub(crate) fn level_labels(q: &Question) -> Vec<String> {
    let n = levels(q);
    (0..n)
        .map(|i| format!("Level {i} on a scale from 0 to {}", n.saturating_sub(1)))
        .collect()
}

pub(crate) fn validate(questions: &[Question]) -> Result<(), DecideError> {
    let names: HashSet<&str> = questions.iter().map(|q| q.name).collect();
    if names.len() != questions.len() {
        return Err(unavailable("Duplicate question name"));
    }
    for q in questions {
        if q.name.is_empty() {
            return Err(unavailable("Invalid question"));
        }
        if q.kind == Kind::Choice {
            let distinct: HashSet<&String> = q.options.iter().collect();
            if q.options.len() < 2 || distinct.len() != q.options.len() {
                return Err(unavailable("Provide at least two distinct options"));
            }
        }
        if q.kind == Kind::Score && q.levels != 0 && !(2..=10).contains(&q.levels) {
            return Err(unavailable("Provide 2 to 10 score levels"));
        }
    }
    Ok(())
}

fn number(value: Option<&Value>, maximum: f64) -> Result<f64, DecideError> {
    value
        .and_then(Value::as_f64)
        .filter(|n| (0.0..=maximum).contains(n))
        .ok_or_else(|| malformed("Invalid decision value"))
}

pub(crate) fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Predicate => "predicate",
        Kind::Choice => "choice",
        Kind::Score => "score",
    }
}

pub(crate) fn answers(
    questions: &[Question],
    rows: &Value,
    backend: &str,
    start: Instant,
) -> Result<Vec<Answer>, DecideError> {
    let rows = rows
        .as_array()
        .ok_or_else(|| malformed("Decision answers must be a list"))?;
    let mut names = HashSet::new();
    for row in rows {
        let name = row
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("Invalid decision answer"))?;
        names.insert(name);
    }
    let wanted: HashSet<&str> = questions.iter().map(|q| q.name).collect();
    if rows.len() != questions.len() || names != wanted {
        return Err(malformed("Incomplete or duplicate decision answers"));
    }
    let latency_ms = start.elapsed().as_secs_f64() * 1000.0;
    let mut out = Vec::with_capacity(questions.len());
    for q in questions {
        let row = rows
            .iter()
            .find(|r| r.get("name").and_then(Value::as_str) == Some(q.name))
            .ok_or_else(|| malformed("Incomplete or duplicate decision answers"))?;
        if row.get("type").is_some_and(|t| t.as_str() != Some(kind_name(q.kind))) {
            return Err(DecideError::Malformed(format!("Refusal or wrong type for {}", q.name)));
        }
        let mut a = Answer {
            name: q.name.into(),
            latency_ms,
            backend: backend.into(),
            ..Answer::default()
        };
        match q.kind {
            Kind::Predicate => a.probability = Some(number(row.get("probability"), 1.0)?),
            Kind::Choice => {
                let choice = row
                    .get("choice")
                    .and_then(Value::as_str)
                    .filter(|c| q.options.iter().any(|o| o == c))
                    .ok_or_else(|| malformed("Unknown choice"))?;
                a.choice = Some(choice.into());
            }
            Kind::Score => a.score = Some(number(row.get("score"), f64::from(levels(q) - 1))?),
        }
        match row.get("probabilities") {
            None | Some(Value::Null) => {}
            Some(probs) => {
                let pairs: Vec<(String, &Value)> = match probs {
                    Value::Array(list) => list
                        .iter()
                        .map(|p| Some((crate::http::plain(p.get("value")?), p.get("probability")?)))
                        .collect::<Option<_>>()
                        .ok_or_else(|| malformed("Invalid probabilities"))?,
                    Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), v)).collect(),
                    _ => return Err(malformed("Invalid probabilities")),
                };
                if q.kind == Kind::Choice {
                    let keys: HashSet<&str> = pairs.iter().map(|p| p.0.as_str()).collect();
                    let options: HashSet<&str> = q.options.iter().map(String::as_str).collect();
                    if keys != options {
                        return Err(malformed("Invalid choice probabilities"));
                    }
                }
                for (_, v) in pairs {
                    number(Some(v), 1.0)?;
                }
            }
        }
        if let Some(c) = row.get("confidence").filter(|c| !c.is_null()) {
            number(Some(c), 1.0)?;
        }
        out.push(a);
    }
    Ok(out)
}
