//! What the offline checks cost: first use, later uses and memory.
//!     cargo run --release -p freefall-safety --example bench
use std::hint::black_box;
use std::time::Instant;

use freefall_gate::{Platform, rules::Rules};
use freefall_safety::{always_ask_category, always_ask_target, risky, sensitive};

/// Resident memory in MB (macOS and Linux).
fn resident() -> f64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok()?.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
        / 1024.0
}

fn main() {
    let el = serde_json::json!({"role": "AXButton", "title": "Delete account"});
    let rules = Rules::new(Platform::host());
    for (kind, text) in [
        ("ascii", "Save the changes to the file"),
        ("accents", "Guardar la sesión de José"),
    ] {
        let checks: [(&str, &dyn Fn()); 5] = [
            ("typed text", &|| {
                black_box(rules.text_rules(text));
            }),
            ("risky", &|| {
                black_box(risky(text));
            }),
            ("sensitive", &|| {
                black_box(sensitive(text));
            }),
            ("always asks", &|| {
                black_box(always_ask_category(text));
            }),
            ("target", &|| {
                black_box(always_ask_target(&el, &[], text, false));
            }),
        ];
        for (name, check) in checks {
            let before = resident();
            let t = Instant::now();
            check();
            let first = t.elapsed().as_secs_f64() * 1e3;
            let grown = resident() - before;
            let t = Instant::now();
            for _ in 0..200 {
                check();
            }
            let each = t.elapsed().as_secs_f64() * 1e6 / 200.0;
            println!("{kind:8} {name:12} first {first:8.2} ms {grown:+6.1} MB, then {each:7.1} us");
        }
    }
    println!("resident {:.1} MB", resident());
}
