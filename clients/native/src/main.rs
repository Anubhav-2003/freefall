//! `freefall --text "..."`: the client of this OS with the brain built in.
//! `freefall login`: sign in with ChatGPT, no API key.
//! `freefall serve`: the brain alone.
//! `freefall notes`: the per-app notes.

use freefall_client_core::transport::{Transport, set_built_in_brain};
use freefall_native::{BuiltIn, SERVE_USAGE, commands, login, models, serve};

fn built_in() -> Result<Box<dyn Transport>, String> {
    let mut models = models(|_| {})?;
    // `--yes` accepts who gets the screen unseen, so it must have been named.
    if !std::env::args().any(|a| a == "--yes") {
        login::use_chatgpt_plan(&mut models)?;
    }
    Ok(Box::new(BuiltIn::start(models)?))
}

#[cfg(target_os = "linux")]
use freefall_linux as client;
#[cfg(target_os = "macos")]
use freefall_macos as client;
#[cfg(windows)]
use freefall_windows as client;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => println!("freefall {} (native)", env!("CARGO_PKG_VERSION")),
        Some("login") => {
            if let Err(e) = login::run() {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        // The Mac app's Settings runs these, as it ran the Python brain's.
        Some("models") => std::process::exit(commands::plan_models()),
        Some("notes") => std::process::exit(commands::notes(&args[1..])),
        Some("speech-model") => std::process::exit(commands::speech_model(&args[1..])),
        Some("update") => {
            eprintln!("updates are off in this build of Freefall");
            std::process::exit(2);
        }
        Some("serve") => {
            if args[1..].iter().any(|a| a == "--help" || a == "-h") {
                println!("{SERVE_USAGE}");
                return;
            }
            // SAFETY: nothing has started a thread yet.
            let owner_token = unsafe { freefall_server::take_owner_token() };
            if let Err(e) = serve(&args[1..], owner_token) {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        _ => {
            set_built_in_brain(built_in);
            std::process::exit(client::main());
        }
    }
}
