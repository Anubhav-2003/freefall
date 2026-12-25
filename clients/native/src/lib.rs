//! Freefall as one native binary: the brain runs on a thread of the client's
//! own process and the two pass protocol messages in memory. No Python, no
//! second process, no socket.

pub mod login;

use std::sync::mpsc;
use std::time::Duration;

use freefall_client_core::transport::{Incoming, Transport};
use freefall_providers::Config as Models;
use freefall_server::{Config, Hub, Message};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc as aio;
use tokio::task::LocalSet;

/// Messages waiting for the brain before the client's send blocks: a few
/// frames, so a slow brain holds the capture back instead of filling memory.
const TO_BRAIN: usize = 16;

fn runtime() -> Result<Runtime, String> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the brain: {e}"))
}

/// The user's settings, from their config file and environment.
pub fn models(change: impl FnOnce(&mut Models)) -> Result<Models, String> {
    let mut models = Models::from_env().map_err(|e| e.to_string())?;
    change(&mut models);
    only_named_hosted(&mut models);
    Ok(models)
}

/// The safety check sees the screen and speech-to-text hears the user. Each
/// uses a hosted service only when the user named one, never because a key or
/// a default happens to allow it (`serve --only-named-hosted` of the Python
/// brain).
fn only_named_hosted(m: &mut Models) {
    if !m.named.contains("decider") && !m.is_local(true, &m.decider) {
        m.decider = "local".into();
    }
    if !m.named.contains("stt") && !m.stt_is_local(&m.stt) {
        m.stt = "off".into();
    }
}

/// The client's end of the brain in this process.
pub struct BuiltIn {
    to_brain: aio::Sender<Message>,
    from_brain: mpsc::Receiver<Incoming>,
}

impl BuiltIn {
    /// Start a brain on its own thread. It ends when this is dropped.
    pub fn start(models: Models) -> Result<BuiltIn, String> {
        let (to_brain, brain_rx) = aio::channel(TO_BRAIN);
        let (client_tx, from_brain) = mpsc::channel();
        let rt = runtime()?;
        std::thread::Builder::new()
            .name("freefall-brain".into())
            .spawn(move || {
                LocalSet::new().block_on(&rt, async move {
                    let (brain_tx, mut out) = aio::unbounded_channel();
                    let hub = Hub::new(Config::new(models), None);
                    let forward = async {
                        while let Some(m) = out.recv().await {
                            if let Message::Text(text) = m
                                && client_tx.send(Incoming::Text(text)).is_err()
                            {
                                break;
                            }
                        }
                    };
                    let (result, ()) = tokio::join!(hub.session(brain_rx, brain_tx), forward);
                    if let Err(refused) = result {
                        eprintln!("brain: {}", refused.0);
                    }
                    let _ = client_tx.send(Incoming::Closed);
                });
            })
            .map_err(|e| format!("cannot start the brain: {e}"))?;
        Ok(BuiltIn { to_brain, from_brain })
    }

    fn send(&self, m: Message) -> Result<(), String> {
        self.to_brain
            .blocking_send(m)
            .map_err(|_| "the brain has stopped".into())
    }
}

impl Transport for BuiltIn {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.send(Message::Text(text))
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.send(Message::binary(&bytes).ok_or("a media frame without its header")?)
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        match self.from_brain.recv_timeout(timeout) {
            Ok(m) => Ok(Some(m)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Some(Incoming::Closed)),
        }
    }
}

/// `freefall serve`: the brain alone, for the clients that connect to one.
/// `owner_token`: with one, only the app that holds it gets a session.
pub fn serve(args: &[String], owner_token: Option<String>) -> Result<(), String> {
    let (mut port, mut provider, mut decider) = (8765u16, None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--port" => port = value()?.parse().map_err(|_| "--port must be a number up to 65535")?,
            "--provider" => provider = Some(value()?),
            "--decider" => decider = Some(value()?),
            other => return Err(format!("unknown argument {other}\n{SERVE_USAGE}")),
        }
    }
    let models = models(|m| {
        if let Some(p) = provider {
            m.provider = p;
        }
        if let Some(d) = decider {
            m.named.insert("decider".into());
            m.decider = d;
        }
    })?;
    let rt = runtime()?;
    LocalSet::new().block_on(&rt, async move {
        let hub = Hub::new(Config::new(models), owner_token);
        eprintln!("Freefall brain on ws://127.0.0.1:{port}/v1/session (Ctrl+C stops it)");
        freefall_server::serve(([127, 0, 0, 1], port).into(), hub)
            .await
            .map_err(|e| format!("cannot listen on port {port}: {e}"))
    })
}

pub const SERVE_USAGE: &str = "usage: freefall serve [--port N] [--provider VENDOR:MODEL] [--decider SPEC]";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hosted_safety_check_must_be_named() {
        let mut m = Models::default();
        assert_ne!(m.decider, "local", "the default is hosted");
        only_named_hosted(&mut m);
        assert_eq!(m.decider, "local");
        assert_eq!(m.stt, "off");

        let mut m = Models::default();
        m.named.insert("decider".into());
        let named = m.decider.clone();
        only_named_hosted(&mut m);
        assert_eq!(m.decider, named);
    }

    #[test]
    fn serve_refuses_bad_arguments() {
        let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(serve(&s(&["--port", "70000"]), None).unwrap_err().contains("--port"));
        assert!(serve(&s(&["--port"]), None).unwrap_err().contains("needs a value"));
        assert!(
            serve(&s(&["--host", "0.0.0.0"]), None)
                .unwrap_err()
                .contains("unknown argument")
        );
    }

    /// A whole dry run in memory: the scripted model, the client's fake
    /// screen and input, no socket.
    #[test]
    fn the_demo_task_runs_end_to_end_in_process() {
        use freefall_client_core::runner::{RunHooks, parse_args, run_with_output};
        use freefall_client_core::{fakes, transport};
        transport::set_built_in_brain(|| {
            let mut m = Models::default();
            m.provider = "fake:demo".into();
            m.decider = "local".into();
            Ok(Box::new(BuiltIn::start(m)?))
        });
        let a = parse_args(&["--fake".into(), "--text".into(), "show me a dry run".into()]).unwrap();
        assert_eq!(a.brain, transport::BUILT_IN);
        let mut lines = Vec::new();
        let result = run_with_output(
            "freefall-macos/0.3",
            &a,
            fakes::backends(None).0,
            RunHooks::fake(),
            |l| lines.push(l),
        );
        assert_eq!(result, Ok(()), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("brain: built in")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("ok=true")), "{lines:#?}");
    }
}
