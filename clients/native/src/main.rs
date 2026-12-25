//! `freefall --text "..."`: the client of this OS with the brain built in.
//! `freefall serve`: the brain alone.

use freefall_client_core::transport::{Transport, set_built_in_brain};
use freefall_native::{BuiltIn, SERVE_USAGE, models, serve};

fn built_in() -> Result<Box<dyn Transport>, String> {
    Ok(Box::new(BuiltIn::start(models(|_| {})?)?))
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
