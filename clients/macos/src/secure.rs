//! Password fields to black out of every frame (the Swift client's
//! `SecureFieldMask`): the focused one, and those a bounded scan of the app's
//! windows finds. When the focus can not be checked the frame is held.

use std::time::{Duration, Instant};

use crate::ax::{Element, Read, is_secure};

pub const HOLD_FOCUS: &str = "frame held: the focused element may be a password field and could not be checked";
pub const HOLD_BOUNDS: &str = "frame held: focused password field has no bounds";
pub const HOLD_PAGE: &str = "frame held: the focused web page could not be checked for password fields";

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

/// The password fields at the focus of `app`, or why the frame is held.
pub fn focused_fields<E: Element>(app: &E) -> Result<Vec<[f64; 4]>, &'static str> {
    let element = match app.focused_element() {
        Read::Value(e) => e,
        Read::Absent => return Ok(Vec::new()),
        Read::Failed => return Err(HOLD_FOCUS),
    };
    let a = element.attrs().ok_or(HOLD_FOCUS)?;
    if is_secure(&a.role, &a.subrole) {
        return bounds(a.frame).map(|r| vec![r]).ok_or(HOLD_BOUNDS);
    }
    if a.role != "AXWebArea" {
        return Ok(Vec::new());
    }
    // The page would not say where its focus is: check the whole page.
    if a.children.is_empty() {
        return Err(HOLD_PAGE);
    }
    let page = scan(a.children, 3000, Duration::from_millis(300));
    if page.capped {
        return Err(HOLD_PAGE);
    }
    Ok(page.rects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::tests::{Fake, Node, node};
    use std::rc::Rc;

    fn app(focused: Node) -> Fake {
        Fake(Rc::new(Node {
            focused: Some(Fake(Rc::new(focused))),
            ..Default::default()
        }))
    }

    #[test]
    fn focused_and_scanned_password_fields() {
        let r = [1.0, 2.0, 30.0, 10.0];
        let pw = || node(1, "AXSecureTextField", "", r, vec![]);
        assert_eq!(focused_fields(&app(pw())), Ok(vec![r]));
        assert_eq!(
            focused_fields(&app(node(1, "AXSecureTextField", "", [0.0; 4], vec![]))),
            Err(HOLD_BOUNDS)
        );
        assert_eq!(focused_fields(&app(node(1, "AXTextField", "", r, vec![]))), Ok(vec![]));
        assert_eq!(focused_fields(&Fake::default()), Ok(vec![]));
        assert_eq!(
            focused_fields(&app(node(1, "AXWebArea", "", r, vec![]))),
            Err(HOLD_PAGE)
        );
        let page = node(1, "AXWebArea", "", r, vec![Fake(Rc::new(pw()))]);
        assert_eq!(focused_fields(&app(page)), Ok(vec![r]));
        let tree = Fake(Rc::new(node(1, "AXWindow", "", r, vec![Fake(Rc::new(pw()))])));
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
