//! The native brain with the scripted fake model, for client tests: the CLI
//! of `clients/scripts/fake_brain.py`. Listens on a free loopback port, prints
//! `PORT <n>`, and serves until stdin closes.
//!
//!     cargo run -p freefall-server --example fake_brain -- --data-dir .scratch/fake-brain

use std::collections::BTreeMap;
use std::io::{Read, Write};

use freefall_server::{Config, Hub, serve_listener, take_owner_token};

fn main() {
    // SAFETY: nothing else runs yet.
    let token = unsafe { take_owner_token() };
    let (mut provider, mut data_dir) = ("fake:demo".to_string(), None);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--provider", Some(v)) => provider = v,
            ("--data-dir", Some(v)) => data_dir = Some(v.into()),
            _ => panic!("usage: fake_brain --data-dir DIR [--provider SPEC]"),
        }
    }
    let mut providers = freefall_providers::Config::default();
    // Only the fake model's own switches: no key or setting of this computer.
    providers.env = std::env::vars()
        .filter(|(name, _)| name.starts_with("FREEFALL_FAKE_"))
        .collect::<BTreeMap<_, _>>();
    providers.provider = provider;
    providers.decider = "fake".into();
    let mut cfg = Config::new(providers);
    cfg.stt = "fake:search".into();
    cfg.data_dir = Some(data_dir.expect("--data-dir is required"));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        println!("PORT {}", listener.local_addr().expect("the port").port());
        std::io::stdout().flush().expect("stdout");
        let (closed, stdin) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            let _ = std::io::stdin().read_to_end(&mut Vec::new());
            drop(closed);
        });
        tokio::select! {
            served = serve_listener(listener, Hub::new(cfg, token)) => served.expect("serve"),
            _ = stdin => {}
        }
    });
}
