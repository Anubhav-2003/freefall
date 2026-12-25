//! Scripted provider for tests and offline demos (`providers/fake.py`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use freefall_brain_api::{Provider, ReplyStream, Request};

use crate::config::{Config, ConfigError};
use crate::http::spawn_reply;

const DEFAULT_SCRIPT: &str = "open \"Safari\"\nwait 500\ndone \"opened Safari (scripted)\"\n";

fn demo_script(size: Option<(u32, u32)>) -> String {
    let (mut x, mut y) = (640, 360);
    if let Some((w, h)) = size.filter(|&(w, h)| x >= w || y >= h) {
        (x, y) = (w / 2, h / 2);
    }
    format!(
        "say \"This is a dry run. I plan every click and key, and post nothing.\"\n\
         move {x} {y}\nclick {x} {y}\ntype \"hello from Freefall\"\n\
         done \"dry run finished, nothing was sent to your apps\"\n"
    )
}

/// `text` cut into (piece, offset, attempt) the way a bad transport hands it
/// over: repeated, swapped and late pieces, and optionally a restart.
fn unreliable(text: &str, chunk: usize, seed: u64, restart_after: Option<usize>) -> Vec<(String, usize, u32)> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut rand = move |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % n.max(1) as u64) as usize
    };
    let parts: Vec<(String, usize, u32)> = pieces(text, chunk)
        .into_iter()
        .enumerate()
        .map(|(i, p)| (p, i * chunk, 0))
        .collect();
    let mut out = Vec::new();
    for p in &parts {
        out.push(p.clone());
        if rand(4) == 0 {
            out.push(p.clone());
        }
    }
    let mut i = 0;
    while i + 1 < out.len() {
        if rand(2) == 0 {
            out.swap(i, i + 1);
        }
        i += 3;
    }
    if parts.len() > 2 {
        let early = parts[rand(parts.len() / 2)].clone();
        out.insert(out.len() - 1, early);
    }
    if let Some(n) = restart_after {
        out.truncate(n);
        out.extend(parts.into_iter().map(|p| (p.0, p.1, 1)));
    }
    out
}

fn pieces(text: &str, chunk: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(chunk.max(1)).map(|c| c.iter().collect()).collect()
}

pub struct FakeProvider {
    name: String,
    demo: bool,
    pub scripts: Vec<String>,
    pub chunk: usize,
    pub delay: Duration,
    pub first_token: Duration,
    pub unreliable_seed: Option<u64>,
    pub restart_after: Option<usize>,
    calls: AtomicUsize,
}

impl FakeProvider {
    pub fn new(model: &str, scripts: Vec<String>) -> FakeProvider {
        let model = if model.is_empty() { "scripted" } else { model };
        FakeProvider {
            name: format!("fake:{model}"),
            demo: model == "demo",
            scripts: if scripts.is_empty() {
                vec![DEFAULT_SCRIPT.into()]
            } else {
                scripts
            },
            chunk: 7,
            delay: Duration::ZERO,
            first_token: Duration::ZERO,
            unreliable_seed: None,
            restart_after: None,
            calls: AtomicUsize::new(0),
        }
    }

    /// How many requests it has served.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    /// `FREEFALL_FAKE_SCRIPT_FILE`, `_TTFT_MS`, `_CHUNK_MS`, `_UNRELIABLE`.
    pub fn from_config(model: &str, cfg: &Config) -> Result<FakeProvider, ConfigError> {
        let var = |n: &str| cfg.env.get(n).map(String::as_str).filter(|v| !v.is_empty());
        let mut scripts = Vec::new();
        if let Some(path) = var("FREEFALL_FAKE_SCRIPT_FILE") {
            let raw = std::fs::read(path)
                .map_err(|e| ConfigError::Invalid(format!("FREEFALL_FAKE_SCRIPT_FILE: cannot read {path} ({e})")))?;
            let raw = String::from_utf8(raw)
                .map_err(|_| ConfigError::Invalid(format!("FREEFALL_FAKE_SCRIPT_FILE: {path} is not UTF-8 text")))?
                .replace("\r\n", "\n");
            if !freefall_pycompat::text::strip(&raw).is_empty() {
                scripts = raw
                    .split("\n---\n")
                    .map(|p| format!("{}\n", p.trim_matches('\n')))
                    .collect();
            }
        }
        if model == "demo" {
            scripts = vec![demo_script(None)];
        }
        let mut p = FakeProvider::new(model, scripts);
        let millis = |n: &str| -> Result<Duration, ConfigError> {
            let ms: f64 = match var(n) {
                Some(v) => v
                    .trim()
                    .parse()
                    .map_err(|_| ConfigError::Invalid(format!("{n} must be a number")))?,
                None => 0.0,
            };
            Ok(Duration::try_from_secs_f64(ms / 1000.0).unwrap_or_default())
        };
        p.delay = millis("FREEFALL_FAKE_CHUNK_MS")?;
        p.first_token = millis("FREEFALL_FAKE_TTFT_MS")?;
        p.unreliable_seed = var("FREEFALL_FAKE_UNRELIABLE").and_then(|s| s.trim().parse().ok());
        Ok(p)
    }
}

impl Provider for FakeProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, req: Request) -> ReplyStream {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        let mut text = self.scripts[call.min(self.scripts.len() - 1)].clone();
        // The demo's click falls back to the centre of a small screenshot.
        let last = req.images.last().filter(|_| self.demo && text == demo_script(None));
        if let Some(f) = last {
            text = demo_script(Some((f.width, f.height)));
        }
        let parts: Vec<(String, usize, u32)> = match self.unreliable_seed {
            Some(seed) => unreliable(&text, self.chunk, seed + call as u64, self.restart_after),
            None => pieces(&text, self.chunk)
                .into_iter()
                .enumerate()
                .map(|(i, p)| (p, i * self.chunk.max(1), 0))
                .collect(),
        };
        let (delay, first) = (self.delay, self.first_token);
        spawn_reply(move |mut sink| async move {
            if !first.is_zero() {
                tokio::time::sleep(first).await;
            }
            sink.mark(|t| t.headers_at = Some(std::time::Instant::now()));
            for (piece, offset, attempt) in parts {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                sink.delta(piece, offset, attempt).await;
            }
            sink.done();
            Ok(())
        })
    }
}
