//! The settings a session reads, with the Python brain's defaults
//! (`freefall/config.py`).

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    /// Models, keys and base URLs.
    pub providers: freefall_providers::Config,
    pub ring_size: usize,
    /// 0: 10 turns in Drive, 6 otherwise.
    pub max_turns: u32,
    pub max_seconds: f64,
    pub frames_per_turn: usize,
    pub app_response_timeout_s: f64,
    pub risk_threshold: f64,
    pub risk_timeout_s: f64,
    /// `mutating` or `off` (dry runs only).
    pub risk_check: String,
    pub risk_fast_path: bool,
    /// Ask only about what matters (`GateConfig::ease`).
    pub ease: bool,
    pub confirmations: bool,
    pub app_notes: bool,
    /// Where the per-app notes live; None: none are read.
    pub data_dir: Option<PathBuf>,
    /// A client that is not the owner may get Drive.
    pub drive_allowed: bool,
    /// Speech-to-text spec (`brain/voice`); "off" refuses push to talk.
    pub stt: String,
    pub stt_language: String,
    /// `auto`, `on` or `off`: transcribe in the pause before the release.
    pub stt_early: String,
}

impl Config {
    pub fn new(providers: freefall_providers::Config) -> Config {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        Config {
            stt: providers.stt.clone(),
            stt_language: providers.stt_language.clone(),
            stt_early: providers.stt_early.clone(),
            providers,
            ring_size: 8,
            max_turns: 0,
            max_seconds: 120.0,
            frames_per_turn: 1,
            app_response_timeout_s: 1.5,
            risk_threshold: 0.6,
            risk_timeout_s: 2.5,
            risk_check: "mutating".into(),
            risk_fast_path: true,
            ease: true,
            confirmations: true,
            app_notes: true,
            data_dir: home.map(|h| PathBuf::from(h).join(".freefall")),
            drive_allowed: false,
        }
    }

    pub(crate) fn turns_for(&self, drive: bool) -> u32 {
        match self.max_turns {
            0 if drive => 10,
            0 => 6,
            n => n,
        }
    }
}
