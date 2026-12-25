//! A scripted speech service on 127.0.0.1: one reply per request, in order.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// Each request: its head, then its body.
pub type Requests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

pub struct Service {
    pub url: String,
    pub seen: Requests,
}

pub fn service(replies: Vec<(u16, &'static str)>) -> Service {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/v1", listener.local_addr().expect("address"));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for ((status, reply), stream) in replies.into_iter().zip(listener.incoming()) {
            let mut stream = stream.expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("a header");
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().expect("a length");
                }
                if line.trim().is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("the body");
            log.lock().expect("lock").push((head, body));
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nlocation: http://192.0.2.1/\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    Service { url, seen }
}

/// `ms` of 24 kHz PCM16: a square wave of `amplitude` (0 is silence).
pub fn pcm(amplitude: i16, ms: usize) -> Vec<u8> {
    let sample = |i: usize| if i / 20 % 2 == 0 { amplitude } else { -amplitude };
    (0..24 * ms).flat_map(|i| sample(i).to_le_bytes()).collect()
}
