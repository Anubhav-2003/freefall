//! What one run may do, and how it ended.

use std::cell::RefCell;
use std::rc::Rc;

use freefall_brain_api::Space;
use freefall_gate::Platform;

use crate::clock::ActionTiming;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    DryRun,
    Guide,
    Background,
    Drive,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Guide => "guide",
            Mode::Background => "background",
            Mode::Drive => "drive",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BrainConfig {
    pub mode: Mode,
    pub platform: Platform,
    pub max_turns: u32,
    pub max_seconds: f64,
    pub max_tokens: u32,
    pub frames_per_turn: usize,
    pub app_response_timeout_s: f64,
    pub verify_done: bool,
    /// step_done below this: keep going, or report unverified.
    pub done_threshold: f64,
    /// step_done on the whole task while the next turn is planned: at or
    /// above this the task ends verified. None disables it.
    pub early_done_threshold: Option<f64>,
    /// Watch for a screen that changed under the plan. None: outside dry-run.
    pub replan_check: Option<bool>,
    /// Changes smaller than this share of the frame never trigger a replan.
    pub replan_min_area: f64,
    /// None: the provider's own convention.
    pub space: Option<Space>,
    /// The user's spoken language (ISO 639-1, "" = not set).
    pub language: String,
    /// The client opens and switches apps (`open "Name"`).
    pub app_client: bool,
    pub draw: bool,
    pub draw_visible: bool,
    /// The longest a run waits while the client holds screen frames.
    pub frames_held_max_s: f64,
    /// The one app the session works in, when it has one.
    pub target_app: Option<String>,
    /// Private capture: only the target app's windows, and keys go to it.
    pub private_capture: bool,
    /// The Windows and Super key open an app search on this Linux desktop.
    pub linux_launcher: bool,
}

impl BrainConfig {
    pub fn new(mode: Mode, platform: Platform) -> BrainConfig {
        BrainConfig {
            mode,
            platform,
            max_turns: 6,
            max_seconds: 120.0,
            max_tokens: 600,
            frames_per_turn: 1,
            app_response_timeout_s: 1.5,
            verify_done: true,
            done_threshold: 0.5,
            early_done_threshold: Some(0.8),
            replan_check: None,
            replan_min_area: 0.02,
            space: None,
            language: String::new(),
            app_client: true,
            draw: true,
            draw_visible: false,
            frames_held_max_s: 30.0,
            target_app: None,
            private_capture: false,
            linux_launcher: linux_desktop_has_launcher(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()),
        }
    }
    pub fn dry_run(&self) -> bool {
        self.mode == Mode::DryRun
    }
    pub fn guide(&self) -> bool {
        self.mode == Mode::Guide
    }
    pub fn background(&self) -> bool {
        self.mode == Mode::Background
    }
    /// Drive in one shared app: system shortcuts and screenshots are refused.
    pub fn private_drive(&self) -> bool {
        self.mode == Mode::Drive && self.private_capture && self.has_target()
    }
    /// Keys go to the target's process whatever a click hits.
    pub(crate) fn clicks_keep_app(&self) -> bool {
        self.has_target() && (self.background() || self.private_capture)
    }
    fn has_target(&self) -> bool {
        self.target_app.as_deref().is_some_and(|t| !t.is_empty())
    }
}

/// Only GNOME and KDE open an app search on Super ("ubuntu:GNOME").
pub fn linux_desktop_has_launcher(desktops: &str) -> bool {
    desktops
        .split(':')
        .any(|d| ["GNOME", "KDE"].contains(&d.trim().to_uppercase().as_str()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Done,
    Asked,
    Unverified,
    MaxTurns,
    Timeout,
    Stopped,
    Stuck,
    Error,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Done => "done",
            Status::Asked => "asked",
            Status::Unverified => "unverified",
            Status::MaxTurns => "max_turns",
            Status::Timeout => "timeout",
            Status::Stopped => "stopped",
            Status::Stuck => "stuck",
            Status::Error => "error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub status: Status,
    pub summary: String,
    pub turns: u32,
    pub commands: usize,
    pub timings: Vec<Rc<RefCell<ActionTiming>>>,
    pub error: Option<String>,
    /// step_done probability when the model said done.
    pub verified_p: Option<f64>,
    /// The provider's name when the model call itself failed.
    pub failed_model: String,
    /// Why the repeat guard stopped, for the user (no typed text).
    pub stuck_reason: String,
}

impl RunResult {
    pub(crate) fn new(status: Status) -> RunResult {
        RunResult {
            status,
            summary: String::new(),
            turns: 0,
            commands: 0,
            timings: vec![],
            error: None,
            verified_p: None,
            failed_model: String::new(),
            stuck_reason: String::new(),
        }
    }
    pub(crate) fn end(&mut self, status: Status, summary: impl Into<String>) {
        self.status = status;
        self.summary = summary.into();
    }
    pub(crate) fn unverified(&mut self, summary: String, error: String) {
        self.end(Status::Unverified, summary);
        self.error = Some(error);
    }
}
