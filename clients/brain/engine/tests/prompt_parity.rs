//! Every system prompt of the option matrix, and the turn contexts, byte for
//! byte as Python writes them (fixture: clients/scripts/engine_fixture.py).

use freefall_brain_api::{Frame, Space};
use freefall_engine::prompt::{Context, PromptOptions, build_context, system_prompt};
use freefall_gate::Platform;
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("prompts.json")).unwrap()
}
fn flag(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}
fn list(v: &Value) -> Vec<String> {
    let a = v.as_array().map(Vec::as_slice).unwrap_or_default();
    a.iter().map(|s| s.as_str().unwrap().to_string()).collect()
}
fn space(v: &Value) -> Space {
    if text(v, "space") == "norm1000" {
        Space::Norm1000
    } else {
        Space::Pixels
    }
}
fn fnv(s: &str) -> String {
    let h = s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    format!("{h:016x}")
}

#[test]
fn system_prompts_match_python() {
    let f = fixture();
    let cases = f["prompts"].as_array().unwrap();
    assert!(cases.len() > 2000);
    for c in cases {
        let prompt = system_prompt(&PromptOptions {
            space: space(c),
            pointer: flag(c, "pointer"),
            elements: flag(c, "elements"),
            guide: flag(c, "guide"),
            platform: Platform::parse(text(c, "platform")).unwrap(),
            language: text(c, "language"),
            app_client: flag(c, "app_client"),
            draw: flag(c, "draw"),
            draw_visible: flag(c, "draw_visible"),
        });
        // The one passage Python's prompt does not have.
        let prompt = prompt.replace(freefall_engine::prompt_text::MEDIA_NOTE, "");
        assert_eq!(prompt.chars().count() as u64, c["len"].as_u64().unwrap(), "{c}");
        assert_eq!(fnv(&prompt), text(c, "hash"), "{c}");
    }
}

#[test]
fn contexts_match_python() {
    let frame = Frame {
        width: 1280,
        height: 831,
        t: 12.345,
        seq: 7,
        ..Frame::default()
    };
    for case in fixture()["contexts"].as_array().unwrap() {
        let a = &case["args"];
        let hints = list(&a["hints"]);
        let notes = a.get("app_notes").map(|n| (n[0].as_str().unwrap(), list(&n[1])));
        let context = build_context(
            &Context {
                task: text(a, "task"),
                turn: a["turn"].as_u64().unwrap() as u32,
                max_turns: a["max_turns"].as_u64().unwrap() as u32,
                held: text(a, "held"),
                confirmed: &list(&a["confirmed"]),
                confirmed_names: flag(a, "confirmed_names"),
                feedback: &list(&a["feedback"]),
                tasks_summary: text(a, "tasks_summary"),
                notes: &list(&a["notes"]),
                transcript: &list(&a["transcript"]),
                hints: &hints.iter().map(String::as_str).collect::<Vec<_>>(),
                dry_run: flag(a, "dry_run"),
                space: space(a),
                elements: &list(&a["elements"]),
                elements_truncated: flag(a, "elements_truncated"),
                guide: flag(a, "guide"),
                app_notes: notes.as_ref().map(|(app, lines)| (*app, &lines[..])),
            },
            &frame,
        );
        assert_eq!(context, text(case, "text"));
    }
}
