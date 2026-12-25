//! Speech against a scripted service: what each route sends, the loopback
//! rules, early transcription and the continuous-voice pipeline.

mod fake_service;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use fake_service::{pcm, service};
use freefall_providers::Config;
use freefall_voice::{EarlyTranscriber, Kind, SttError, VoicePipeline, make_stt};
use tokio::task::LocalSet;

fn has(body: &[u8], what: &str) -> bool {
    body.windows(what.len()).any(|w| w == what.as_bytes())
}

/// Every route's settings at `url`, with keys and a dead proxy.
fn config(url: &str) -> Config {
    let mut cfg = Config::default();
    for vendor in ["openai", "deepseek", "gemini", "whisper-local"] {
        cfg.base_urls.insert(vendor.into(), url.into());
    }
    cfg.set_env("OPENAI_API_KEY", "test-openai")
        .set_env("DEEPSEEK_API_KEY", "test-deepseek")
        .set_env("GEMINI_API_KEY", "test-gemini")
        .set_env("HTTP_PROXY", "http://127.0.0.1:9")
        .set_env("ALL_PROXY", "http://127.0.0.1:9");
    cfg
}

#[tokio::test]
async fn hosted_routes_send_the_recording() {
    let gemini = r#"{"candidates":[{"content":{"parts":[{"text":"hmm","thought":true},{"text":" hello "}]}}]}"#;
    let s = service(vec![
        (200, r#"{"text":" hello "}"#),
        (200, gemini),
        (200, r#"{"text":"hello"}"#),
        (401, r#"{"error":{"message":"bad key test-openai"}}"#),
    ]);
    let cfg = config(&s.url);
    for spec in ["openai:gpt-4o-mini-transcribe", "gemini:", "deepseek:asr"] {
        let stt = make_stt(spec, "pt-BR", &cfg).expect("a setting");
        assert_eq!(
            stt.transcribe(&pcm(9000, 100), 24_000).await,
            Ok("hello".into()),
            "{spec}"
        );
    }
    let failed = make_stt("openai:x", "", &cfg).expect("a setting");
    let error = failed.transcribe(&pcm(9000, 100), 24_000).await.expect_err("401");
    assert_eq!(error.reason(), "HTTP 401");
    assert!(!error.to_string().contains("test-openai"), "{error}");

    let seen = s.seen.lock().expect("lock");
    let (head, body) = &seen[0];
    assert!(head.starts_with("POST /v1/audio/transcriptions "), "{head}");
    assert!(head.contains("authorization: Bearer test-openai"), "{head}");
    assert!(has(body, "name=\"model\"\r\n\r\ngpt-4o-mini-transcribe"));
    assert!(has(body, "name=\"language\"\r\n\r\npt\r\n"));
    assert!(has(body, "filename=\"audio.wav\"") && has(body, "RIFF"));
    let (head, body) = &seen[1];
    assert!(head.contains("/models/gemini-3.5-flash-lite:generateContent"), "{head}");
    assert!(head.contains("x-goog-api-key: test-gemini"), "{head}");
    assert!(has(body, "The speaker uses Portuguese."));
    let (head, body) = &seen[2];
    assert!(head.starts_with("POST /v1/v1/tools/asr "), "{head}");
    assert!(!has(body, "name=\"model\""));
}

#[tokio::test]
async fn refused_settings_and_recordings_send_nothing() {
    let cfg = config("http://127.0.0.1:9/v1");
    let long = vec![0; 24_000 * 2 * 121];
    let deepseek = make_stt("deepseek:asr", "", &cfg).expect("a setting");
    let error = deepseek.transcribe(&long, 24_000).await.expect_err("too long");
    assert!(matches!(error, SttError::TooLong { seconds, .. } if seconds == 121.0));
    let unkeyed = make_stt("groq:whisper", "", &cfg).expect("a setting");
    let error = unkeyed.transcribe(&pcm(9000, 100), 24_000).await.expect_err("no key");
    assert_eq!(error, SttError::MissingKey { vendor: "Groq" });
    for spec in ["parakeet:v3", "canary:180m-flash", "whisper:turbo"] {
        let refused = make_stt(spec, "", &cfg).err().expect("refused");
        assert!(refused.detail.contains("whisper-local"), "{spec}: {}", refused.detail);
        assert!(refused.short.len() <= 40);
    }
    for url in [
        "http://localhost:8178/v1",
        "http://192.168.1.2:8178/v1",
        "http://user:pw@127.0.0.1:8178/v1",
        "http://127.0.0.1@evil.example/v1",
        "file:///tmp/whisper",
    ] {
        let refused = make_stt("whisper-local", "", &config(url)).err().expect("refused");
        assert!(!refused.detail.contains("pw"), "{}", refused.detail);
    }
}

#[tokio::test]
async fn whisper_local_stays_on_loopback_with_no_key() {
    let s = service(vec![(200, r#"{"text":"hi"}"#), (302, ""), (500, "secret words")]);
    // The dead proxy in the config is never used for loopback.
    let stt = make_stt("whisper-local", "", &config(&s.url)).expect("a setting");
    let audio = pcm(9000, 100);
    assert_eq!(stt.transcribe(&audio, 24_000).await, Ok("hi".into()));
    for status in [302, 500] {
        let error = stt.transcribe(&audio, 24_000).await.expect_err("refused");
        assert!(matches!(&error, SttError::Local { short, .. } if short.contains(&status.to_string())));
        assert!(!error.to_string().contains("secret"));
    }
    let seen = s.seen.lock().expect("lock");
    assert_eq!(seen.len(), 3, "the redirect was not followed");
    let (head, body) = &seen[0];
    assert!(!head.to_lowercase().contains("authorization"), "{head}");
    assert!(!head.contains("test-"), "{head}");
    assert!(has(body, "name=\"model\"\r\n\r\nwhisper-1"));
    let riff = body.windows(4).position(|w| w == b"RIFF").expect("a WAV");
    assert_eq!(body[riff + 24..riff + 28], 16_000u32.to_le_bytes());
    assert_eq!(body[riff + 40..riff + 44], 3200u32.to_le_bytes(), "resampled to 16 kHz");
}

#[tokio::test]
async fn an_early_run_is_used_only_if_nothing_more_was_said() {
    LocalSet::new()
        .run_until(async {
            let cfg = Config::default();
            let stt = Rc::new(make_stt("fake:open the browser", "", &cfg).expect("a setting"));
            let feed = |early: &mut EarlyTranscriber, audio: &mut Vec<u8>, amplitude, ms| {
                for chunk in pcm(amplitude, ms).chunks(960) {
                    audio.extend_from_slice(chunk);
                    early.feed(chunk, audio);
                }
            };
            let (mut early, mut audio) = (EarlyTranscriber::new(stt.clone(), 24_000), Vec::new());
            feed(&mut early, &mut audio, 9000, 2000);
            feed(&mut early, &mut audio, 0, 400);
            assert_eq!(early.started, 1, "started in the pause");
            assert_eq!(early.take().await.as_deref(), Some("open the browser"));

            // They go on talking, softly: the early transcript is dropped.
            let (mut early, mut audio) = (EarlyTranscriber::new(stt.clone(), 24_000), Vec::new());
            feed(&mut early, &mut audio, 9000, 2000);
            feed(&mut early, &mut audio, 0, 400);
            feed(&mut early, &mut audio, 150, 200);
            assert_eq!(early.take().await, None);
            assert_eq!((early.started, early.used), (1, 0));
        })
        .await;
}

#[tokio::test]
async fn the_pipeline_acts_on_a_partial_and_corrects_with_the_final() {
    LocalSet::new()
        .run_until(async {
            let cfg = Config::default();
            let said = "open the browser and search for cats";
            let stt = Rc::new(make_stt(&format!("fake:{said}"), "", &cfg).expect("a setting"));
            let heard: Rc<RefCell<Vec<String>>> = Rc::default();
            let (intents, finals) = (heard.clone(), heard.clone());
            let pipeline = VoicePipeline {
                stt,
                decider: None,
                partial_every: Duration::ZERO,
                act_threshold: 0.7,
                early: false,
                on_intent: Rc::new(move |t| intents.borrow_mut().push(format!("intent {t}"))),
                on_final: Rc::new(move |t| finals.borrow_mut().push(format!("final {t}"))),
            };
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let speak = async move {
                let audio = [pcm(9000, 3000), pcm(0, 700)].concat();
                for chunk in audio.chunks(4800) {
                    tx.send((chunk.to_vec(), 24_000)).await.expect("running");
                    tokio::task::yield_now().await;
                }
            };
            let (events, ()) = tokio::join!(pipeline.run(rx), speak);
            let heard = heard.borrow();
            assert!(heard[0].starts_with("intent open the browser and"), "{heard:?}");
            assert_eq!(heard[1..], [format!("final {said}")]);
            assert_eq!(events.last().expect("events").kind, Kind::Final);
        })
        .await;
}
