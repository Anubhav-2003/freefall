//! Password fields to black out of every frame (the Swift client's
//! `SecureFieldMask`): the focused one, and those a bounded scan of the app's
//! windows finds. When the focus can not be checked the frame is held.

use std::time::{Duration, Instant};

use crate::ax::{Element, Read, is_secure};

pub const HOLD_FOCUS: &str = "frame held: the focused element may be a password field and could not be checked";
pub const HOLD_BOUNDS: &str = "frame held: focused password field has no bounds";
pub const HOLD_PAGE: &str = "frame held: the focused web page could not be checked for password fields";
pub const HOLD_LARGE: &str = "frame held: the web page is too large to check for password fields";
pub const HOLD_HIDDEN: &str = "frame held: the web page shows no content to Accessibility";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scan {
    /// Global points.
    pub rects: Vec<[f64; 4]>,
    /// Stopped at its node or time limit: fields past it are not listed.
    pub capped: bool,
}

fn bounds(f: Option<[f64; 4]>) -> Option<[f64; 4]> {
    f.filter(|r| r.iter().all(|v| v.is_finite()) && r[2] > 0.0 && r[3] > 0.0)
}

/// Find password fields under `roots`; nothing under one is read.
pub fn scan<E: Element>(roots: Vec<E>, max_nodes: usize, budget: Duration) -> Scan {
    let end = Instant::now() + budget;
    let mut out = Scan::default();
    let (mut stack, mut seen) = (roots, 0);
    while let Some(e) = stack.pop() {
        if seen >= max_nodes || Instant::now() >= end {
            out.capped = true;
            break;
        }
        seen += 1;
        let Some(a) = e.attrs() else { continue };
        if is_secure(&a.role, &a.subrole) {
            out.rects.extend(bounds(a.frame));
        } else {
            stack.extend(a.children);
        }
    }
    out
}

/// The reads the web page check needs beyond [`Element`]. `Absent` is only
/// "no value" or "unsupported"; every other error is `Failed`.
pub trait Probe: Element {
    fn role(&self) -> Read<String>;
    fn subrole(&self) -> Read<String>;
    fn parent(&self) -> Read<Self>;
    fn child_list(&self) -> Read<Vec<Self>>;
    /// A web area's element at the start of its selection (the caret).
    fn caret(&self) -> Read<Self>;
    /// The page's text fields, by the browser's search; `Absent` when it
    /// does not support it.
    fn search_fields(&self) -> Read<Vec<Self>>;
    fn same(&self, other: &Self) -> bool;
}

struct ReadFailed;

fn get<T>(r: Read<T>) -> Result<Option<T>, ReadFailed> {
    match r {
        Read::Value(v) => Ok(Some(v)),
        Read::Absent => Ok(None),
        Read::Failed => Err(ReadFailed),
    }
}

/// None: a read failed.
fn secure_now<E: Probe>(e: &E) -> Option<bool> {
    let Some(role) = get(e.role()).ok()? else {
        return Some(false);
    };
    let subrole = get(e.subrole()).ok()?.unwrap_or_default();
    Some(is_secure(&role, &subrole))
}

fn is_web_area<E: Probe>(e: &E) -> Result<bool, ReadFailed> {
    Ok(get(e.role())?.as_deref() == Some("AXWebArea"))
}

/// The caret may sit in a part of a password field (its text): up to three
/// parents.
fn field_of<E: Probe>(e: E) -> Result<E, ReadFailed> {
    let mut cur = e.clone();
    for _ in 0..3 {
        let Some(p) = get(cur.parent())? else { break };
        if is_web_area(&p)? {
            break;
        }
        let secure = is_secure(
            &get(p.role())?.unwrap_or_default(),
            &get(p.subrole())?.unwrap_or_default(),
        );
        if secure {
            return Ok(p);
        }
        cur = p;
    }
    Ok(e)
}

enum WebFocus<E> {
    Element(E),
    /// The page would not say where its focus is.
    Page(E),
    /// No children: its content is not exposed.
    Hidden,
}

/// Ask the page for its focused element (a frame's page in turn), then for
/// the element at the caret.
fn web_focus<E: Probe>(top: E) -> Result<WebFocus<E>, ReadFailed> {
    let mut area = top;
    for _ in 0..4 {
        if get(area.child_list())?.is_none_or(|c| c.is_empty()) {
            return Ok(WebFocus::Hidden);
        }
        let mut inner = None;
        if let Some(f) = get(area.focused_element())?
            && !f.same(&area)
        {
            if !is_web_area(&f)? {
                return Ok(WebFocus::Element(field_of(f)?));
            }
            inner = Some(f);
        }
        if let Some(c) = get(area.caret())?
            && !c.same(&area)
            && !is_web_area(&c)?
        {
            return Ok(WebFocus::Element(field_of(c)?));
        }
        match inner {
            Some(next) => area = next,
            None => return Ok(WebFocus::Page(area)),
        }
    }
    Err(ReadFailed) // frames nested too deep
}

/// Text fields at most: a search that returns this many may have more.
pub const SEARCH_LIMIT: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PageCheck {
    Clean,
    Found,
    Capped,
    Failed,
}

/// Password fields in one page: its text fields by search, else a bounded
/// walk of that page alone.
pub fn check_page<E: Probe>(page: &E, max_nodes: usize, budget: Duration) -> PageCheck {
    match page.search_fields() {
        Read::Value(fields) if fields.len() >= SEARCH_LIMIT => return PageCheck::Capped,
        Read::Value(fields) => {
            for f in &fields {
                match secure_now(f) {
                    Some(true) => return PageCheck::Found,
                    Some(false) => {}
                    None => return PageCheck::Failed,
                }
            }
            return PageCheck::Clean;
        }
        Read::Failed => return PageCheck::Failed,
        Read::Absent => {}
    }
    let end = Instant::now() + budget;
    let (mut stack, mut seen) = (vec![page.clone()], 0);
    while let Some(e) = stack.pop() {
        if seen >= max_nodes || Instant::now() >= end {
            return PageCheck::Capped;
        }
        seen += 1;
        match secure_now(&e) {
            Some(true) => return PageCheck::Found,
            Some(false) => {}
            None => return PageCheck::Failed,
        }
        match e.child_list() {
            Read::Value(kids) => stack.extend(kids),
            Read::Absent => {}
            Read::Failed => return PageCheck::Failed,
        }
    }
    PageCheck::Clean
}

/// How long one page check counts.
const PAGE_TTL: Duration = Duration::from_millis(500);

/// Recent page checks, by element.
pub struct Pages<E>(Vec<(E, Instant, PageCheck)>);

impl<E> Default for Pages<E> {
    fn default() -> Self {
        Pages(Vec::new())
    }
}

impl<E: Probe> Pages<E> {
    fn check(&mut self, page: E) -> PageCheck {
        self.0.retain(|(_, at, _)| at.elapsed() < PAGE_TTL);
        if let Some((_, _, result)) = self.0.iter().find(|(p, _, _)| p.same(&page)) {
            return *result;
        }
        let result = check_page(&page, 3000, Duration::from_millis(300));
        self.0.push((page, Instant::now(), result));
        result
    }
}

fn classify<E: Probe>(e: &E) -> Result<Vec<[f64; 4]>, &'static str> {
    match secure_now(e) {
        None => Err(HOLD_FOCUS),
        Some(false) => Ok(Vec::new()),
        Some(true) => bounds(e.attrs().and_then(|a| a.frame))
            .map(|r| vec![r])
            .ok_or(HOLD_BOUNDS),
    }
}

/// The password fields at the focus of `app`, or why the frame is held.
pub fn focused_fields<E: Probe>(app: &E, pages: &mut Pages<E>) -> Result<Vec<[f64; 4]>, &'static str> {
    let element = match app.focused_element() {
        Read::Value(e) => e,
        Read::Absent => return Ok(Vec::new()),
        Read::Failed => return Err(HOLD_FOCUS),
    };
    if !matches!(element.role(), Read::Value(r) if r == "AXWebArea") {
        return classify(&element);
    }
    match web_focus(element) {
        Err(ReadFailed) => Err(HOLD_PAGE),
        Ok(WebFocus::Hidden) => Err(HOLD_HIDDEN),
        Ok(WebFocus::Element(e)) => classify(&e),
        // Only once a check of that page alone found no password field.
        Ok(WebFocus::Page(page)) => match pages.check(page) {
            PageCheck::Clean => Ok(Vec::new()),
            PageCheck::Capped => Err(HOLD_LARGE),
            PageCheck::Found | PageCheck::Failed => Err(HOLD_PAGE),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::tests::{Fake, Node, node};
    use std::rc::Rc;

    impl Probe for Fake {
        fn role(&self) -> Read<String> {
            if self.0.attrs.role == "broken" {
                Read::Failed
            } else {
                Read::Value(self.0.attrs.role.clone())
            }
        }
        fn subrole(&self) -> Read<String> {
            Read::Value(self.0.attrs.subrole.clone())
        }
        fn parent(&self) -> Read<Self> {
            Read::Absent
        }
        fn child_list(&self) -> Read<Vec<Self>> {
            Read::Value(self.attrs().map(|a| a.children).unwrap_or_default())
        }
        fn caret(&self) -> Read<Self> {
            Read::Absent
        }
        fn search_fields(&self) -> Read<Vec<Self>> {
            Read::Absent
        }
        fn same(&self, other: &Self) -> bool {
            Rc::ptr_eq(&self.0, &other.0)
        }
    }

    fn app(focused: Node) -> Fake {
        Fake(Rc::new(Node {
            focused: Some(Fake(Rc::new(focused))),
            ..Default::default()
        }))
    }

    fn held(app: &Fake) -> Result<Vec<[f64; 4]>, &'static str> {
        focused_fields(app, &mut Pages::default())
    }

    #[test]
    fn focused_and_scanned_password_fields() {
        let r = [1.0, 2.0, 30.0, 10.0];
        let pw = || node(1, "AXSecureTextField", "", r, vec![]);
        assert_eq!(held(&app(pw())), Ok(vec![r]));
        assert_eq!(
            held(&app(node(1, "AXSecureTextField", "", [0.0; 4], vec![]))),
            Err(HOLD_BOUNDS)
        );
        assert_eq!(held(&app(node(1, "AXTextField", "", r, vec![]))), Ok(vec![]));
        assert_eq!(held(&Fake::default()), Ok(vec![]));
        assert_eq!(held(&app(node(1, "broken", "", r, vec![]))), Err(HOLD_FOCUS));
        let web = |kids: Vec<Node>| {
            let kids = kids.into_iter().map(|k| Fake(Rc::new(k))).collect();
            app(node(1, "AXWebArea", "", r, kids))
        };
        assert_eq!(held(&web(vec![])), Err(HOLD_HIDDEN));
        assert_eq!(held(&web(vec![pw()])), Err(HOLD_PAGE));
        assert_eq!(held(&web(vec![node(1, "AXTextField", "", r, vec![])])), Ok(vec![]));
        assert_eq!(held(&web(vec![node(1, "broken", "", r, vec![])])), Err(HOLD_PAGE));
        let tree = Fake(Rc::new(node(1, "AXWindow", "", r, vec![Fake(Rc::new(pw()))])));
        assert_eq!(check_page(&tree, 1, Duration::from_secs(1)), PageCheck::Capped);
        assert_eq!(
            scan(vec![tree.clone()], 10, Duration::from_secs(1)),
            Scan {
                rects: vec![r],
                capped: false
            }
        );
        assert!(scan(vec![tree], 1, Duration::from_secs(1)).capped);
    }
}
