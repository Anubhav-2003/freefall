//! Request bodies written straight into one preallocated buffer: images are
//! base64-encoded in place, never held as strings or in a JSON tree.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use freefall_brain_api::{Frame, Message, Request};

pub(crate) struct Body(pub Vec<u8>);

impl Body {
    /// Room for `req`'s images and messages plus some JSON around them.
    pub fn for_request(req: &Request) -> Body {
        let text: usize = req.messages.iter().map(|m| m.content.len() + 64).sum();
        Body(Vec::with_capacity(images_len(&req.images) + text + text / 8 + 512))
    }

    pub fn with_capacity(n: usize) -> Body {
        Body(Vec::with_capacity(n))
    }

    pub fn raw(&mut self, s: &str) -> &mut Self {
        self.0.extend_from_slice(s.as_bytes());
        self
    }

    /// `s` as a JSON string, quotes included.
    pub fn string(&mut self, s: &str) -> &mut Self {
        // Writing a str into a Vec cannot fail.
        let _ = serde_json::to_writer(&mut self.0, s);
        self
    }

    pub fn value(&mut self, v: &serde_json::Value) -> &mut Self {
        let _ = serde_json::to_writer(&mut self.0, v);
        self
    }

    /// The base64 of `data` (no quotes).
    pub fn base64(&mut self, data: &[u8]) -> &mut Self {
        let start = self.0.len();
        self.0.resize(start + data.len().div_ceil(3) * 4, 0);
        // The slice has exactly the padded length.
        let n = STANDARD.encode_slice(data, &mut self.0[start..]).unwrap_or(0);
        self.0.truncate(start + n);
        self
    }

    /// `"data:image/jpeg;base64,..."`, quotes included.
    pub fn data_url(&mut self, f: &Frame) -> &mut Self {
        self.raw("\"data:image/jpeg;base64,").base64(&f.jpeg).raw("\"")
    }

    /// A comma unless this opens an array or object.
    pub fn sep(&mut self) -> &mut Self {
        if !matches!(self.0.last(), Some(b'[' | b'{') | None) {
            self.0.push(b',');
        }
        self
    }
}

pub(crate) fn images_len(images: &[Arc<Frame>]) -> usize {
    images.iter().map(|f| f.jpeg.len().div_ceil(3) * 4 + 128).sum()
}

/// The messages with the images' home marked: `(role, content, take_images)`.
/// Images go with the last user message; one is added when the last message
/// is not the user's.
pub(crate) fn turns<'a>(messages: &[&'a Message], images: bool) -> Vec<(&'a str, Option<&'a str>, bool)> {
    let mut out: Vec<(&str, Option<&str>, bool)> = messages
        .iter()
        .map(|m| (m.role.as_str(), Some(m.content.as_str()), false))
        .collect();
    if images {
        match out.last_mut() {
            Some(last) if last.0 == "user" => last.2 = true,
            _ => out.push(("user", None, true)),
        }
    }
    out
}
