//! The contract between the parts of the native brain. Everything that
//! crosses a crate boundary is here, so providers, the safety gate and the
//! planner loop build and test on their own.
//!
//! Concurrency model: one current-thread tokio runtime. Traits are object
//! safe and return boxed futures; dropping a future or a [`ReplyStream`]
//! cancels the request behind it (that is how Esc twice stops a reply).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Map, Value};
use tokio::sync::mpsc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// One captured JPEG frame. Shared, never copied: the bytes are handed from
/// the socket (or the in-process client) to the provider by reference count.
#[derive(Debug, Clone, Default)]
pub struct Frame {
    pub jpeg: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    /// Session clock, seconds, at capture.
    pub t: f64,
    pub seq: u64,
    pub label: String,
    pub meta: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub messages: Vec<Message>,
    /// In prompt order; attached to the last user message.
    pub images: Vec<Arc<Frame>>,
    pub max_tokens: u32,
}

/// A text delta: `offset` is its position (in chars) in the reply's text for
/// this `attempt`; a reply that starts over counts `attempt` up from 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    pub text: String,
    pub offset: usize,
    pub attempt: u32,
}

/// Clock marks of one streamed request.
#[derive(Debug, Clone)]
pub struct StreamTiming {
    pub request_start: Instant,
    pub headers_at: Option<Instant>,
    pub first_token_at: Option<Instant>,
    pub done_at: Option<Instant>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Stopped at the output token limit: the last line may be cut.
    pub truncated: bool,
}

impl Default for StreamTiming {
    fn default() -> Self {
        StreamTiming {
            request_start: Instant::now(),
            headers_at: None,
            first_token_at: None,
            done_at: None,
            input_tokens: None,
            output_tokens: None,
            truncated: false,
        }
    }
}

/// A failed request. The message never holds a key (adapters redact it).
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderError {
    pub message: String,
    pub status: Option<u16>,
    pub retry_after: Option<f64>,
}

impl ProviderError {
    pub fn new(message: impl Into<String>) -> Self {
        ProviderError {
            message: message.into(),
            status: None,
            retry_after: None,
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ProviderError {}

/// A reply as it streams in. `None` from [`ReplyStream::next`] is a clean
/// end; an error is always the last item. Dropping it aborts the request.
pub struct ReplyStream {
    pub rx: mpsc::Receiver<Result<Delta, ProviderError>>,
    pub timing: Arc<Mutex<StreamTiming>>,
    /// The task that reads the socket.
    pub task: Option<tokio::task::JoinHandle<()>>,
}

impl ReplyStream {
    pub async fn next(&mut self) -> Option<Result<Delta, ProviderError>> {
        self.rx.recv().await
    }
    pub fn timing(&self) -> StreamTiming {
        self.timing.lock().map(|t| t.clone()).unwrap_or_default()
    }
}

impl Drop for ReplyStream {
    fn drop(&mut self) {
        if let Some(t) = &self.task {
            t.abort();
        }
    }
}

/// How the planner model writes coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Space {
    #[default]
    Pixels,
    Norm1000,
}

impl Space {
    pub fn as_str(self) -> &'static str {
        match self {
            Space::Pixels => "pixels",
            Space::Norm1000 => "norm1000",
        }
    }
}

pub trait Provider {
    /// The spec: `openai:gpt-6.1-terra`.
    fn name(&self) -> &str;
    fn supports_images(&self) -> bool {
        true
    }
    fn space(&self) -> Space {
        Space::Pixels
    }
    /// Start a request on the current runtime.
    fn stream(&self, req: Request) -> ReplyStream;
    /// Open the connection ahead of the first request (no request is sent).
    fn warm(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Predicate,
    Choice,
    Score,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub name: &'static str,
    pub kind: Kind,
    pub instructions: &'static str,
    pub options: Vec<String>,
    /// For a score: answers run 0..levels-1.
    pub levels: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Answer {
    pub name: String,
    pub probability: Option<f64>,
    pub choice: Option<String>,
    /// As the backend sent it, unvalidated: the gate asks on NaN or out of range.
    pub score: Option<f64>,
    pub latency_ms: f64,
    pub backend: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecideError {
    /// It answered with nothing usable. Fails closed: the gate asks.
    Malformed(String),
    /// It could not be reached. The gate falls back to the offline check.
    Unavailable(String),
}

pub trait Decider {
    fn name(&self) -> &str;
    /// It cannot see images: the gate never scores below the offline check.
    fn text_only(&self) -> bool {
        false
    }
    fn decide<'a>(
        &'a self,
        questions: &'a [Question],
        text: &'a str,
        images: &'a [Arc<Frame>],
    ) -> BoxFuture<'a, Result<Vec<Answer>, DecideError>>;
}

/// The standard questions, worded exactly as `freefall/decide/base.py`.
pub mod questions;
