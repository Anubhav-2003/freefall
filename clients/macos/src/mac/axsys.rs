//! `ax::Element` over AXUIElement, with batched attribute reads and messaging
//! timeouts.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_application_services::{AXCopyMultipleAttributeOptions, AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFNumber, CFRetained, CFString, CFType, CGPoint, CGSize};

use crate::ax::{Attrs, Element, Read, Source};

/// Seconds one AX message may take, so a hung app cannot stall the client.
const TIMEOUT: f32 = 0.25;

/// Set the timeout for every AX message of this process.
pub fn set_global_timeout() {
    // SAFETY: the system-wide element is always valid.
    unsafe { AXUIElement::new_system_wide().set_messaging_timeout(TIMEOUT) };
}

const NAMES: [&str; 12] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXPlaceholderValue",
    "AXIdentifier",
    "AXHelp",
    "AXEnabled",
    "AXFocused",
    "AXPosition",
    "AXSize",
    "AXChildren",
];

#[derive(Clone)]
pub struct AxRef(pub CFRetained<AXUIElement>);

fn name(s: &'static str) -> CFRetained<CFString> {
    CFString::from_static_str(s)
}

impl AxRef {
    pub fn application(pid: u32) -> AxRef {
        // SAFETY: any pid is accepted; a bad one fails on use.
        AxRef(unsafe { AXUIElement::new_application(pid as i32) })
    }

    pub fn copy(&self, attr: &'static str) -> Result<CFRetained<CFType>, AXError> {
        let mut value: *const CFType = std::ptr::null();
        // SAFETY: `value` receives a +1 reference on success.
        let err = unsafe { self.0.copy_attribute_value(&name(attr), NonNull::from(&mut value)) };
        match NonNull::new(value.cast_mut()) {
            // SAFETY: the copy rule gives us the ownership.
            Some(v) if err == AXError::Success => Ok(unsafe { CFRetained::from_raw(v) }),
            _ => Err(err),
        }
    }

    fn read(&self, attr: &'static str) -> Read<AxRef> {
        match self.copy(attr) {
            Ok(v) => v
                .downcast::<AXUIElement>()
                .map_or(Read::Failed, |e| Read::Value(AxRef(e))),
            Err(AXError::NoValue | AXError::AttributeUnsupported) => Read::Absent,
            Err(_) => Read::Failed,
        }
    }

    fn elements(&self, attr: &'static str) -> Vec<AxRef> {
        self.copy(attr)
            .ok()
            .and_then(|v| v.downcast::<CFArray>().ok())
            .map(|a| elements_of(&a))
            .unwrap_or_default()
    }

    fn set(&self, attr: &'static str, value: &CFType) -> bool {
        // SAFETY: a valid element, attribute name and CF value.
        unsafe { self.0.set_attribute_value(&name(attr), value) == AXError::Success }
    }

    fn settable(&self, attr: &'static str) -> bool {
        let mut out = 0u8;
        // SAFETY: `out` is a Boolean written by the call.
        let err = unsafe { self.0.is_attribute_settable(&name(attr), NonNull::from(&mut out)) };
        err == AXError::Success && out != 0
    }

    pub fn bool_attr(&self, attr: &'static str) -> Option<bool> {
        self.copy(attr).ok()?.downcast::<CFBoolean>().ok().map(|b| b.as_bool())
    }

    pub fn set_bool(&self, attr: &'static str, on: bool) -> bool {
        self.set(attr, CFBoolean::new(on))
    }
}

fn elements_of(a: &CFArray) -> Vec<AxRef> {
    (0..a.len() as isize)
        .filter_map(|i| {
            // SAFETY: the index is in range; the array holds CF objects.
            let item = unsafe { a.value_at_index(i) };
            let item = NonNull::new(item.cast_mut())?.cast::<CFType>();
            // SAFETY: retained while the array still holds it.
            let item = unsafe { CFRetained::retain(item) };
            item.downcast::<AXUIElement>().ok().map(AxRef)
        })
        .collect()
}

fn ax_value<T: Default>(v: &CFType, kind: AXValueType) -> Option<T> {
    let v = v.downcast_ref::<AXValue>()?;
    let mut out = T::default();
    // SAFETY: `out` has the C layout `kind` names; a mismatch returns false.
    let ok = unsafe { v.value(kind, NonNull::from(&mut out).cast::<c_void>()) };
    ok.then_some(out)
}

impl Element for AxRef {
    fn attrs(&self) -> Option<Attrs<Self>> {
        let names: Vec<CFRetained<CFString>> = NAMES.iter().map(|n| name(n)).collect();
        let names = CFArray::from_retained_objects(&names);
        let mut out: *const CFArray = std::ptr::null();
        // SAFETY: an array of attribute names; `out` receives a +1 array.
        let err = unsafe {
            self.0.copy_multiple_attribute_values(
                names.as_opaque(),
                AXCopyMultipleAttributeOptions(0),
                NonNull::from(&mut out),
            )
        };
        let out = NonNull::new(out.cast_mut())?;
        // SAFETY: the copy rule gives us the ownership.
        let out = unsafe { CFRetained::from_raw(out) };
        if err != AXError::Success || out.len() != NAMES.len() {
            return None;
        }
        // Per-attribute failures are AXValue errors, which fail each downcast.
        let at = |i: usize| -> Option<&CFType> {
            // SAFETY: the index is in range and the array outlives the borrow.
            unsafe { out.value_at_index(i as isize).cast::<CFType>().as_ref() }
        };
        let text = |i| {
            at(i)
                .and_then(|v| v.downcast_ref::<CFString>())
                .map(|s| s.to_string())
                .unwrap_or_default()
        };
        let flag = |i| at(i).and_then(|v| v.downcast_ref::<CFBoolean>()).map(|b| b.as_bool());
        let role = text(0);
        if role.is_empty() {
            return None;
        }
        let position = at(9).and_then(|v| ax_value::<CGPoint>(v, AXValueType::CGPoint));
        let size = at(10).and_then(|v| ax_value::<CGSize>(v, AXValueType::CGSize));
        Some(Attrs {
            role,
            subrole: text(1),
            title: text(2),
            label: text(3),
            placeholder: text(4),
            identifier: text(5),
            help: text(6),
            enabled: flag(7).unwrap_or(true),
            focused: flag(8).unwrap_or(false),
            frame: position.zip(size).map(|(p, s)| [p.x, p.y, s.width, s.height]),
            children: at(11)
                .and_then(|v| v.downcast_ref::<CFArray>())
                .map(elements_of)
                .unwrap_or_default(),
        })
    }

    fn pid(&self) -> Option<u32> {
        let mut pid = 0i32;
        // SAFETY: `pid` is written on success.
        let err = unsafe { self.0.pid(NonNull::from(&mut pid)) };
        (err == AXError::Success).then_some(pid as u32)
    }

    fn value(&self) -> Option<String> {
        let v = self.copy("AXValue").ok()?;
        if let Some(s) = v.downcast_ref::<CFString>() {
            return Some(s.to_string());
        }
        if let Some(b) = v.downcast_ref::<CFBoolean>() {
            return Some(i32::from(b.as_bool()).to_string());
        }
        let n = v.downcast_ref::<CFNumber>()?;
        n.as_i64()
            .map(|i| i.to_string())
            .or_else(|| n.as_f64().map(|f| f.to_string()))
    }

    fn windows(&self) -> Vec<Self> {
        // AXWindows can come back empty (another Space): also ask for the
        // main and focused window, and window children.
        let mut out = self.elements("AXWindows");
        let extra = ["AXMainWindow", "AXFocusedWindow"]
            .into_iter()
            .filter_map(|a| match self.read(a) {
                Read::Value(w) => Some(w),
                _ => None,
            })
            .chain(self.elements("AXChildren").into_iter().filter(|c| {
                c.copy("AXRole").ok().is_some_and(|r| {
                    r.downcast_ref::<CFString>()
                        .is_some_and(|r| matches!(r.to_string().as_str(), "AXWindow" | "AXMenu" | "AXSheet"))
                })
            }));
        for w in extra {
            if !out.iter().any(|o| o.0 == w.0) {
                out.push(w);
            }
        }
        out
    }

    fn focused_element(&self) -> Read<Self> {
        self.read("AXFocusedUIElement")
    }

    fn press(&self) -> bool {
        // SAFETY: a valid element and action name.
        unsafe { self.0.perform_action(&name("AXPress")) == AXError::Success }
    }

    fn focus(&self) -> bool {
        self.set_bool("AXFocused", true)
    }

    fn set_selected_text(&self, text: &str) -> bool {
        self.settable("AXSelectedText") && self.set("AXSelectedText", &CFString::from_str(text))
    }

    fn set_value(&self, text: &str) -> bool {
        self.settable("AXValue") && self.set("AXValue", &CFString::from_str(text))
    }
}

/// Application elements. Electron and Chromium build their tree only when
/// asked (AXManualAccessibility): turned on if off, and set back on drop.
#[derive(Default)]
pub struct AxApps {
    seen: Vec<u32>,
    flipped: Vec<u32>,
}

impl Source for AxApps {
    type E = AxRef;
    fn application(&mut self, pid: u32) -> AxRef {
        let app = AxRef::application(pid);
        if !self.seen.contains(&pid) {
            self.seen.push(pid);
            if app.bool_attr("AXManualAccessibility") != Some(true) && app.set_bool("AXManualAccessibility", true) {
                self.flipped.push(pid);
            }
        }
        app
    }
}

impl Drop for AxApps {
    fn drop(&mut self) {
        for pid in &self.flipped {
            AxRef::application(*pid).set_bool("AXManualAccessibility", false);
        }
    }
}
