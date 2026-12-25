//! Freefall as one native binary: the brain runs on a thread of the client's
//! own process and the two pass protocol messages in memory. No Python, no
//! second process, no socket.

pub mod commands;
pub mod login;

use std::net::{IpAddr, SocketAddr};
use std::sync::mpsc;
use std::time::Duration;

use freefall_client_core::transport::{Incoming, Transport};
use freefall_providers::{Config as Models, normalize_language, split_spec};
use freefall_server::{Config, Hub, Message};
use tokio::net::TcpListener;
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
        // A ChatGPT plan that already sees the screen hears the user too: the
        // same company, the same sign-in, no key.
        let plan = matches!(split_spec(&m.provider).0.as_str(), "chatgpt" | "codex" | "gg-login");
        m.stt = if plan { "chatgpt" } else { "off" }.into();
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

/// What `freefall serve` was asked for. The Mac app passes the Python brain's
/// flags (`BrainLaunch.command` and `Voice.serveArguments`).
struct ServeArgs {
    address: SocketAddr,
    provider: Option<String>,
    app_provider: Option<String>,
    decider: Option<String>,
    stt: Option<String>,
    stt_language: Option<String>,
}

fn serve_args(args: &[String]) -> Result<ServeArgs, String> {
    let mut out = ServeArgs {
        address: SocketAddr::from(([127, 0, 0, 1], 8765)),
        provider: None,
        app_provider: None,
        decider: None,
        stt: None,
        stt_language: None,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--port" => {
                let port = value()?.parse().map_err(|_| "--port must be a number up to 65535")?;
                out.address.set_port(port);
            }
            "--host" => {
                let host = value()?;
                let ip: Option<IpAddr> = match host.as_str() {
                    "localhost" => Some(out.address.ip()),
                    _ => host.parse().ok(),
                };
                let ip = ip.filter(IpAddr::is_loopback).ok_or(format!(
                    "--host {host}: this brain listens on this computer only (127.0.0.1 or ::1)"
                ))?;
                out.address.set_ip(ip);
            }
            "--provider" => out.provider = Some(value()?),
            "--app-provider" => out.app_provider = Some(value()?),
            "--decider" => out.decider = Some(value()?),
            "--stt" => out.stt = Some(value()?),
            "--stt-language" => {
                out.stt_language = Some(normalize_language(&value()?).map_err(|e| e.to_string())?);
            }
            // Always so here: see `only_named_hosted`.
            "--only-named-hosted" => {}
            other => return Err(format!("unknown argument {other}\n{SERVE_USAGE}")),
        }
    }
    Ok(out)
}

/// Who receives the screen for `spec`: equal for two specs only when they
/// reach the same company (`config._service`).
fn service(spec: &str) -> Vec<String> {
    let (vendor, rest) = split_spec(spec);
    let wrapper = match vendor.as_str() {
        "structured" => Some("structured"),
        "jev" | "typesafe" => Some("jev"),
        _ => None,
    };
    if let Some(wrapper) = wrapper {
        let mut out = vec![wrapper.to_string()];
        if rest.contains(':') {
            out.extend(service(&rest));
        }
        return out;
    }
    if matches!(vendor.as_str(), "openrouter" | "vercel") {
        let company = rest.split('/').next().unwrap_or("").trim().to_lowercase();
        return vec![vendor, company];
    }
    vec![vendor]
}

/// The app's model against the one the user wrote (`config._app_provider`):
/// the user's wins on the service the app chose; on another service the app's
/// stays, because the app told the user which company gets the screen.
fn app_provider(m: &mut Models, app: String) -> Option<String> {
    let named = m.named.contains("provider");
    if named && service(&m.provider) == service(&app) {
        return (m.provider != app).then(|| {
            format!(
                "planner {} from your config file or environment, not the app's {app}",
                m.provider
            )
        });
    }
    let note = (named && m.provider != app).then(|| {
        format!(
            "your config file or environment names planner {}, but the app chose {app} on another service, \
             so the app's choice is used (change it in Settings > Models)",
            m.provider
        )
    });
    m.provider = app;
    m.named.insert("provider".into());
    note
}

/// The app keeps the brain's stdin open. When the app goes away, even by a
/// crash, stdin closes and this resolves; without the app it never does.
async fn app_gone(with_app: bool) {
    if !with_app {
        return std::future::pending().await;
    }
    let (closed, gone) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = closed.send(());
    });
    let _ = gone.await;
}

/// `freefall serve`: the brain alone, for the clients that connect to one.
/// `owner_token`: with one, only the app that holds it gets a session.
pub fn serve(args: &[String], owner_token: Option<String>) -> Result<(), String> {
    let args = serve_args(args)?;
    let mut note = None;
    let models = models(|m| {
        if let Some(p) = args.provider {
            m.named.insert("provider".into());
            m.provider = p;
        } else if let Some(p) = args.app_provider {
            note = app_provider(m, p);
        }
        if let Some(stt) = args.stt {
            m.named.insert("stt".into());
            m.stt = stt;
        }
        if let Some(language) = args.stt_language {
            m.stt_language = language;
        }
        if let Some(d) = args.decider {
            m.named.insert("decider".into());
            m.decider = d;
        }
    })?;
    if let Some(note) = note {
        eprintln!("note: {note}");
    }
    let config = Config::new(models.clone());
    let with_app = std::env::var("FREEFALL_EXIT_WITH_APP").is_ok_and(|v| v == "1");
    let address = args.address;
    let rt = runtime()?;
    LocalSet::new().block_on(&rt, async move {
        let cannot = |e: std::io::Error| format!("cannot listen on port {}: {e}", address.port());
        let listener = TcpListener::bind(address).await.map_err(cannot)?;
        eprintln!(
            "Freefall brain on ws://{address}/v1/session (provider={} decider={})",
            models.provider, models.decider
        );
        let gg_login = with_app && split_spec(&models.provider).0 == "gg-login";
        if gg_login {
            tokio::task::spawn_local(async move {
                if let Err(e) = login::ensure_running(&models).await {
                    eprintln!("{e}");
                }
            });
        }
        let hub = Hub::new(config, owner_token);
        tokio::select! {
            served = freefall_server::serve_listener(listener, hub) => served.map_err(cannot),
            () = app_gone(with_app) => {
                eprintln!("The app closed, so the brain stops.");
                Ok(())
            }
        }
    })
}

pub const SERVE_USAGE: &str = "usage: freefall serve [--host ADDRESS] [--port N] [--provider VENDOR:MODEL] \
    [--app-provider VENDOR:MODEL] [--decider SPEC] [--stt SPEC] [--stt-language CODE] [--only-named-hosted]";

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
        for plan in ["chatgpt:default", "gg-login:default"] {
            let mut m = Models::default();
            m.provider = plan.into();
            only_named_hosted(&mut m);
            assert_eq!(m.stt, "chatgpt");
            m.stt = "off".into();
            m.named.insert("stt".into());
            only_named_hosted(&mut m);
            assert_eq!(m.stt, "off", "the user's own setting wins");
        }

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
                .contains("this computer only")
        );
        assert!(
            serve(&s(&["--pointer", "dexter"]), None)
                .unwrap_err()
                .contains("unknown argument")
        );
    }

    #[test]
    fn the_apps_model_never_changes_who_gets_the_screen() {
        let named = |spec: &str| {
            let mut m = Models::default();
            m.provider = spec.into();
            m.named.insert("provider".into());
            m
        };
        let mut m = named("ollama:mine");
        app_provider(&mut m, "ollama:theirs".into());
        assert_eq!(m.provider, "ollama:mine");
        for (user, app) in [
            ("openai:gpt", "gg-login:default"),
            ("openrouter:google/a", "openrouter:openai/b"),
        ] {
            let mut m = named(user);
            assert!(app_provider(&mut m, app.into()).is_some());
            assert_eq!(m.provider, app);
        }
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
