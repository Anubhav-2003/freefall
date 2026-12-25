//! Adapters against a scripted server on 127.0.0.1. Nothing leaves the machine.

use std::sync::Arc;
use std::time::Duration;

use freefall_brain_api::{DecideError, Frame, Message, ProviderError, ReplyStream, Request, Role, Space, questions};
use freefall_providers::{Config, ConfigError, blip_delay, get_decider, get_provider, next_step, spec_problem};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const KEY: &str = "test-secret-key-0123456789abcdef";

#[derive(Debug)]
struct Seen {
    path: String,
    headers: String,
    body: Value,
    connection: usize,
}

#[derive(Clone)]
struct Reply {
    status: u16,
    /// Written one by one, each flushed, as HTTP chunks.
    chunks: Vec<Vec<u8>>,
    /// Keep the body open after the chunks.
    hang: bool,
}

fn reply(status: u16, body: &str) -> Reply {
    Reply {
        status,
        chunks: vec![body.as_bytes().to_vec()],
        hang: false,
    }
}

/// SSE events, cut into `size`-byte chunks.
fn sse(events: &[&str], size: usize) -> Reply {
    let body: String = events.iter().map(|e| format!("data: {e}\r\n\r\n")).collect();
    Reply {
        status: 200,
        chunks: body.as_bytes().chunks(size).map(<[u8]>::to_vec).collect(),
        hang: false,
    }
}

fn hung_up(closed: &mpsc::UnboundedSender<()>) {
    let _ = closed.send(());
}

/// Serve `replies` in order (the last one repeats). The second channel tells
/// when a client closed a connection.
async fn server(replies: Vec<Reply>) -> (String, mpsc::UnboundedReceiver<Seen>, mpsc::UnboundedReceiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (seen_tx, seen_rx) = mpsc::unbounded_channel();
    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    let replies = Arc::new(std::sync::Mutex::new((replies, 0usize)));
    tokio::spawn(async move {
        let mut connection = 0;
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            connection += 1;
            let (replies, seen, closed) = (replies.clone(), seen_tx.clone(), closed_tx.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                loop {
                    let head_end = loop {
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                        let mut tmp = [0; 4096];
                        match sock.read(&mut tmp).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                            _ => return hung_up(&closed),
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(str::to_string))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    while buf.len() < head_end + length {
                        let mut tmp = [0; 4096];
                        let n = sock.read(&mut tmp).await.unwrap();
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = serde_json::from_slice(&buf[head_end..head_end + length]).unwrap_or(Value::Null);
                    buf.drain(..head_end + length);
                    let _ = seen.send(Seen {
                        path: head.split_whitespace().nth(1).unwrap().into(),
                        headers: head.to_lowercase(),
                        body,
                        connection,
                    });
                    let r = {
                        let mut g = replies.lock().unwrap();
                        let i = g.1.min(g.0.len() - 1);
                        g.1 += 1;
                        g.0[i].clone()
                    };
                    let head = format!(
                        "HTTP/1.1 {} X\r\ncontent-type: text/event-stream\r\nretry-after: 2\r\ntransfer-encoding: chunked\r\n\r\n",
                        r.status
                    );
                    sock.write_all(head.as_bytes()).await.unwrap();
                    for c in &r.chunks {
                        let mut out = format!("{:x}\r\n", c.len()).into_bytes();
                        out.extend_from_slice(c);
                        out.extend_from_slice(b"\r\n");
                        if sock.write_all(&out).await.is_err() {
                            {
                                let _ = closed.send(());
                                return;
                            }
                        }
                        let _ = sock.flush().await;
                        tokio::task::yield_now().await;
                    }
                    if r.hang {
                        let mut tmp = [0; 16];
                        while matches!(sock.read(&mut tmp).await, Ok(n) if n > 0) {}
                        {
                            let _ = closed.send(());
                            return;
                        }
                    }
                    if sock.write_all(b"0\r\n\r\n").await.is_err() {
                        {
                            let _ = closed.send(());
                            return;
                        }
                    }
                }
            });
        }
    });
    (url, seen_rx, closed_rx)
}

fn run(f: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(20), f)
                .await
                .expect("test timed out");
        });
}

fn config(url: &str) -> Config {
    let mut cfg = Config::default();
    for env in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "OPENROUTER_API_KEY",
    ] {
        cfg.set_env(env, KEY);
    }
    for env in ["DEEPSEEK_API_KEY", "AI_GATEWAY_API_KEY", "TYPESAFE_API_KEY"] {
        cfg.set_env(env, KEY);
    }
    for v in cfg.base_urls.values_mut() {
        v.clone_from(&url.to_string());
    }
    cfg.base_urls.insert("typesafe".into(), url.into());
    cfg.base_urls.insert("nemotron".into(), url.into());
    cfg
}

fn request(images: usize) -> Request {
    let frame = Arc::new(Frame {
        jpeg: Arc::from(&b"\xff\xd8jpg"[..]),
        width: 100,
        height: 100,
        ..Frame::default()
    });
    Request {
        messages: vec![
            Message {
                role: Role::System,
                content: "sys \"q\"".into(),
            },
            Message {
                role: Role::User,
                content: "go".into(),
            },
        ],
        images: vec![frame; images],
        max_tokens: 600,
    }
}

async fn collect(mut s: ReplyStream) -> (String, Option<ProviderError>) {
    let mut text = String::new();
    while let Some(item) = s.next().await {
        match item {
            Ok(d) => {
                assert_eq!(d.offset, text.chars().count());
                text.push_str(&d.text);
            }
            Err(e) => {
                assert!(s.next().await.is_none(), "an error is the last item");
                return (text, Some(e));
            }
        }
    }
    (text, None)
}

const B64: &str = "/9hqcGc=";

#[test]
fn openai_compatible_streams_split_anywhere() {
    run(async {
        let events = [
            r#"{"choices":[{"delta":{"content":"click é€ "}}]}"#,
            r#"{"choices":[{"delta":{"content":"1 2\n"},"finish_reason":"length"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#,
            "[DONE]",
        ];
        for size in [1, 3, 7, 1000] {
            let (url, mut seen, _) = server(vec![sse(&events, size)]).await;
            let p = get_provider("ollama:qwen3-vl:8b", &config(&url)).unwrap();
            assert_eq!(p.space(), Space::Norm1000);
            let mut s = p.stream(request(2));
            let mut text = String::new();
            while let Some(d) = s.next().await {
                text.push_str(&d.unwrap().text);
            }
            assert_eq!(text, "click é€ 1 2\n", "chunk {size}");
            let t = s.timing();
            assert!(t.truncated && t.headers_at.is_some() && t.first_token_at.is_some() && t.done_at.is_some());
            assert_eq!((t.input_tokens, t.output_tokens), (Some(7), Some(3)));
            let got = seen.recv().await.unwrap();
            assert_eq!(got.path, "/chat/completions");
            assert!(!got.headers.contains("authorization"), "no key for stock Ollama");
            assert_eq!(got.body["think"], false);
            assert_eq!(got.body["max_tokens"], 600);
            let content = &got.body["messages"][1]["content"];
            assert_eq!(content[0]["image_url"]["url"], format!("data:image/jpeg;base64,{B64}"));
            assert_eq!(content[2], json!({"type": "text", "text": "go"}));
        }
    });
}

#[test]
fn connection_is_reused() {
    run(async {
        let events = [r#"{"choices":[{"delta":{"content":"a"}}]}"#, "[DONE]"];
        let (url, mut seen, _) = server(vec![sse(&events, 50)]).await;
        let p = get_provider("vllm:m", &config(&url)).unwrap();
        for _ in 0..3 {
            assert_eq!(collect(p.stream(request(0))).await.0, "a");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for _ in 0..3 {
            assert_eq!(seen.recv().await.unwrap().connection, 1);
        }
        p.warm().await; // loopback: nothing is sent
        assert!(seen.try_recv().is_err());
    });
}

#[test]
fn dropping_the_stream_aborts_and_deltas_arrive_at_once() {
    run(async {
        let mut r = sse(&[r#"{"choices":[{"delta":{"content":"first"}}]}"#], 1000);
        r.hang = true;
        let (url, _seen, mut closed) = server(vec![r]).await;
        let p = get_provider("lmstudio:m", &config(&url)).unwrap();
        let mut s = p.stream(request(0));
        assert_eq!(s.next().await.unwrap().unwrap().text, "first");
        drop(s);
        closed.recv().await.expect("the connection was closed");
    });
}

#[test]
fn anthropic() {
    run(async {
        let events = [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":11}}}"#,
            r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"x"}}"#,
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"wait 5"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":4}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let (url, mut seen, _) = server(vec![sse(&events, 5), sse(&events[..3], 500)]).await;
        let p = get_provider("claude:claude-haiku-5-5", &config(&url)).unwrap();
        let mut s = p.stream(request(1));
        assert_eq!(s.next().await.unwrap().unwrap().text, "wait 5");
        assert!(s.next().await.is_none());
        let t = s.timing();
        assert_eq!(
            (t.input_tokens, t.output_tokens, t.truncated),
            (Some(11), Some(4), true)
        );
        let got = seen.recv().await.unwrap();
        assert!(got.headers.contains(&format!("x-api-key: {KEY}")) && got.headers.contains("anthropic-version"));
        assert_eq!(
            (got.body["system"].as_str(), got.body["max_tokens"].as_u64()),
            (Some("sys \"q\""), Some(2648))
        );
        assert_eq!(got.body["messages"][0]["content"][0]["source"]["data"], B64);
        assert_eq!(got.body["messages"][0]["content"][1]["text"], "go");

        let (_, e) = collect(p.stream(request(0))).await;
        assert_eq!(e.unwrap().message, "Anthropic stream ended before message_stop");
    });
}

#[test]
fn openai_responses() {
    run(async {
        let ok = sse(
            &[
                r#"{"type":"response.output_text.delta","delta":"hi"}"#,
                r#"{"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":2}}}"#,
            ],
            9,
        );
        let failed = sse(
            &[r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"boom"}}}"#],
            90,
        );
        let (url, mut seen, _) = server(vec![ok, failed, sse(&["nonsense"], 90), reply(200, "{}")]).await;
        let p = get_provider("openai:gpt-6.1-terra", &config(&url)).unwrap();
        assert_eq!(collect(p.stream(request(1))).await, ("hi".into(), None));
        let got = seen.recv().await.unwrap();
        assert_eq!(got.path, "/responses");
        assert_eq!(got.body["input"][1]["content"][0]["type"], "input_text");
        assert_eq!(
            got.body["input"][1]["content"][1]["image_url"],
            format!("data:image/jpeg;base64,{B64}")
        );
        assert_eq!(got.body["max_output_tokens"], 600);
        let message = |s| async { collect(s).await.1.unwrap().message };
        assert_eq!(
            message(p.stream(request(0))).await,
            "OpenAI Responses: response.failed: boom (server_error)"
        );
        assert_eq!(
            message(p.stream(request(0))).await,
            "127.0.0.1 sent a reply that is not valid JSON"
        );
        assert_eq!(
            message(p.stream(request(0))).await,
            "127.0.0.1 sent no stream events (reply type text/event-stream)"
        );
    });
}

#[test]
fn gemini_retries_without_thinking() {
    run(async {
        let refused = reply(
            400,
            r#"{"error":{"code":400,"message":"Thinking level is not supported","status":"INVALID_ARGUMENT"}}"#,
        );
        let ok = sse(
            &[
                r#"{"candidates":[{"content":{"parts":[{"text":"skip","thought":true},{"text":"ok"}]}}],"usageMetadata":{"promptTokenCount":5}}"#,
            ],
            11,
        );
        let (url, mut seen, _) = server(vec![refused, ok]).await;
        let p = get_provider("google:models/gemini-3.5-flash-lite", &config(&url)).unwrap();
        assert_eq!(p.name(), "gemini:gemini-3.5-flash-lite");
        assert_eq!(collect(p.stream(request(1))).await, ("ok".into(), None));
        let first = seen.recv().await.unwrap();
        assert_eq!(
            first.path,
            "/models/gemini-3.5-flash-lite:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            first.body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "minimal"
        );
        assert_eq!(first.body["contents"][0]["parts"][0]["inline_data"]["data"], B64);
        let second = seen.recv().await.unwrap();
        assert!(second.body["generationConfig"].get("thinkingConfig").is_none());
        assert_eq!(second.body["generationConfig"]["maxOutputTokens"], 2648);
        // Remembered for later turns.
        assert_eq!(collect(p.stream(request(0))).await.0, "ok");
        assert!(
            seen.recv().await.unwrap().body["generationConfig"]
                .get("thinkingConfig")
                .is_none()
        );
    });
}

#[test]
fn routed_vendors() {
    run(async {
        let ok = sse(&[r#"{"choices":[{"delta":{"content":"x"}}]}"#, "[DONE]"], 64);
        let mandatory = reply(
            400,
            r#"{"error":{"message":"Reasoning is mandatory for this endpoint","code":400}}"#,
        );
        let (url, mut seen, _) = server(vec![mandatory, ok.clone()]).await;
        let p = get_provider("openrouter:google/gemini-4", &config(&url)).unwrap();
        assert_eq!(p.space(), Space::Norm1000);
        assert_eq!(collect(p.stream(request(0))).await, ("x".into(), None));
        assert_eq!(seen.recv().await.unwrap().body["reasoning"], json!({"enabled": false}));
        let second = seen.recv().await.unwrap();
        assert!(second.headers.contains("x-title: freefall"));
        assert_eq!(second.body["max_tokens"], 2648);
        assert_eq!(second.body["reasoning"]["effort"], "low");

        let (url, mut seen, _) = server(vec![ok]).await;
        let p = get_provider("deepseek:deepseek-flash", &config(&url)).unwrap();
        assert_eq!(p.space(), Space::Norm1000);
        collect(p.stream(request(0))).await;
        assert_eq!(seen.recv().await.unwrap().body["thinking"]["type"], "disabled");

        let call = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"click","arguments":"{\"x\":3,"}}]}}]}"#;
        let rest = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"y\":4}"}}]}}]}"#;
        let (url, _seen, _) = server(vec![sse(&[call, rest, "[DONE]"], 33)]).await;
        let p = get_provider("vercel:a/b", &config(&url)).unwrap();
        assert_eq!(collect(p.stream(request(0))).await.0, "\nclick 3 4\n");
    });
}

#[test]
fn errors_never_hold_a_key() {
    run(async {
        let echo = format!(
            r#"{{"error":{{"message":"bad key {KEY} Authorization: Bearer {KEY}","code":"invalid_api_key"}}}}"#
        );
        let inline = format!(r#"{{"error":{{"message":"echo {KEY}"}}}}"#);
        let specs = [
            "openai:m",
            "anthropic:m",
            "gemini:gemini-2.5-pro",
            "openrouter:a/b",
            "deepseek:d",
            "vercel:a/b",
            "ollama:m",
        ];
        for spec in specs {
            let (url, _seen, _) = server(vec![reply(401, &echo), sse(&[&inline], 99)]).await;
            let cfg = config(&url);
            let p = get_provider(spec, &cfg).unwrap();
            let e = collect(p.stream(request(1))).await.1.unwrap();
            assert_eq!(e.status, Some(401), "{spec}");
            assert!(
                e.message.starts_with("HTTP 401 from 127.0.0.1: bad key [redacted]"),
                "{}",
                e.message
            );
            assert!(next_step(&e).unwrap().starts_with("Re-enter the key"));
            assert!(blip_delay(&e).is_none());
            let inline_error = collect(p.stream(request(0))).await.1.unwrap();
            assert!(
                !format!("{e:?}{inline_error:?}{cfg:?}").contains(KEY),
                "{spec}: {inline_error:?}"
            );
        }
        let (url, _seen, _) = server(vec![reply(503, "busy"), reply(404, "nope")]).await;
        let p = get_provider("ollama:m", &config(&url)).unwrap();
        let e = collect(p.stream(request(0))).await.1.unwrap();
        assert_eq!((blip_delay(&e), e.retry_after), (Some(2.0), Some(2.0)));
        let e = collect(p.stream(request(0))).await.1.unwrap();
        assert!(
            e.message
                .contains("Freefall asked this server for the model \"ollama:m\"")
        );

        // A closed port is a blip.
        let p = get_provider("ollama:m", &config("http://127.0.0.1:1")).unwrap();
        let e = collect(p.stream(request(0))).await.1.unwrap();
        assert!(e.message.starts_with("ConnectError: "), "{}", e.message);
        assert_eq!(blip_delay(&e), Some(1.0));
    });
}

#[test]
fn deciders() {
    run(async {
        let q = [questions::risk()];
        let frames = request(1).images;

        let ok = r#"{"answers":[{"name":"risk","type":"score","score":4,"confidence":0.9}]}"#;
        let (url, mut seen, _) = server(vec![reply(200, ok), reply(200, r#"{"answers":[]}"#), reply(500, KEY)]).await;
        let d = get_decider("openai:gpt-6-luna", &config(&url)).unwrap();
        assert_eq!(d.decide(&q, "press Send", &frames).await.unwrap()[0].score, Some(4.0));
        let got = seen.recv().await.unwrap();
        assert_eq!(got.path, "/decisions");
        assert_eq!(
            got.body["questions"][0]["levels"][4]["description"],
            "Level 4 on a scale from 0 to 4"
        );
        assert_eq!(got.body["input"][0]["content"][1]["type"], "input_image");
        assert!(matches!(d.decide(&q, "t", &[]).await, Err(DecideError::Malformed(_))));
        let e = d.decide(&q, "t", &[]).await.unwrap_err();
        assert!(matches!(e, DecideError::Unavailable(_)) && !format!("{e:?}").contains(KEY));

        let ok = r#"{"answers":{"risk":{"type":"score","score":1.5,"probabilities":{"1":0.5,"2":0.5}}}}"#;
        let (url, mut seen, _) = server(vec![reply(200, ok), reply(400, "{}"), reply(429, "{}")]).await;
        let d = get_decider("gemini:gemini-decision-2", &config(&url)).unwrap();
        assert_eq!(d.decide(&q, "t", &frames).await.unwrap()[0].score, Some(1.5));
        let got = seen.recv().await.unwrap();
        assert_eq!(got.body["input"][0]["text"], "t\n");
        assert_eq!(got.body["input"][1]["data"], B64);
        assert_eq!(got.body["questions"]["risk"]["criteria"].as_array().unwrap().len(), 5);
        assert!(matches!(d.decide(&q, "t", &[]).await, Err(DecideError::Malformed(_))));
        assert!(matches!(d.decide(&q, "t", &[]).await, Err(DecideError::Unavailable(_))));

        let ok = r#"{"answers":{"page_loading":{"type":"noul","noul":0.25}}}"#;
        let q2 = [questions::page_loading()];
        for spec in ["jev", "jev:openrouter:typesafe/jev-1.14", "nemotron"] {
            let (url, mut seen, _) = server(vec![reply(200, ok), reply(200, "not json")]).await;
            let d = get_decider(spec, &config(&url)).unwrap();
            assert_eq!(d.text_only(), spec == "nemotron");
            let a = d.decide(&q2, "t", &frames).await.unwrap();
            assert_eq!(a[0].probability, Some(0.25), "{spec}");
            let got = seen.recv().await.unwrap();
            assert_eq!(got.body["questions"]["page_loading"]["type"], "noul");
            match spec {
                "jev" => {
                    let id = got.body["state"]["frames"][0].as_str().unwrap();
                    assert_eq!(got.body["assets"][id]["data_base64"], B64);
                    assert!(got.headers.contains("typesafe-danger-zone-images: true"));
                }
                "nemotron" => assert!(!got.headers.contains("authorization") && !got.body.to_string().contains(B64)),
                _ => assert!(
                    got.body["state"][1]["image_url"]["url"]
                        .as_str()
                        .unwrap()
                        .ends_with(B64)
                ),
            }
            assert!(matches!(d.decide(&q2, "t", &[]).await, Err(DecideError::Malformed(_))));
        }

        let chunk = json!({"choices":[{"delta":{"content":"```json\n{\"answers\":[{\"name\":\"risk\",\"type\":\"score\",\"score\":0}]}\n```"}}]});
        let (url, _seen, _) = server(vec![sse(&[&chunk.to_string(), "[DONE]"], 20)]).await;
        let d = get_decider("structured:ollama:m", &config(&url)).unwrap();
        assert_eq!(d.name(), "structured:ollama:m");
        assert_eq!(d.decide(&q, "t", &[]).await.unwrap()[0].score, Some(0.0));
    });
}

#[test]
fn fake_and_local() {
    run(async {
        let cfg = Config::default();
        let p = get_provider("fake:demo", &cfg).unwrap();
        let (text, e) = collect(p.stream(request(1))).await;
        assert!(e.is_none() && text.contains("click 50 50\n"));
        let d = get_decider("local", &cfg).unwrap();
        let a = d.decide(&[questions::risk()], "delete the file", &[]).await.unwrap();
        assert_eq!((a[0].score, a[0].backend.as_str()), (Some(4.0), "local"));
        let mut cfg = Config::default();
        cfg.set_env("FREEFALL_FAKE_ANSWERS", r#"{"risk": 3}"#);
        let d = get_decider("fake", &cfg).unwrap();
        assert_eq!(
            d.decide(&[questions::risk()], "", &[]).await.unwrap()[0].score,
            Some(3.0)
        );
    });
}

#[test]
fn config_errors_and_resolution() {
    let cfg = Config::default();
    let err = |spec: &str| get_provider(spec, &cfg).err().unwrap();
    assert_eq!(
        err("anthropic:m"),
        ConfigError::MissingKey {
            vendor: "anthropic".into(),
            env: "ANTHROPIC_API_KEY".into()
        }
    );
    assert_eq!(
        err("anthropic:m").to_string(),
        "no Anthropic API key (set ANTHROPIC_API_KEY)"
    );
    for spec in ["gemini-live:x", "realtime:y", "gemini-computer-use:z"] {
        assert!(matches!(err(spec), ConfigError::NotInNativeBuild(_)), "{spec}");
        assert!(spec_problem(spec).unwrap().ends_with("is not in the native build yet"));
    }
    assert!(
        spec_problem("nope:x")
            .unwrap()
            .starts_with("unknown provider vendor 'nope'; known: anthropic,")
    );
    assert_eq!(
        spec_problem("openai").unwrap(),
        "provider spec 'openai' needs a model, e.g. openai:<model>"
    );
    assert_eq!(spec_problem("ollama:m"), None);
    assert!(get_decider("wat", &cfg).is_err());

    let mut bad = Config::default();
    bad.base_urls.insert("ollama".into(), "http://example.com/v1".into());
    let e = get_provider("ollama:m", &bad).err().unwrap().to_string();
    assert!(e.contains("cleartext http:// to 'example.com'"), "{e}");
    bad.base_urls
        .insert("ollama".into(), "https://u:pw@example.com/v1".into());
    let e = get_provider("ollama:m", &bad).err().unwrap().to_string();
    assert!(e.ends_with("must not contain credentials") && !e.contains("pw"), "{e}");
    bad.base_urls.insert("ollama".into(), "http://example.com/v1".into());
    bad.set_env("FREEFALL_ALLOW_CLEARTEXT_BASE_URL", "1");
    assert!(get_provider("ollama:m", &bad).is_ok());

    // Files and the environment, as load_config resolves them.
    let dir = std::env::temp_dir().join(format!("freefall-providers-{}", std::process::id()));
    std::fs::create_dir_all(dir.join(".config/freefall")).unwrap();
    std::fs::write(
        dir.join(".config/freefall/config.toml"),
        "provider = \"ollama:qwen\"\n[keys]\nopenai = \"MY_KEY\"\n[base_urls]\nvllm = \"http://localhost:9/v1/\"\n[ollama]\nthink = [\"qwen\"]\n",
    )
    .unwrap();
    let env = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let home = dir.to_str().unwrap();
    let cfg = Config::load(None, env(&[("HOME", home), ("USERPROFILE", home), ("MY_KEY", KEY)])).unwrap();
    assert_eq!(cfg.provider, "ollama:qwen");
    assert_eq!(cfg.api_key("openai"), Some(KEY));
    assert_eq!(cfg.base_url("vllm").unwrap(), "http://localhost:9/v1");
    assert!(cfg.ollama_think("qwen") && !cfg.ollama_think("other"));
    // A local planner keeps the unnamed safety check local.
    assert_eq!(cfg.decider, "local");
    let cfg = Config::load(
        None,
        env(&[
            ("HOME", home),
            ("USERPROFILE", home),
            ("FREEFALL_DECIDER", "openai:gpt-6-luna"),
        ]),
    )
    .unwrap();
    assert_eq!(cfg.decider, "openai:gpt-6-luna");
    std::fs::write(dir.join("bad.toml"), format!("key = {KEY}\n")).unwrap();
    let e = Config::load(Some(&dir.join("bad.toml")), env(&[]))
        .unwrap_err()
        .to_string();
    assert!(e.contains("line 1") && !e.contains(KEY), "{e}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// GG Login's `/ask`: its events, cut anywhere, become command lines.
#[test]
fn gg_login_hands_over_lines_and_says_what_went_wrong() {
    run(async {
        let body = concat!(
            r#"{"type":"text","text":"thinking"}"#,
            "\n",
            r#"{"type":"call","arguments":{"lines":["click 1 2\ntype \"é\""," ",7]}}"#,
            "\n",
            r#"{"type":"usage","input_tokens":7,"output_tokens":3}"#,
            "\n",
            r#"{"type":"exit","error":null}"#,
            "\n"
        );
        for size in [1, 5, 1000] {
            let (url, mut seen, _) = server(vec![Reply {
                status: 200,
                chunks: body.as_bytes().chunks(size).map(<[u8]>::to_vec).collect(),
                hang: false,
            }])
            .await;
            let p = get_provider("gg-login:default", &config(&url)).unwrap();
            let mut s = p.stream(request(2));
            let mut text = String::new();
            while let Some(d) = s.next().await {
                text.push_str(&d.unwrap().text);
            }
            assert_eq!(text, "click 1 2\ntype \"é\"\n");
            assert_eq!(s.timing().input_tokens, Some(7));
            let r = seen.recv().await.unwrap();
            assert_eq!(r.path, "/ask");
            assert!(r.headers.contains("x-gg-login-client: 1") && !r.headers.contains(KEY));
            assert_eq!(r.body["images"][1], json!({"type": "image/jpeg", "data": B64}));
            assert_eq!(r.body["tool"]["name"], "freefall_commands");
            assert_eq!(r.body["effort"], "low");
            assert!(r.body.get("model").is_none());
            assert!(r.body["system"].as_str().unwrap().ends_with("sys \"q\""));
        }
        for (status, body, says) in [
            (
                200,
                r#"{"type":"exit","error":"signed_out","message":"x"}"#,
                "freefall login",
            ),
            (
                200,
                r#"{"type":"exit","error":"unsafe","message":"not locked down"}"#,
                "not locked down",
            ),
            (200, r#"{"type":"text","text":"click 1 1"}"#, "stopped in the middle"),
            (404, "{}", "Update it"),
            (429, "{}", "busy"),
        ] {
            let (url, _seen, _) = server(vec![reply(status, &format!("{body}\n"))]).await;
            let p = get_provider("gg-login:m", &config(&url)).unwrap();
            let (text, e) = collect(p.stream(request(1))).await;
            assert_eq!(text, "");
            assert!(e.as_ref().unwrap().message.contains(says), "{e:?}");
        }
        let p = get_provider("gg-login:m", &config("http://127.0.0.1:9")).unwrap();
        let (_, e) = collect(p.stream(request(1))).await;
        assert!(e.unwrap().message.contains("not running"));
        assert!(get_provider("gg-login:m", &config("https://example.com")).is_err());
    });
}

/// The user's Codex, started by Freefall itself, against the stand-in the
/// Python tests use.
#[cfg(unix)]
#[test]
fn codex_is_locked_down_and_anything_odd_stops_the_step() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("freefall-stub-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mode = |p: &std::path::Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    mode(&dir, 0o755);
    let stub = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tests/codex_stub.py");
    run(async {
        for (kind, want, says) in [
            ("lines", true, ""),
            ("text", true, ""),
            ("shell", false, "does not allow"),
            ("signed-out", false, "not signed in"),
            ("no-shell-feature", false, "cannot turn off shell_tool"),
            ("mcp-list-fails", false, "could not list"),
            ("mcp-list-garbage", false, "could not list"),
            ("mcp-still-on", false, "still on"),
            ("mcp-status-unsupported", false, "could not confirm"),
        ] {
            let exe = dir.join(format!("codex-{kind}"));
            let log = dir.join(format!("log-{kind}"));
            let script = format!(
                "#!/bin/sh\nCODEX_STUB_MODE={kind} CODEX_STUB_LOG='{}' exec python3 '{stub}' \"$@\"\n",
                log.display()
            );
            std::fs::write(&exe, script).unwrap();
            mode(&exe, 0o755);
            let mut cfg = config("http://127.0.0.1:9");
            cfg.set_env("HOME", dir.to_str().unwrap());
            cfg.codex_bin = exe.to_str().unwrap().into();
            let p = get_provider("chatgpt:default", &cfg).unwrap();
            for _ in 0..2 {
                let (text, e) = collect(p.stream(request(1))).await;
                assert_eq!(e.is_none(), want, "{kind}: {e:?}");
                assert_eq!(!text.is_empty(), want, "{kind}: {text}");
                if let Some(e) = e {
                    assert!(e.message.contains(says), "{kind}: {e:?}");
                }
            }
            // The same Codex as speech to text: words only, never a tool.
            if kind == "text" || !want {
                let heard = freefall_providers::ChatGptSpeech::new("hears", &cfg);
                heard.warm().await;
                let heard = heard.transcribe(b"RIFF", "English").await;
                match heard {
                    Ok(text) => assert_eq!(text, "press cmd+t\ndone \"typed as text\"", "{kind}"),
                    Err(e) if kind == "shell" => assert!(e.message.contains("transcription was stopped"), "{e:?}"),
                    Err(e) => assert!(!want && e.message.contains(says), "{kind}: {e:?}"),
                }
            }
            let log = std::fs::read_to_string(log).unwrap_or_default();
            assert!(!log.contains(KEY), "{kind}");
        }
    });
    let _ = std::fs::remove_dir_all(dir);
}
