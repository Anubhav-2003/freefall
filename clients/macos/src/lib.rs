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

use crate::geom::{DEFAULT_MAX_EDGE, FrameCap};
use crate::monitor::ChannelMonitor;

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
pub fn disclosure(a: &Args, esc_twice: bool) -> String {
    let what = match &a.private {
        Some(name) => format!("only the windows of {name} (Private mode)"),
        None => "your full screen (display 1)".into(),
    };
    let stop = if esc_twice {
        "To stop everything, press Esc twice."
    } else {
        "Nothing can stop the agent except closing this terminal."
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

/// Acting modes need a way for the user to stop the agent.
pub fn require_monitor(mode: Mode, monitor: Option<ChannelMonitor>) -> Result<ChannelMonitor, String> {
    match monitor {
        Some(m) => Ok(m),
        None if mode.posts_nothing() => Ok(ChannelMonitor::idle()),
        None => Err(format!(
            "{} mode needs a way to stop the agent (Esc twice), and none is available",
            mode.as_str()
        )),
    }
}

/// The core's `UserMonitor`.
pub fn user_monitor(mut monitor: ChannelMonitor) -> UserMonitor {
    Box::new(move || monitor.drain())
}

/// Run against the brain with the real macOS backends.
pub fn run_real(a: &Args, cap: FrameCap, mut output: impl FnMut(String)) -> Result<(), String> {
    let real = real_backends(a.mode, a.private.as_deref(), cap)?;
    let esc = real.monitor.is_some();
    output(match &real.monitor_error {
        None => "stop: press Esc twice".into(),
        Some(why) => format!("stop: no way to stop the agent is active: {why}"),
    });
    let monitor = require_monitor(a.mode, real.monitor).map_err(|why| match real.monitor_error {
        Some(cause) => format!("{why}: {cause}"),
        None => why,
    })?;
    let hooks = RunHooks {
        // Unused without --private (full screen binds nothing).
        target: real.target.unwrap_or(FAKE_TARGET),
        user_events: user_monitor(monitor),
        consent: Some(Gate::terminal(a.yes).sharing(disclosure(a, esc))),
        owner_token: None,
    };
    runner::run_with_output(CLIENT_NAME, a, real.backends, hooks, output)
}

/// The binary: `--fake` runs the fake backends; otherwise the real macOS ones.
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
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
            println!("{e}\n{MAX_WIDTH_USAGE}");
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
            Box::new(input::MacInput::new(mac::cg::CgSink::new()?))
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
        assert!(disclosure(&full, true).contains("full screen"));
        assert!(disclosure(&full, false).contains("closing this terminal"));
        // The protocol sends no platform for this name yet, which the brain reads as macOS.
        assert!(matches!(platform_of(CLIENT_NAME), None | Some("macos")));
        assert!(require_monitor(Mode::DryRun, None).is_ok());
        assert!(require_monitor(Mode::Background, None).is_err());
        assert!(user_monitor(require_monitor(Mode::Guide, None).unwrap())().is_empty());
    }

    #[test]
    fn a_fake_backend_session_captures() {
        use freefall_client_core::transport::{Transport, mem_pair};
        use freefall_client_core::{Client, ClientConfig};
        let (end, mut brain) = mem_pair();
        let created = r#"{"type":"session.created","id":"e","session":"s_1","ts":1.0,"data":{"session":"s_1","brain":"freefall/0.3"}}"#;
        brain.send_text(created.into()).unwrap();
        let mut c = Client::new(ClientConfig::new(CLIENT_NAME), end, fakes::backends(None).0);
        c.set_user_monitor(user_monitor(ChannelMonitor::idle()));
        c.start(std::time::Duration::from_secs(1)).unwrap();
        assert!(c.capture_once().unwrap());
    }
}
