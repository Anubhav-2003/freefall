//! `freefall login`: use a ChatGPT plan instead of an API key, through GG
//! Login. Codex does the sign-in in the browser and keeps it; Freefall never
//! sees it.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use freefall_providers::codex_cli::{SignIn, find_codex, find_tool};
use freefall_providers::{Config, GgLogin, GgLoginStatus, split_spec};

use crate::{models, runtime};

const START: &str = "npx -y gg-login@latest";
const INSTALL_CODEX: &str = "Codex is not installed. It is OpenAI's own app for using a ChatGPT plan: install it from \
    developers.openai.com/codex, then run `freefall login` again.";

pub fn run() -> Result<(), String> {
    let cfg = models(|_| {})?;
    runtime()?.block_on(async {
        let gg = GgLogin::new(&cfg).map_err(|e| e.to_string())?;
        let mut status = match gg.status().await {
            Some(s) => s,
            None => start(&gg, &cfg).await?,
        };
        if !status.can_ask {
            return Err(format!(
                "GG Login {} is running, and Freefall needs 0.6.0 or later. Stop it, then run `freefall login` again.",
                status.version
            ));
        }
        if !status.codex {
            return Err(INSTALL_CODEX.into());
        }
        if status.signed_in != "chatgpt" {
            println!("Opening the ChatGPT sign-in in your browser...");
            gg.sign_in().await.map_err(|e| e.message)?;
            status = gg.status().await.ok_or("GG Login stopped")?;
            if status.signed_in != "chatgpt" {
                return Err(
                    "Codex is signed in, but not with a ChatGPT plan. Run `codex logout`, then try again.".into(),
                );
            }
        }
        println!("Signed in with ChatGPT through GG Login {}.", status.version);
        let vendor = split_spec(&cfg.provider).0;
        if cfg.named.contains("provider") && vendor != "gg-login" {
            println!(
                "Your settings name another model ({}). To use your plan: provider = \"gg-login:default\"",
                vendor
            );
        } else {
            println!("Try it: freefall --mode guide --text \"What is on my screen?\"");
        }
        Ok(())
    })
}

/// Start GG Login unless it already runs: the brain an app started plans with
/// it after a restart of the computer too.
pub(crate) async fn ensure_running(cfg: &Config) -> Result<(), String> {
    let gg = GgLogin::new(cfg).map_err(|e| e.to_string())?;
    if gg.status().await.is_none() {
        start(&gg, cfg).await?;
    }
    Ok(())
}

/// GG Login gets no key: it needs none, and it outlives Freefall.
fn is_secret(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.ends_with("_API_KEY") || name.starts_with("FREEFALL_")
}

/// Start GG Login in the background and wait until it answers.
async fn start(gg: &GgLogin, cfg: &Config) -> Result<GgLoginStatus, String> {
    let no_node = || format!("GG Login needs Node.js 18 or later (nodejs.org). With it installed, run: {START}");
    println!("Starting GG Login ({START})...");
    let mut words = START.split(' ');
    let program = words.next().unwrap_or("npx");
    let mut command = if cfg!(windows) {
        let mut c = Command::new("cmd"); // npx is a script there
        c.args(["/C", program]);
        c
    } else {
        let (path, dirs) = find_tool(program, &cfg.env).ok_or_else(no_node)?;
        let mut c = Command::new(path);
        c.env("PATH", dirs);
        c
    };
    for name in cfg.env.keys().filter(|k| is_secret(k)) {
        command.env_remove(name);
    }
    command
        .args(words)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // It outlives this command, and Ctrl+C in this terminal.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().map_err(|_| no_node())?;
    let until = Instant::now() + Duration::from_secs(90);
    while Instant::now() < until {
        if let Some(status) = gg.status().await {
            return Ok(status);
        }
        if child.try_wait().is_ok_and(|done| done.is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("GG Login did not start. Run it yourself to see why: {START}"))
}

/// With no provider named and no key for the default one, plan with the
/// ChatGPT plan when it is signed in (`first_model.py`): through GG Login, or
/// straight through Codex when GG Login is not running. The consent step names
/// OpenAI before anything is sent.
pub fn use_chatgpt_plan(cfg: &mut Config) -> Result<(), String> {
    if cfg.named.contains("provider") || cfg.api_key(&split_spec(&cfg.provider).0).is_some() {
        return Ok(());
    }
    let found = runtime()?.block_on(async {
        if let Ok(gg) = GgLogin::new(cfg)
            && let Some(s) = gg.status().await
            && s.can_ask
            && s.signed_in == "chatgpt"
        {
            return Some("gg-login:default");
        }
        let codex = find_codex(cfg).ok()?;
        (codex.sign_in_state().await == SignIn::ChatGpt).then_some("chatgpt:default")
    });
    if let Some(spec) = found {
        cfg.provider = spec.into();
    }
    Ok(())
}
