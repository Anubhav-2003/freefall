//! CGEvent posting and the keyboard layout.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use freefall_client_core::lines::Button;
use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use freefall_client_core::protocol::Mode;
use freefall_client_core::safety::EVENT_TAG;
use objc2_core_foundation::{CFData, CFRetained, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventType,
    CGMouseButton, CGScrollEventUnit,
};

use super::MacProbe;
use crate::geom;
use crate::input::{Op, Route, Sink};
use crate::keys::{self, Stroke};

/// When the agent last posted: (mach_absolute_time, wall). Capture waits for a
/// frame newer than this.
pub static LAST_POST: Mutex<Option<(u64, Instant)>> = Mutex::new(None);

unsafe extern "C" {
    pub fn mach_absolute_time() -> u64;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> *const c_void;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const c_void;
    fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u8;
    #[allow(clippy::too_many_arguments)]
    fn UCKeyTranslate(
        layout: *const u8,
        code: u16,
        action: u16,
        modifiers: u32,
        kbd_type: u32,
        options: u32,
        dead_keys: *mut u32,
        max: usize,
        len: *mut usize,
        out: *mut u16,
    ) -> i32;
    fn CFRelease(object: *const c_void);
    pub fn IsSecureEventInputEnabled() -> u8;
}

fn source_table(source: *const c_void) -> HashMap<String, Stroke> {
    if source.is_null() {
        return HashMap::new();
    }
    // SAFETY: a live input source and the TIS property key.
    let data = unsafe { TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) };
    let table = if data.is_null() {
        HashMap::new()
    } else {
        // SAFETY: the property is a CFData owned by the source, released below.
        let data = unsafe { &*data.cast::<CFData>() };
        let layout = data.byte_ptr();
        // SAFETY: no arguments.
        let kbd = u32::from(unsafe { LMGetKbdType() });
        keys::layout_table(|code, modifiers| {
            let (mut dead, mut len, mut out) = (0u32, 0usize, [0u16; 4]);
            // SAFETY: the layout pointer lives as long as `data`; buffers are sized.
            let err = unsafe {
                UCKeyTranslate(
                    layout,
                    code,
                    0, // key down
                    modifiers,
                    kbd,
                    1, // no dead keys
                    &mut dead,
                    out.len(),
                    &mut len,
                    out.as_mut_ptr(),
                )
            };
            (err == 0 && len == 1).then(|| String::from_utf16_lossy(&out[..len]))
        })
    };
    // SAFETY: balances the Copy call.
    unsafe { CFRelease(source) };
    table
}

/// The current layout's characters, plus the ASCII-capable layout's for keys
/// it lacks (so cmd+c works on Cyrillic). Main thread only (TIS).
fn current_layout() -> HashMap<String, Stroke> {
    // SAFETY: plain Copy calls.
    let mut table = source_table(unsafe { TISCopyCurrentKeyboardLayoutInputSource() });
    // SAFETY: as above.
    for (k, v) in source_table(unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() }) {
        table.entry(k).or_insert(v);
    }
    table
}

/// Note that the agent just acted.
pub fn mark_posted() {
    // SAFETY: no arguments.
    let now = unsafe { mach_absolute_time() };
    if let Ok(mut last) = LAST_POST.lock() {
        *last = Some((now, Instant::now()));
    }
}

pub struct CgSink {
    source: CFRetained<CGEventSource>,
    /// Private mode's app: the only one `open` may open.
    shared: Option<TargetBinding>,
}

impl CgSink {
    pub fn new(shared: Option<TargetBinding>) -> Result<CgSink, String> {
        let source = CGEventSource::new(CGEventSourceStateID::Private).ok_or("cannot create a CGEvent source")?;
        CGEventSource::set_user_data(Some(&source), EVENT_TAG);
        // Let our events through right after real user input.
        CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);
        Ok(CgSink { source, shared })
    }

    fn deliver(&self, event: &CGEvent, flags: u64, route: Route) {
        CGEvent::set_integer_value_field(Some(event), CGEventField::EventSourceUserData, EVENT_TAG);
        CGEvent::set_flags(Some(event), CGEventFlags(flags));
        match route {
            Route::Hid => CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event)),
            Route::Pid(pid) => CGEvent::post_to_pid(pid as i32, Some(event)),
        }
        mark_posted();
    }

    fn here(&self) -> CGPoint {
        let event = CGEvent::new(None);
        CGEvent::location(event.as_deref())
    }

    #[allow(clippy::too_many_arguments)]
    fn mouse(
        &self,
        kind: CGEventType,
        at: CGPoint,
        button: CGMouseButton,
        clicks: i64,
        flags: u64,
        route: Route,
    ) -> Result<(), String> {
        let event =
            CGEvent::new_mouse_event(Some(&self.source), kind, at, button).ok_or("could not create a mouse event")?;
        if clicks > 0 {
            CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventClickState, clicks);
        }
        if let Route::Pid(pid) = route
            && let Some(id) = geom::window_for(&super::window_list(true), pid, at.x, at.y)
        {
            // Events posted to a process skip the window server's hit test:
            // without a window number AppKit cannot route the click.
            // (kCGMouseEventWindowUnderMousePointer and its twin.)
            for field in [91, 92] {
                CGEvent::set_integer_value_field(Some(&event), CGEventField(field), i64::from(id));
            }
        }
        self.deliver(&event, flags, route);
        Ok(())
    }
}

fn button_types(b: Button) -> (CGEventType, CGEventType, CGEventType, CGMouseButton) {
    match b {
        Button::Left => (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGEventType::LeftMouseDragged,
            CGMouseButton::Left,
        ),
        Button::Right => (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGEventType::RightMouseDragged,
            CGMouseButton::Right,
        ),
        Button::Middle => (
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGEventType::OtherMouseDragged,
            CGMouseButton::Center,
        ),
    }
}

impl Sink for CgSink {
    fn layout(&mut self) -> HashMap<String, Stroke> {
        current_layout()
    }

    fn post(&mut self, op: &Op, flags: u64, route: Route) -> Result<(), String> {
        match op {
            Op::Sleep(ms) => std::thread::sleep(Duration::from_millis((*ms).min(60_000))),
            Op::Move { x, y } => self.mouse(
                CGEventType::MouseMoved,
                CGPoint::new(*x, *y),
                CGMouseButton::Left,
                0,
                flags,
                route,
            )?,
            Op::Drag { x, y, button } => {
                let (_, _, drag, b) = button_types(*button);
                self.mouse(drag, CGPoint::new(*x, *y), b, 0, flags, route)?;
            }
            Op::Button {
                x,
                button,
                down,
                clicks,
            } => {
                let at = x.map_or_else(|| self.here(), |(x, y)| CGPoint::new(x, y));
                let (d, u, _, b) = button_types(*button);
                self.mouse(if *down { d } else { u }, at, b, *clicks, flags, route)?;
            }
            Op::Scroll { at, dx, dy } => {
                let event =
                    CGEvent::new_scroll_wheel_event2(Some(&self.source), CGScrollEventUnit::Line, 2, *dy, *dx, 0)
                        .ok_or("could not create a scroll event")?;
                if let Some((x, y)) = at {
                    CGEvent::set_location(Some(&event), CGPoint::new(*x, *y));
                }
                self.deliver(&event, flags, route);
            }
            Op::Key { code, down } => {
                let event = CGEvent::new_keyboard_event(Some(&self.source), *code, *down)
                    .ok_or("could not create a key event")?;
                self.deliver(&event, flags, route);
            }
            Op::Text(units) => {
                for down in [true, false] {
                    let event = CGEvent::new_keyboard_event(Some(&self.source), 0, down)
                        .ok_or("could not create a text event")?;
                    // SAFETY: the pointer and length describe `units`.
                    unsafe {
                        CGEvent::keyboard_set_unicode_string(Some(&event), units.len() as _, units.as_ptr());
                    }
                    self.deliver(&event, flags, route);
                }
            }
        }
        Ok(())
    }

    fn user_flags(&mut self) -> u64 {
        CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState).0
            & (keys::SHIFT | keys::CONTROL | keys::OPTION | keys::CMD)
    }

    fn process_alive(&mut self, target: TargetBinding) -> bool {
        MacProbe.start_time(target.pid) == Some(target.start_time)
    }

    fn bring_forward(&mut self, pid: u32) {
        super::bring_forward(pid);
    }

    fn window_under(&mut self, pid: u32, x: f64, y: f64) -> Option<u32> {
        geom::window_for(&super::window_list(true), pid, x, y)
    }

    fn open(&mut self, name: &str, mode: Mode) -> Result<serde_json::Value, String> {
        super::open::open(name, mode, self.shared)
    }

    fn is_front(&mut self, pid: u32) -> bool {
        geom::front_pid(&super::window_list(true)) == Some(pid)
    }

    fn point_on_target(&mut self, pid: u32, x: f64, y: f64) -> bool {
        geom::point_on_target(&super::window_list(true), pid, x, y)
    }
}
