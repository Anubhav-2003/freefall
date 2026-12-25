//! The offline decider and redaction against the Python code
//! (`gen_local_parity.py` writes the fixture).

use freefall_brain_api::{Kind, Question};
use freefall_providers::decide::local::{
    LocalDecider, backs_out, imperative, normalize, risk_level, risky, without_negations,
};
use freefall_providers::{Config, redact};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("local_parity.json")).unwrap()
}

#[test]
fn local_decider_matches_python() {
    let fx = fixture();
    let cases = fx["local"].as_array().unwrap();
    assert!(cases.len() >= 500);
    for c in cases {
        let t = c["text"].as_str().unwrap();
        assert_eq!(normalize(t), c["normalize"].as_str().unwrap(), "normalize {t:?}");
        assert_eq!(risky(t, true), c["risky"], "risky {t:?}");
        assert_eq!(risky(t, false), c["risky_plain"], "risky_plain {t:?}");
        assert_eq!(
            without_negations(t),
            c["negations"].as_str().unwrap(),
            "negations {t:?}"
        );
        assert_eq!(imperative(t), c["imperative"], "imperative {t:?}");
        assert_eq!(backs_out(t), c["backs_out"], "backs_out {t:?}");
        for (i, levels) in [2, 3, 5, 10].into_iter().enumerate() {
            assert_eq!(
                risk_level(t, levels),
                c["risk"][i].as_f64().unwrap(),
                "risk {levels} {t:?}"
            );
        }
    }
    for c in fx["choices"].as_array().unwrap() {
        let q = Question {
            name: "target",
            kind: Kind::Choice,
            instructions: "",
            options: c["options"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| o.as_str().unwrap().into())
                .collect(),
            levels: 0,
        };
        let a = LocalDecider.answer(std::slice::from_ref(&q), c["text"].as_str().unwrap());
        assert_eq!(a[0].choice.as_deref(), c["choice"].as_str(), "{c}");
    }
}

#[test]
fn redact_matches_python() {
    let fx = fixture();
    let mut cfg = Config::default();
    for (k, v) in fx["env"].as_object().unwrap() {
        cfg.set_env(k, v.as_str().unwrap());
    }
    for c in fx["redact"].as_array().unwrap() {
        let t = c["text"].as_str().unwrap();
        assert_eq!(redact::redact(t, &cfg), c["redact"].as_str().unwrap(), "redact {t:?}");
        assert_eq!(
            redact::redact_provider_text(t, &cfg),
            c["provider"].as_str().unwrap(),
            "provider {t:?}"
        );
        assert_eq!(redact::scrub_long_tokens(t), c["long"].as_str().unwrap(), "long {t:?}");
    }
}
