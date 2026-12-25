//! Freefall client for macOS (Intel and Apple silicon).
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the macOS backends:
//!
//! - Capture: one persistent ScreenCaptureKit stream per display, newest
//!   frame kept, GPU scaled (long edge 1280 px unless `--max-width`), JPEG.
//!   Private mode includes only the bound process's windows (pid plus start
//!   time) and fails closed. Password manager windows and password fields are
//!   blacked out; when the focus can not be checked the frame is black.
//! - Input: CGEvents, drive mode to the HID stream, background to the pid.
//! - Accessibility: the bound target's AXUIElement tree only; secure values
//!   are never read.
//! - Stop: a listen-only event tap (Esc twice, user takeover).
//!
//! Needs Screen Recording and Accessibility; nothing here asks for them, a
//! missing one is an error naming the setting.
//!
//! The rules are pure modules tested on any OS; the OS calls are in `mac`.

pub mod ax;
pub mod geom;
pub mod input;
pub mod keys;
pub mod monitor;
pub mod open;
pub mod pixels;
pub mod secure;
pub mod target;

#[cfg(target_os = "macos")]
pub mod mac;

use freefall_client_core::backend::Backends;
use freefall_client_core::consent::Gate;
use freefall_client_core::fakes;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};
use freefall_client_core::session::UserMonitor;
use freefall_linux::monitor::ChannelMonitor as StopMonitor;
use freefall_linux::stopfile;

use crate::geom::{DEFAULT_MAX_EDGE, FrameCap};
use crate::monitor::ChannelMonitor;
use std::path::PathBuf;

pub const CLIENT_NAME: &str = concat!(
    "freefall-macos/",
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR")
);

pub const SCREEN_PERMISSION: &str = "Screen Recording permission is missing: allow this terminal (or freefall-macos) \
     in System Settings > Privacy & Security > Screen & System Audio Recording, then run it again";
pub const ACCESSIBILITY_PERMISSION: &str = "Accessibility permission is missing (needed to hide password fields and \
     to stop the agent): allow this terminal (or freefall-macos) in System Settings > Privacy & Security > \
     Accessibility, then run it again";

/// The macOS client's own flag, after the shared ones in `--help`.
pub const MAX_WIDTH_USAGE: &str =
    "       [--max-width N]  scale screenshots down to at most N px wide (default: long edge 1280)";
/// `freefall-macos stop`, after the flags in `--help`.
pub const STOP_USAGE: &str = "freefall-macos stop     stop the running client (or kill -USR1 <pid>)";
/// Smallest and largest `--max-width`.
pub const MAX_WIDTH_RANGE: std::ops::RangeInclusive<u32> = 320..=7680;

/// Take `--max-width N` out of the arguments (the shared parser does not know
/// it): the rest, and the width when given.
pub fn take_max_width(args: Vec<String>) -> Result<(Vec<String>, Option<u32>), String> {
    let mut rest = Vec::with_capacity(args.len());
    let mut width = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg != "--max-width" {
            rest.push(arg);
            continue;
        }
        let value = it.next().ok_or("--max-width needs a value")?;
        width = Some(
            value
                .parse()
                .ok()
                .filter(|w| MAX_WIDTH_RANGE.contains(w))
                .ok_or_else(|| {
                    format!(
                        "--max-width must be a number from {} to {}",
                        MAX_WIDTH_RANGE.start(),
                        MAX_WIDTH_RANGE.end()
                    )
                })?,
        );
    }
    Ok((rest, width))
}

/// Shown before the first frame: what is shared, with whom, and how to stop.
pub fn disclosure(a: &Args, esc_twice: bool, stop_file: bool) -> String {
    let what = match &a.private {
        Some(name) => format!("only the windows of {name} (Private mode)"),
        None => "your full screen (display 1)".into(),
    };
    let stop = match (esc_twice, stop_file) {
        (true, true) => "To stop everything, press Esc twice or run `freefall-macos stop`.",
        (true, false) => "To stop everything, press Esc twice.",
        (false, true) => "To stop everything, run `freefall-macos stop`.",
        (false, false) => "Nothing can stop the agent except closing this terminal.",
    };
    format!(
        "Freefall is sharing {what} with the brain at {} until this run ends. {stop}",
        a.brain
    )
}

/// The real backends for one run, with the app instance `--private` resolved
/// to and the user-input monitor (None when it could not start).
pub struct Real {
    pub backends: Backends,
    pub target: Option<TargetBinding>,
    pub monitor: Option<ChannelMonitor>,
    /// Why no monitor started.
    pub monitor_error: Option<String>,
}

/// The stops that started: the event tap and the stop file (with SIGUSR1).
#[derive(Default)]
pub struct Stops {
    pub tap: Option<ChannelMonitor>,
    pub file: Option<StopMonitor>,
}

impl Stops {
    /// Watch the stop file and SIGUSR1; why not, when it can not be done.
    pub fn watch_file(&mut self, path: Option<PathBuf>, signal: bool) -> Result<(), String> {
        let path = path.ok_or("no home folder for the stop file")?;
        let (monitor, tx) = StopMonitor::new();
        stopfile::watch(path, signal, tx)?;
        self.file = Some(monitor);
        Ok(())
    }

    /// Acting modes need a way for the user to stop the agent.
    pub fn require(&self, mode: Mode) -> Result<(), String> {
        if mode.posts_nothing() || self.tap.is_some() || self.file.is_some() {
            return Ok(());
        }
        Err(format!(
            "{} mode needs a way to stop the agent (Esc twice or `freefall-macos stop`), and none is available",
            mode.as_str()
        ))
    }
}

/// The core's `UserMonitor`.
pub fn user_monitor(mut stops: Stops) -> UserMonitor {
    Box::new(move || {
        let mut out = stops.tap.as_mut().map_or_else(Vec::new, ChannelMonitor::drain);
        out.extend(stops.file.as_mut().map_or_else(Vec::new, StopMonitor::drain));
        out
    })
}

/// `freefall-macos stop`: ask the running client to stop.
pub fn stop_command(args: &[String], path: Option<PathBuf>, out: &mut dyn FnMut(String)) -> i32 {
    if !args.is_empty() {
        out(format!("usage: {STOP_USAGE}"));
        return 2;
    }
    let done = path
        .ok_or("no home folder for the stop file".to_string())
        .and_then(|p| stopfile::request_stop(&p));
    match done {
        Ok(()) => {
            out("stop requested".into());
            0
        }
        Err(e) => {
            out(e);
            1
        }
    }
}

/// Run against the brain with the real macOS backends.
pub fn run_real(a: &Args, cap: FrameCap, mut output: impl FnMut(String)) -> Result<(), String> {
    let real = real_backends(a.mode, a.private.as_deref(), cap)?;
    let mut stops = Stops {
        tap: real.monitor,
        file: None,
    };
    if let Err(why) = stops.watch_file(stopfile::default_path(), true) {
        output(format!("stop: `freefall-macos stop` is not active: {why}"));
    }
    let (esc, file) = (stops.tap.is_some(), stops.file.is_some());
    if esc {
        output("stop: press Esc twice".into());
    } else if let Some(why) = &real.monitor_error {
        output(format!("stop: Esc twice is not active: {why}"));
    }
    if file {
        output(format!(
            "stop: or run `freefall-macos stop`, or kill -USR1 {}",
            std::process::id()
        ));
    }
    stops.require(a.mode).map_err(|why| match real.monitor_error {
        Some(cause) => format!("{why}: {cause}"),
        None => why,
    })?;
    let hooks = RunHooks {
        // Unused without --private (full screen binds nothing).
        target: real.target.unwrap_or(FAKE_TARGET),
        user_events: user_monitor(stops),
        consent: Some(Gate::terminal(a.yes).sharing(disclosure(a, esc, file))),
        owner_token: None,
    };
    runner::run_with_output(CLIENT_NAME, a, real.backends, hooks, output)
}

/// The binary: `--fake` runs the fake backends; otherwise the real macOS ones.
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("stop") {
        return stop_command(&args[1..], stopfile::default_path(), &mut |line| println!("{line}"));
    }
    let (args, max_width) = match take_max_width(args) {
        Ok(split) => split,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let cap = max_width.map_or(FrameCap::LongEdge(DEFAULT_MAX_EDGE), FrameCap::Width);
    let a = match runner::parse_args(&args) {
        Ok(a) => a,
        Err(e) if e == runner::USAGE => {
            println!("{e}\n{MAX_WIDTH_USAGE}\n{STOP_USAGE}");
            return 0;
        }
        Err(e) => {
            eprintln!("{e}");
            if e.starts_with("usage:") || e.contains("\nusage:") {
                eprintln!("{MAX_WIDTH_USAGE}");
            }
            return 2;
        }
    };
    let print = |line: String| println!("{line}");
    // A run without --text only checks the connection: no screen backend.
    let result = if a.fake || a.text.is_none() {
        let backends = fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0;
        runner::run_with_output(CLIENT_NAME, &a, backends, RunHooks::fake(), print)
    } else {
        run_real(&a, cap, print)
    };
    runner::exit_code(result)
}

/// The macOS backends for this session.
pub fn real_backends(mode: Mode, private: Option<&str>, cap: FrameCap) -> Result<Real, String> {
    #[cfg(target_os = "macos")]
    {
        build::build(mode, private, cap)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (mode, private, cap);
        Err("the real macOS backends run on macOS only; use --fake here".into())
    }
}

#[cfg(target_os = "macos")]
mod build {
    use super::*;
    use freefall_client_core::backend::{Accessibility, AxAction, Input};
    use freefall_client_core::plan::PlannedEvent;
    use freefall_client_core::privacy::AxNode;
    use freefall_client_core::protocol::AxElement;
    use objc2_core_graphics::{
        CGPreflightListenEventAccess, CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess,
    };

    use crate::mac::{self, MacProbe};

    /// Full screen: no target, so no app's tree is ever read.
    struct NoAccessibility;

    impl Accessibility for NoAccessibility {
        fn tree(&mut self, _t: TargetBinding, _r: [f64; 4], _f: [u32; 2]) -> Result<Vec<AxNode>, String> {
            Ok(Vec::new())
        }
        fn act(&mut self, _t: TargetBinding, _e: &AxElement, _a: &AxAction) -> Result<&'static str, String> {
            Err("no_target_app".into())
        }
    }

    /// Dry-run and Guide never post.
    struct NoInput;

    impl Input for NoInput {
        fn name(&self) -> &'static str {
            "cgevent"
        }
        fn post(&mut self, _e: &[PlannedEvent], _m: Mode, _t: Option<TargetBinding>) -> Result<&'static str, String> {
            Err("bad_command: this mode posts nothing".into())
        }
    }

    pub fn build(mode: Mode, private: Option<&str>, cap: FrameCap) -> Result<Real, String> {
        // Preflight only: none of these show a prompt.
        if !CGPreflightScreenCaptureAccess() {
            return Err(SCREEN_PERMISSION.into());
        }
        if !mac::accessibility_trusted() {
            return Err(ACCESSIBILITY_PERMISSION.into());
        }
        mac::axsys::set_global_timeout();
        let target = match private {
            Some(name) => Some(target::resolve(name, &mac::candidates())?),
            None => None,
        };
        let capture = mac::capture::MacCapture::new(target, cap)?;
        let ax: Box<dyn Accessibility> = match target {
            Some(_) => Box::new(ax::MacAx::new(mac::axsys::AxApps::default(), Box::new(MacProbe))),
            None => Box::new(NoAccessibility),
        };
        let input: Box<dyn Input> = if mode.posts_nothing() {
            Box::new(NoInput)
        } else {
            if !CGPreflightPostEventAccess() {
                return Err(ACCESSIBILITY_PERMISSION.into());
            }
            Box::new(input::MacInput::new(mac::cg::CgSink::new(target)?))
        };
        // Accessibility (checked above) also allows a listen-only tap.
        let (monitor, monitor_error) = match mac::tap::start() {
            Ok(m) => (Some(m), None),
            Err(e) => {
                let hint = if CGPreflightListenEventAccess() {
                    String::new()
                } else {
                    " (allow Input Monitoring in System Settings > Privacy & Security)".into()
                };
                (None, Some(format!("{e}{hint}")))
            }
        };
        Ok(Real {
            backends: Backends {
                capture: Box::new(capture),
                ax,
                input,
                probe: Box::new(MacProbe),
            },
            target,
            monitor,
            monitor_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::protocol::platform_of;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn flags_disclosure_and_the_stop_rule() {
        let (rest, width) = take_max_width(s(&["--fake", "--max-width", "800"])).unwrap();
        assert_eq!((rest, width), (s(&["--fake"]), Some(800)));
        for bad in [&["--max-width"][..], &["--max-width", "0"], &["--max-width", "wide"]] {
            assert!(take_max_width(s(bad)).is_err(), "{bad:?}");
        }
        let full = runner::parse_args(&s(&["--fake"])).unwrap();
        assert!(disclosure(&full, true, true).contains("full screen"));
        assert!(disclosure(&full, false, false).contains("closing this terminal"));
        assert_eq!(platform_of(CLIENT_NAME), Some("macos"));
        assert!(Stops::default().require(Mode::DryRun).is_ok());
        assert!(Stops::default().require(Mode::Background).is_err());
        assert!(user_monitor(Stops::default())().is_empty());
    }

    #[test]
    fn the_stop_command_reaches_the_run() {
        let dir = std::env::temp_dir().join(format!("freefall-macos-stop-{}", std::process::id()));
        let path = dir.join(".freefall").join(stopfile::FILE);
        let mut stops = Stops::default();
        stops.watch_file(Some(path.clone()), false).unwrap();
        assert!(stops.require(Mode::Drive).is_ok());
        let mut drain = user_monitor(stops);
        assert_eq!(stop_command(&[], Some(path), &mut |_| {}), 0);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while drain().is_empty() {
            assert!(std::time::Instant::now() < end, "no stop arrived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(stop_command(&s(&["x"]), None, &mut |_| {}), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fake_backend_session_captures() {
        use freefall_client_core::transport::{Transport, mem_pair};
        use freefall_client_core::{Client, ClientConfig};
        let (end, mut brain) = mem_pair();
        let created = r#"{"type":"session.created","id":"e","session":"s_1","ts":1.0,"data":{"session":"s_1","brain":"freefall/0.3"}}"#;
        brain.send_text(created.into()).unwrap();
        let mut c = Client::new(ClientConfig::new(CLIENT_NAME), end, fakes::backends(None).0);
        c.set_user_monitor(user_monitor(Stops::default()));
        c.start(std::time::Duration::from_secs(1)).unwrap();
        assert!(c.capture_once().unwrap());
    }
}
