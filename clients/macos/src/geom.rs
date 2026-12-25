//! Displays, frame sizes and the window list, as plain values.

use freefall_client_core::privacy::{is_password_manager, visible_vaults};

/// Default cap of a frame's long edge, in pixels (the Swift client's `maxEdge`).
pub const DEFAULT_MAX_EDGE: u32 = 1280;

/// How large a frame may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameCap {
    LongEdge(u32),
    /// `--max-width N`.
    Width(u32),
}

/// Pixel size of a frame showing `w_pt` x `h_pt` points at `scale`.
pub fn frame_size(w_pt: f64, h_pt: f64, scale: f64, cap: FrameCap) -> (u32, u32) {
    let (pw, ph) = (w_pt * scale, h_pt * scale);
    let (edge, max) = match cap {
        FrameCap::LongEdge(m) => (pw.max(ph), f64::from(m)),
        FrameCap::Width(m) => (pw, f64::from(m)),
    };
    let k = if edge > max { max / edge } else { 1.0 };
    let side = |v: f64| (v * k).round().clamp(1.0, f64::from(u16::MAX)) as u32;
    (side(pw), side(ph))
}

/// One window as CGWindowList reports it (front to back), rect in global points.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Win {
    pub id: u32,
    pub pid: u32,
    pub layer: i64,
    pub rect: [f64; 4],
    pub alpha: f64,
    /// kCGWindowSharingState: 0 is not readable by capture.
    pub sharing: i64,
    pub on_screen: bool,
    pub owner: String,
    pub title: String,
}

pub fn contains(rect: [f64; 4], x: f64, y: f64) -> bool {
    x >= rect[0] && y >= rect[1] && x < rect[0] + rect[2] && y < rect[1] + rect[3]
}

/// Bundle ids of password managers and the system's password windows.
const PASSWORD_BUNDLES: &[&str] = &[
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.agilebits.onepassword-osx",
    "com.bitwarden.desktop",
    "org.keepassxc.keepassxc",
    "com.dashlane.dashlanephonefinal",
    "com.dashlane.Dashlane",
    "com.lastpass.LastPass",
    "me.proton.pass.electron",
    "ch.protonmail.pass",
    "com.apple.keychainaccess",
    "com.apple.Passwords",
    "com.apple.SecurityAgent",
];

fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether a window belongs to a password manager: the Swift client's list
/// plus the core's.
pub fn is_vault(bundle: Option<&str>, owner: &str, title: &str) -> bool {
    if let Some(b) = bundle
        && (PASSWORD_BUNDLES.contains(&b) || (b == "com.apple.systempreferences" && squash(title) == "passwords"))
    {
        return true;
    }
    let name = squash(owner);
    name == "passwords" || name.starts_with("keychainaccess") || is_password_manager(owner, title)
}

/// The visible parts of password manager windows in a front-to-back list.
/// `me` is this process: its windows are left out of capture, so they cover nothing.
pub fn vault_rects(front_to_back: &[Win], me: u32, bundle_of: impl Fn(u32) -> Option<String>) -> Vec<[f64; 4]> {
    let shown: Vec<&Win> = front_to_back
        .iter()
        .filter(|w| w.on_screen && w.rect[2] > 0.0 && w.rect[3] > 0.0)
        .collect();
    visible_vaults(
        &shown,
        |w| is_vault(bundle_of(w.pid).as_deref(), &w.owner, &w.title),
        |w| w.layer == 0 && w.alpha >= 1.0 && w.sharing != 0 && w.pid != me,
        |w| w.rect,
    )
}

/// The process of the frontmost normal window: where drive-mode keys land.
pub fn front_pid(front_to_back: &[Win]) -> Option<u32> {
    front_to_back
        .iter()
        .find(|w| w.on_screen && w.layer == 0 && w.alpha > 0.0)
        .map(|w| w.pid)
}

/// Whether the frontmost window under a point belongs to `pid` (any layer:
/// a click lands on whatever is on top).
pub fn point_on_target(front_to_back: &[Win], pid: u32, x: f64, y: f64) -> bool {
    front_to_back
        .iter()
        .find(|w| w.on_screen && w.alpha > 0.0 && contains(w.rect, x, y))
        .is_some_and(|w| w.pid == pid)
}

/// The window of `pid` under a point, else its frontmost normal window
/// (events posted to a process need a window number to be routed).
pub fn window_for(front_to_back: &[Win], pid: u32, x: f64, y: f64) -> Option<u32> {
    let mine = || front_to_back.iter().filter(move |w| w.pid == pid && w.layer == 0);
    mine()
        .find(|w| contains(w.rect, x, y))
        .or_else(|| mine().next())
        .map(|w| w.id)
}

/// The display the shared app moved to (the Swift client's `movedDisplay`):
/// only when every normal window has left `current` and all of them fit on
/// one other display. A hidden, straddling or split app is not a move.
pub fn moved_display(current: u32, displays: &[(u32, [f64; 4])], windows: &[[f64; 4]]) -> Option<u32> {
    let windows: Vec<&[f64; 4]> = windows.iter().filter(|w| w[2] >= 8.0 && w[3] >= 8.0).collect();
    if windows.is_empty() {
        return None;
    }
    let mut to = None;
    for &(id, [x, y, w, h]) in displays {
        if id == current
            && windows
                .iter()
                .any(|r| r[0] < x + w && r[0] + r[2] > x && r[1] < y + h && r[1] + r[3] > y)
        {
            return None;
        }
        if windows
            .iter()
            .all(|r| r[0] >= x && r[1] >= y && r[0] + r[2] <= x + w && r[1] + r[3] <= y + h)
            && to.replace(id).is_some()
        {
            return None;
        }
    }
    to.filter(|id| *id != current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: u32, pid: u32, owner: &str, rect: [f64; 4]) -> Win {
        Win {
            id,
            pid,
            rect,
            owner: owner.into(),
            alpha: 1.0,
            sharing: 1,
            on_screen: true,
            ..Default::default()
        }
    }

    #[test]
    fn frames_are_capped_on_the_long_edge_or_the_width() {
        let edge = FrameCap::LongEdge(DEFAULT_MAX_EDGE);
        assert_eq!(frame_size(1440.0, 900.0, 2.0, edge), (1280, 800));
        assert_eq!(frame_size(900.0, 1440.0, 2.0, edge), (800, 1280));
        assert_eq!(frame_size(640.0, 400.0, 1.0, edge), (640, 400));
        assert_eq!(frame_size(900.0, 1440.0, 2.0, FrameCap::Width(900)), (900, 1440));
    }

    #[test]
    fn vaults_are_hidden_where_they_show() {
        let list = [
            win(1, 10, "Safari", [50.0, 0.0, 100.0, 100.0]),
            win(2, 20, "Whatever", [0.0, 0.0, 100.0, 100.0]),
        ];
        let bundle = |pid| (pid == 20).then(|| "com.apple.Passwords".to_string());
        assert_eq!(vault_rects(&list, 99, bundle), vec![[0.0, 0.0, 50.0, 100.0]]);
        // Our own window in front covers nothing.
        assert_eq!(vault_rects(&list, 10, bundle), vec![[0.0, 0.0, 100.0, 100.0]]);
        assert!(is_vault(None, "1Password 7", ""));
        assert!(is_vault(None, "Keychain Access", ""));
        assert!(is_vault(
            Some("com.apple.systempreferences"),
            "System Settings",
            "Passwords"
        ));
        assert!(!is_vault(Some("com.apple.TextEdit"), "TextEdit", "passwords.txt"));
    }

    #[test]
    fn the_window_on_top_decides() {
        let list = [
            win(1, 10, "A", [0.0, 0.0, 50.0, 50.0]),
            win(2, 20, "B", [0.0, 0.0, 100.0, 100.0]),
        ];
        assert_eq!(front_pid(&list), Some(10));
        assert!(point_on_target(&list, 10, 10.0, 10.0));
        assert!(!point_on_target(&list, 20, 10.0, 10.0));
        assert!(point_on_target(&list, 20, 60.0, 60.0));
        assert!(!point_on_target(&list, 20, 500.0, 60.0));
        assert_eq!(window_for(&list, 20, 500.0, 0.0), Some(2));
        assert_eq!(window_for(&list, 30, 0.0, 0.0), None);
    }

    #[test]
    fn the_shared_app_moves_only_as_a_whole() {
        let d = [(1, [0.0, 0.0, 100.0, 100.0]), (2, [100.0, 0.0, 100.0, 100.0])];
        let (here, there) = ([10.0, 10.0, 20.0, 20.0], [110.0, 10.0, 20.0, 20.0]);
        assert_eq!(moved_display(1, &d, &[there]), Some(2));
        assert_eq!(moved_display(1, &d, &[there, here]), None);
        assert_eq!(moved_display(1, &d, &[[90.0, 0.0, 20.0, 20.0]]), None, "straddles");
        assert_eq!(moved_display(1, &d, &[]), None);
        assert_eq!(moved_display(2, &d, &[there]), None);
    }
}
