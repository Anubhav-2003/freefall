//! Differential test: this gate against the Python gate's answers.
//! `tests/fixtures/safety_cases.json` is written by
//! `clients/scripts/safety_fixture.py`. Any difference fails.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use freefall_brain_api::{Answer, BoxFuture, DecideError, Decider, Frame, Question, questions};
use freefall_gate::Platform;
use freefall_lines::Command;
use freefall_safety::*;
use serde_json::{Map, Value, json};

fn fixture() -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/safety_cases.json");
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

struct Pool<'a>(&'a [Value]);

impl<'a> Pool<'a> {
    fn get(&self, i: &Value) -> &'a Value {
        &self.0[i.as_u64().unwrap() as usize]
    }
    fn list(&self, v: &Value) -> Vec<Value> {
        v.as_array().unwrap().iter().map(|i| self.get(i).clone()).collect()
    }
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|s| text(s).to_string()).collect()
}

struct Scripted {
    spec: Value,
    text_only: bool,
    asked: RefCell<Vec<Value>>,
}

impl Decider for Scripted {
    fn name(&self) -> &str {
        "scripted"
    }
    fn text_only(&self) -> bool {
        self.text_only
    }
    fn decide<'a>(
        &'a self,
        asked: &'a [Question],
        question_text: &'a str,
        images: &'a [Arc<Frame>],
    ) -> BoxFuture<'a, Result<Vec<Answer>, DecideError>> {
        assert_eq!(asked[0].instructions, questions::risk().instructions);
        self.asked
            .borrow_mut()
            .push(json!([question_text, asked[0].levels, images.len()]));
        let answer = |name: &str, score| Answer {
            name: name.into(),
            score,
            ..Answer::default()
        };
        Box::pin(async move {
            let score = match self.spec.as_str() {
                Some("malformed") => return Err(DecideError::Malformed("no".into())),
                Some("unavailable") => return Err(DecideError::Unavailable("RuntimeError".into())),
                Some("timeout") => return std::future::pending().await,
                Some("empty") => return Ok(vec![]),
                Some("other") => return Ok(vec![answer("step_done", Some(0.0))]),
                Some(s) => Some(s.parse::<f64>().unwrap()),
                None => self.spec.as_f64(),
            };
            Ok(vec![answer("step_done", Some(4.0)), answer("risk", score)])
        })
    }
}

type Asked = Rc<RefCell<Vec<String>>>;

fn gate(c: &Value, spec: &Value) -> (Rc<Gate>, Option<Rc<Scripted>>, Asked) {
    let flag = |k: &str| c[k].as_bool().unwrap();
    let asked: Asked = Asked::default();
    let reply = c["answer"].clone();
    let confirm: Option<Confirm> = (!reply.is_null()).then(|| {
        let asked = asked.clone();
        Rc::new(move |_: Command, v: Verdict| -> BoxFuture<'static, bool> {
            asked.borrow_mut().push(v.reason);
            // "raise": the callback reports a failure as no.
            let ok = reply == Value::Bool(true);
            Box::pin(async move { ok })
        }) as Confirm
    });
    let decider = (spec != "none").then(|| {
        Rc::new(Scripted {
            spec: spec.clone(),
            text_only: flag("text_only"),
            asked: RefCell::default(),
        })
    });
    let cfg = GateConfig {
        platform: Platform::parse(text(&c["platform"])).unwrap(),
        threshold: c["threshold"].as_f64().unwrap(),
        timeout_s: if spec == "timeout" { 0.001 } else { 5.0 },
        mode: text(&c["mode"]).into(),
        levels: c["levels"].as_u64().unwrap() as u32,
        live: flag("live"),
        confirmations: flag("confirmations"),
        fast_path: flag("fast_path"),
        ease: false,
        confirm,
    };
    let gate = Gate::new(cfg, decider.clone().map(|d| d as Rc<dyn Decider>), Default::default());
    gate.untasked.set(flag("untasked"));
    (gate, decider, asked)
}

fn command(pool: &Pool, v: &Value) -> Command {
    let mut args: Map<String, Value> = v["args"].as_object().unwrap().clone();
    if let Some(element) = args.get_mut("element") {
        *element = pool.get(element).clone();
    }
    Command::new(text(&v["verb"]), args, text(&v["raw"]), 0)
}

/// A plan as the fixture writes it: only what is not the default.
fn plan(pool: &Pool, v: &Value) -> Plan {
    let list = |k: &str| v.get(k).map(|l| pool.list(l)).unwrap_or_default();
    Plan {
        under: v.get("under").map_or("", text).into(),
        targets: list("targets"),
        held: v.get("held").map(strings).unwrap_or_default(),
        allow_fast: v.get("allow_fast").is_none_or(|b| b == true),
        app: v.get("app").and_then(Value::as_str).map(str::to_string),
        screen: list("screen"),
        blind: v.get("blind").map_or("", text).into(),
    }
}

fn outcome(v: &Verdict) -> Value {
    json!([
        v.action.as_str(),
        v.reason,
        v.risk,
        v.backend,
        v.fast,
        v.force,
        v.confirmed,
        v.decision_ms.is_some()
    ])
}

/// Equal verdicts; the risk may differ in the last bit of its JSON form.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => (x.as_f64().unwrap() - y.as_f64().unwrap()).abs() < 1e-12,
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y)),
        _ => a == b,
    }
}

async fn run_case(pool: &Pool<'_>, case: &Value) -> Result<(), String> {
    let c = pool.get(&case[0]);
    let spec = pool.get(&case[1]);
    let seed = pool.get(&case[2]);
    let (gate, decider, asked) = gate(c, spec);
    if let Some(held) = seed.get("held") {
        gate.held.borrow_mut().extend(strings(held));
    }
    if let Some(line) = seed.get("line") {
        gate.line.borrow_mut().text = text(line).into();
        gate.line.borrow_mut().overflow = seed.get("overflow").is_some_and(|v| v == true);
    }
    let steps: Vec<(Command, Plan, &str, &Value)> = case[4]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                command(pool, pool.get(&s[0])),
                plan(pool, pool.get(&s[1])),
                text(pool.get(&s[2])),
                pool.get(&s[3]),
            )
        })
        .collect();
    let mut assessed = vec![];
    if case[3] == true {
        for (cmd, p, ctx, _) in &steps {
            assessed.push(gate.assess(cmd, None, ctx, p).await);
        }
    }
    for (i, (cmd, p, ctx, want)) in steps.iter().enumerate() {
        let v = match assessed.get(i) {
            Some(v) => v.clone(),
            None => gate.assess(cmd, None, ctx, p).await,
        };
        let first = outcome(&v);
        let before = asked.borrow().len();
        let last = outcome(&gate.finalize(cmd, v).await);
        let line = gate.line.borrow();
        let got = json!([
            first,
            last,
            line.text,
            line.overflow,
            gate.held.borrow().iter().collect::<Vec<_>>(),
            asked.borrow()[before..].to_vec(),
        ]);
        let mut want = Value::clone(want);
        if want[1].is_null() {
            want[1] = want[0].clone();
        }
        for i in 0..3 {
            want[i] = pool.get(&want[i]).clone();
        }
        if !same(&got, &want) {
            return Err(format!(
                "step {i} {:?}\n  cfg {c}\n  spec {spec} seed {seed}\n  args {}\n  plan {p:?}\n  ctx {ctx:?}\n  got  {got}\n  want {want}",
                cmd.raw,
                Value::Object(cmd.args.clone()),
            ));
        }
    }
    let got: Vec<Value> = decider.map(|d| d.asked.borrow().clone()).unwrap_or_default();
    let want: Vec<Value> = pool
        .get(&case[5])
        .as_array()
        .unwrap()
        .iter()
        .map(|q| json!([pool.get(&q[0]), q[1], q[2]]))
        .collect();
    if got != want {
        return Err(format!("questions differ\n  got  {got:?}\n  want {want:?}"));
    }
    Ok(())
}

fn report(what: &str, total: usize, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{what}: {} of {total} differ\n{}",
        failures.len(),
        failures.iter().take(12).cloned().collect::<Vec<_>>().join("\n")
    );
    println!("{what}: {total} cases agree");
}

#[test]
fn verdicts_match_python() {
    let f = fixture();
    let pool = Pool(f["pool"].as_array().unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    for (group, cases) in f["cases"].as_object().unwrap() {
        let cases = cases.as_array().unwrap();
        let mut failures = vec![];
        for case in cases {
            if let Err(e) = runtime.block_on(run_case(&pool, case)) {
                failures.push(e);
            }
        }
        report(group, cases.len(), &failures);
    }
}

#[test]
fn name_helpers_match_python() {
    let f = fixture();
    let cases = f["helpers"].as_array().unwrap();
    let mut failures = vec![];
    for case in cases {
        let t = text(&case[0]);
        let el = json!({"role": "AXTextField", "title": t});
        let flags = [
            risky(t),
            fast_name_ok(t),
            sensitive(t),
            fast_name_ok(t) && fast_field(&el),
        ];
        let flags: u64 = flags.iter().enumerate().map(|(i, &f)| u64::from(f) << i).sum();
        let mut read = readings(t).to_vec();
        if read.iter().all(|r| *r == read[0]) {
            read.truncate(1);
        }
        // The offline score, through a gate whose decider is down.
        let got = json!([t, always_ask_category(t), flags, offline_level(t), split_name(t), read]);
        if got != *case {
            failures.push(format!("got  {got}\nwant {case}"));
        }
    }
    report("helpers", cases.len(), &failures);
}

fn offline_level(t: &str) -> u64 {
    let cfg = GateConfig {
        platform: Platform::Macos,
        threshold: 2.0,
        timeout_s: 1.0,
        mode: "mutating".into(),
        levels: 5,
        live: false,
        confirmations: true,
        fast_path: false,
        ease: false,
        confirm: None,
    };
    let gate = Gate::new(cfg, None, Default::default());
    // Space keeps the whole question, context included, in the offline text;
    // the line itself holds no risk word.
    let cmd = Command::new(
        "press",
        json!({"keys": ["space"]}).as_object().unwrap().clone(),
        "press space",
        0,
    );
    let plan = Plan::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let v = runtime.block_on(gate.assess(&cmd, None, t, &plan));
    match v.risk {
        Some(r) => (r * 4.0).round() as u64,
        None => u64::MAX,
    }
}

#[test]
fn element_helpers_match_python() {
    let f = fixture();
    let pool = Pool(f["pool"].as_array().unwrap());
    let cases = f["elements"].as_array().unwrap();
    let mut failures = vec![];
    for case in cases {
        let e = pool.get(&case[0]);
        let screen = pool.list(&case[1]);
        let (ctx, app, weak) = (text(&case[2]), case[3].as_str(), case[4] == true);
        let got = json!([
            always_ask_target(e, &screen, ctx, weak),
            return_may_send(e, app),
            editor_text_area(e, app),
            secure_field(e),
            text_field(e),
            fast_field(e),
            element_describe(e),
            element_names(e),
            search_or_address_field(e),
        ]);
        if got != case[5] {
            failures.push(format!(
                "{e} screen {screen:?} ctx {ctx:?} app {app:?} weak {weak}\n  got  {got}\n  want {}",
                case[5]
            ));
        }
    }
    report("elements", cases.len(), &failures);
}

/// Every code point reads as in Python (normalize, marks, lookalikes).
#[test]
fn every_code_point_reads_like_python() {
    let f = fixture();
    let mut all = String::new();
    for c in (0..0x11_0000).filter_map(char::from_u32) {
        all.push_str(&readings(&format!("a{c}b")).join("\0"));
        all.push('\n');
    }
    assert_eq!(sha256(all.as_bytes()), text(&f["unicode"]));
}

fn sha256(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend((data.len() as u64 * 8).to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, b) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let [a, b, c, d, e, f, g, hh] = v;
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            v = [
                t1.wrapping_add(s0).wrapping_add(maj),
                a,
                b,
                c,
                d.wrapping_add(t1),
                e,
                f,
                g,
            ];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}
