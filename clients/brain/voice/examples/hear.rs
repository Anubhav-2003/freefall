//! `cargo run -p freefall-voice --example hear -- SPEC FILE.wav [WARM_MS]`:
//! what a speech service hears in a 24 kHz mono PCM16 file, and how long it
//! took after the recording ended.

use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let wav = std::fs::read(&args[1]).expect("the file");
    let at = wav.windows(4).position(|w| w == b"data").expect("a WAV file") + 8;
    let cfg = freefall_providers::Config::from_env().expect("settings");
    let stt = freefall_voice::make_stt(&args[0], "", &cfg)
        .map_err(|e| e.detail)
        .expect("setting");
    let warm: u64 = args.get(2).map_or(0, |m| m.parse().expect("milliseconds"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    tokio::task::LocalSet::new().block_on(&rt, async {
        for _ in 0..3 {
            let talking = tokio::time::sleep(Duration::from_millis(warm));
            if warm > 0 {
                tokio::join!(talking, stt.warm());
            }
            let start = Instant::now();
            let heard = stt.transcribe(&wav[at..], 24_000).await;
            println!("{:.2} s: {heard:?}", start.elapsed().as_secs_f32());
        }
    });
}
