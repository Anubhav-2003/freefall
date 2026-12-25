//! Opening with NSWorkspace: apps, folders (in Finder), links and drafts.

use std::collections::HashMap;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use block2::RcBlock;
use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use freefall_client_core::protocol::Mode;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString, NSURL};
use serde_json::{Value, json};

use super::{MacProbe, window_list};
use crate::geom;
use crate::open::{self, Names, Target};

/// The launch itself.
const LAUNCH_WAIT: Duration = Duration::from_secs(5);
/// Then for the app's window (and, in drive mode, for it to be in front).
const UP_WAIT: Duration = Duration::from_secs(2);

fn list(dir: &str) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|d| d.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect())
        .unwrap_or_default()
}

fn is_folder(path: &str) -> bool {
    std::path::Path::new(path).is_dir()
        && !NSWorkspace::sharedWorkspace().isFilePackageAtPath(&NSString::from_str(path))
}

type Plist = Retained<NSDictionary<NSString, AnyObject>>;

fn plist(path: &str) -> Option<Plist> {
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    // SAFETY: reads a property list; a non-dictionary is an error.
    unsafe { NSDictionary::dictionaryWithContentsOfURL_error(&url) }.ok()
}

const NAME_KEYS: [&str; 2] = ["CFBundleDisplayName", "CFBundleName"];

fn text(d: &NSDictionary<NSString, AnyObject>, key: &str) -> Option<String> {
    Some(
        d.objectForKey(&NSString::from_str(key))?
            .downcast::<NSString>()
            .ok()?
            .to_string(),
    )
}

/// Bundle id and names from Info.plist; translations from each
/// InfoPlist.strings and InfoPlist.loctable.
fn names(app: &str) -> Names {
    let mut out = Names::default();
    let info = plist(&format!("{app}/Contents/Info.plist"));
    if let Some(info) = &info {
        out.identity.extend(
            ["CFBundleIdentifier"]
                .iter()
                .chain(&NAME_KEYS)
                .filter_map(|k| text(info, k)),
        );
    }
    let resources = format!("{app}/Contents/Resources");
    let mut tables: Vec<Plist> = list(&resources)
        .iter()
        .filter(|e| e.ends_with(".lproj"))
        .filter_map(|e| plist(&format!("{resources}/{e}/InfoPlist.strings")))
        .collect();
    if let Some(table) = plist(&format!("{resources}/InfoPlist.loctable")) {
        let keys = table.allKeys();
        tables.extend(keys.iter().filter_map(|k| {
            let inner = table.objectForKey(&k)?.downcast::<NSDictionary>().ok()?;
            // SAFETY: property list dictionaries have string keys.
            Some(unsafe { Retained::cast_unchecked::<NSDictionary<NSString, AnyObject>>(inner) })
        }));
    }
    for t in &tables {
        out.localized.extend(NAME_KEYS.iter().filter_map(|k| text(t, k)));
    }
    out
}

fn url_path(url: Option<Retained<NSURL>>) -> Option<String> {
    Some(url?.path()?.to_string())
}

/// A running app by bundle id, name or executable name.
fn running(query: &str) -> Option<String> {
    let q = query.trim().to_lowercase();
    let apps = NSWorkspace::sharedWorkspace().runningApplications();
    let same = |s: Option<Retained<NSString>>| s.is_some_and(|s| s.to_string().to_lowercase() == q);
    let exe = |a: &NSRunningApplication| a.executableURL().and_then(|u| u.lastPathComponent());
    let app = apps
        .iter()
        .find(|a| same(a.bundleIdentifier()))
        .or_else(|| apps.iter().find(|a| same(a.localizedName())))
        .or_else(|| apps.iter().find(|a| same(exe(a))))?;
    url_path(app.bundleURL())
}

fn find(name: &str) -> Option<Target> {
    let home = std::env::var("HOME").unwrap_or_default();
    open::resolve(name, &home, is_folder, list)
        .or_else(|| {
            (!name.trim().starts_with(['/', '~']))
                .then(|| running(name))
                .flatten()
                .map(Target::App)
        })
        .or_else(|| open::installed(name, &home, list, names))
}

/// Whether the bundle at `path` is the shared app's.
fn is_shared(path: &str, target: TargetBinding) -> bool {
    if MacProbe.start_time(target.pid) != Some(target.start_time) {
        return false;
    }
    let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(target.pid as i32) else {
        return false;
    };
    let id = app.bundleIdentifier().map(|s| s.to_string());
    let here = plist(&format!("{path}/Contents/Info.plist")).and_then(|i| text(&i, "CFBundleIdentifier"));
    url_path(app.bundleURL()).as_deref() == Some(path) || (id.is_some() && id == here)
}

/// What a finished launch reports: the app's pid and name.
type Done = Result<Option<(u32, String)>, ()>;

fn completion(tx: Sender<Done>) -> RcBlock<dyn Fn(*mut NSRunningApplication, *mut NSError)> {
    RcBlock::new(move |app: *mut NSRunningApplication, error: *mut NSError| {
        // SAFETY: AppKit passes a live object or null.
        let app = unsafe { app.as_ref() };
        let result = if error.is_null() {
            Ok(app.map(|a| {
                (
                    a.processIdentifier() as u32,
                    a.localizedName().map(|n| n.to_string()).unwrap_or_default(),
                )
            }))
        } else {
            Err(())
        };
        let _ = tx.send(result);
    })
}

fn launch(target: &Target, activate: bool) -> Result<Option<(u32, String)>, String> {
    let ws = NSWorkspace::sharedWorkspace();
    let config = NSWorkspaceOpenConfiguration::configuration();
    config.setActivates(activate);
    let (tx, rx) = channel();
    let done = completion(tx);
    let file = |p: &str| NSURL::fileURLWithPath(&NSString::from_str(p));
    match target {
        Target::App(path) => ws.openApplicationAtURL_configuration_completionHandler(&file(path), &config, Some(&done)),
        Target::Link(url) => {
            let url = NSURL::URLWithString(&NSString::from_str(url)).ok_or("open_invalid_url")?;
            ws.openURL_configuration_completionHandler(&url, &config, Some(&done));
        }
        // Finder, never the folder's default handler.
        Target::Folder(path) => {
            let finder = ws
                .URLForApplicationWithBundleIdentifier(&NSString::from_str("com.apple.finder"))
                .ok_or("open_failed")?;
            ws.openURLs_withApplicationAtURL_configuration_completionHandler(
                &NSArray::from_retained_slice(&[file(path)]),
                &finder,
                &config,
                Some(&done),
            );
        }
    }
    match rx.recv_timeout(LAUNCH_WAIT) {
        Ok(Ok(app)) => Ok(app),
        Ok(Err(())) => Err("open_failed".into()),
        Err(_) => Err("open_timeout".into()),
    }
}

/// Wait (bounded) until the app has a window, and in drive mode until it is
/// in front, asking for that once more on the way.
fn wait_up(pid: u32, drive: bool) {
    let start = Instant::now();
    let mut asked = false;
    while start.elapsed() < UP_WAIT {
        let windows = window_list(true);
        let up = if drive {
            geom::front_pid(&windows) == Some(pid)
        } else {
            windows.iter().any(|w| w.pid == pid && w.layer == 0)
        };
        if up {
            return;
        }
        if drive && !asked && start.elapsed() > UP_WAIT / 2 {
            super::bring_forward(pid);
            asked = true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `open "name"`. `shared`: Private mode's app, the only one that may be
/// opened (no folders or links then).
pub fn open(name: &str, mode: Mode, shared: Option<TargetBinding>) -> Result<Value, String> {
    let drive = match mode {
        Mode::Drive => true,
        Mode::Background => false,
        _ => return Err("bad_command: this mode opens nothing".into()),
    };
    autoreleasepool(|_| {
        let target = match open::link_url(name)? {
            Some(url) => Target::Link(url),
            None => find(name).ok_or("open_not_found")?,
        };
        if let Some(t) = shared
            && !matches!(&target, Target::App(p) if is_shared(p, t))
        {
            return Err("off_target_app".into());
        }
        let app = launch(&target, drive)?;
        let mut observed = HashMap::from([("via", "workspace".to_string()), ("open", target.kind().to_string())]);
        if let Some((pid, app_name)) = app {
            wait_up(pid, drive);
            if drive && matches!(target, Target::App(_)) && !app_name.is_empty() {
                observed.insert("opened_app", app_name);
            }
        }
        // The next frame must be newer than this.
        super::cg::mark_posted();
        Ok(json!(observed))
    })
}
