//! Scrub credentials from text before it is shown or logged (`redact.py`).

use std::sync::LazyLock;

use freefall_pycompat::pattern::Flags;
use freefall_pycompat::re::{PyRe, group};

use crate::config::{Config, url_parts};

const MARK: &str = "[redacted]";
const MAX_SCAN_CHARS: usize = 64 * 1024;
const MIN_SECRET_LEN: usize = 8;
const AUTH: &str =
    r"(?:Token|ApiKey|API-Key|OAuth|Digest|Negotiate|Hawk|Mutual|HOBA|MAC|HMAC|AWS4-HMAC-SHA256|SCRAM-SHA-[0-9]+)";

/// The values to scrub, gathered once from a [`Config`].
#[derive(Clone, Default)]
pub struct Secrets {
    /// Longest first.
    values: Vec<String>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secrets({})", self.values.len())
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let escaped = b
            .get(i + 1..i + 3)
            .filter(|h| b[i] == b'%' && h.iter().all(u8::is_ascii_hexdigit));
        if let Some(hex) = escaped {
            let hex = std::str::from_utf8(hex).unwrap_or("0");
            out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Secrets {
    pub fn new(cfg: &Config) -> Secrets {
        let named: Vec<&String> = cfg.key_envs.values().flatten().chain(&cfg.extra_secret_envs).collect();
        let mut values: Vec<String> = Vec::new();
        for (name, value) in &cfg.env {
            let upper = name.to_uppercase();
            if named.contains(&name)
                || ["_API_KEY", "_KEY", "_TOKEN", "_SECRET"]
                    .iter()
                    .any(|s| upper.ends_with(s))
            {
                values.push(value.clone());
            }
            if upper.ends_with("_PROXY") && upper != "NO_PROXY" {
                let url = if value.contains("://") {
                    value.clone()
                } else {
                    format!("//{value}")
                };
                let netloc = match url_parts(&url) {
                    Ok(p) => p.netloc,
                    // "//host" has no scheme.
                    Err(()) => "",
                };
                let password = netloc.rsplit_once('@').and_then(|(auth, _)| auth.split_once(':'));
                if let Some((_, password)) = password {
                    values.push(password.to_string());
                    values.push(percent_decode(password));
                }
            }
        }
        values.retain(|v| v.chars().count() >= MIN_SECRET_LEN);
        values.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then_with(|| a.cmp(b)));
        values.dedup();
        Secrets { values }
    }

    /// Configured key values, URL credentials and token shapes replaced.
    pub fn redact(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut text = freefall_pycompat::text::prefix(text, MAX_SCAN_CHARS).to_string();
        for value in &self.values {
            if text.contains(value.as_str()) {
                text = text.replace(value.as_str(), MARK);
            }
        }
        if text.contains("://") {
            text = TOKEN.sub(&text, 0, |c| scrub_url_credentials(group(c, 0)));
        }
        for (pattern, keep, tail) in PATTERNS.iter() {
            text = pattern.sub(&text, 0, |c| {
                let kept = if *keep { group(c, 1) } else { "" };
                format!("{kept}{tail}{MARK}")
            });
        }
        text
    }

    /// `redact`, then [`scrub_long_tokens`]: for a provider's error message.
    pub fn redact_provider(&self, text: &str) -> String {
        scrub_long_tokens(&self.redact(text))
    }
}

pub fn redact(text: &str, cfg: &Config) -> String {
    Secrets::new(cfg).redact(text)
}

pub fn redact_provider_text(text: &str, cfg: &Config) -> String {
    Secrets::new(cfg).redact_provider(text)
}

fn ci() -> Flags {
    Flags {
        ignore_case: true,
        ..Flags::default()
    }
}

static TOKEN: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"\S+"));

fn scrub_url_credentials(token: &str) -> String {
    let (Some(start), Some(at)) = (token.find("://"), token.rfind('@')) else {
        return token.to_string();
    };
    if at < start + 3 {
        return token.to_string();
    }
    format!("{}://{MARK}{}", &token[..start], &token[at..])
}

/// (pattern, keep group 1, text between it and the mark).
static PATTERNS: LazyLock<Vec<(PyRe, bool, &'static str)>> = LazyLock::new(|| {
    let plain = Flags::default();
    let list: Vec<(String, Flags, bool, &'static str)> = vec![
        (r"\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=\-]{6,}".into(), ci(), true, " "),
        (
            format!(r#"(authorization\"?\s*[:=]\s*\"?{AUTH}\s+)[^\s\"',;&}}]{{6,}}"#),
            ci(),
            true,
            "",
        ),
        (
            format!(r#"(authorization\"?\s*[:=]\s*\"?)(?!\s*(?:(?:Bearer|Basic)|{AUTH})\b)[^\r\n\"']+"#),
            ci(),
            true,
            "",
        ),
        (
            r#"([?&;](?:key|api[_-]?key|apikey|access[_-]?token|token|secret|sig|signature|x-amz-signature|x-amz-security-token|x-amz-credential|x-goog-signature|x-goog-credential)=)[^&\s\"'<>]+"#.into(),
            ci(),
            true,
            "",
        ),
        (
            format!(r#"((?:x-goog-api-key|x-api-key|api[_-]?key|access[_-]?token|authorization)\"?\s*[:=]\s*\"?)(?!Bearer\b|Basic\b|{AUTH}\b)[^\s\"',;&}}]{{6,}}"#),
            ci(),
            true,
            "",
        ),
        (
            r#"(\b(?:signature|accountkey|sharedaccesskey|sharedaccesssignature)\"?\s*=\s*\"?)[^\s\"',;&}]{6,}"#.into(),
            ci(),
            true,
            "",
        ),
        (r"\bsk-[A-Za-z0-9_\-]{8,}".into(), plain, false, ""),
        (r"\bxox[abposr]-[A-Za-z0-9\-]{8,}".into(), plain, false, ""),
        (r"\bvck_[A-Za-z0-9_\-]{16,}".into(), plain, false, ""),
        (r"\bAIza[0-9A-Za-z_\-]{30,}".into(), plain, false, ""),
        (
            r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}".into(),
            plain,
            false,
            "",
        ),
    ];
    list.into_iter()
        .map(|(p, f, keep, tail)| (PyRe::new(&p, f), keep, tail))
        .collect()
});

static KEYISH_RUN: LazyLock<PyRe> =
    LazyLock::new(|| PyRe::plain(r"(?<![A-Za-z0-9_\-*+/=])[A-Za-z0-9_\-*+/=]{12,}(?![A-Za-z0-9_\-*+/=])"));
static SUPPORT_ID: LazyLock<PyRe> = LazyLock::new(|| PyRe::new(r"(?:req_|gen-)[A-Za-z0-9]", ci()));
static ID_LABEL: LazyLock<PyRe> = LazyLock::new(|| {
    PyRe::new(
        r#"\b(?:request[\s_-]?id|cf[\s_-]?ray|trace[\s_-]?id|trace|correlation[\s_-]?id)[\"']?\s*(?:[:=]|is)?\s*[\"'`(]?\s*$"#,
        ci(),
    )
});

fn looks_random(piece: &str) -> bool {
    if piece.len() < 16 {
        return false;
    }
    let digits = piece.chars().filter(char::is_ascii_digit).count();
    let letters = piece.chars().filter(char::is_ascii_alphabetic).count();
    let distinct: std::collections::HashSet<char> = piece.chars().collect();
    digits >= 2 && letters >= 2 && distinct.len() >= 10
}

fn looks_base64(run: &str) -> bool {
    let compact: String = run.chars().filter(char::is_ascii_alphanumeric).collect();
    if compact.len() < 20 || !looks_random(&compact) {
        return false;
    }
    let kinds: Vec<u8> = compact
        .bytes()
        .map(|c| {
            if c.is_ascii_digit() {
                0
            } else if c.is_ascii_uppercase() {
                1
            } else {
                2
            }
        })
        .collect();
    let switches = kinds.windows(2).filter(|w| w[0] != w[1]).count();
    switches as f64 >= 0.3 * compact.len() as f64
}

/// Key-like tokens of no known shape scrubbed; request and trace ids kept.
pub fn scrub_long_tokens(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let text = freefall_pycompat::text::prefix(text, MAX_SCAN_CHARS);
    KEYISH_RUN.sub(text, 0, |c| {
        let m = c.get(0).map_or((0, ""), |m| (m.start(), m.as_str()));
        let (start, run) = m;
        let before = &text[..start];
        let tail_at = before.char_indices().rev().nth(39).map_or(0, |x| x.0);
        if SUPPORT_ID.match_(run).is_some() || ID_LABEL.is_search(&before[tail_at..]) {
            return run.to_string();
        }
        if run.contains("****") && run.chars().any(|c| c.is_ascii_alphanumeric()) {
            return MARK.to_string();
        }
        if run.split(['-', '_', '*', '+', '/', '=']).any(looks_random)
            || (run.contains(['+', '/', '=']) && looks_base64(run))
        {
            return MARK.to_string();
        }
        run.to_string()
    })
}
