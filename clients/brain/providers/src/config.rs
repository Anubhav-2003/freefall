//! The part of `config.py` providers and deciders need: keys, base URLs,
//! the default model and decider, and the TOML files and environment they
//! come from. Keys stay in the (snapshot of the) environment and are never
//! printed.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

const DEFAULT_KEY_ENVS: &[(&str, &[&str])] = &[
    ("openai", &["OPENAI_API_KEY"]),
    ("anthropic", &["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"]),
    ("gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
    ("openrouter", &["OPENROUTER_API_KEY"]),
    ("deepseek", &["DEEPSEEK_API_KEY"]),
    ("vercel", &["AI_GATEWAY_API_KEY"]),
    ("openai-compatible", &["OPENAI_COMPATIBLE_API_KEY"]),
    ("ollama", &["OLLAMA_API_KEY"]),
    ("deepgram", &["DEEPGRAM_API_KEY"]),
    ("typesafe", &["TYPESAFE_API_KEY"]),
    ("dashscope", &["DASHSCOPE_API_KEY"]),
    ("dexter", &["FREEFALL_DEXTER_KEY"]),
];

const DEFAULT_BASE_URLS: &[(&str, &str)] = &[
    ("openai", "https://api.openai.com/v1"),
    ("anthropic", "https://api.anthropic.com/v1"),
    ("gemini", "https://generativelanguage.googleapis.com/v1beta"),
    ("openrouter", "https://openrouter.ai/api/v1"),
    ("deepseek", "https://api.deepseek.com"),
    ("vercel", "https://ai-gateway.vercel.sh/v1"),
    ("ollama", "http://localhost:11434/v1"),
    ("lmstudio", "http://localhost:1234/v1"),
    ("vllm", "http://localhost:8000/v1"),
    ("openai-compatible", "http://localhost:8000/v1"),
    ("gg-login", "http://127.0.0.1:5180"),
    ("whisper-local", "http://127.0.0.1:8178/v1"),
];

/// Settings a `./freefall.toml` may not set, among the ones read here.
const CWD_UNTRUSTED: &[&str] = &[
    "base_urls",
    "codex_bin",
    "stt",
    "stt_early",
    "keys",
    "key_envs",
    "decider",
    "live_provider",
    "grounder",
    "allowed_providers",
    "provider",
    "reasoning_effort",
];

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigError {
    /// A vendor whose key is not set; `env` is the variable to set.
    MissingKey { vendor: String, env: String },
    /// A feature of the Python brain that is not ported.
    NotInNativeBuild(String),
    /// Anything else, in words for the user.
    Invalid(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::MissingKey { vendor, env } => {
                let name = match vendor.as_str() {
                    "openai" => "OpenAI API",
                    "anthropic" => "Anthropic API",
                    "gemini" => "Gemini API",
                    "openrouter" => "OpenRouter API",
                    "deepseek" => "DeepSeek API",
                    "vercel" => "Vercel AI Gateway",
                    "typesafe" => "TypeSafe API",
                    other => other,
                };
                write!(f, "no {name} key (set {env})")
            }
            ConfigError::NotInNativeBuild(what) => {
                write!(f, "{what} is not in the native build yet")
            }
            ConfigError::Invalid(why) => f.write_str(why),
        }
    }
}
impl std::error::Error for ConfigError {}

fn invalid(why: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(why.into())
}

/// `"openrouter:google/x"` -> `("openrouter", "google/x")`.
pub fn split_spec(spec: &str) -> (String, String) {
    use freefall_pycompat::text::{lower, strip};
    match spec.split_once(':') {
        Some((v, rest)) => (lower(strip(v)), strip(rest).to_string()),
        None => (lower(strip(spec)), String::new()),
    }
}

/// `localhost`, `localhost.`, `127.x`, `::1`, `::ffff:127.0.0.1`. Any other
/// name may resolve off this computer.
pub fn is_loopback(host: &str) -> bool {
    let name = host
        .trim_matches(['[', ']'])
        .to_lowercase()
        .trim_end_matches('.')
        .to_string();
    if name == "localhost" {
        return true;
    }
    match name.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
            Some(v4) => v4.is_loopback(),
            None => ip.is_loopback(),
        },
        Err(_) => false,
    }
}

/// The parts of a URL `urlsplit` gives that matter here.
pub struct UrlParts<'a> {
    pub scheme: String,
    pub netloc: &'a str,
    pub host: String,
    pub port: Option<u16>,
}

#[allow(clippy::result_unit_err)] // each caller words its own error
pub fn url_parts(url: &str) -> Result<UrlParts<'_>, ()> {
    let (scheme, rest) = match url.split_once(':') {
        Some((s, r)) if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) => {
            (s.to_ascii_lowercase(), r)
        }
        _ => (String::new(), url),
    };
    let netloc = match rest.strip_prefix("//") {
        Some(r) => &r[..r.find(['/', '?', '#']).unwrap_or(r.len())],
        None => "",
    };
    let hostport = netloc.rsplit_once('@').map_or(netloc, |x| x.1);
    let (host, port) = if let Some(r) = hostport.strip_prefix('[') {
        let (h, after) = r.split_once(']').ok_or(())?;
        h.parse::<std::net::Ipv6Addr>().map_err(|_| ())?;
        (h, after.strip_prefix(':'))
    } else {
        if hostport.contains(['[', ']']) {
            return Err(());
        }
        match hostport.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        }
    };
    let port = match port {
        None | Some("") => None,
        Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => Some(p.parse::<u16>().map_err(|_| ())?),
        Some(_) => return Err(()),
    };
    Ok(UrlParts {
        scheme,
        netloc,
        host: host.to_ascii_lowercase(),
        port,
    })
}

/// "es", "ES", "pt-BR" -> "es", "es", "pt"; "" or "auto" -> "" (the service
/// detects it).
pub fn normalize_language(code: &str) -> Result<String, ConfigError> {
    let raw = freefall_pycompat::text::strip(code).to_lowercase().replace('_', "-");
    if matches!(raw.as_str(), "" | "auto" | "detect") {
        return Ok(String::new());
    }
    let base = raw.split('-').next().unwrap_or_default();
    if !(2..=3).contains(&base.len()) || !base.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(invalid(format!(
            "unknown language {}: use an ISO 639-1 code such as es, fr or pt-BR, or auto",
            freefall_pycompat::text::repr(code)
        )));
    }
    Ok(base.into())
}

/// Refuse a provider URL that would leak keys or screenshots. The error never
/// echoes the URL, which may hold a credential.
pub fn check_base_url(vendor: &str, url: &str, allow_cleartext: bool) -> Result<(), ConfigError> {
    let q = freefall_pycompat::text::repr(vendor);
    let parts = url_parts(url).map_err(|_| invalid(format!("base URL for {q} is not a valid URL")))?;
    if parts.netloc.contains('@') {
        return Err(invalid(format!("base URL for {q} must not contain credentials")));
    }
    if !matches!(parts.scheme.as_str(), "http" | "https")
        || parts.host.is_empty()
        || url.chars().any(|c| c.is_control() || c == ' ')
    {
        return Err(invalid(format!("base URL for {q} must be an http:// or https:// URL")));
    }
    if parts.scheme == "http" && !is_loopback(&parts.host) && !allow_cleartext {
        let host = freefall_pycompat::text::repr(&parts.host);
        return Err(invalid(format!(
            "base URL for {q} uses cleartext http:// to {host}, which would send keys and screenshots \
             unencrypted; use https://, an SSH tunnel to a local port, or set FREEFALL_ALLOW_CLEARTEXT_BASE_URL=1"
        )));
    }
    Ok(())
}

#[derive(Clone)]
pub struct Config {
    /// Planner spec.
    pub provider: String,
    /// Safety checker spec.
    pub decider: String,
    /// Speech-to-text spec; "off" refuses push to talk.
    pub stt: String,
    pub stt_language: String,
    /// `auto`, `on` or `off`: transcribe in the pause before the release.
    pub stt_early: String,
    /// The Live mode model, its end of speech silence, and the model that
    /// finds a described target on the screen ("" = accessibility only).
    pub live_provider: String,
    pub live_silence_ms: u32,
    pub grounder: String,
    /// Specs a client other than the app may pick besides the configured ones.
    pub allowed_providers: Vec<String>,
    pub reasoning_effort: String,
    pub coordinate_space: String,
    pub max_tokens: u32,
    /// The Codex CLI for the ChatGPT plan; "" looks in the usual folders.
    pub codex_bin: String,
    /// Its reasoning effort per planner turn; "" is the model's default.
    pub codex_effort: String,
    /// `[ollama] think`: every model, or only the listed ones.
    pub ollama_think_all: bool,
    pub ollama_think_models: Vec<String>,
    /// vendor -> env var names tried in order.
    pub key_envs: BTreeMap<String, Vec<String>>,
    pub base_urls: BTreeMap<String, String>,
    /// The environment keys and switches are read from.
    pub env: BTreeMap<String, String>,
    /// The settings the user chose (a file or an `FREEFALL_` variable).
    pub named: BTreeSet<String>,
    /// What `keep_local` changed, in plain words.
    pub kept_local: Vec<String>,
    /// Env names added with `set_key_env`: their values are secrets.
    pub(crate) extra_secret_envs: BTreeSet<String>,
    pub(crate) http: Arc<OnceLock<crate::http::Client>>,
}

/// Names of settings and variables only, never values.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set: Vec<&str> = self
            .key_envs
            .values()
            .flatten()
            .filter(|n| self.env.get(*n).is_some_and(|v| !v.is_empty()))
            .map(String::as_str)
            .collect();
        f.debug_struct("Config")
            .field("provider", &crate::redact::redact(&self.provider, self))
            .field("decider", &crate::redact::redact(&self.decider, self))
            .field("keys_set", &set)
            .finish_non_exhaustive()
    }
}

impl Default for Config {
    /// The built-in defaults with an empty environment.
    fn default() -> Self {
        Config {
            provider: "openrouter:anthropic/claude-haiku-5.5".into(),
            decider: "openai:gpt-6-luna".into(),
            stt: "openai:gpt-4o-mini-transcribe".into(),
            stt_language: String::new(),
            stt_early: "auto".into(),
            live_provider: "gemini-live:gemini-live-1".into(),
            live_silence_ms: 300,
            grounder: "gemini-computer-use:gemini-3.5-flash-lite".into(),
            allowed_providers: Vec::new(),
            reasoning_effort: String::new(),
            coordinate_space: "auto".into(),
            max_tokens: 600,
            codex_bin: String::new(),
            codex_effort: "low".into(),
            ollama_think_all: false,
            ollama_think_models: Vec::new(),
            key_envs: DEFAULT_KEY_ENVS
                .iter()
                .map(|(v, e)| (v.to_string(), e.iter().map(|s| s.to_string()).collect()))
                .collect(),
            base_urls: DEFAULT_BASE_URLS
                .iter()
                .map(|(v, u)| (v.to_string(), u.to_string()))
                .collect(),
            env: BTreeMap::new(),
            named: BTreeSet::new(),
            kept_local: Vec::new(),
            extra_secret_envs: BTreeSet::new(),
            http: Arc::default(),
        }
    }
}

impl Config {
    pub fn set_env(&mut self, name: &str, value: &str) -> &mut Self {
        self.env.insert(name.into(), value.into());
        self
    }

    fn env_value(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(String::as_str)
    }

    pub fn api_key(&self, vendor: &str) -> Option<&str> {
        self.key_envs
            .get(vendor)?
            .iter()
            .filter_map(|n| self.env_value(n))
            .find(|v| !v.is_empty())
    }

    /// The key, or which variable to set.
    pub(crate) fn require_key(&self, vendor: &str) -> Result<String, ConfigError> {
        self.api_key(vendor)
            .map(str::to_string)
            .ok_or_else(|| ConfigError::MissingKey {
                vendor: vendor.into(),
                env: self
                    .key_envs
                    .get(vendor)
                    .and_then(|e| e.first())
                    .cloned()
                    .unwrap_or_default(),
            })
    }

    /// The configured base URL before any check: only for a caller with a
    /// stricter one of its own (whisper-local: loopback only).
    pub fn base_url_unchecked(&self, vendor: &str) -> String {
        let name = format!("FREEFALL_{}_BASE_URL", vendor.to_uppercase().replace('-', "_"));
        self.env_value(&name)
            .filter(|v| !v.is_empty())
            .or_else(|| self.base_urls.get(vendor).map(String::as_str))
            .unwrap_or("")
            .trim_end_matches('/')
            .to_string()
    }

    /// The configured base URL, checked; "" when there is none.
    pub fn base_url(&self, vendor: &str) -> Result<String, ConfigError> {
        let url = self.base_url_unchecked(vendor);
        if !url.is_empty() {
            let cleartext = self.env_value("FREEFALL_ALLOW_CLEARTEXT_BASE_URL") == Some("1");
            check_base_url(vendor, &url, cleartext)?;
        }
        Ok(url)
    }

    /// True when config keeps Ollama thinking on for `model`.
    pub fn ollama_think(&self, model: &str) -> bool {
        self.ollama_think_all || self.ollama_think_models.iter().any(|m| m == model)
    }

    pub fn set_key_env(&mut self, vendor: &str, env_name: &str) {
        if !env_name.is_empty() {
            self.extra_secret_envs.insert(env_name.into());
        }
        let envs = self.key_envs.entry(vendor.into()).or_default();
        envs.retain(|n| n != env_name);
        envs.insert(0, env_name.into());
    }

    /// The process environment and the usual config files, as `load_config()`.
    pub fn from_env() -> Result<Config, ConfigError> {
        let env: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        Config::load(None, env)
    }

    /// Defaults, then the config files (`path`, else
    /// `~/.config/freefall/config.toml` and `./freefall.toml`), then `env`,
    /// then [`Config::keep_local`].
    pub fn load(path: Option<&Path>, env: BTreeMap<String, String>) -> Result<Config, ConfigError> {
        let mut cfg = Config {
            env,
            ..Config::default()
        };
        let home = cfg
            .env_value(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from);
        let expand = |p: &Path| match (&home, p.strip_prefix("~")) {
            (Some(h), Ok(rest)) => h.join(rest),
            _ => p.to_path_buf(),
        };
        let mut files: Vec<(PathBuf, bool)> = Vec::new(); // (path, from the working directory)
        match path {
            Some(p) => files.push((expand(p), false)),
            None => {
                if let Some(h) = &home {
                    files.push((h.join(".config/freefall/config.toml"), false));
                }
                files.push((PathBuf::from("freefall.toml"), true));
            }
        }
        for (p, untrusted) in files {
            cfg.read_file(&p, path.is_some(), untrusted)?;
        }
        cfg.apply_env()?;
        cfg.check_speech()?;
        cfg.keep_local();
        Ok(cfg)
    }

    fn read_file(&mut self, p: &Path, explicit: bool, untrusted: bool) -> Result<(), ConfigError> {
        let shown = p.display();
        let fail = |why: String| invalid(format!("cannot read config {shown}: {why}"));
        match std::fs::metadata(p) {
            Ok(m) if m.is_file() => {
                if m.len() > MAX_CONFIG_BYTES {
                    return Err(fail(format!("larger than {MAX_CONFIG_BYTES} bytes")));
                }
            }
            Ok(_) if explicit => return Err(fail("not a regular file".into())),
            Err(e) if explicit => return Err(fail(e.to_string())),
            _ => return Ok(()),
        }
        let text = std::fs::read_to_string(p).map_err(|e| fail(e.to_string()))?;
        self.apply_toml(text.strip_prefix('\u{feff}').unwrap_or(&text), untrusted)
            .map_err(fail)
    }

    /// Apply one TOML document; `untrusted` is a working-directory file.
    fn apply_toml(&mut self, text: &str, untrusted: bool) -> Result<(), String> {
        // The parser's own message quotes the offending line, which may hold
        // a secret: only say where.
        let data: toml::Table = toml::from_str(text).map_err(|e: toml::de::Error| {
            let line = e
                .span()
                .map_or(0, |s| text[..s.start.min(text.len())].matches('\n').count() + 1);
            format!("invalid TOML at line {line}")
        })?;
        let mut dropped = Vec::new();
        for (raw, value) in &data {
            let key = raw.replace('-', "_");
            if untrusted && CWD_UNTRUSTED.contains(&key.as_str()) {
                dropped.push(raw.as_str());
                continue;
            }
            let string = || {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("config '{key}' must be a string"))
            };
            let strings = |v: &toml::Value| -> Result<BTreeMap<String, String>, String> {
                v.as_table()
                    .and_then(|t| {
                        t.iter()
                            .map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .ok_or_else(|| format!("config '{key}' must be a table of strings"))
            };
            match key.as_str() {
                "provider" => self.provider = string()?,
                "decider" => self.decider = string()?,
                "stt" => self.stt = string()?,
                "stt_language" => self.stt_language = string()?,
                "stt_early" => self.stt_early = string()?,
                "reasoning_effort" => self.reasoning_effort = string()?,
                "coordinate_space" => self.coordinate_space = string()?,
                "codex_bin" => self.codex_bin = string()?,
                "codex_effort" => self.codex_effort = string()?,
                "live_provider" => self.live_provider = string()?,
                "grounder" => self.grounder = string()?,
                "live_silence_ms" => {
                    self.live_silence_ms = value
                        .as_integer()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or("config 'live_silence_ms' must be an integer")?;
                }
                "allowed_providers" => {
                    self.allowed_providers = value
                        .as_array()
                        .and_then(|a| a.iter().map(|x| x.as_str().map(str::to_string)).collect())
                        .ok_or("config 'allowed_providers' must be a list of strings")?;
                }
                "max_tokens" => {
                    self.max_tokens = value
                        .as_integer()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or("config 'max_tokens' must be an integer")?;
                }
                "keys" => {
                    for (vendor, env) in strings(value)? {
                        self.set_key_env(&vendor, &env);
                    }
                }
                "key_envs" => {
                    let table = value.as_table().ok_or("config 'key_envs' must be a table")?;
                    self.key_envs = table
                        .iter()
                        .map(|(k, v)| {
                            let names = v
                                .as_array()
                                .and_then(|a| a.iter().map(|x| x.as_str().map(str::to_string)).collect())
                                .ok_or("config 'key_envs' must hold lists of strings")?;
                            Ok((k.clone(), names))
                        })
                        .collect::<Result<_, String>>()?;
                }
                "base_urls" => self.base_urls.extend(strings(value)?),
                "ollama" => self.apply_ollama(value)?,
                _ => continue,
            }
            self.named.insert(key);
        }
        if !dropped.is_empty() {
            eprintln!(
                "warning: ignoring {} from ./freefall.toml (a working-directory config may not change keys, \
                 endpoints or safety checks; use the user config or --config)",
                dropped.join(", ")
            );
        }
        Ok(())
    }

    fn apply_ollama(&mut self, value: &toml::Value) -> Result<(), String> {
        let table = value.as_table().ok_or("config 'ollama' must be a table")?;
        let unknown: Vec<&str> = table.keys().filter(|k| *k != "think").map(String::as_str).collect();
        if !unknown.is_empty() {
            return Err(format!("config 'ollama' has unknown keys: {}", unknown.join(", ")));
        }
        let bad = "config 'ollama.think' must be true, false or a list of model names";
        match table.get("think") {
            None => {}
            Some(toml::Value::Boolean(b)) => {
                self.ollama_think_all = *b;
                self.ollama_think_models.clear();
            }
            Some(toml::Value::Array(a)) => {
                self.ollama_think_all = false;
                self.ollama_think_models = a
                    .iter()
                    .map(|x| x.as_str().map(str::to_string))
                    .collect::<Option<_>>()
                    .ok_or(bad)?;
            }
            Some(_) => return Err(bad.into()),
        }
        Ok(())
    }

    fn apply_env(&mut self) -> Result<(), ConfigError> {
        for (key, field) in [
            ("provider", &mut self.provider),
            ("decider", &mut self.decider),
            ("stt", &mut self.stt),
            ("stt_language", &mut self.stt_language),
            ("stt_early", &mut self.stt_early),
            ("reasoning_effort", &mut self.reasoning_effort),
            ("coordinate_space", &mut self.coordinate_space),
            ("codex_bin", &mut self.codex_bin),
            ("codex_effort", &mut self.codex_effort),
            ("live_provider", &mut self.live_provider),
            ("grounder", &mut self.grounder),
        ] {
            if let Some(v) = self.env.get(&format!("FREEFALL_{}", key.to_uppercase())) {
                field.clone_from(v);
                self.named.insert(key.into());
            }
        }
        if let Some(v) = self.env.get("FREEFALL_ALLOWED_PROVIDERS") {
            self.allowed_providers = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            self.named.insert("allowed_providers".into());
        }
        if let Some(v) = self.env.get("FREEFALL_LIVE_SILENCE_MS") {
            self.live_silence_ms = v
                .trim()
                .parse()
                .map_err(|_| invalid("FREEFALL_LIVE_SILENCE_MS must be an integer"))?;
            self.named.insert("live_silence_ms".into());
        }
        if let Some(v) = self.env.get("FREEFALL_MAX_TOKENS") {
            self.max_tokens = v.trim().parse().map_err(|_| {
                invalid(format!(
                    "FREEFALL_MAX_TOKENS must be an integer, got {}",
                    freefall_pycompat::text::repr(v)
                ))
            })?;
            self.named.insert("max_tokens".into());
        }
        Ok(())
    }

    /// The speech settings, normalized as the Python brain loads them.
    fn check_speech(&mut self) -> Result<(), ConfigError> {
        self.stt_language = normalize_language(&self.stt_language)?;
        let early = freefall_pycompat::text::strip(&self.stt_early).to_lowercase();
        if !matches!(early.as_str(), "" | "auto" | "on" | "off") {
            return Err(invalid(format!(
                "stt_early must be auto, on or off, not {} (check FREEFALL_STT_EARLY or the config file)",
                freefall_pycompat::text::repr(&self.stt_early)
            )));
        }
        self.stt_early = if early.is_empty() { "auto".into() } else { early };
        Ok(())
    }

    /// True when speech-to-text `spec` keeps the voice on this computer.
    pub fn stt_is_local(&self, spec: &str) -> bool {
        let (vendor, _) = split_spec(spec);
        match vendor.as_str() {
            // The last three are speech models the Python brain runs itself:
            // refused here, so nothing is sent.
            "fake" | "off" | "whisper-local" | "parakeet" | "canary" | "whisper" => true,
            "openai-compatible" => url_parts(&self.base_url_unchecked(&vendor)).is_ok_and(|p| is_loopback(&p.host)),
            _ => false,
        }
    }

    /// True when `spec` keeps everything on this computer (`safety/egress.py`).
    /// An Ollama cloud tag never does.
    pub fn is_local(&self, decider: bool, spec: &str) -> bool {
        let tag = spec.trim().to_lowercase();
        if tag.ends_with(":cloud") || tag.ends_with("-cloud") {
            return false;
        }
        let (vendor, rest) = split_spec(spec);
        let v = vendor.as_str();
        if decider {
            if matches!(v, "local" | "heuristic" | "none" | "fake") {
                return true;
            }
            if v == "structured" {
                return !rest.is_empty() && self.is_local(false, &rest);
            }
        } else if v == "fake" {
            return true;
        }
        if !matches!(v, "openai-compatible" | "ollama" | "lmstudio" | "vllm" | "nemotron") {
            return false;
        }
        match self.base_url(v) {
            Ok(mut url) => {
                if url.is_empty() && v == "nemotron" {
                    url = "http://127.0.0.1:8000/v1".into();
                }
                url_parts(&url).is_ok_and(|p| is_loopback(&p.host))
            }
            Err(_) => false,
        }
    }

    /// A planner on this computer keeps the safety check and the voice on
    /// it, unless the user named a decider or a speech service.
    pub fn keep_local(&mut self) {
        if !self.is_local(false, &self.provider) {
            return;
        }
        let why = format!("your model {} runs on this computer", self.provider);
        if !self.named.contains("decider") && !self.is_local(true, &self.decider) {
            self.kept_local.push(format!(
                "{why}, so the safety check uses the offline 'local' checker instead of {} \
                 (set decider to choose a hosted one)",
                self.decider
            ));
            self.decider = "local".into();
        }
        if !self.named.contains("stt") && !self.stt_is_local(&self.stt) {
            self.kept_local.push(format!(
                "{why}, so push to talk does not send your voice to {}: set stt to whisper-local to keep \
                 speech on this computer, or set stt to choose a hosted one",
                self.stt
            ));
            self.stt = "off".into();
        }
    }
}
