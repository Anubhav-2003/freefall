//! The shared pooled client and the SSE reader (`providers/_http.py`).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use freefall_brain_api::{Delta, ProviderError, ReplyStream, StreamTiming};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HeaderName, HeaderValue};
use hyper::{Method, Response, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::proxy::Tunnel;
use hyper_util::client::proxy::matcher::Matcher;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tower_service::Service;

use crate::config::{Config, is_loopback};
use crate::error::parse_retry_after;
use crate::redact::Secrets;

const USER_AGENT: &str = "freefall/0.1";
const CONNECT: Duration = Duration::from_secs(10);
const READ: Duration = Duration::from_secs(60);
/// A model server on this computer may need minutes before its first token.
const LOCAL_READ: Duration = Duration::from_secs(300);
const KEEPALIVE: Duration = Duration::from_secs(120);
const WARM: Duration = Duration::from_secs(5);
const DRAIN: Duration = Duration::from_secs(1);
const MAX_LINE: usize = 16 * 1024 * 1024;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub(crate) type Client = hyper_util::client::legacy::Client<HttpsConnector<Connector>, Full<Bytes>>;

/// TCP, directly or through the proxy the environment names. Loopback is
/// always direct.
#[derive(Clone)]
pub(crate) struct Connector {
    direct: HttpConnector,
    proxies: Arc<Matcher>,
}

impl Service<Uri> for Connector {
    type Response = TokioIo<tokio::net::TcpStream>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let proxy = match uri.host() {
            Some(h) if !is_loopback(h) => self.proxies.intercept(&uri),
            _ => None,
        };
        let mut direct = self.direct.clone();
        match proxy {
            None => Box::pin(async move { Ok(direct.call(uri).await?) }),
            Some(p) => {
                if p.uri().scheme_str() != Some("http") {
                    return Box::pin(async { Err("only http:// proxies are in the native build yet".into()) });
                }
                let mut tunnel = Tunnel::new(p.uri().clone(), direct);
                if let Some(auth) = p.basic_auth() {
                    tunnel = tunnel.with_auth(auth.clone());
                }
                Box::pin(async move { Ok(tunnel.call(uri).await?) })
            }
        }
    }
}

pub(crate) fn client(cfg: &Config) -> Client {
    cfg.http
        .get_or_init(|| {
            let var = |name: &str| {
                cfg.env
                    .get(name)
                    .or_else(|| cfg.env.get(&name.to_lowercase()))
                    .cloned()
                    .unwrap_or_default()
            };
            let proxies = Matcher::builder()
                .all(var("ALL_PROXY"))
                .http(var("HTTP_PROXY"))
                .https(var("HTTPS_PROXY"))
                .no(var("NO_PROXY"))
                .build();
            let mut direct = HttpConnector::new();
            direct.enforce_http(false);
            direct.set_nodelay(true);
            direct.set_connect_timeout(Some(CONNECT));
            // The replacement wants the rustls crate named just for this.
            #[allow(deprecated)]
            let https = HttpsConnectorBuilder::new()
                .with_webpki_roots()
                .https_or_http()
                .enable_http1()
                .enable_http2()
                .wrap_connector(Connector {
                    direct,
                    proxies: Arc::new(proxies),
                });
            hyper_util::client::legacy::Client::builder(TokioExecutor::new())
                .pool_timer(TokioTimer::new())
                .timer(TokioTimer::new())
                .pool_idle_timeout(KEEPALIVE)
                .build(https)
        })
        .clone()
}

/// What every request of one adapter shares. Public for speech-to-text
/// (`brain/voice`), which posts with the same client, proxy rules and
/// redaction.
#[derive(Clone)]
pub struct Http {
    pub(crate) client: Client,
    pub(crate) secrets: Arc<Secrets>,
}

fn host_of(url: &str) -> String {
    url.parse::<Uri>()
        .ok()
        .and_then(|u| u.host().map(str::to_string))
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .to_string()
}

fn read_timeout(url: &str) -> Duration {
    if is_loopback(&host_of(url)) { LOCAL_READ } else { READ }
}

fn chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

impl Http {
    pub fn new(cfg: &Config) -> Http {
        Http {
            client: client(cfg),
            secrets: Arc::new(Secrets::new(cfg)),
        }
    }

    /// An error with its message scrubbed.
    pub fn error(&self, message: impl AsRef<str>) -> ProviderError {
        ProviderError::new(self.secrets.redact(message.as_ref()))
    }

    fn network(&self, kind: &str, detail: &str, url: &str) -> ProviderError {
        self.error(format!("{kind}: {detail} ({})", host_of(url)))
    }

    /// Send one request and wait for the response headers.
    pub async fn send(
        &self,
        url: &str,
        headers: &[(&'static str, String)],
        body: Bytes,
        timeout: Option<Duration>,
    ) -> Result<Response<Incoming>, ProviderError> {
        let mut req = hyper::Request::builder()
            .method(Method::POST)
            .uri(url)
            .header("user-agent", USER_AGENT)
            .header("accept", "*/*")
            .header("content-type", "application/json");
        for (name, value) in headers {
            let mut v = HeaderValue::from_str(value)
                .map_err(|_| self.error(format!("the {name} header holds a character HTTP does not allow")))?;
            v.set_sensitive(true);
            let name = HeaderName::from_static(name);
            if let Some(h) = req.headers_mut() {
                h.insert(name, v);
            }
        }
        let req = req
            .body(Full::new(body))
            .map_err(|_| self.error("the base URL is not a valid URL"))?;
        let wait = timeout.unwrap_or_else(|| read_timeout(url));
        match tokio::time::timeout(wait, self.client.request(req)).await {
            Err(_) => Err(self.network("ReadTimeout", "timed out", url)),
            Ok(Err(e)) => {
                let kind = if e.is_connect() {
                    "ConnectError"
                } else {
                    "RemoteProtocolError"
                };
                Err(self.network(kind, &chain(&e), url))
            }
            Ok(Ok(resp)) => Ok(resp),
        }
    }

    /// The next chunk of a body, None at its end.
    pub async fn chunk(&self, body: &mut Incoming, url: &str) -> Result<Option<Bytes>, ProviderError> {
        loop {
            match tokio::time::timeout(read_timeout(url), body.frame()).await {
                Err(_) => return Err(self.network("ReadTimeout", "timed out", url)),
                Ok(None) => return Ok(None),
                Ok(Some(Err(e))) => return Err(self.network("ReadError", &chain(&e), url)),
                Ok(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }

    pub async fn read_all(&self, body: &mut Incoming, url: &str) -> Result<Vec<u8>, ProviderError> {
        let mut out = Vec::new();
        while let Some(c) = self.chunk(body, url).await? {
            out.extend_from_slice(&c);
            if out.len() > MAX_LINE {
                return Err(self.network("RemoteProtocolError", "the reply is too large", url));
            }
        }
        Ok(out)
    }

    /// A POST answered in one piece: status, Retry-After and body.
    pub async fn post(
        &self,
        url: &str,
        headers: &[(&'static str, String)],
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<(u16, Option<f64>, Vec<u8>), ProviderError> {
        let all = async {
            let mut resp = self.send(url, headers, body.into(), Some(timeout)).await?;
            let status = resp.status().as_u16();
            let retry = retry_after(&resp);
            let bytes = self.read_all(resp.body_mut(), url).await?;
            Ok((status, retry, bytes))
        };
        tokio::time::timeout(timeout, all)
            .await
            .unwrap_or_else(|_| Err(self.network("ReadTimeout", "timed out", url)))
    }

    /// Error message only, with credentials scrubbed, cut to `limit` chars.
    pub fn safe_error_text(&self, body: &[u8], limit: usize) -> String {
        let mut text = String::from_utf8_lossy(body).into_owned();
        if let Ok(data) = serde_json::from_str::<Value>(&text) {
            let mut err = match &data {
                Value::Object(o) => o.get("error").unwrap_or(&data),
                _ => &data,
            };
            if let Some(a @ [Value::Object(first), ..]) = err.as_array().map(Vec::as_slice) {
                err = first.get("error").unwrap_or(&a[0]);
            }
            text = match err {
                Value::Object(o) => {
                    let pick = |keys: &[&str]| keys.iter().filter_map(|k| o.get(*k)).find(|v| truthy(v));
                    let mut t = pick(&["message", "type", "status"]).map_or_else(|| err.to_string(), plain);
                    let code = pick(&["code", "status"]);
                    if let Some(code @ (Value::String(_) | Value::Number(_))) = code {
                        let code = plain(code);
                        if !t.contains(&code) {
                            t = format!("{t} ({code})");
                        }
                    }
                    t
                }
                other => plain(other),
            };
        }
        let scrubbed = self.secrets.redact_provider(&text);
        freefall_pycompat::text::prefix(&scrubbed, limit).to_string()
    }

    /// The error of a reply with status 400 or more.
    pub async fn status_error(
        &self,
        mut resp: Response<Incoming>,
        url: &str,
        limit: usize,
        model_spec: &str,
    ) -> ProviderError {
        let status = resp.status().as_u16();
        let retry = retry_after(&resp);
        let body = match self.read_all(resp.body_mut(), url).await {
            Ok(b) => b,
            Err(e) => return e,
        };
        let reason = self.safe_error_text(&body, limit);
        let mut text = format!("HTTP {status} from {}", host_of(url));
        if !reason.is_empty() {
            text.push_str(": ");
            text.push_str(&reason);
        }
        if status == 404 && !model_spec.is_empty() {
            let vendor = model_spec.split(':').next().unwrap_or("");
            text.push_str(&format!(
                " Freefall asked this server for the model \"{model_spec}\", from the `provider` setting. \
                 Pick a model the server has: in the app, Settings > Models; in ~/.config/freefall/config.toml, \
                 provider = \"{vendor}:<model name>\"."
            ));
        }
        let mut e = self.error(text);
        e.status = Some(status);
        e.retry_after = retry;
        e
    }

    /// POST and hand out the SSE `data:` lines of a successful reply.
    pub(crate) async fn sse(
        &self,
        url: &str,
        headers: &[(&'static str, String)],
        body: Vec<u8>,
        sink: &mut Sink,
        model_spec: &str,
        error_limit: usize,
    ) -> Result<Sse, ProviderError> {
        let resp = self.send(url, headers, body.into(), None).await?;
        sink.mark(|t| {
            t.headers_at.get_or_insert_with(Instant::now);
        });
        if resp.status().as_u16() >= 400 {
            return Err(self.status_error(resp, url, error_limit, model_spec).await);
        }
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .filter(|v| !v.is_empty())
            .unwrap_or("no content type")
            .to_string();
        Ok(Sse {
            http: self.clone(),
            url: url.to_string(),
            content_type,
            body: Some(resp.into_body()),
            lines: Lines::default(),
            ended: false,
        })
    }

    /// Open the pooled connection ahead of the first call: a HEAD of the
    /// server's root, without a key. https and not on this computer only.
    pub async fn warm(&self, base_url: &str) -> bool {
        let Ok(u) = base_url.parse::<Uri>() else {
            return false;
        };
        let (Some("https"), Some(authority)) = (u.scheme_str(), u.authority()) else {
            return false;
        };
        if is_loopback(authority.host()) {
            return false;
        }
        let Ok(req) = hyper::Request::builder()
            .method(Method::HEAD)
            .uri(format!("https://{authority}/"))
            .header("user-agent", USER_AGENT)
            .body(Full::default())
        else {
            return false;
        };
        match tokio::time::timeout(WARM, self.client.request(req)).await {
            Ok(Ok(resp)) => {
                let _ = resp.into_body().collect().await;
                true
            }
            _ => false,
        }
    }
}

fn retry_after(resp: &Response<Incoming>) -> Option<f64> {
    parse_retry_after(resp.headers().get("retry-after").and_then(|v| v.to_str().ok()))
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// A string as it is, anything else as JSON.
pub(crate) fn plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Splits a byte stream into lines (`\n`, `\r\n` or `\r`) without scanning a
/// byte twice.
#[derive(Default)]
pub(crate) struct Lines {
    buf: Vec<u8>,
    /// Start of the unread part.
    start: usize,
    /// Everything before this holds no line end.
    scanned: usize,
    skip_lf: bool,
}

impl Lines {
    pub fn push(&mut self, chunk: &[u8]) {
        if self.start > 0 {
            self.buf.drain(..self.start);
            self.scanned -= self.start;
            self.start = 0;
        }
        self.buf.extend_from_slice(chunk);
    }

    pub fn next_line(&mut self) -> Option<&[u8]> {
        if self.skip_lf && self.start < self.buf.len() {
            self.skip_lf = false;
            if self.buf[self.start] == b'\n' {
                self.start += 1;
                self.scanned = self.scanned.max(self.start);
            }
        }
        let found = self.buf[self.scanned..].iter().position(|&b| b == b'\n' || b == b'\r');
        let Some(i) = found else {
            self.scanned = self.buf.len();
            return None;
        };
        let end = self.scanned + i;
        self.skip_lf = self.buf[end] == b'\r';
        let begin = self.start;
        self.start = end + 1;
        self.scanned = end + 1;
        Some(&self.buf[begin..end])
    }

    /// The last line, when the stream ended without a line end.
    pub fn rest(&mut self) -> Option<&[u8]> {
        let begin = self.start;
        self.start = self.buf.len();
        self.scanned = self.buf.len();
        (begin < self.buf.len()).then(|| &self.buf[begin..])
    }

    pub fn len(&self) -> usize {
        self.buf.len() - self.start
    }
}

/// The lines of one SSE reply.
pub(crate) struct Sse {
    http: Http,
    url: String,
    content_type: String,
    body: Option<Incoming>,
    lines: Lines,
    ended: bool,
}

impl Sse {
    pub async fn line(&mut self) -> Result<Option<String>, ProviderError> {
        loop {
            if let Some(l) = self.lines.next_line() {
                return Ok(Some(String::from_utf8_lossy(l).into_owned()));
            }
            if self.ended {
                return Ok(self.lines.rest().map(|l| String::from_utf8_lossy(l).into_owned()));
            }
            let Some(body) = self.body.as_mut() else {
                return Ok(None);
            };
            match self.http.chunk(body, &self.url).await? {
                Some(c) => self.lines.push(&c),
                None => self.ended = true,
            }
            if self.lines.len() > MAX_LINE {
                return Err(self.http.error("RemoteProtocolError: a stream line is too long"));
            }
        }
    }

    pub fn host(&self) -> String {
        host_of(&self.url)
    }

    pub fn no_events(&self) -> ProviderError {
        self.http.error(format!(
            "{} sent no stream events (reply type {})",
            self.host(),
            self.content_type
        ))
    }

    /// The last event has arrived: read the end of the body off the caller's
    /// path, so the connection goes back to the pool.
    pub fn finish(mut self) {
        let ended = self.ended;
        if let Some(mut body) = self.body.take().filter(|_| !ended) {
            tokio::spawn(async move {
                let _ = tokio::time::timeout(DRAIN, async { while let Some(Ok(_)) = body.frame().await {} }).await;
            });
        }
    }
}

/// The JSON events of an SSE reply: one object per `data:` line, or several
/// lines up to a blank one.
pub(crate) struct Events {
    sse: Sse,
    pending: Vec<String>,
    queued: Option<Map<String, Value>>,
    saw_data: bool,
    done: bool,
}

enum Parsed {
    Object(Map<String, Value>),
    /// Valid so far but not complete.
    Incomplete,
    Nothing,
}

fn parse(raw: &str) -> Parsed {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(o)) => Parsed::Object(o),
        // As Python: only a document cut between tokens continues.
        Err(e) if e.is_eof() && !e.to_string().contains("string") => Parsed::Incomplete,
        _ => Parsed::Nothing,
    }
}

impl Events {
    pub fn new(sse: Sse) -> Events {
        Events {
            sse,
            pending: Vec::new(),
            queued: None,
            saw_data: false,
            done: false,
        }
    }

    fn flush(&mut self) -> Option<Map<String, Value>> {
        if self.pending.is_empty() {
            return None;
        }
        let raw = self.pending.join("\n");
        self.pending.clear();
        match parse(&raw) {
            Parsed::Object(o) => Some(o),
            _ => None,
        }
    }

    pub async fn next(&mut self) -> Result<Option<Map<String, Value>>, ProviderError> {
        if let Some(o) = self.queued.take() {
            return Ok(Some(o));
        }
        while !self.done {
            let Some(line) = self.sse.line().await? else {
                self.done = true;
                if !self.saw_data {
                    return Err(self.sse.no_events());
                }
                return Ok(self.flush());
            };
            if line.is_empty() {
                if let Some(o) = self.flush() {
                    return Ok(Some(o));
                }
                continue;
            }
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = freefall_pycompat::text::strip(data);
            if data.is_empty() {
                continue;
            }
            self.saw_data = true;
            if data == "[DONE]" {
                self.done = true;
                return Ok(self.flush());
            }
            if !self.pending.is_empty() {
                self.pending.push(data.to_string());
                continue;
            }
            match parse(data) {
                Parsed::Object(o) => return Ok(Some(o)),
                Parsed::Incomplete => self.pending.push(data.to_string()),
                Parsed::Nothing => {}
            }
        }
        Ok(None)
    }

    pub fn finish(self) {
        self.sse.finish();
    }
}

/// Where an adapter's task puts its deltas and clock marks.
pub(crate) struct Sink {
    tx: mpsc::Sender<Result<Delta, ProviderError>>,
    timing: Arc<Mutex<StreamTiming>>,
    offset: usize,
}

impl Sink {
    pub fn mark(&self, f: impl FnOnce(&mut StreamTiming)) {
        if let Ok(mut t) = self.timing.lock() {
            f(&mut t);
        }
    }

    pub async fn text(&mut self, text: &str) {
        self.delta(text.to_string(), self.offset, 0).await;
    }

    pub async fn delta(&mut self, text: String, offset: usize, attempt: u32) {
        if text.is_empty() {
            return;
        }
        self.mark(|t| {
            t.first_token_at.get_or_insert_with(Instant::now);
        });
        self.offset = offset + text.chars().count();
        // A closed receiver means the task is about to be aborted.
        let _ = self.tx.send(Ok(Delta { text, offset, attempt })).await;
    }

    pub fn done(&self) {
        self.mark(|t| t.done_at = Some(Instant::now()));
    }

    /// A new attempt of the same request starts its clock again.
    pub fn restart(&self) {
        self.mark(|t| *t = StreamTiming::default());
    }
}

/// Run `f` on the current runtime, as the source of a [`ReplyStream`].
pub(crate) fn spawn_reply<F, Fut>(f: F) -> ReplyStream
where
    F: FnOnce(Sink) -> Fut,
    Fut: Future<Output = Result<(), ProviderError>> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(64);
    let timing = Arc::new(Mutex::new(StreamTiming::default()));
    let work = f(Sink {
        tx: tx.clone(),
        timing: timing.clone(),
        offset: 0,
    });
    let task = tokio::spawn(async move {
        if let Err(e) = work.await {
            let _ = tx.send(Err(e)).await;
        }
    });
    ReplyStream {
        rx,
        timing,
        task: Some(task),
    }
}

#[cfg(test)]
mod tests {
    use super::Lines;

    #[test]
    fn lines_across_chunks() {
        let whole = "data: a\r\n\r\ndata: é€\rdata: b\n\ntail".as_bytes();
        for size in 1..=whole.len() {
            let mut l = Lines::default();
            let mut got = Vec::new();
            for c in whole.chunks(size) {
                l.push(c);
                while let Some(line) = l.next_line() {
                    got.push(String::from_utf8(line.to_vec()).unwrap());
                }
            }
            if let Some(line) = l.rest() {
                got.push(String::from_utf8(line.to_vec()).unwrap());
            }
            assert_eq!(got, ["data: a", "", "data: é€", "data: b", "", "tail"], "chunk {size}");
        }
    }
}
