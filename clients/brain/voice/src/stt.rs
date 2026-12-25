//! Speech-to-text over HTTP (`audio/stt.py`). Specs:
//! `openai:<model>`, `groq:<model>`, `openai-compatible:<model>`,
//! `gemini:<model>`, `deepseek:asr`, `chatgpt[:<model>]` (the user's ChatGPT
//! plan through their Codex CLI, no key), `whisper-local[:<model>]` (a server on
//! literal loopback; the audio never leaves this computer), `fake:<text>` and
//! `off`.

use std::cell::Cell;
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use base64::Engine as _;
use freefall_providers::{ChatGptSpeech, Config, Http, split_spec, url_parts};
use freefall_pycompat::text::{repr, strip};
use serde_json::{Value, json};

use crate::audio::{pcm_seconds, pcm_to_wav, resample, wav_header};

const HOSTED: Duration = Duration::from_secs(30);
const LOCAL: Duration = Duration::from_secs(60);
/// What Whisper models take; resampling here keeps the server simple.
const LOCAL_RATE: u32 = 16_000;
/// DeepSeek's per-request audio cap.
const DEEPSEEK_MAX_S: f64 = 120.0;
const GEMINI_PROMPT: &str =
    "Transcribe this audio verbatim. Return only the spoken words, or an empty string if there is no speech.";
const CUT_OFF: &str = "Gemini cut off the transcription at the output limit";
/// Models the Python brain runs itself.
const IN_PYTHON: [&str; 3] = ["parakeet", "canary", "whisper"];
const LOCAL_URL_SHORT: &str = "Local speech URL must be 127.0.0.1.";
const SETTING_SHORT: &str = "Speech setting invalid. See Settings.";

/// The speech setting itself cannot work: only another setting helps. `short`
/// fits the app's overlay; neither text holds a URL, which may hold a secret.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingError {
    pub short: &'static str,
    pub detail: String,
}

/// Why a request to a speech service failed, without its response text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Failed {
    Http(u16),
    TimedOut,
    NoServer,
    Network,
    /// An answer that could not be used.
    Answer,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SttError {
    MissingKey {
        vendor: &'static str,
    },
    /// Push to talk is off: the planner runs on this computer and no speech
    /// model was picked for it.
    Off,
    /// The service takes shorter audio; nothing was sent.
    TooLong {
        vendor: &'static str,
        seconds: f64,
        limit: f64,
    },
    /// The loopback Whisper server.
    Local {
        short: String,
        detail: String,
    },
    Failed {
        why: Failed,
        detail: String,
    },
}

impl SttError {
    /// A short reason: a status code or the kind of failure.
    pub fn reason(&self) -> String {
        match self {
            SttError::MissingKey { .. } => "no API key".into(),
            SttError::Off => "SpeechOff".into(),
            SttError::TooLong { .. } => "AudioTooLong".into(),
            SttError::Local { .. } => "LocalSpeechError".into(),
            SttError::Failed { why, .. } => match why {
                Failed::Http(status) => format!("HTTP {status}"),
                Failed::TimedOut => "timed out".into(),
                Failed::NoServer => "no server answered".into(),
                Failed::Network => "network error".into(),
                Failed::Answer => "RuntimeError".into(),
            },
        }
    }
}

impl fmt::Display for SttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SttError::MissingKey { vendor } => write!(f, "no API key for STT {vendor}"),
            SttError::Off => f.write_str("push to talk is off: pick a speech model on this computer, or set stt"),
            SttError::TooLong { vendor, seconds, limit } => write!(
                f,
                "{vendor} speech-to-text takes at most {limit:.0} s at a time; this was {} s, so nothing was sent",
                seconds.ceil()
            ),
            SttError::Local { detail, .. } | SttError::Failed { detail, .. } => f.write_str(detail),
        }
    }
}

impl std::error::Error for SttError {}

enum Kind {
    Fake(String, Cell<u32>),
    Off,
    /// The OpenAI transcription route; `keyless` for a self-hosted server.
    OpenAi {
        model: String,
        key: Option<String>,
        url: String,
        keyless: bool,
        vendor: &'static str,
    },
    Gemini {
        model: String,
        key: Option<String>,
        url: String,
    },
    DeepSeek {
        key: Option<String>,
        url: String,
    },
    ChatGpt(ChatGptSpeech),
    /// No key is sent, redirects are never followed (the client follows none)
    /// and loopback never goes through a proxy.
    Whisper {
        model: String,
        url: String,
        netloc: String,
    },
}

/// One configured speech-to-text.
pub struct Stt {
    kind: Kind,
    http: Http,
    /// ISO 639-1, or "" to let the service detect it.
    language: String,
}

/// True when speech-to-text runs on this computer: the loopback Whisper
/// server or an on-device model. Live mode, which streams the microphone, is
/// refused then.
pub fn voice_stays_local(spec: &str) -> bool {
    let vendor = split_spec(spec).0;
    vendor == "whisper-local" || IN_PYTHON.contains(&vendor.as_str())
}

/// The base URL if it points at this computer's loopback, else why not. Only
/// literal 127.0.0.0/8 or ::1 pass: a name could be pointed elsewhere.
fn loopback_url(url: &str) -> Result<(String, String), String> {
    const WANT: &str = "local speech-to-text URL must be http://127.0.0.1:PORT/v1";
    let parts = url_parts(url).map_err(|()| WANT.to_string())?;
    if !matches!(parts.scheme.as_str(), "http" | "https")
        || parts.host.is_empty()
        || url.chars().any(|c| c.is_control() || " ?#\\".contains(c))
    {
        return Err(WANT.into());
    }
    if parts.netloc.contains('@') {
        return Err("local speech-to-text URL must not carry a user name or password".into());
    }
    if !parts.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return Err(format!(
            "local speech-to-text must listen on 127.0.0.1 (this computer only), got host {}",
            repr(&parts.host)
        ));
    }
    Ok((url.trim_end_matches('/').into(), parts.netloc.into()))
}

/// The speech-to-text of `spec`, or why that setting cannot be used.
pub fn make_stt(spec: &str, language: &str, cfg: &Config) -> Result<Stt, SettingError> {
    let (vendor, model) = split_spec(spec);
    let invalid = |detail: String| SettingError {
        short: SETTING_SHORT,
        detail,
    };
    let language = freefall_providers::normalize_language(language).map_err(|e| invalid(e.to_string()))?;
    let key = |v: &str| cfg.api_key(v).map(str::to_string);
    let base = |v: &str| {
        let url = cfg.base_url(v).map_err(|e| invalid(e.to_string()))?;
        if url.is_empty() && cfg.api_key(v).is_some() {
            return Err(invalid(format!("no base URL for {}: set [base_urls] {v}", repr(v))));
        }
        Ok(url)
    };
    let openai = |vendor: &'static str| {
        Ok::<_, SettingError>(Kind::OpenAi {
            model: model.clone(),
            key: key(vendor),
            url: base(vendor)?,
            keyless: vendor == "openai-compatible",
            vendor,
        })
    };
    let kind = match vendor.as_str() {
        "fake" => Kind::Fake(model.clone(), Cell::new(0)),
        "off" => Kind::Off,
        "chatgpt" | "codex" | "gg-login" => Kind::ChatGpt(ChatGptSpeech::new(&model, cfg)),
        "openai" => openai("openai")?,
        "groq" => openai("groq")?,
        "openai-compatible" => openai("openai-compatible")?,
        "deepseek" => Kind::DeepSeek {
            key: key("deepseek"),
            url: base("deepseek")?,
        },
        "gemini" => Kind::Gemini {
            model: match model.strip_prefix("models/").unwrap_or(&model) {
                "" => "gemini-3.5-flash-lite".into(),
                m => m.into(),
            },
            key: key("gemini"),
            url: base("gemini")?,
        },
        "whisper-local" => {
            let (url, netloc) =
                loopback_url(&cfg.base_url_unchecked("whisper-local")).map_err(|detail| SettingError {
                    short: LOCAL_URL_SHORT,
                    detail,
                })?;
            let model = if model.is_empty() { "whisper-1".into() } else { model };
            Kind::Whisper { model, url, netloc }
        }
        v if IN_PYTHON.contains(&v) => {
            return Err(SettingError {
                short: "Use whisper-local for on-device speech.",
                detail: format!(
                    "{} runs inside the Python brain and is not in the native build. To keep speech on this \
                     computer, set stt to whisper-local and run a local Whisper server (README: Voice that \
                     stays on your Mac).",
                    repr(spec)
                ),
            });
        }
        _ => return Err(invalid(format!("unknown STT {}", repr(spec)))),
    };
    Ok(Stt {
        kind,
        http: Http::new(cfg),
        language,
    })
}

/// A multipart/form-data body with `fields` and the audio as `audio.wav`, built
/// once with room for all of it.
fn multipart(fields: &[(&str, &str)], pcm: &[u8], rate: u32) -> (String, Vec<u8>) {
    // A system without randomness cannot serve safely.
    let boundary = format!("freefall-{:016x}", getrandom::u64().expect("the system random source"));
    let mut body = Vec::with_capacity(pcm.len() + 1024);
    for (name, value) in fields {
        let part = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
        body.extend_from_slice(part.as_bytes());
    }
    let head = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\n"
    );
    body.extend_from_slice(head.as_bytes());
    body.extend_from_slice(&wav_header(pcm.len(), rate));
    body.extend_from_slice(pcm);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

/// The "text" of a transcription answer; None when it is not one.
fn text_of(body: &[u8]) -> Option<String> {
    let data: Value = serde_json::from_slice(body).ok()?;
    match data.as_object()?.get("text") {
        None | Some(Value::Null) => Some(String::new()),
        Some(v) => v.as_str().map(|t| strip(t).to_string()),
    }
}

fn answer(detail: &str) -> SttError {
    SttError::Failed {
        why: Failed::Answer,
        detail: detail.into(),
    }
}

/// Gemini's candidates are alternative transcripts; only the parts within one
/// belong together.
fn gemini_text(body: &[u8]) -> Result<String, SttError> {
    let data: Value = serde_json::from_slice(body).map_err(|_| answer("the answer is not JSON"))?;
    let mut cut = false;
    for candidate in data["candidates"].as_array().into_iter().flatten() {
        let at_limit = candidate["finishReason"] == "MAX_TOKENS";
        cut |= at_limit;
        let parts = candidate["content"]["parts"].as_array().into_iter().flatten();
        let text: String = parts
            .filter(|p| p["thought"] != true)
            .filter_map(|p| p["text"].as_str())
            .collect();
        let text = strip(&text);
        if !text.is_empty() {
            // Cut off, it could be the start of a different command.
            return if at_limit {
                Err(answer(CUT_OFF))
            } else {
                Ok(text.into())
            };
        }
    }
    // The limit spent before any text is not silence.
    if cut { Err(answer(CUT_OFF)) } else { Ok(String::new()) }
}

impl Stt {
    /// One request to a hosted service: the body of a successful answer.
    async fn post(&self, url: &str, headers: &[(&'static str, String)], body: Vec<u8>) -> Result<Vec<u8>, SttError> {
        match self.http.post(url, headers, body, HOSTED).await {
            Ok((status, _, body)) if status < 400 => Ok(body),
            Ok((status, _, body)) => Err(SttError::Failed {
                why: Failed::Http(status),
                detail: format!("STT HTTP {status}: {}", self.http.safe_error_text(&body, 200)),
            }),
            Err(e) => Err(SttError::Failed {
                why: match e.message.split(':').next() {
                    Some("ReadTimeout") => Failed::TimedOut,
                    Some("ConnectError") => Failed::NoServer,
                    _ => Failed::Network,
                },
                detail: e.message,
            }),
        }
    }

    /// The user started to talk: get ready. Nothing is sent of what they say.
    pub async fn warm(&self) {
        if let Kind::ChatGpt(speech) = &self.kind {
            speech.warm().await;
        }
    }

    pub async fn transcribe(&self, pcm: &[u8], rate: u32) -> Result<String, SttError> {
        let bearer = |key: &str| ("authorization", format!("Bearer {key}"));
        match &self.kind {
            Kind::Off => Err(SttError::Off),
            Kind::Fake(text, calls) => {
                calls.set(calls.get() + 1);
                // Partials grow with the audio, like a real recognizer.
                let words: Vec<&str> = text.split_whitespace().collect();
                let n = ((pcm_seconds(pcm, rate) * 3.0) as usize).min(words.len()).max(1);
                Ok(words[..n.min(words.len())].join(" "))
            }
            Kind::OpenAi {
                model,
                key,
                url,
                keyless,
                vendor,
            } => {
                if key.is_none() && !keyless {
                    let vendor = if *vendor == "groq" { "Groq" } else { "OpenAI" };
                    return Err(SttError::MissingKey { vendor });
                }
                let (content_type, body) = multipart(&self.form(model), pcm, rate);
                let mut headers = vec![("content-type", content_type)];
                headers.extend(key.as_deref().map(bearer));
                let reply = self
                    .post(&format!("{url}/audio/transcriptions"), &headers, body)
                    .await?;
                text_of(&reply).ok_or_else(|| answer("the answer has no transcript"))
            }
            Kind::DeepSeek { key, url } => {
                let Some(key) = key else {
                    return Err(SttError::MissingKey { vendor: "DeepSeek" });
                };
                let seconds = pcm_seconds(pcm, rate);
                if seconds > DEEPSEEK_MAX_S {
                    return Err(SttError::TooLong {
                        vendor: "DeepSeek",
                        seconds,
                        limit: DEEPSEEK_MAX_S,
                    });
                }
                // No model field: the endpoint has one and detects the language.
                let (content_type, body) = multipart(&[], pcm, rate);
                let headers = [("content-type", content_type), bearer(key)];
                let reply = self.post(&format!("{url}/v1/tools/asr"), &headers, body).await?;
                text_of(&reply).ok_or_else(|| answer("the answer has no transcript"))
            }
            Kind::Gemini { model, key, url } => {
                let Some(key) = key else {
                    return Err(SttError::MissingKey { vendor: "Gemini" });
                };
                let prompt = match language_name(&self.language) {
                    "" => GEMINI_PROMPT.to_string(),
                    name => format!("The speaker uses {name}. {GEMINI_PROMPT}"),
                };
                let audio = base64::engine::general_purpose::STANDARD.encode(pcm_to_wav(pcm, rate));
                let payload = json!({
                    "contents": [{"role": "user", "parts": [
                        {"inline_data": {"mime_type": "audio/wav", "data": audio}},
                        {"text": prompt},
                    ]}],
                    "generationConfig": {"temperature": 0.0, "maxOutputTokens": 256},
                });
                let url = format!("{url}/models/{model}:generateContent");
                let headers = [("x-goog-api-key", key.clone())];
                gemini_text(&self.post(&url, &headers, payload.to_string().into_bytes()).await?)
            }
            Kind::ChatGpt(speech) => {
                let wav = pcm_to_wav(pcm, rate);
                let heard = speech.transcribe(&wav, language_name(&self.language)).await;
                heard.map_err(|e| answer(&e.message))
            }
            Kind::Whisper { model, url, netloc } => self.whisper(model, url, netloc, pcm, rate).await,
        }
    }

    /// The OpenAI form fields.
    fn form<'a>(&'a self, model: &'a str) -> Vec<(&'a str, &'a str)> {
        let mut fields = vec![("model", model), ("response_format", "json")];
        if !self.language.is_empty() {
            fields.push(("language", &self.language));
        }
        fields
    }

    async fn whisper(&self, model: &str, url: &str, netloc: &str, pcm: &[u8], rate: u32) -> Result<String, SttError> {
        let local = |short: String, detail: String| SttError::Local { short, detail };
        let (content_type, body) = multipart(&self.form(model), &resample(pcm, rate, LOCAL_RATE), LOCAL_RATE);
        let url = format!("{url}/audio/transcriptions");
        let sent = self
            .http
            .post(&url, &[("content-type", content_type)], body, LOCAL)
            .await;
        let (status, _, reply) = sent.map_err(|e| {
            let kind = e.message.split(':').next().unwrap_or_default();
            local(
                "No local Whisper server. See Settings.".into(),
                format!(
                    "No local Whisper server answers at {netloc} ({kind}). Start it as in the README section \
                     Voice that stays on your Mac, or turn off Voice stays on this Mac in Settings > Voice."
                ),
            )
        })?;
        if (300..400).contains(&status) {
            let short = format!("Local Whisper redirected (HTTP {status}).");
            let detail = format!("Local Whisper redirected (HTTP {status}); not followed.");
            return Err(local(short, detail));
        }
        if status >= 400 {
            // No server text: it can echo the transcript or the request.
            let short = format!("Local Whisper error (HTTP {status}).");
            let detail = format!("Local Whisper error (HTTP {status}). Try again or type.");
            return Err(local(short, detail));
        }
        text_of(&reply).ok_or_else(|| {
            local(
                "Local Whisper answer unreadable.".into(),
                "Local Whisper returned an unreadable answer.".into(),
            )
        })
    }

    /// How often the scripted `fake:` speech-to-text was asked (tests).
    pub fn fake_calls(&self) -> u32 {
        match &self.kind {
            Kind::Fake(_, calls) => calls.get(),
            _ => 0,
        }
    }
}

fn language_name(code: &str) -> &str {
    match code {
        "en" => "English",
        "es" => "Spanish",
        "fr" => "French",
        "de" => "German",
        "pt" => "Portuguese",
        "ar" => "Arabic",
        "hi" => "Hindi",
        "zh" => "Chinese",
        "ja" => "Japanese",
        "ko" => "Korean",
        "ru" => "Russian",
        "it" => "Italian",
        "nl" => "Dutch",
        "pl" => "Polish",
        "tr" => "Turkish",
        "uk" => "Ukrainian",
        other => other,
    }
}
