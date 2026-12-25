//! Ask a model about one picture, twice, and time it:
//! `cargo run -p freefall-providers --example ask -- SPEC picture.jpg WIDTH HEIGHT "question"`

use std::sync::Arc;
use std::time::Instant;

use freefall_brain_api::{Frame, Message, Request, Role};
use freefall_providers::{Config, get_provider};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [spec, picture, width, height, question] = a.as_slice() else {
        eprintln!("usage: ask SPEC picture.jpg WIDTH HEIGHT \"question\"");
        std::process::exit(2);
    };
    let cfg = Config::from_env().expect("settings");
    let provider = get_provider(spec, &cfg).expect("provider");
    let t = Instant::now();
    provider.warm().await;
    println!("ready     {:.2} s", t.elapsed().as_secs_f64());
    let frame = Arc::new(Frame {
        jpeg: std::fs::read(picture).expect("picture").into(),
        width: width.parse().expect("width"),
        height: height.parse().expect("height"),
        ..Frame::default()
    });
    for _ in 0..2 {
        let t = Instant::now();
        let mut reply = provider.stream(Request {
            messages: vec![
                Message {
                    role: Role::System,
                    content: "You control a computer by writing command lines, one per line, in the form: click X Y"
                        .into(),
                },
                Message {
                    role: Role::User,
                    content: question.clone(),
                },
            ],
            images: vec![frame.clone()],
            max_tokens: 300,
        });
        let (mut first, mut text) = (None, String::new());
        while let Some(piece) = reply.next().await {
            match piece {
                Ok(d) => {
                    first.get_or_insert_with(|| t.elapsed().as_secs_f64());
                    text += &d.text;
                }
                Err(e) => println!("error: {e}"),
            }
        }
        let first = first.unwrap_or_default();
        println!(
            "first {first:.2} s, all {:.2} s: {}",
            t.elapsed().as_secs_f64(),
            text.trim()
        );
    }
}
