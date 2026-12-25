//! The listen-only event tap, on its own thread and run loop.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use freefall_client_core::safety::UserEvent;
use objc2_core_foundation::{CFMachPort, CFRunLoop, kCFRunLoopCommonModes};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
};

use crate::monitor::{ChannelMonitor, TAPPED_TYPES, from_tap};

struct State {
    tx: Sender<UserEvent>,
    start: Instant,
    modifiers: u64,
    port: *const CFMachPort,
}

unsafe extern "C-unwind" fn callback(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    info: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: `info` is the State the tap thread owns, only used on that thread.
    let state = unsafe { &mut *info.cast::<State>() };
    // SAFETY: the system passes a valid event for the duration of the call.
    let e = unsafe { event.as_ref() };
    // kCGEventTapDisabledByTimeout / ByUserInput.
    if kind.0 >= 0xFFFF_FFFE {
        // SAFETY: the port is kept alive by the tap thread.
        if let Some(port) = unsafe { state.port.as_ref() } {
            CGEvent::tap_enable(port, true);
        }
    } else if let Some(user) = from_tap(
        kind.0,
        CGEvent::integer_value_field(Some(e), CGEventField::KeyboardEventKeycode),
        CGEvent::flags(Some(e)).0,
        CGEvent::integer_value_field(Some(e), CGEventField::EventSourceUserData),
        state.start.elapsed().as_secs_f64(),
        &mut state.modifiers,
    ) {
        let _ = state.tx.send(user);
    }
    event.as_ptr()
}

/// Start the tap. The caller has checked permission, so no prompt appears.
pub fn start() -> Result<ChannelMonitor, String> {
    let start = Instant::now();
    let (monitor, tx) = ChannelMonitor::new(start);
    let (ready_tx, ready) = channel::<Result<(), String>>();
    std::thread::Builder::new()
        .name("freefall-tap".into())
        .spawn(move || {
            let mut state = Box::new(State {
                tx,
                start,
                modifiers: 0,
                port: std::ptr::null(),
            });
            let mask = TAPPED_TYPES.iter().fold(0u64, |m, t| m | (1 << t));
            // SAFETY: the callback matches the type and `state` outlives the run loop.
            let port = unsafe {
                CGEvent::tap_create(
                    CGEventTapLocation::SessionEventTap,
                    CGEventTapPlacement::HeadInsertEventTap,
                    CGEventTapOptions::ListenOnly,
                    mask,
                    Some(callback),
                    (&raw mut *state).cast(),
                )
            };
            let Some(port) = port else {
                let _ = ready_tx.send(Err("cannot create the input tap".into()));
                return;
            };
            state.port = &*port;
            let source = CFMachPort::new_run_loop_source(None, Some(&port), 0);
            let (Some(source), Some(run_loop)) = (source, CFRunLoop::current()) else {
                let _ = ready_tx.send(Err("cannot create the input tap's run loop".into()));
                return;
            };
            // SAFETY: a constant the framework defines.
            run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
            CGEvent::tap_enable(&port, true);
            // Without permission the tap can stay disabled and hear nothing.
            if !CGEvent::tap_is_enabled(&port) {
                let _ = ready_tx.send(Err("macOS keeps the input tap disabled".into()));
                return;
            }
            let _ = ready_tx.send(Ok(()));
            CFRunLoop::run();
            // Dropping `state` closes the channel: the session reads a stop.
        })
        .map_err(|e| format!("cannot start the input monitor: {e}"))?;
    ready
        .recv_timeout(Duration::from_secs(3))
        .map_err(|_| "the input monitor did not start".to_string())??;
    Ok(monitor)
}
