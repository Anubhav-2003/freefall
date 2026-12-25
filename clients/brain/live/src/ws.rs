//! One WebSocket to a model: rustls (ring) for wss, the environment's HTTP
//! proxy for hosts off this computer, and a sink that survives a reconnect.

use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use freefall_providers::{Config, is_loopback};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use hyper_util::client::proxy::matcher::Matcher;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue, Uri};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

const MAX_MESSAGE: usize = 16 << 20;
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a send waits for a reconnect in progress.
const RECONNECT_WAIT: Duration = Duration::from_secs(5);

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> Io for T {}

type Socket = WebSocketStream<Box<dyn Io>>;
pub(crate) type Source = SplitStream<Socket>;
pub(crate) type Sink = SplitSink<Socket, Message>;

/// The proxy settings of the environment.
pub(crate) struct Net {
    proxies: Matcher,
}

impl Net {
    pub fn new(cfg: &Config) -> Net {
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
        Net { proxies }
    }

    /// TCP to the host, or a CONNECT tunnel through the proxy. Loopback is
    /// always direct.
    async fn tcp(&self, secure: bool, host: &str, port: u16) -> Result<TcpStream, String> {
        let target: Uri = format!("{}://{host}:{port}", if secure { "https" } else { "http" })
            .parse()
            .map_err(|_| "bad model server address")?;
        let name = host.trim_matches(['[', ']']);
        let proxy = (!is_loopback(name)).then(|| self.proxies.intercept(&target)).flatten();
        let fail = |e: std::io::Error| format!("cannot connect: {e}");
        let Some(proxy) = proxy else {
            let tcp = TcpStream::connect((name, port)).await.map_err(fail)?;
            let _ = tcp.set_nodelay(true);
            return Ok(tcp);
        };
        let via = proxy.uri();
        if via.scheme_str() != Some("http") {
            return Err("only http:// proxies are in the native build yet".into());
        }
        let proxy_host = via.host().ok_or("bad proxy address")?.trim_matches(['[', ']']);
        let mut tcp = TcpStream::connect((proxy_host, via.port_u16().unwrap_or(80)))
            .await
            .map_err(fail)?;
        let _ = tcp.set_nodelay(true);
        let mut head = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
        if let Some(auth) = proxy.basic_auth().and_then(|a| a.to_str().ok()) {
            head.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
        }
        head.push_str("\r\n");
        tcp.write_all(head.as_bytes()).await.map_err(fail)?;
        // Byte by byte: nothing after the blank line is the proxy's.
        let mut reply = Vec::new();
        while !reply.ends_with(b"\r\n\r\n") {
            if reply.len() > 8192 {
                return Err("the proxy's answer is too long".into());
            }
            reply.push(tcp.read_u8().await.map_err(fail)?);
        }
        if reply.split(|b| *b == b' ').nth(1) != Some(b"200") {
            return Err("the proxy refused the connection".into());
        }
        Ok(tcp)
    }

    pub async fn open(&self, url: &str, headers: &[(&'static str, String)]) -> Result<(Sink, Source), String> {
        tokio::time::timeout(OPEN_TIMEOUT, self.open_now(url, headers))
            .await
            .map_err(|_| "connecting timed out".to_string())?
    }

    async fn open_now(&self, url: &str, headers: &[(&'static str, String)]) -> Result<(Sink, Source), String> {
        let mut request = url.into_client_request().map_err(|_| "bad model server address")?;
        for (name, value) in headers {
            let mut value = HeaderValue::from_str(value).map_err(|_| "an API key has characters no header takes")?;
            value.set_sensitive(true);
            request.headers_mut().insert(HeaderName::from_static(name), value);
        }
        let uri = request.uri();
        let secure = uri.scheme_str() == Some("wss");
        let host = uri.host().ok_or("bad model server address")?.to_string();
        let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
        let tcp = self.tcp(secure, &host, port).await?;
        let io: Box<dyn Io> = if secure {
            let name =
                ServerName::try_from(host.trim_matches(['[', ']']).to_string()).map_err(|_| "bad model server name")?;
            let tls = tls().connect(name, tcp).await;
            Box::new(tls.map_err(|e| format!("TLS failed: {e}"))?)
        } else {
            Box::new(tcp)
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (ws, _) = tokio_tungstenite::client_async_with_config(request, io, Some(config))
            .await
            .map_err(|e| format!("WebSocket refused: {e}"))?;
        Ok(ws.split())
    }
}

// As hyper-rustls in brain/providers: ring, not the default provider.
#[allow(deprecated)]
fn tls() -> TlsConnector {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = ClientConfig::builder_with_provider(Arc::new(crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring has the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

/// The next JSON message. Err: the socket closed, with its code.
pub(crate) async fn recv(source: &mut Source) -> Result<Value, String> {
    while let Some(message) = source.next().await {
        match message {
            Ok(Message::Text(text)) => return serde_json::from_str(&text).map_err(|_| "unreadable message".into()),
            Ok(Message::Binary(data)) => return serde_json::from_slice(&data).map_err(|_| "unreadable message".into()),
            Ok(Message::Close(frame)) => {
                return Err(frame.map_or_else(
                    || "closed (1005)".into(),
                    |f| {
                        let reason: String = f.reason.chars().take(200).collect();
                        format!(
                            "closed ({}{}{reason})",
                            u16::from(f.code),
                            if reason.is_empty() { "" } else { ", " }
                        )
                    },
                ));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Err("closed (1006)".into())
}

/// The sending half, shared with the reader, which swaps it on a reconnect.
#[derive(Default)]
pub(crate) struct Link {
    sink: Mutex<Option<Sink>>,
    up: Notify,
    closed: Cell<bool>,
}

impl Link {
    pub async fn set(&self, sink: Option<Sink>) {
        if sink.is_some() {
            self.closed.set(false);
        }
        *self.sink.lock().await = sink;
        self.up.notify_waiters();
    }

    pub async fn send(&self, text: String) -> Result<(), String> {
        let message = Utf8Bytes::from(text);
        let waited = tokio::time::timeout(RECONNECT_WAIT, async {
            loop {
                let up = self.up.notified();
                tokio::pin!(up);
                up.as_mut().enable();
                {
                    let mut sink = self.sink.lock().await;
                    if let Some(sink) = sink.as_mut() {
                        return sink
                            .send(Message::Text(message.clone()))
                            .await
                            .map_err(|e| e.to_string());
                    }
                }
                if self.closed.get() {
                    return Err("the model connection is closed".into());
                }
                up.await;
            }
        });
        waited
            .await
            .unwrap_or_else(|_| Err("the model connection is closed".into()))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.get()
    }

    /// No more sends and no reconnect. Bounded: a stuck peer is left behind.
    pub async fn close(&self, goodbye: Option<String>) {
        self.closed.set(true);
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            let mut sink = self.sink.lock().await;
            if let Some(mut sink) = sink.take() {
                if let Some(text) = goodbye {
                    let _ = sink.send(Message::Text(text.into())).await;
                }
                let _ = sink.close().await;
            }
        })
        .await;
        self.up.notify_waiters();
    }
}

/// `data` as base64 inside `before` and `after`, built once: audio and frames
/// are never copied into a JSON tree.
pub(crate) fn wrap(before: &str, data: &[u8], after: &str) -> String {
    let mut out = String::with_capacity(before.len() + after.len() + data.len().div_ceil(3) * 4);
    out.push_str(before);
    STANDARD.encode_string(data, &mut out);
    out.push_str(after);
    out
}

pub(crate) fn unbase64(text: &str) -> Vec<u8> {
    STANDARD.decode(text).unwrap_or_default()
}

/// The reader task of a backend, ended with it.
#[derive(Default)]
pub(crate) struct Tasks(std::cell::RefCell<Vec<tokio::task::JoinHandle<()>>>);

impl Tasks {
    pub fn spawn(&self, f: impl std::future::Future<Output = ()> + 'static) {
        self.0.borrow_mut().push(tokio::task::spawn_local(f));
    }

    pub fn stop(&self) {
        for task in self.0.borrow_mut().drain(..) {
            task.abort();
        }
    }
}

impl Drop for Tasks {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `value` as a string field, "" without it.
pub(crate) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn count(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Tool arguments that may arrive as a JSON string.
pub(crate) fn arguments(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| serde_json::json!({"_raw": s})),
        Some(v) if !v.is_null() => v.clone(),
        _ => serde_json::json!({}),
    }
}
