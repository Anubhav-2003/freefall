//! The loopback WebSocket in front of [`Hub::session`].

use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Message as Ws, Utf8Bytes};

use crate::{Hub, Message};

const PATH: &str = "/v1/session";
/// The largest message a client may send.
const MAX_MESSAGE: usize = 8 << 20;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Messages read ahead of the session.
const INBOUND: usize = 16;

fn loopback_only(addr: SocketAddr) -> io::Result<()> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the brain listens on loopback only",
        ))
    }
}

/// Listen on the loopback address `addr` until dropped. Must run inside a
/// `tokio::task::LocalSet`.
pub async fn serve(addr: SocketAddr, hub: Rc<Hub>) -> io::Result<()> {
    loopback_only(addr)?;
    serve_listener(TcpListener::bind(addr).await?, hub).await
}

/// [`serve`] on a listener the caller bound (to learn its port first).
pub async fn serve_listener(listener: TcpListener, hub: Rc<Hub>) -> io::Result<()> {
    loopback_only(listener.local_addr()?)?;
    // Dropping the set (this future) ends every connection.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn_local(connection(stream, hub.clone()));
                }
                // Out of file descriptors and the like: wait, do not spin.
                Err(e) => {
                    eprintln!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next() => {}
        }
    }
}

/// Browsers send an Origin: none of them gets in.
#[allow(clippy::result_large_err)] // tungstenite's callback signature
fn refuse_origin(request: &Request, response: Response) -> Result<Response, ErrorResponse> {
    if request.headers().contains_key("origin") {
        let mut refused = ErrorResponse::new(None);
        *refused.status_mut() = StatusCode::FORBIDDEN;
        return Err(refused);
    }
    Ok(response)
}

async fn connection(stream: TcpStream, hub: Rc<Hub>) {
    let _ = stream.set_nodelay(true);
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let mut path_ok = false;
    let callback = |request: &Request, response: Response| {
        path_ok = request.uri().path_and_query().is_some_and(|p| p.as_str() == PATH);
        refuse_origin(request, response)
    };
    let handshake = tokio_tungstenite::accept_hdr_async_with_config(stream, callback, Some(config));
    // A port probe or a plain HTTP client fails here, quietly.
    let Ok(Ok(ws)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await else {
        return;
    };
    let (mut sink, mut source) = ws.split();
    if !path_ok {
        let _ = sink.send(close("expected /v1/session")).await;
        return;
    }
    let (in_tx, in_rx) = mpsc::channel(INBOUND);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();

    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn_local(async move {
        while let Some(Ok(message)) = source.next().await {
            let message = match message {
                Ws::Text(text) => Message::Text(text.as_str().into()),
                Ws::Binary(data) => match Message::binary(&data) {
                    Some(m) => m,
                    // Too short for a header: an invalid frame kind.
                    None => Message::media(0, 0.0, 0, [].into()),
                },
                Ws::Close(_) => break,
                _ => continue,
            };
            if in_tx.send(message).await.is_err() {
                break;
            }
        }
    });
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Option<&'static str>>();
    let writer = tokio::task::spawn_local(async move {
        while let Some(message) = out_rx.recv().await {
            let message = match message {
                Message::Text(text) => Ws::Text(Utf8Bytes::from(text)),
                Message::Binary { header, payload } => {
                    let mut data = header.to_vec();
                    data.extend_from_slice(&payload);
                    Ws::Binary(data.into())
                }
            };
            if sink.send(message).await.is_err() {
                return;
            }
        }
        if let Ok(Some(reason)) = done_rx.await {
            let _ = sink.send(close(reason)).await;
        } else {
            let _ = sink.close().await;
        }
    });

    let refused = hub.session(in_rx, out_tx).await.err().map(|r| r.0);
    let _ = done_tx.send(refused);
    // A peer that stopped reading must not hold the connection.
    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, writer).await;
}

fn close(reason: &'static str) -> Ws {
    Ws::Close(Some(CloseFrame {
        code: CloseCode::Policy,
        reason: Utf8Bytes::from_static(reason),
    }))
}
