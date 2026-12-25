//! `gg-login:`: plans with the user's ChatGPT plan through GG Login
//! (github.com/corridor/gg-login), which runs on this computer and keeps the
//! user's own Codex open, signed in and locked down.
//!
//! The model gets the same one tool as [`super::chatgpt`], which starts Codex
//! without GG Login, and its lines go through the same parser and safety gate.

use std::time::{Duration, Instant};

use freefall_brain_api::{BoxFuture, Provider, ProviderError, ReplyStream, Request};
use freefall_pycompat::text::strip;
use http_body_util::Full;
use hyper::body::Bytes;
use serde_json::{Value, json};

use super::chatgpt::{TOOL, prompts, split_lines, tool_spec};
use crate::body::{Body, images_len};
use crate::config::{Config, ConfigError, is_loopback, url_parts};
use crate::http::{Http, Lines, Sink, spawn_reply};

const NOT_RUNNING: &str = "GG Login is not running. Run `freefall login`.";
const TOO_OLD: &str = "this GG Login cannot answer questions about pictures yet. Update it: npx -y gg-login@latest";
const REPLY: &str = "Freefall received your lines. Each one goes through its safety gate; you will see the result in \
    the next screenshot. End your turn now.";
const MAX_LINE: usize = 16 * 1024 * 1024;

/// The GG Login on this computer.
#[derive(Clone)]
pub struct GgLogin {
    http: Http,
    url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub version: String,
    /// It has `/ask` (0.6.0 or later).
    pub can_ask: bool,
    pub codex: bool,
    /// "chatgpt", "api_key", "none", or "" when it does not know.
    pub signed_in: String,
}

impl GgLogin {
    pub fn new(cfg: &Config) -> Result<GgLogin, ConfigError> {
        let url = cfg.base_url("gg-login")?;
        // It is sent the screen, and trusts any program on its computer.
        if !url_parts(&url).is_ok_and(|p| is_loopback(&p.host)) {
            return Err(ConfigError::Invalid("GG Login must run on this computer".into()));
        }
        Ok(GgLogin {
            http: Http::new(cfg),
            url,
        })
    }

    fn headers() -> [(&'static str, String); 1] {
        [("x-gg-login-client", "1".into())]
    }

    /// What is running there, or None.
    pub async fn status(&self) -> Option<Status> {
        let req = hyper::Request::builder()
            .uri(format!("{}/health", self.url))
            .header("x-gg-login-client", "1")
            .body(Full::<Bytes>::default())
            .ok()?;
        let reply = async {
            let mut resp = self.http.client.request(req).await.ok()?;
            self.http.read_all(resp.body_mut(), &self.url).await.ok()
        };
        let body = tokio::time::timeout(Duration::from_secs(2), reply).await.ok()??;
        let v: Value = serde_json::from_slice(&body).ok()?;
        let codex = &v["clis"]["codex"];
        (v["name"] == "gg-login").then(|| Status {
            version: v["version"].as_str().unwrap_or("").into(),
            can_ask: v["can"].as_array().is_some_and(|c| c.iter().any(|x| x == "ask")),
            codex: codex["found"] == true,
            signed_in: codex["signed_in"].as_str().unwrap_or("").into(),
        })
    }

    async fn command(&self, route: &str, limit: Duration) -> Result<Value, ProviderError> {
        let url = format!("{}{route}", self.url);
        let body = json!({"cli": "codex"}).to_string().into_bytes();
        let (status, _, body) = self.http.post(&url, &Self::headers(), body, limit).await?;
        if status == 404 {
            return Err(ProviderError::new(TOO_OLD));
        }
        serde_json::from_slice(&body).map_err(|_| ProviderError::new("GG Login gave an unexpected answer"))
    }

    /// Open the ChatGPT sign-in in the browser and wait for the user.
    pub async fn sign_in(&self) -> Result<(), ProviderError> {
        let v = self.command("/login", Duration::from_secs(11 * 60)).await?;
        if v["ok"] == true {
            return Ok(());
        }
        let why = v["message"].as_str().unwrap_or("the ChatGPT sign-in did not finish");
        Err(self.http.error(why))
    }
}

#[derive(Clone)]
pub(super) struct ThroughGgLogin {
    gg: GgLogin,
    name: String,
    model: String,
    effort: String,
}

impl ThroughGgLogin {
    pub fn new(model: &str, cfg: &Config) -> Result<Self, ConfigError> {
        let model = if model == "default" { "" } else { model };
        Ok(ThroughGgLogin {
            gg: GgLogin::new(cfg)?,
            name: format!("gg-login:{}", if model.is_empty() { "default" } else { model }),
            model: model.into(),
            effort: cfg.codex_effort.clone(),
        })
    }

    fn body(&self, req: &Request) -> Vec<u8> {
        let (system, prompt) = prompts(&req.messages);
        let spec = tool_spec();
        let tool = json!({
            "name": TOOL,
            "description": spec["description"],
            "input": spec["inputSchema"],
            "reply": REPLY,
        });
        let room = images_len(&req.images) + system.len() + prompt.len();
        let mut b = Body::with_capacity(room + room / 16 + 2048);
        b.raw("{\"cli\":\"codex\",\"system\":").string(&system);
        b.raw(",\"prompt\":").string(&prompt);
        if !self.model.is_empty() {
            b.raw(",\"model\":").string(&self.model);
        }
        if !self.effort.is_empty() {
            b.raw(",\"effort\":").string(&self.effort);
        }
        b.raw(",\"tool\":").value(&tool).raw(",\"images\":[");
        for f in &req.images {
            b.sep()
                .raw("{\"type\":\"image/jpeg\",\"data\":\"")
                .base64(&f.jpeg)
                .raw("\"}");
        }
        b.raw("]}");
        b.0
    }

    async fn turn(self, req: Request, sink: &mut Sink) -> Result<(), ProviderError> {
        let http = &self.gg.http;
        let url = format!("{}/ask", self.gg.url);
        let sent = http.send(&url, &GgLogin::headers(), self.body(&req).into(), None).await;
        let mut resp = match sent {
            Ok(r) => r,
            Err(e) if e.message.starts_with("ConnectError") => return Err(ProviderError::new(NOT_RUNNING)),
            Err(e) => return Err(e),
        };
        match resp.status().as_u16() {
            200 => {}
            404 => return Err(ProviderError::new(TOO_OLD)),
            429 => {
                return Err(ProviderError::new(
                    "GG Login is busy with other calls. Try again in a moment.",
                ));
            }
            _ => return Err(http.status_error(resp, &url, 300, "").await),
        }
        sink.mark(|t| t.headers_at = Some(Instant::now()));
        let mut lines = Lines::default();
        let (mut text, mut any) = (String::new(), false);
        while let Some(chunk) = http.chunk(resp.body_mut(), &url).await? {
            lines.push(&chunk);
            while let Some(line) = lines.next_line() {
                let Ok(event) = serde_json::from_slice::<Value>(line) else {
                    continue;
                };
                match event["type"].as_str().unwrap_or("") {
                    "call" => {
                        for line in split_lines(&event["arguments"]) {
                            any = true;
                            sink.text(&format!("{line}\n")).await;
                        }
                    }
                    "text" => text += event["text"].as_str().unwrap_or(""),
                    "retry" => text.clear(),
                    "usage" => sink.mark(|t| {
                        t.input_tokens = event["input_tokens"].as_u64().or(t.input_tokens);
                        t.output_tokens = event["output_tokens"].as_u64().or(t.output_tokens);
                    }),
                    "exit" => {
                        self.check(&event)?;
                        // Lines written as chat text: the parser and the
                        // safety gate decide what they are.
                        if !any && !strip(&text).is_empty() {
                            sink.text(&format!("{}\n", strip(&text))).await;
                        }
                        sink.done();
                        return Ok(());
                    }
                    _ => {}
                }
            }
            if lines.len() > MAX_LINE {
                return Err(ProviderError::new("GG Login's answer is too large"));
            }
        }
        Err(ProviderError::new("GG Login stopped in the middle of an answer"))
    }

    fn check(&self, exit: &Value) -> Result<(), ProviderError> {
        let Some(error) = exit["error"].as_str() else {
            return Ok(());
        };
        let why = exit["message"].as_str().unwrap_or(error);
        Err(match error {
            "signed_out" => ProviderError::new("ChatGPT is not signed in. Run `freefall login`."),
            "cli_missing" => ProviderError::new(
                "GG Login found no Codex on this computer. Install it (developers.openai.com/codex), then run \
                 `freefall login`.",
            ),
            _ => self.gg.http.error(why),
        })
    }
}

impl Provider for ThroughGgLogin {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, req: Request) -> ReplyStream {
        let this = self.clone();
        spawn_reply(move |mut sink| async move { this.turn(req, &mut sink).await })
    }

    /// Get Codex ready: nothing about the screen is sent. A failure is left
    /// for the first request to report.
    fn warm(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            let _ = self.gg.command("/warm", Duration::from_secs(60)).await;
        })
    }
}
