//! The OS calls: windows, displays, processes and permissions.

pub mod axsys;
pub mod capture;
pub mod cg;
pub mod open;
pub mod tap;

use std::collections::HashMap;
use std::ffi::c_void;

use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use freefall_client_core::protocol::DisplayInfo;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::CFArray;
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGGetActiveDisplayList, CGMainDisplayID,
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use crate::geom::Win;
use crate::target::Candidate;

/// AXIsProcessTrusted: no prompt.
pub fn accessibility_trusted() -> bool {
    // SAFETY: no arguments, never prompts.
    unsafe { objc2_application_services::AXIsProcessTrusted() }
}

#[repr(C)]
struct ProcBsdInfo {
    head: [u32; 12],
    comm: [u8; 16],
    name: [u8; 32],
    tail: [u32; 6],
    start_sec: u64,
    start_usec: u64,
}
const PROC_PIDTBSDINFO: i32 = 3;

unsafe extern "C" {
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
    fn proc_pidpath(pid: i32, buffer: *mut c_void, size: u32) -> i32;
}

/// Process start time (microseconds since the epoch), from the kernel.
pub struct MacProbe;

impl ProcessProbe for MacProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        let pid = i32::try_from(pid).ok().filter(|p| *p > 0)?;
        let mut info = std::mem::MaybeUninit::<ProcBsdInfo>::zeroed();
        let size = size_of::<ProcBsdInfo>() as i32;
        // SAFETY: the buffer is `size` bytes of plain integers, valid when zeroed.
        let n = unsafe { proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
        // SAFETY: zeroed, and filled by the kernel when n == size.
        let info = unsafe { info.assume_init() };
        (n == size).then(|| info.start_sec * 1_000_000 + info.start_usec)
    }
}

/// The executable path of a process.
pub fn process_path(pid: u32) -> Option<String> {
    let mut buf = [0u8; 4096];
    // SAFETY: the buffer and its size match.
    let n = unsafe { proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

fn running_app(pid: u32) -> Option<Retained<NSRunningApplication>> {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32)
}

pub fn bundle_id(pid: u32) -> Option<String> {
    running_app(pid)?.bundleIdentifier().map(|s| s.to_string())
}

fn number(d: &NSDictionary<NSString, AnyObject>, key: &str) -> Option<Retained<NSNumber>> {
    d.objectForKey(&NSString::from_str(key))?.downcast::<NSNumber>().ok()
}

fn string(d: &NSDictionary<NSString, AnyObject>, key: &str) -> String {
    d.objectForKey(&NSString::from_str(key))
        .and_then(|o| o.downcast::<NSString>().ok())
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Every window, front to back. `on_screen`: only those on screen.
pub fn window_list(on_screen: bool) -> Vec<Win> {
    let mut option = CGWindowListOption::ExcludeDesktopElements;
    if on_screen {
        option |= CGWindowListOption::OptionOnScreenOnly;
    }
    let Some(list) = CGWindowListCopyWindowInfo(option, 0) else {
        return Vec::new();
    };
    // SAFETY: toll-free bridged; the list is an array of string-keyed dictionaries.
    let list: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*(&*list as *const CFArray).cast::<NSArray<NSDictionary<NSString, AnyObject>>>() };
    list.iter()
        .filter_map(|d| {
            let bounds = d.objectForKey(&NSString::from_str("kCGWindowBounds"))?;
            let mut rect = objc2_core_foundation::CGRect::default();
            // SAFETY: kCGWindowBounds is a CGRect dictionary, toll-free bridged.
            let ok =
                unsafe { CGRectMakeWithDictionaryRepresentation(Some(&*Retained::as_ptr(&bounds).cast()), &mut rect) };
            ok.then(|| Win {
                id: number(&d, "kCGWindowNumber").map_or(0, |n| n.unsignedIntValue()),
                pid: number(&d, "kCGWindowOwnerPID").map_or(0, |n| n.unsignedIntValue()),
                layer: number(&d, "kCGWindowLayer").map_or(-1, |n| n.longLongValue()),
                rect: [rect.origin.x, rect.origin.y, rect.size.width, rect.size.height],
                alpha: number(&d, "kCGWindowAlpha").map_or(0.0, |n| n.doubleValue()),
                sharing: number(&d, "kCGWindowSharingState").map_or(0, |n| n.longLongValue()),
                on_screen: number(&d, "kCGWindowIsOnscreen").is_some_and(|n| n.boolValue()),
                owner: string(&d, "kCGWindowOwnerName"),
                title: string(&d, "kCGWindowName"),
            })
        })
        .collect()
}

/// Ask macOS to bring a process to the front. Both ways: `activate` may be
/// declined from a process that is not active itself.
pub fn bring_forward(pid: u32) {
    if let Some(app) = running_app(pid) {
        app.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions(0));
    }
    axsys::AxRef::application(pid).set_bool("AXFrontmost", true);
}

/// Active displays, main first. The session's display ids are 1-based places
/// in this list (`ids`), so "display 1" is always the first.
pub fn display_ids() -> Vec<u32> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: room for 16 ids, and count is written.
    unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) };
    let main = CGMainDisplayID();
    let mut ids = ids[..(count as usize).min(16)].to_vec();
    ids.sort_by_key(|id| *id != main);
    ids
}

pub fn bounds(id: u32) -> [f64; 4] {
    let b = CGDisplayBounds(id);
    [b.origin.x, b.origin.y, b.size.width, b.size.height]
}

pub fn scale(id: u32) -> f64 {
    let Some(mode) = CGDisplayCopyDisplayMode(id) else {
        return 1.0;
    };
    let points = CGDisplayMode::width(Some(&mode));
    let pixels = CGDisplayMode::pixel_width(Some(&mode));
    if points > 0 { pixels as f64 / points as f64 } else { 1.0 }
}

pub fn display_infos(order: &[u32]) -> Vec<DisplayInfo> {
    order
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let [x, y, w, h] = bounds(*id);
            DisplayInfo {
                id: i as u32 + 1,
                origin: [x, y],
                width_pt: w,
                height_pt: h,
                scale: scale(*id),
            }
        })
        .collect()
}

/// Processes with a normal window, with the names `--private` may use.
pub fn candidates() -> Vec<Candidate> {
    let me = std::process::id();
    let mut names: HashMap<u32, Vec<String>> = HashMap::new();
    for w in window_list(false) {
        if w.layer == 0 && w.pid != me {
            names.entry(w.pid).or_insert_with(|| vec![w.owner.clone()]);
        }
    }
    names
        .into_iter()
        .filter_map(|(pid, mut names)| {
            let start_time = MacProbe.start_time(pid)?;
            if let Some(app) = running_app(pid) {
                names.extend(app.bundleIdentifier().map(|s| s.to_string()));
                names.extend(app.localizedName().map(|s| s.to_string()));
            }
            if let Some(path) = process_path(pid) {
                names.extend(path.rsplit('/').next().map(str::to_string));
            }
            Some(Candidate {
                binding: TargetBinding { pid, start_time },
                names,
            })
        })
        .collect()
}
