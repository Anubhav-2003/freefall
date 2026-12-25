//! The core's `Accessibility` over the macOS AX tree. Generic over
//! [`Element`] so the walk, the secure-field rules and the actions are tested
//! without the OS.

use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction};
use freefall_client_core::privacy::{AxNode, ProcessProbe, SECURE_ROLE, TargetBinding};
use freefall_client_core::protocol::AxElement;

/// One attribute read.
#[derive(Debug, Clone, PartialEq)]
pub enum Read<T> {
    Value(T),
    Absent,
    Failed,
}

/// The attributes read in one batched call. Never the value.
#[derive(Debug, Clone, Default)]
pub struct Attrs<E> {
    pub role: String,
    pub subrole: String,
    pub title: String,
    pub label: String,
    pub placeholder: String,
    pub identifier: String,
    pub help: String,
    pub enabled: bool,
    pub focused: bool,
    /// Global points, top-left origin.
    pub frame: Option<[f64; 4]>,
    pub children: Vec<E>,
}

pub trait Element: Clone {
    /// None: the element is gone or the app did not answer.
    fn attrs(&self) -> Option<Attrs<Self>>;
    fn pid(&self) -> Option<u32>;
    /// Only called for elements that are not secure.
    fn value(&self) -> Option<String>;
    fn windows(&self) -> Vec<Self>;
    fn focused_element(&self) -> Read<Self>;
    fn press(&self) -> bool;
    fn focus(&self) -> bool;
    fn set_selected_text(&self, text: &str) -> bool;
    fn set_value(&self, text: &str) -> bool;
}

/// The OS side: the application element of one process.
pub trait Source {
    type E: Element;
    fn application(&mut self, pid: u32) -> Self::E;
}

pub fn is_secure(role: &str, subrole: &str) -> bool {
    role == "AXSecureTextField" || subrole == "AXSecureTextField"
}

fn is_dialog(role: &str, subrole: &str) -> bool {
    matches!(role, "AXSheet" | "AXDialog")
        || matches!(
            subrole,
            "AXDialog" | "AXSystemDialog" | "AXApplicationDialog" | "AXApplicationAlertDialog"
        )
}

/// The core's role names.
pub fn role_name(role: &str, subrole: &str) -> &'static str {
    match role {
        "AXTextField" | "AXTextArea" | "AXSearchField" => "field",
        "AXComboBox" | "AXPopUpButton" => "combobox",
        "AXButton" | "AXMenuButton" | "AXDisclosureTriangle" => "button",
        "AXCheckBox" => "checkbox",
        "AXRadioButton" if subrole == "AXTabButton" => "tab",
        "AXRadioButton" => "radio",
        "AXTab" => "tab",
        "AXMenuItem" | "AXMenuBarItem" => "menuitem",
        "AXLink" => "link",
        "AXCell" => "cell",
        "AXRow" => "row",
        "AXSlider" => "slider",
        "AXStaticText" => "text",
        "AXImage" => "image",
        "AXWindow" => "window",
        _ => "group",
    }
}

const NAME_LIMIT: usize = 120;
pub const MAX_NODES: usize = 4000;
const WALK_BUDGET: Duration = Duration::from_millis(1500);

fn text(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.chars().take(NAME_LIMIT).collect())
}

/// A global rect in frame pixels, clipped to the frame; zero when unknown.
pub fn frame_rect(f: Option<[f64; 4]>, region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    let Some([x, y, w, h]) = f else { return [0; 4] };
    let (sx, sy) = (f64::from(frame[0]) / region[2], f64::from(frame[1]) / region[3]);
    let (x0, y0) = ((x - region[0]) * sx, (y - region[1]) * sy);
    let (x1, y1) = ((x + w - region[0]) * sx, (y + h - region[1]) * sy);
    if x0 < 0.0 || y0 < 0.0 || x0 >= f64::from(frame[0]) || y0 >= f64::from(frame[1]) {
        return [0; 4]; // top-left off the frame: skipped, as in Swift
    }
    let (x1, y1) = (x1.min(f64::from(frame[0])), y1.min(f64::from(frame[1])));
    [
        x0 as i64,
        y0 as i64,
        ((x1 - x0) as i64).max(1),
        ((y1 - y0) as i64).max(1),
    ]
}

/// An element of the last tree, for acting on it.
pub struct Listed<E> {
    role: String,
    title: Option<String>,
    label: Option<String>,
    rect: [i64; 4],
    secure: bool,
    element: E,
}

struct Walk<E> {
    target: TargetBinding,
    region: [f64; 4],
    frame: [u32; 2],
    seen: usize,
    deadline: Instant,
    listed: Vec<Listed<E>>,
}

impl<E: Element> Walk<E> {
    fn node(&mut self, element: &E, depth: usize) -> Option<AxNode> {
        if self.seen >= MAX_NODES || depth > 60 || Instant::now() >= self.deadline {
            return None;
        }
        self.seen += 1;
        // Another process's element (and all under it) is never read.
        if element.pid()? != self.target.pid {
            return None;
        }
        let a = element.attrs()?;
        let secure = is_secure(&a.role, &a.subrole);
        let mut n = AxNode {
            role: if secure {
                SECURE_ROLE.into()
            } else {
                role_name(&a.role, &a.subrole).into()
            },
            enabled: a.enabled,
            secure,
            focused: a.focused,
            owner: Some(self.target),
            rect: frame_rect(a.frame, self.region, self.frame),
            dialog: !secure && is_dialog(&a.role, &a.subrole),
            layer: match a.role.as_str() {
                "AXMenu" => Some("menu"),
                "AXPopover" => Some("popover"),
                "AXSheet" => Some("sheet"),
                _ => None, // a dialog is marked by `dialog`
            },
            ..Default::default()
        };
        if !secure {
            n.title = text(&a.title);
            n.label = text(&a.label).or_else(|| text(&a.help));
            n.placeholder = text(&a.placeholder);
            n.id = text(&a.identifier);
            if !matches!(n.role.as_str(), "group" | "window") {
                n.value = element.value().and_then(|v| text(&v));
            }
            // Nameless text and images say nothing to the model.
            if matches!(n.role.as_str(), "text" | "image")
                && n.title.is_none()
                && n.label.is_none()
                && n.value.is_none()
            {
                n.role = "group".into();
            }
        }
        if n.rect[2] > 1 && n.rect[3] > 1 {
            self.listed.push(Listed {
                role: n.role.clone(),
                title: n.title.clone(),
                label: n.label.clone(),
                rect: n.rect,
                secure,
                element: element.clone(),
            });
        }
        if !secure {
            n.children = a.children.iter().filter_map(|c| self.node(c, depth + 1)).collect();
        }
        Some(n)
    }
}

pub struct MacAx<S: Source> {
    pub src: S,
    probe: Box<dyn ProcessProbe>,
    listed: Vec<Listed<S::E>>,
    last_target: Option<TargetBinding>,
}

impl<S: Source> MacAx<S> {
    pub fn new(src: S, probe: Box<dyn ProcessProbe>) -> Self {
        MacAx {
            src,
            probe,
            listed: Vec::new(),
            last_target: None,
        }
    }

    fn check(&self, t: TargetBinding) -> Result<(), String> {
        if self.probe.start_time(t.pid) != Some(t.start_time) {
            return Err("no_target_app".into());
        }
        Ok(())
    }
}

impl<S: Source> Accessibility for MacAx<S> {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.check(target)?;
        let app = self.src.application(target.pid);
        let windows = app.windows();
        if windows.is_empty() && app.attrs().is_none() {
            return Err("accessibility: the app did not answer".into());
        }
        let mut walk = Walk {
            target,
            region,
            frame,
            seen: 0,
            deadline: Instant::now() + WALK_BUDGET,
            listed: Vec::new(),
        };
        let roots = windows.iter().filter_map(|w| walk.node(w, 0)).collect();
        self.listed = walk.listed;
        self.last_target = Some(target);
        Ok(roots)
    }

    fn act(&mut self, target: TargetBinding, e: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        self.check(target)?;
        if self.last_target != Some(target) {
            return Err("stale_target".into());
        }
        let rect = [e.x, e.y, e.w, e.h];
        let found = self
            .listed
            .iter()
            .find(|l| {
                l.role == e.role
                    && l.title == e.title
                    && l.label == e.label
                    && l.rect.iter().zip(rect).all(|(a, b)| (a - b).abs() <= 1)
            })
            .ok_or("stale_target")?;
        let el = &found.element;
        if el.pid() != Some(target.pid) {
            return Err("off_target_element".into());
        }
        let focus = || {
            el.focus()
                .then_some("ax-focus")
                .ok_or_else(|| "ax_focus_failed".to_string())
        };
        if found.secure {
            // Never typed into or set through accessibility.
            return match action {
                AxAction::Press | AxAction::Focus => focus(),
                AxAction::Insert(_) => Err("bad_command: a password field is never typed into by element".into()),
            };
        }
        match action {
            AxAction::Focus => focus(),
            AxAction::Press if matches!(found.role.as_str(), "field" | "combobox") => focus(),
            AxAction::Press => el
                .press()
                .then_some("ax-press")
                .ok_or_else(|| "bad_command: the element has no press action".into()),
            AxAction::Insert(t) => insert(el, t),
        }
    }
}

fn normalized(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\u{a0}', " ")
}

/// Replace the selection, else append to the value; believe it only when the
/// value reads back changed and holding the text.
fn insert<E: Element>(el: &E, text: &str) -> Result<&'static str, String> {
    let _ = el.focus();
    let before = el.value().unwrap_or_default();
    let wanted = normalized(text);
    let shows = || {
        for _ in 0..20 {
            let after = el.value().map(|v| normalized(&v)).unwrap_or_default();
            if after != normalized(&before) && after.contains(&wanted) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    if el.set_selected_text(text) && shows() {
        return Ok("ax-insert");
    }
    let whole = if before == "\n" || before == "\r\n" {
        text.to_string()
    } else {
        format!("{before}{text}")
    };
    if el.set_value(&whole) && shows() {
        return Ok("ax-value");
    }
    Err("bad_command: the element did not take the text".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use freefall_client_core::privacy::element_table;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    pub struct Node {
        pub pid: u32,
        pub attrs: Attrs<Fake>,
        pub value: RefCell<String>,
        pub value_reads: RefCell<u32>,
        pub actions: RefCell<Vec<&'static str>>,
        pub windows: Vec<Fake>,
        pub focused: Option<Fake>,
    }

    #[derive(Clone, Default)]
    pub struct Fake(pub Rc<Node>);

    impl Element for Fake {
        fn attrs(&self) -> Option<Attrs<Self>> {
            Some(self.0.attrs.clone())
        }
        fn pid(&self) -> Option<u32> {
            Some(self.0.pid)
        }
        fn value(&self) -> Option<String> {
            *self.0.value_reads.borrow_mut() += 1;
            Some(self.0.value.borrow().clone())
        }
        fn windows(&self) -> Vec<Self> {
            self.0.windows.clone()
        }
        fn focused_element(&self) -> Read<Self> {
            self.0.focused.clone().map_or(Read::Absent, Read::Value)
        }
        fn press(&self) -> bool {
            self.0.actions.borrow_mut().push("press");
            true
        }
        fn focus(&self) -> bool {
            self.0.actions.borrow_mut().push("focus");
            true
        }
        fn set_selected_text(&self, _text: &str) -> bool {
            false
        }
        fn set_value(&self, text: &str) -> bool {
            *self.0.value.borrow_mut() = text.into();
            true
        }
    }

    pub fn node(pid: u32, role: &str, title: &str, frame: [f64; 4], children: Vec<Fake>) -> Node {
        Node {
            pid,
            attrs: Attrs {
                role: role.into(),
                title: title.into(),
                enabled: true,
                frame: Some(frame),
                children,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    struct App(Fake);
    impl Source for App {
        type E = Fake;
        fn application(&mut self, _pid: u32) -> Fake {
            self.0.clone()
        }
    }

    struct Alive;
    impl ProcessProbe for Alive {
        fn start_time(&self, _pid: u32) -> Option<u64> {
            Some(1)
        }
    }

    #[test]
    fn walks_only_the_target_and_never_reads_secure_values() {
        let secure = Fake(Rc::new(node(
            5,
            "AXSecureTextField",
            "Password",
            [110.0, 140.0, 80.0, 20.0],
            vec![],
        )));
        let button = Fake(Rc::new(node(5, "AXButton", "Go", [110.0, 110.0, 40.0, 20.0], vec![])));
        let field = Fake(Rc::new(node(
            5,
            "AXTextField",
            "Name",
            [110.0, 170.0, 80.0, 20.0],
            vec![],
        )));
        let other = Fake(Rc::new(node(
            9,
            "AXButton",
            "Theirs",
            [110.0, 200.0, 40.0, 20.0],
            vec![],
        )));
        let window = Fake(Rc::new(node(
            5,
            "AXWindow",
            "W",
            [100.0, 100.0, 400.0, 300.0],
            vec![secure.clone(), button.clone(), field.clone(), other.clone()],
        )));
        let app = Fake(Rc::new(Node {
            windows: vec![window],
            ..node(5, "AXApplication", "A", [0.0; 4], vec![])
        }));
        let mut ax = MacAx::new(App(app), Box::new(Alive));
        let t = TargetBinding { pid: 5, start_time: 1 };
        // Region at (100,100) shown at twice the size.
        let roots = ax.tree(t, [100.0, 100.0, 400.0, 300.0], [800, 600]).unwrap();
        let (table, _) = element_table(&roots, t, [800, 600]);
        let titles: Vec<_> = table.iter().map(|e| e.title.clone().unwrap_or_default()).collect();
        assert_eq!(titles, ["Go", "", "Name"]);
        assert_eq!(*secure.0.value_reads.borrow(), 0, "secure values are never read");
        assert_eq!(*other.0.value_reads.borrow(), 0, "nor another process");
        let by = |role: &str| table.iter().find(|e| e.role == role).unwrap().clone();
        assert_eq!((by("button").x, by("button").y, by("button").w), (20, 20, 80));
        assert_eq!(ax.act(t, &by("button"), &AxAction::Press), Ok("ax-press"));
        assert_eq!(ax.act(t, &by("field"), &AxAction::Press), Ok("ax-focus"));
        assert_eq!(ax.act(t, &by("field"), &AxAction::Insert("hi".into())), Ok("ax-value"));
        assert_eq!(*field.0.value.borrow(), "hi");
        assert_eq!(ax.act(t, &by(SECURE_ROLE), &AxAction::Press), Ok("ax-focus"));
        assert!(ax.act(t, &by(SECURE_ROLE), &AxAction::Insert("x".into())).is_err());
        assert_eq!(*secure.0.value_reads.borrow(), 0);
        let mut moved = by("button");
        moved.x += 9;
        assert_eq!(ax.act(t, &moved, &AxAction::Press), Err("stale_target".into()));
        let dead = TargetBinding { pid: 5, start_time: 2 };
        assert!(ax.tree(dead, [0.0, 0.0, 1.0, 1.0], [1, 1]).is_err());
    }

    #[test]
    fn rects_off_the_frame_are_zero() {
        let region = [0.0, 0.0, 100.0, 100.0];
        assert_eq!(frame_rect(Some([-5.0, 0.0, 10.0, 10.0]), region, [100, 100]), [0; 4]);
        assert_eq!(
            frame_rect(Some([90.0, 90.0, 40.0, 40.0]), region, [200, 200]),
            [180, 180, 20, 20]
        );
    }
}
