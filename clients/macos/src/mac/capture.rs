//! ScreenCaptureKit: one persistent stream per display. The newest complete
//! frame waits in a slot; `grab` converts and encodes it without creating
//! anything. SCK scales to the frame size on the GPU.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use freefall_client_core::backend::{Capture, Frame};
use freefall_client_core::privacy::{CapturePlan, ProcessProbe, TargetBinding, WindowInfo, hidden_rects};
use freefall_client_core::protocol::DisplayInfo;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGPreflightScreenCaptureAccess;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCRunningApplication, SCScreenshotManager, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamFrameInfoDisplayTime, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
    SCWindow,
};

use super::axsys::{AxApps, AxRef};
use super::cg::{IsSecureEventInputEnabled, LAST_POST, mach_absolute_time};
use super::{MacProbe, bundle_id, display_ids, display_infos, process_path, scale, window_list};
use crate::ax::Element;
use crate::ax::Source;
use crate::geom::{self, FrameCap};
use crate::pixels;
use crate::secure::{self, Scan};

const OS_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `grab` waits for a fresh frame before it takes a screenshot.
const FRAME_WAIT: Duration = Duration::from_millis(400);
/// The stream calls back while idle; this long without a call means it stalled.
const QUIET: Duration = Duration::from_secs(1);
/// How long after a post a newer frame is still worth waiting for.
const SETTLE: Duration = Duration::from_millis(80);
const BGRA: u32 = u32::from_be_bytes(*b"BGRA");

/// A CF or ObjC object handed between threads; all uses are thread safe.
struct Sendable<T>(T);
// SAFETY: CoreVideo buffers and ScreenCaptureKit's immutable objects may be
// used and released on any thread.
unsafe impl<T> Send for Sendable<T> {}

struct Latest {
    buffer: Sendable<CFRetained<CVPixelBuffer>>,
    /// mach_absolute_time the pixels were on screen.
    time: u64,
}

#[derive(Default)]
struct Slot {
    frame: Option<Latest>,
    last_callback: Option<Instant>,
    stopped: Option<String>,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Slot>,
    new_frame: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// The status and display time of a sample buffer.
fn frame_info(sample: &CMSampleBuffer) -> (Option<i64>, Option<u64>) {
    // SAFETY: a valid sample buffer from ScreenCaptureKit.
    let Some(array) = (unsafe { sample.sample_attachments_array(false) }) else {
        return (None, None);
    };
    // SAFETY: toll-free bridged array of dictionaries keyed by SCStreamFrameInfo strings.
    let array: &NSArray<NSDictionary<NSString, AnyObject>> = unsafe { &*(&*array as *const _ as *const _) };
    let Some(info) = array.firstObject() else {
        return (None, None);
    };
    let number = |key: &NSString| info.objectForKey(key).and_then(|o| o.downcast::<NSNumber>().ok());
    // SAFETY: framework string constants.
    let (status, time) = unsafe { (SCStreamFrameInfoStatus, SCStreamFrameInfoDisplayTime) };
    (
        number(status).map(|n| n.longLongValue()),
        number(time).map(|n| n.unsignedLongLongValue()),
    )
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the ivars are thread safe.
    #[unsafe(super(NSObject))]
    #[ivars = Arc<Shared>]
    struct Output;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for Output {}

    // SAFETY: the signature matches the protocol.
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            let (status, time) = frame_info(sample);
            let mut slot = self.ivars().lock();
            slot.last_callback = Some(Instant::now());
            // Only complete frames (status 0) carry new pixels.
            // SAFETY: a valid sample buffer.
            if status.unwrap_or(0) == 0
                && let Some(buffer) = unsafe { sample.image_buffer() }
            {
                slot.frame = Some(Latest {
                    buffer: Sendable(buffer),
                    // SAFETY: no arguments.
                    time: time.unwrap_or_else(|| unsafe { mach_absolute_time() }),
                });
                self.ivars().new_frame.notify_all();
            }
        }
    }

    // SAFETY: the signature matches the protocol.
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let mut slot = self.ivars().lock();
            slot.frame = None;
            // -3817: the user stopped sharing from the menu bar.
            let why = error.localizedDescription().to_string();
            slot.stopped = Some(if error.code() == -3817 {
                "capture stopped: screen sharing was stopped by the user".into()
            } else {
                why
            });
            self.ivars().new_frame.notify_all();
        }
    }
);

impl Output {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }
}

fn wait<T>(rx: Receiver<T>, what: &str) -> Result<T, String> {
    rx.recv_timeout(OS_TIMEOUT)
        .map_err(|_| format!("capture: ScreenCaptureKit did not answer ({what})"))
}

fn error_text(error: *mut NSError) -> Option<String> {
    // SAFETY: null or a valid NSError for the duration of the handler.
    unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string())
}

/// Run a call whose completion handler gets an optional NSError.
fn completed(what: &str, call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<(), String> {
    let (tx, rx) = channel();
    let block = RcBlock::new(move |error| {
        let _ = tx.send(error_text(error));
    });
    call(&block);
    match wait(rx, what)? {
        None => Ok(()),
        Some(e) => Err(format!("capture: {what}: {e}")),
    }
}

fn shareable() -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = channel();
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: null or a valid object, retained before the handler returns.
        let content = unsafe { Retained::retain(content) };
        let _ = tx.send(content.map(Sendable).ok_or_else(|| error_text(error)));
    });
    // SAFETY: the block matches the handler's signature.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false, false, &block,
        );
    }
    wait(rx, "listing the screen")?
        .map(|c| c.0)
        .map_err(|e| format!("capture: cannot list the screen: {}", e.unwrap_or_default()))
}

/// What a stream was built to show.
#[derive(Clone, Copy, PartialEq)]
struct Shape {
    /// Local to the display, in points.
    source: [f64; 4],
    width: u32,
    height: u32,
}

struct Stream {
    stream: Retained<SCStream>,
    filter: Retained<SCContentFilter>,
    shape: Shape,
    shared: Arc<Shared>,
    /// Frames older than this predate the current configuration.
    since: u64,
    _output: Retained<Output>,
    _queue: dispatch2::DispatchRetained<DispatchQueue>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: a live stream; no handler is needed.
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

fn configuration(shape: Shape) -> Retained<SCStreamConfiguration> {
    // SAFETY: plain property setters on a new configuration.
    unsafe {
        let c = SCStreamConfiguration::new();
        c.setWidth(shape.width as usize);
        c.setHeight(shape.height as usize);
        let [x, y, w, h] = shape.source;
        c.setSourceRect(CGRect::new(CGPoint::new(x, y), CGSize::new(w, h)));
        c.setMinimumFrameInterval(CMTime::new(1, 30));
        c.setPixelFormat(BGRA);
        c.setShowsCursor(true);
        c.setQueueDepth(5);
        c
    }
}

/// Exclude ourselves (full screen), or include only the bound app (Private).
fn filter(display: u32, private: Option<TargetBinding>) -> Result<Retained<SCContentFilter>, String> {
    let content = shareable()?;
    // SAFETY: property reads and filter initializers on live objects.
    unsafe {
        let sc_display = content
            .displays()
            .iter()
            .find(|d| d.displayID() == display)
            .ok_or("capture: the display is gone")?;
        let windows: Retained<NSArray<SCWindow>> = NSArray::new();
        let apps = content.applications();
        let pick = |pid: u32| -> Vec<Retained<SCRunningApplication>> {
            apps.iter().filter(|a| a.processID() as u32 == pid).collect()
        };
        let init = SCContentFilter::alloc();
        Ok(match private {
            None => SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                init,
                &sc_display,
                &NSArray::from_retained_slice(&pick(std::process::id())),
                &windows,
            ),
            Some(t) => {
                let app = pick(t.pid);
                if app.is_empty() || MacProbe.start_time(t.pid) != Some(t.start_time) {
                    return Err("capture: the shared app is gone".into());
                }
                SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                    init,
                    &sc_display,
                    &NSArray::from_retained_slice(&app),
                    &windows,
                )
            }
        })
    }
}

impl Stream {
    fn start(display: u32, private: Option<TargetBinding>, shape: Shape) -> Result<Stream, String> {
        let filter = filter(display, private)?;
        let config = configuration(shape);
        let shared = Arc::new(Shared::default());
        let output = Output::new(shared.clone());
        let queue = DispatchQueue::new("freefall.capture", DispatchQueueAttr::SERIAL);
        // SAFETY: valid filter, configuration and delegate.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        // SAFETY: the output implements the protocol; the queue outlives the stream.
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        }
        .map_err(|e| format!("capture: {}", e.localizedDescription()))?;
        // SAFETY: the block matches the handler's signature.
        completed("starting the stream", |b| unsafe {
            stream.startCaptureWithCompletionHandler(Some(b))
        })?;
        Ok(Stream {
            stream,
            filter,
            shape,
            shared,
            since: 0,
            _output: output,
            _queue: queue,
        })
    }

    fn reshape(&mut self, shape: Shape) -> Result<(), String> {
        let config = configuration(shape);
        // SAFETY: the block matches the handler's signature.
        completed("changing the captured area", |b| unsafe {
            self.stream.updateConfiguration_completionHandler(&config, Some(b))
        })?;
        // SAFETY: no arguments.
        self.since = unsafe { mach_absolute_time() };
        self.shape = shape;
        self.shared.lock().frame = None;
        Ok(())
    }

    /// Copy the pixels of a buffer of the current shape into `out`.
    fn copy(&self, buffer: &CVPixelBuffer, out: &mut Vec<u8>) -> Result<(), String> {
        let (w, h) = (CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer));
        if (w as u32, h as u32) != (self.shape.width, self.shape.height) {
            return Err("capture: the frame has another size".into());
        }
        // SAFETY: locked for reading until the unlock below.
        if unsafe { CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly) } != 0 {
            return Err("capture: cannot read the frame".into());
        }
        let stride = CVPixelBufferGetBytesPerRow(buffer);
        let base = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
        let result = if base.is_null() {
            Err("capture: the frame has no pixels".into())
        } else {
            // SAFETY: a locked BGRA buffer holds stride * height bytes.
            let pixels = unsafe { std::slice::from_raw_parts(base, stride * h) };
            pixels::pack_bgra(pixels, stride, self.shape.width, self.shape.height, out)
        };
        // SAFETY: pairs with the lock.
        unsafe { CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly) };
        result
    }

    /// Wait for a usable frame. False: none came, take a screenshot.
    fn read(&self, out: &mut Vec<u8>) -> Result<bool, String> {
        let posted = LAST_POST
            .lock()
            .ok()
            .and_then(|p| *p)
            .filter(|(_, at)| at.elapsed() < SETTLE);
        let deadline = Instant::now() + FRAME_WAIT;
        let mut slot = self.shared.lock();
        loop {
            if let Some(why) = &slot.stopped {
                return Err(why.clone());
            }
            let now = Instant::now();
            // Right after input, give the screen a moment to redraw.
            let settling = posted.filter(|(_, at)| at.elapsed() < SETTLE);
            let limit = match (&slot.frame, settling) {
                (Some(f), Some((mach, at))) if f.time < mach => at + SETTLE,
                (Some(f), _) if f.time >= self.since => {
                    if slot.last_callback.is_some_and(|c| c.elapsed() > QUIET) {
                        return Ok(false);
                    }
                    self.copy(&f.buffer.0, out)?;
                    return Ok(true);
                }
                _ => deadline,
            };
            if now >= deadline {
                return Ok(false);
            }
            let limit = limit.min(deadline).saturating_duration_since(now);
            slot = self
                .shared
                .new_frame
                .wait_timeout(slot, limit.max(Duration::from_millis(1)))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// One picture with the stream's own filter and configuration.
    fn screenshot(&self, out: &mut Vec<u8>) -> Result<(), String> {
        // SAFETY: no arguments.
        let asked = unsafe { mach_absolute_time() };
        let (tx, rx) = channel();
        let block = RcBlock::new(move |sample: *mut CMSampleBuffer, error: *mut NSError| {
            // SAFETY: null or a valid sample; the image buffer is retained.
            let buffer = unsafe { sample.as_ref().and_then(|s| s.image_buffer()) };
            let _ = tx.send(buffer.map(Sendable).ok_or_else(|| error_text(error)));
        });
        // SAFETY: valid filter and configuration; the block matches.
        unsafe {
            SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
                &self.filter,
                &configuration(self.shape),
                Some(&block),
            );
        }
        let buffer = wait(rx, "taking a screenshot")?
            .map_err(|e| format!("capture: screenshot failed: {}", e.unwrap_or_default()))?;
        self.copy(&buffer.0, out)?;
        let mut slot = self.shared.lock();
        if slot.frame.as_ref().is_none_or(|f| f.time < asked) {
            slot.frame = Some(Latest { buffer, time: asked });
        }
        Ok(())
    }
}

type ScanSlot = Arc<Mutex<(Option<(u32, Instant, Scan)>, bool)>>;

/// Whether the screen may be sent, and which password fields to black out.
#[derive(Default)]
struct SecureMask {
    scans: ScanSlot,
    previous: Vec<[f64; 4]>,
    pages: secure::Pages<AxRef>,
    /// Turns AXManualAccessibility on for probed apps; set back on drop.
    apps: AxApps,
}

fn scan_app(pid: u32) -> Scan {
    let app = AxRef::application(pid);
    secure::scan(app.windows(), 1500, Duration::from_millis(300))
}

/// The app whose focus decides: the focused application, else the frontmost
/// window's owner when nothing but the system's own windows sit above it.
fn focused_pid() -> Result<Option<u32>, &'static str> {
    // SAFETY: the system-wide element is always valid.
    let system = AxRef(unsafe { objc2_application_services::AXUIElement::new_system_wide() });
    match system.copy("AXFocusedApplication") {
        Ok(v) => v
            .downcast::<objc2_application_services::AXUIElement>()
            .ok()
            .and_then(|e| AxRef(e).pid())
            .map(Some)
            .ok_or(secure::HOLD_FOCUS),
        Err(objc2_application_services::AXError::NoValue) => Ok(None),
        Err(_) => {
            let top = window_list(true).into_iter().find(|w| {
                w.layer >= 0
                    && w.alpha > 0.0
                    && !process_path(w.pid).is_some_and(|p| {
                        [
                            "/Dock.app/",
                            "/SystemUIServer.app/",
                            "/ControlCenter.app/",
                            "/WindowServer",
                        ]
                        .iter()
                        .any(|s| p.starts_with("/System/") && p.contains(s))
                    })
            });
            // SAFETY: no arguments.
            let secret = unsafe { IsSecureEventInputEnabled() } != 0;
            match top {
                Some(w) if w.layer == 0 && !secret => Ok(Some(w.pid)),
                _ => Err(secure::HOLD_FOCUS),
            }
        }
    }
}

impl SecureMask {
    fn fields(&mut self, private: Option<TargetBinding>) -> Result<Vec<[f64; 4]>, &'static str> {
        let pid = match private {
            Some(t) => t.pid,
            None => match focused_pid()? {
                Some(pid) => pid,
                None => return Ok(Vec::new()),
            },
        };
        let app = self.apps.application(pid);
        let mut out = secure::focused_fields(&app, &mut self.pages).inspect_err(|why| {
            if *why == secure::HOLD_HIDDEN {
                // Ask again for its web content, whatever the app is.
                app.set_bool("AXManualAccessibility", true);
            }
        })?;
        let mut cache = self.scans.lock().unwrap_or_else(|p| p.into_inner());
        match &cache.0 {
            Some((p, at, scan)) if *p == pid => {
                out.extend(&scan.rects);
                if at.elapsed() >= Duration::from_millis(500) && !cache.1 {
                    cache.1 = true;
                    let scans = self.scans.clone();
                    std::thread::spawn(move || {
                        let found = scan_app(pid);
                        let mut c = scans.lock().unwrap_or_else(|p| p.into_inner());
                        *c = (Some((pid, Instant::now(), found)), false);
                    });
                }
            }
            // A new app is scanned before its first frame goes out.
            _ => {
                let scan = scan_app(pid);
                out.extend(&scan.rects);
                cache.0 = Some((pid, Instant::now(), scan));
            }
        }
        // Where fields were on the previous frame too: they may have just moved.
        let now = out.clone();
        out.append(&mut self.previous);
        self.previous = now;
        Ok(out)
    }
}

pub struct MacCapture {
    private: Option<TargetBinding>,
    cap: FrameCap,
    /// CGDirectDisplayIDs; the session's display N is entry N - 1.
    order: Vec<u32>,
    streams: HashMap<u32, Stream>,
    secure: SecureMask,
    vaults: Vec<[f64; 4]>,
    /// Bundle id per process instance (the lookup is not free, every frame).
    bundles: RefCell<HashMap<(u32, u64), Option<String>>>,
    bgra: Vec<u8>,
    held: Option<&'static str>,
}

impl MacCapture {
    /// The caller has checked Screen Recording and Accessibility.
    pub fn new(private: Option<TargetBinding>, cap: FrameCap) -> Result<MacCapture, String> {
        let mut order = display_ids();
        if order.is_empty() {
            return Err("capture: no display".into());
        }
        // Private mode uses display 1: put the shared app's display first.
        if let Some(t) = private {
            let windows = window_list(true);
            if let Some(w) = windows.iter().find(|w| w.pid == t.pid && w.layer == 0) {
                let (x, y) = (w.rect[0] + w.rect[2] / 2.0, w.rect[1] + w.rect[3] / 2.0);
                order.sort_by_key(|id| !geom::contains(super::bounds(*id), x, y));
            }
        }
        Ok(MacCapture {
            private,
            cap,
            order,
            streams: HashMap::new(),
            secure: SecureMask::default(),
            vaults: Vec::new(),
            bundles: RefCell::default(),
            bgra: Vec::new(),
            held: None,
        })
    }

    /// Private mode: once every window of the shared app has moved to
    /// another display, that display becomes display 1.
    fn follow(&mut self) {
        let (Some(t), Some(&current)) = (self.private, self.order.first()) else {
            return;
        };
        let windows: Vec<[f64; 4]> = window_list(true)
            .into_iter()
            .filter(|w| w.pid == t.pid && w.layer == 0)
            .map(|w| w.rect)
            .collect();
        let displays: Vec<(u32, [f64; 4])> = display_ids().into_iter().map(|id| (id, super::bounds(id))).collect();
        if let Some(to) = geom::moved_display(current, &displays, &windows) {
            eprintln!("capture: the shared app moved to another display");
            self.order.sort_by_key(|id| *id != to);
        }
    }

    fn real_id(&self, display: u32) -> Option<u32> {
        self.order.get((display as usize).checked_sub(1)?).copied()
    }

    fn pixels(&mut self, id: u32, shape: Shape) -> Result<(), String> {
        // A stream that stopped (display slept or replaced) is built anew,
        // but never one the user stopped.
        let stopped = self.streams.get(&id).and_then(|s| s.shared.lock().stopped.clone());
        match stopped {
            Some(why) if why.contains("by the user") => return Err(why),
            Some(_) => {
                self.streams.remove(&id);
            }
            None => {}
        }
        let stream = match self.streams.entry(id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(Stream::start(id, self.private, shape)?),
        };
        if stream.shape != shape {
            stream.reshape(shape)?;
        }
        if !stream.read(&mut self.bgra)? {
            stream.screenshot(&mut self.bgra)?;
        }
        Ok(())
    }
}

impl Capture for MacCapture {
    fn refresh(&mut self) {
        self.follow();
        let now = display_ids();
        self.order.retain(|id| now.contains(id));
        for id in now {
            if !self.order.contains(&id) {
                self.order.push(id);
            }
        }
        self.streams.retain(|id, _| self.order.contains(id));
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        display_infos(&self.order)
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        self.real_id(display).map(super::bounds)
    }

    fn windows(&self) -> Vec<WindowInfo> {
        let mut starts: HashMap<u32, Option<u64>> = HashMap::new();
        window_list(true)
            .into_iter()
            .filter(|w| w.layer == 0 && w.rect[2] >= 8.0 && w.rect[3] >= 8.0)
            .filter_map(|w| {
                let start_time = (*starts.entry(w.pid).or_insert_with(|| MacProbe.start_time(w.pid)))?;
                Some(WindowInfo {
                    owner: TargetBinding { pid: w.pid, start_time },
                    rect: w.rect,
                    on_screen: true,
                })
            })
            .collect()
    }

    fn password_manager_windows(&self) -> Vec<[f64; 4]> {
        geom::vault_rects(&window_list(true), std::process::id(), |pid| {
            let key = (pid, MacProbe.start_time(pid).unwrap_or(0));
            let mut cache = self.bundles.borrow_mut();
            cache.entry(key).or_insert_with(|| bundle_id(pid)).clone()
        })
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        if !CGPreflightScreenCaptureAccess() {
            return Err(crate::SCREEN_PERMISSION.into());
        }
        if !super::accessibility_trusted() {
            return Err(crate::ACCESSIBILITY_PERMISSION.into());
        }
        // A Private capture never shows the whole display, and the other way round.
        if plan.keep.is_some() != self.private.is_some() {
            return Err("capture: the plan does not match the sharing scope".into());
        }
        let alive = |t: TargetBinding| MacProbe.start_time(t.pid) == Some(t.start_time);
        if self.private.is_some_and(|t| !alive(t)) {
            return Err("capture stopped: the target app exited".into());
        }
        let id = self.real_id(display).ok_or("capture: unknown display")?;
        let [dx, dy, _, _] = super::bounds(id);
        let [x, y, w, h] = plan.region;
        let (width, height) = geom::frame_size(w, h, scale(id), self.cap);
        self.pixels(
            id,
            Shape {
                source: [x - dx, y - dy, w, h],
                width,
                height,
            },
        )?;

        // Password managers: seen before this grab (plan.hide), on the previous
        // frame, and now.
        let mut hide = plan.hide.clone();
        if plan.hide_password_managers {
            let now = hidden_rects(&self.password_manager_windows(), plan.region);
            hide.extend_from_slice(&now);
            hide.append(&mut self.vaults);
            self.vaults = now;
        }
        match self.secure.fields(self.private) {
            Ok(fields) => {
                // A 2 pixel margin, as the Swift mask has.
                let (mx, my) = (2.0 * w / f64::from(width), 2.0 * h / f64::from(height));
                hide.extend(
                    fields
                        .iter()
                        .map(|f| [f[0] - mx, f[1] - my, f[2] + 2.0 * mx, f[3] + 2.0 * my]),
                );
                self.held = None;
            }
            // Cannot tell: send black, never the screen.
            Err(why) => {
                if self.held != Some(why) {
                    eprintln!("{why} (sending a black frame)");
                }
                self.held = Some(why);
                hide.push(plan.region);
            }
        }
        pixels::mask(&mut self.bgra, width, height, plan.region, plan.keep.as_deref(), &hide);
        let jpeg = pixels::encode_bgra_jpeg(&self.bgra, width, height)?;
        // The process may have exited while encoding: drop the frame.
        if self.private.is_some_and(|t| !alive(t)) {
            return Err("capture stopped: the target app exited".into());
        }
        Ok(Frame {
            jpeg,
            width,
            height,
            owner: self.private,
        })
    }
}
