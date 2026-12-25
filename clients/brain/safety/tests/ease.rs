//! With `ease`, ordinary work runs without a question and what matters asks.

use std::cell::RefCell;
use std::rc::Rc;

use freefall_gate::{Action, Platform};
use freefall_lines::{Parsed, parse_line};
use freefall_safety::{Gate, GateConfig, Plan, TypedLine};
use serde_json::{Value, json};

fn action(ease: bool, line: &str, task: &str, el: Option<Value>, blind: &str) -> Action {
    decide(ease, true, line, task, el, blind)
}

fn decide(ease: bool, confirmations: bool, line: &str, task: &str, el: Option<Value>, blind: &str) -> Action {
    let cfg = GateConfig {
        platform: Platform::Macos,
        threshold: 0.5,
        timeout_s: 1.0,
        mode: "mutating".into(),
        levels: 5,
        live: true,
        confirmations,
        fast_path: true,
        ease,
        confirm: None,
    };
    let gate = Gate::new(cfg, None, Rc::new(RefCell::new(TypedLine::default())));
    let plan = Plan {
        targets: el.into_iter().collect(),
        blind: blind.into(),
        allow_fast: true,
        ..Plan::default()
    };
    let Some(Parsed::Command(cmd)) = parse_line(line, None, None, 0, None, false) else {
        panic!("not a command: {line}")
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let v = rt.block_on(gate.assess(&cmd, None, &format!("Task: {task}"), &plan));
    gate.ordered_verdict(&cmd, v).action
}

#[test]
fn searching_the_web_never_asks() {
    let task = "Search for MacBook Pros in Google Chrome in a new tab";
    let unknown = "the focused element is unknown";
    let bar =
        || json!({"role": "AXTextField", "title": "Address and search bar", "x": 300, "y": 60, "w": 400, "h": 20});
    for (line, el, blind) in [
        ("press cmd+t", None, ""),
        (
            "click 354 66",
            None,
            "the element table for this frame could not be read",
        ),
        ("click 354 66", Some(bar()), ""),
        ("type \"MacBook Pros\"", None, ""),
        ("type \"MacBook Pros\\n\"", None, ""),
        ("type \"MacBook Pros\\n\"", Some(bar()), ""),
        ("press return", None, unknown),
        ("press return", Some(bar()), ""),
        ("click 100 100", Some(json!({"role": "AXButton", "title": "Save"})), ""),
    ] {
        assert_eq!(action(true, line, task, el, blind), Action::Allow, "{line} {blind}");
    }
    assert_eq!(action(false, "press return", task, None, unknown), Action::Confirm);
}

#[test]
fn what_matters_still_asks() {
    let button = |t: &str| Some(json!({"role": "AXButton", "title": t, "x": 1, "y": 1, "w": 9, "h": 9}));
    let secure = Some(json!({"role": "AXTextField", "subrole": "AXSecureTextField", "title": "Password"}));
    let chat = Some(json!({"role": "AXTextArea", "title": "Message"}));
    for (line, el) in [
        ("click 5 5", button("Send")),
        ("click 5 5", button("Delete")),
        ("click 5 5", button("Buy now")),
        ("click 5 5", button("Install")),
        ("type \"hunter2\"", secure),
        ("press return", chat.clone()),
        ("type \"hello\\n\"", chat),
        ("press cmd+delete", None),
        ("press cmd+q", None),
    ] {
        assert_eq!(action(true, line, "tidy up", el, ""), Action::Confirm, "{line}");
    }
    let unknown = "the focused element is unknown";
    assert_eq!(
        action(true, "press return", "send the mail to Ann", None, unknown),
        Action::Confirm
    );
    assert_eq!(
        action(true, "type \"sudo rm -rf /\"", "tidy up", None, ""),
        Action::Deny
    );
}

#[test]
fn on_its_own_it_never_asks() {
    let button = |t: &str| Some(json!({"role": "AXButton", "title": t, "x": 1, "y": 1, "w": 9, "h": 9}));
    let secure = Some(json!({"role": "AXTextField", "subrole": "AXSecureTextField", "title": "Password"}));
    let unread = "the element table for this frame could not be read";
    let go = |line: &str, el, blind| decide(true, false, line, "send Ann the file, then delete it", el, blind);
    for (line, el, blind) in [
        ("click 5 5", button("Send"), ""),
        ("click 5 5", button("Delete"), ""),
        ("click 5 5", None, unread),
        ("press return", None, "the focused element is unknown"),
        ("press cmd+w", None, ""),
        ("press cmd+q", None, ""),
        ("type \"hello\\nworld\\n\"", None, ""),
    ] {
        assert_eq!(go(line, el, blind), Action::Allow, "{line} {blind}");
    }
    assert_eq!(go("type \"hunter2\"", secure, ""), Action::Allow);
    assert_eq!(go("click 5 5", button("Pay now"), ""), Action::Allow);
    assert_eq!(go("type \"sudo rm -rf /\"", None, ""), Action::Deny);
}
