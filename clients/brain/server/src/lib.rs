//! The native brain on the Freefall v1 protocol: sessions, instant commands
//! and the loopback WebSocket server. Port of `src/freefall/server/` and
//! `src/freefall/instant.py`.
//!
//! Everything runs on one current-thread tokio runtime inside a `LocalSet`.
//! [`Hub::session`] runs one session over a pair of channels, so a client in
//! the same process needs no socket; [`serve`] is the WebSocket adapter.

mod audio;
mod config;
mod hub;
mod imaging;
mod instant;
mod live;
mod run;
mod session;
mod sink;
#[rustfmt::skip]
mod tlds;
mod ws;

use std::sync::Arc;

pub use config::Config;
use freefall_voice::utterance;
pub use hub::{Hub, OWNER_TOKEN_ENV, Refused, take_owner_token};
pub use ws::{serve, serve_listener};

/// The media header of a binary frame: kind, client time, sequence.
pub const HEADER: usize = 13;

/// One protocol message, either way.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// A JSON envelope.
    Text(String),
    /// A media frame. The payload is shared, never copied, from here into the
    /// frame ring.
    Binary { header: [u8; HEADER], payload: Arc<[u8]> },
}

impl Message {
    /// From a whole binary frame; None when it is shorter than the header.
    /// Copies the payload once, out of the transport's buffer.
    pub fn binary(frame: &[u8]) -> Option<Message> {
        let (header, payload) = frame.split_first_chunk::<HEADER>()?;
        Some(Message::Binary {
            header: *header,
            payload: payload.into(),
        })
    }

    /// An in-process media frame (kind 1: screen JPEG, 2: microphone PCM16).
    pub fn media(kind: u8, ts: f64, seq: u32, payload: Arc<[u8]>) -> Message {
        let mut header = [0; HEADER];
        header[0] = kind;
        header[1..9].copy_from_slice(&ts.to_be_bytes());
        header[9..].copy_from_slice(&seq.to_be_bytes());
        Message::Binary { header, payload }
    }
}
