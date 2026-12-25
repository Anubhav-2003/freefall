//! Instant commands: the small grammar matched before any model call (port of
//! `src/freefall/instant.py` and `open_links.instant_link`).

use std::sync::LazyLock;

use freefall_brain_api::Frame;
use freefall_gate::Platform;
use freefall_lines::commands::{MAX_OPEN_CHARS as MAX_LINK_CHARS, MAX_TYPE_CHARS, quote};
use freefall_lines::keys::parse_combo;
use freefall_lines::links::link_error;
use freefall_pycompat::pattern::Flags;
use freefall_pycompat::re::{PyRe, group};
use freefall_pycompat::text::{is_printable, is_space, lower, strip};
use serde_json::{Map, Value};

use crate::tlds::TLDS;

const REPEAT_WINDOW_S: f64 = 15.0;
const NOTCH_PX: i64 = 120;
const DEFAULT_NOTCHES: i64 = 3;
const MAX_NOTCHES: i64 = 30;
const MAX_OPEN_CHARS: usize = 60;
const PAGE_FRACTION: f64 = 0.85;
const MAX_PAGES: i64 = 10;

fn re(p: &str) -> PyRe {
    PyRe::new(
        p,
        Flags {
            ignore_case: true,
            ..Flags::default()
        },
    )
}

macro_rules! pattern {
    ($name:ident, $p:expr) => {
        static $name: LazyLock<PyRe> = LazyLock::new(|| re($p));
    };
}

pattern!(
    TASKY,
    r"\b(and|then|in|into|on|onto|to|with|for|from|at|about|after|before|until|so|that|which|if)\b|[,;:!?]"
);
pattern!(ARTICLE, r"^(a|an|the|my|some|this|that|new)\b");
pattern!(OPEN_NAME, r"^[\w .'&+~/-]+$");
pattern!(
    POLITE,
    r"^(?:please\s+|hey\s+freefall[,\s]+|freefall[,\s]+|can you\s+|could you\s+)+"
);
pattern!(PLEASE_SUFFIX, r"\splease[.!]*$");
pattern!(OPEN_REQUEST, r"^open\s+(.+)$");
pattern!(LEADING_THE, r"^(the|my)\s+");
pattern!(APP_SUFFIX, r"\s(app|application)$");
pattern!(FOLDER_SUFFIX, r"\sfolder$");
pattern!(PRESS_THE, r"^(the\s+)");
pattern!(KEY_SUFFIX, r"\s(key|keys)$");
pattern!(
    SCROLL,
    r"^scroll\s+(up|down)(?:\s+(?:by\s+)?(\d{1,3})(?:\s+(?:times|notches|steps|lines))?|\s+(a\s+(?:little\s+)?bit|a\s+little|a\s+lot|more))?$"
);
pattern!(
    PAGE_SCROLL,
    r"^(?:scroll|go|move)\s+(up|down)\s+(?:by\s+)?(?:(half)\s+(?:a\s+|of\s+a\s+)?|(a|one|two|three|four|five|\d{1,2})\s+(?:full\s+|whole\s+|entire\s+)?)(?:page|screen)s?$"
);
pattern!(PAGE_KEY, r"^page\s+(up|down)$");
pattern!(
    ANOTHER_PAGE,
    r"^(?:another|one\s+more|next)\s+(?:full\s+)?(?:page|screen)$|^another(?:\s+one)?$"
);
pattern!(
    TAB,
    r"^(?:(?:go|switch)\s+to\s+)?(?:the\s+)?(next|previous|prev)\s+tab$"
);
pattern!(ZOOM, r"^zoom\s+(in|out)$");
pattern!(CLICK, r"^(?:(double|right)[\s-]+)?click(?:\s+(?:here|there|it|that))?$");
pattern!(
    REPEAT,
    r"^(?:(again|once\s+more|one\s+more\s+time|keep\s+going|keep\s+scrolling|scroll\s+more|more)|((?:a\s+)?(?:little|tiny|bit|wee)(?:\s+bit)?\s+more))$"
);
pattern!(
    BROWSER_FAMILY,
    r"^(?:google\s+chrome|chromium|microsoft\s+edge|mozilla\s+firefox|firefox|safari|brave(?:\s+browser)?|opera)(?:\s.*)?$"
);
pattern!(EXE, r"\.exe$");

const SHORTCUT_PHRASES: &[(&str, &str)] = &[
    (
        "find",
        r"find|find\s+(?:on|in)\s+(?:this\s+|the\s+)?page|(?:open|show)\s+(?:the\s+)?find(?:\s+bar)?|search\s+(?:on\s+)?(?:this|the)\s+page|abr[ea]\s+(?:la\s+)?barra\s+de\s+b[uú]squeda|buscar\s+en\s+(?:la|esta)\s+p[aá]gina",
    ),
    (
        "back",
        r"(?:go\s+)?back|go\s+back\s+a\s+page|(?:ir\s+)?atr[aá]s|vuelve\s+atr[aá]s|volver(?:\s+atr[aá]s)?|regresar",
    ),
    ("forward", r"go\s+forward|(?:ir\s+)?adelante|avanzar"),
    (
        "reload",
        r"(?:reload|refresh)(?:\s+(?:the|this)\s+page)?|(?:recarga|recargar|actualiza|actualizar)(?:\s+(?:la|esta)\s+p[aá]gina)?",
    ),
    (
        "new_tab",
        r"(?:open\s+)?(?:a\s+)?new\s+tab|(?:abr[ea]\s+)?(?:una\s+)?nueva\s+pesta[nñ]a",
    ),
    ("undo", r"undo(?:\s+(?:that|it|this))?|deshac(?:er|e)(?:\s+eso)?"),
];
static SHORTCUTS: LazyLock<Vec<(&str, PyRe)>> = LazyLock::new(|| {
    SHORTCUT_PHRASES
        .iter()
        .map(|(n, p)| (*n, re(&format!("^(?:{p})$"))))
        .collect()
});

const BROWSER_NAMES: &[&str] = &[
    "chrome",
    "msedge",
    "edge",
    "arc",
    "orion",
    "zen",
    "zen browser",
    "duckduckgo",
    "librewolf",
    "tor browser",
    "mullvad browser",
    "waterfox",
    "floorp",
    "vivaldi",
    "sigmaos",
    "dia",
    "comet",
    "thorium",
    "yandex",
    "whale",
    "naver whale",
    "epiphany",
    "gnome web",
    "konqueror",
];

fn is_browser(app: Option<&str>) -> bool {
    let Some(app) = app else { return false };
    let mut name = lower(strip(app));
    if EXE.search(&name).is_some() {
        name.truncate(name.len() - 4);
    }
    let name = strip(&name);
    BROWSER_NAMES.contains(&name) || BROWSER_FAMILY.match_(name).is_some()
}

fn mac(platform: Platform) -> bool {
    platform == Platform::Macos
}

fn shortcut_keys(name: &str, platform: Platform) -> Vec<String> {
    let keys: [&str; 2] = match name {
        "back" if mac(platform) => ["cmd", "["],
        "back" => ["alt", "left"],
        "forward" if mac(platform) => ["cmd", "]"],
        "forward" => ["alt", "right"],
        other => {
            let key = match other {
                "find" => "f",
                "reload" => "r",
                "new_tab" => "t",
                _ => "z",
            };
            [if mac(platform) { "cmd" } else { "control" }, key]
        }
    };
    keys.iter().map(|k| k.to_string()).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Intent {
    Open(String),
    /// `dy` in pixels, or `pages` of the frame height (down > 0).
    Scroll {
        dy: i64,
        pages: f64,
    },
    Repeat {
        dx: i64,
        dy: i64,
        scale: f64,
    },
    Press(Vec<String>),
    Type(String),
    Click {
        right: bool,
        double: bool,
    },
}

fn quoted(s: &str) -> Option<&str> {
    let s = strip(s);
    let mut chars = s.chars();
    let (first, last) = (chars.next()?, chars.next_back()?);
    let pair = (first == last && matches!(first, '"' | '\'' | '“')) || (first == '“' && last == '”');
    pair.then(|| &s[first.len_utf8()..s.len() - last.len_utf8()])
}

fn has_scheme(name: &str) -> bool {
    name.split_once(':').is_some_and(|(s, _)| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    })
}

fn domain_ok(domain: &str) -> bool {
    let Some((labels, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    (2..=63).contains(&tld.len())
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && labels.split('.').all(|l| {
            (1..=63).contains(&l.len())
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
}

/// A scheme (even an invalid one), or a bare host with a real TLD as https.
fn instant_link(name: &str) -> Option<String> {
    let host = name.split(['/', '#', '?']).next().unwrap_or("");
    let (domain, port) = host.split_once(':').unwrap_or((host, ""));
    let low = domain.to_lowercase();
    let local = (["com.", "org.", "net.", "io."].iter().any(|p| low.starts_with(p))
        && domain.matches('.').count() >= 2)
        || [".app", ".exe", ".txt", ".md", ".pdf", ".docx", ".xlsx"]
            .iter()
            .any(|s| low.ends_with(s));
    let tld = low.rsplit('.').next().unwrap_or("");
    let real = TLDS.split(' ').any(|t| t == tld);
    if !local && real && domain_ok(domain) && port.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("https://{name}"));
    }
    has_scheme(name).then(|| name.to_string())
}

/// Python's NFC for the only marks the shortcut phrases hold.
fn compose(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let joined = match (out.chars().last(), c) {
            (Some('a'), '\u{301}') => Some('á'),
            (Some('e'), '\u{301}') => Some('é'),
            (Some('u'), '\u{301}') => Some('ú'),
            (Some('n'), '\u{303}') => Some('ñ'),
            _ => None,
        };
        match joined {
            Some(j) => {
                out.pop();
                out.push(j);
            }
            None => out.push(c),
        }
    }
    out
}

fn tail<'a>(p: &PyRe, s: &'a str) -> &'a str {
    match p.search(s) {
        Some(m) => strip(&s[..m.get(0).map_or(s.len(), |g| g.start())]),
        None => s,
    }
}

/// The instant command `text` asks for, or None (it goes to the model).
/// `last_scroll` is (session time, dx, dy); `app` is where input goes.
pub fn matches(
    text: &str,
    last_scroll: Option<(f64, i64, i64)>,
    now: f64,
    platform: Platform,
    app: Option<&str>,
) -> Option<Intent> {
    if strip(text).contains('\n') || text.chars().count() > MAX_TYPE_CHARS + 16 {
        return None;
    }
    let stripped = strip(text);
    let mut request = match POLITE.match_(stripped) {
        Some(m) => &stripped[m.get(0).map_or(0, |g| g.end())..],
        None => stripped,
    };
    if let Some(m) = PLEASE_SUFFIX.search(request) {
        let head = request[..m.get(0).map_or(0, |g| g.start())].trim_end_matches(is_space);
        request = head.strip_suffix(',').unwrap_or(head);
    }
    if let Some(m) = OPEN_REQUEST.match_(request).filter(|_| !request.contains('\n')) {
        let rest = group(&m, 1);
        let q = quoted(rest);
        if q.is_some() || !rest.chars().any(is_space) {
            let mut link = instant_link(q.filter(|q| !q.is_empty()).unwrap_or(rest));
            if q.is_none()
                && rest.ends_with('.')
                && !rest.contains(['/', '#', '?'])
                && link.as_deref().is_none_or(|l| !l.starts_with("https://"))
                && let Some(retry) = instant_link(&rest[..rest.len() - 1])
                && retry.starts_with("https://")
            {
                link = Some(retry);
            }
            if let Some(link) = link {
                return Some(Intent::Open(link));
            }
        }
    }
    let s = request.replace('’', "'");
    let s = strip(s.trim_end_matches([' ', '.', '!']));
    if s.is_empty() {
        return None;
    }
    let low = lower(s);
    // Any whitespace run splits the verb off (pasted or dictated text).
    let (verb, rest) = s.split_once(is_space).unwrap_or((s, ""));
    let verb = lower(verb);
    let rest = strip(rest).to_string();

    if !s.contains(['"', '\'', '“', '”', '‘', '«', '»']) {
        let n = compose(&low);
        let n = strip(n.trim_start_matches(['¡', '¿']));
        if let Some((name, _)) = SHORTCUTS.iter().find(|(_, p)| p.match_(n).is_some()) {
            if *name != "undo" && !is_browser(app) {
                return None;
            }
            return Some(Intent::Press(shortcut_keys(name, platform)));
        }
    }
    if verb == "type" && !rest.is_empty() {
        let body = match quoted(&rest) {
            Some(q) => q,
            None => {
                if ARTICLE.match_(&rest).is_some() || TASKY.search(&rest).is_some() {
                    return None;
                }
                &rest
            }
        };
        if body.is_empty() || body.chars().count() > MAX_TYPE_CHARS || !is_printable(body) {
            return None;
        }
        return Some(Intent::Type(body.to_string()));
    }
    if verb == "open" && !rest.is_empty() {
        let mut name = match LEADING_THE.match_(&rest) {
            Some(m) => strip(&rest[m.get(0).map_or(0, |g| g.end())..]),
            None => &rest,
        };
        name = tail(&APP_SUFFIX, name);
        name = tail(&FOLDER_SUFFIX, name);
        let reserved = ["tab", "window", "it", "this", "that", "up", "a new tab", "new tab"];
        if name.is_empty()
            || name.chars().count() > MAX_OPEN_CHARS
            || name.split_whitespace().count() > 4
            || OPEN_NAME.match_(name).is_none()
            || ARTICLE.match_(name).is_some()
            || TASKY.search(name).is_some()
            || reserved.contains(&lower(name).as_str())
        {
            return None;
        }
        return Some(Intent::Open(name.to_string()));
    }
    if let Some(m) = SCROLL.match_(&low) {
        let sign = if group(&m, 1) == "down" { 1 } else { -1 };
        let mut notches = DEFAULT_NOTCHES;
        let (n, word) = (group(&m, 2), group(&m, 3));
        if !n.is_empty() {
            notches = n.parse().ok()?;
            if !(1..=MAX_NOTCHES).contains(&notches) {
                return None;
            }
        } else if !word.is_empty() {
            notches = match word {
                w if w.contains("lot") => 8,
                "more" => DEFAULT_NOTCHES,
                _ => 1,
            };
        }
        return Some(Intent::Scroll {
            dy: sign * notches * NOTCH_PX,
            pages: 0.0,
        });
    }
    if let Some(m) = PAGE_SCROLL.match_(&low) {
        let sign = if group(&m, 1) == "down" { 1.0 } else { -1.0 };
        let pages = if group(&m, 2).is_empty() {
            let n = match group(&m, 3) {
                "a" | "one" => 1,
                "two" => 2,
                "three" => 3,
                "four" => 4,
                "five" => 5,
                d => d.parse().ok()?,
            };
            if !(1..=MAX_PAGES).contains(&n) {
                return None;
            }
            n as f64
        } else {
            0.5
        };
        return Some(Intent::Scroll {
            dy: 0,
            pages: sign * pages,
        });
    }
    if let Some(m) = PAGE_KEY.match_(&low) {
        let pages = if group(&m, 1) == "down" { 1.0 } else { -1.0 };
        return Some(Intent::Scroll { dy: 0, pages });
    }
    let recent =
        last_scroll.filter(|(t, dx, dy)| (0.0..=REPEAT_WINDOW_S).contains(&(now - t)) && (*dx != 0 || *dy != 0));
    if ANOTHER_PAGE.match_(&low).is_some() {
        if let Some((_, dx, dy)) = recent {
            return Some(Intent::Repeat { dx, dy, scale: 1.0 });
        }
        if low.starts_with("another") && !low.contains("page") && !low.contains("screen") {
            return None;
        }
        return Some(Intent::Scroll { dy: 0, pages: 1.0 });
    }
    let keys = |k: &[&str]| Some(Intent::Press(k.iter().map(|k| k.to_string()).collect()));
    if let Some(m) = TAB.match_(&low) {
        return if group(&m, 1) == "next" {
            keys(&["control", "tab"])
        } else {
            keys(&["control", "shift", "tab"])
        };
    }
    if let Some(m) = ZOOM.match_(&low) {
        let ctl = if mac(platform) { "cmd" } else { "control" };
        return keys(&[ctl, if group(&m, 1) == "in" { "=" } else { "-" }]);
    }
    if verb == "press" && !rest.is_empty() {
        let chord = match PRESS_THE.match_(&rest) {
            Some(m) => &rest[m.get(0).map_or(0, |g| g.end())..],
            None => &rest,
        };
        let chord = tail(&KEY_SUFFIX, chord).replace('+', " ");
        let words: Vec<&str> = chord.split_whitespace().collect();
        if words.is_empty() || words.len() > 5 {
            return None;
        }
        return parse_combo(&words.join("+"), platform == Platform::Windows).map(Intent::Press);
    }
    if let Some(m) = CLICK.match_(&low) {
        return Some(Intent::Click {
            double: group(&m, 1) == "double",
            right: group(&m, 1) == "right",
        });
    }
    if let Some(m) = REPEAT.match_(&low)
        && let Some((_, dx, dy)) = recent
    {
        let scale = if group(&m, 2).is_empty() { 1.0 } else { 0.5 };
        return Some(Intent::Repeat { dx, dy, scale });
    }
    None
}

/// Python's `round` (ties to even), then `copysign` and `int`.
fn magnitude(v: f64, least: i64, sign: f64) -> i64 {
    (v.abs().round_ties_even() as i64).max(least) * if sign < 0.0 { -1 } else { 1 }
}

fn scaled(v: i64, k: f64) -> i64 {
    if v == 0 {
        0
    } else {
        magnitude(v as f64 * k, 40, v as f64)
    }
}

/// The command lines for `intent` on a `width` x `height` frame; `pointer` in
/// its pixels. The error is for the user.
pub fn plan(intent: &Intent, width: i64, height: i64, pointer: Option<(i64, i64)>) -> Result<Vec<String>, String> {
    if width <= 0 || height <= 0 {
        return Err("no screen frame yet".into());
    }
    let pointer = pointer.filter(|(x, y)| (0..width).contains(x) && (0..height).contains(y));
    let (x, y) = pointer.unwrap_or((width / 2, height / 2));
    Ok(vec![match intent {
        Intent::Scroll { dy, pages } => {
            let dy = if *pages != 0.0 {
                magnitude(pages.abs() * height as f64 * PAGE_FRACTION, NOTCH_PX, *pages)
            } else {
                *dy
            };
            format!("scroll {x} {y} 0 {dy}")
        }
        Intent::Repeat { dx, dy, scale } => {
            format!("scroll {x} {y} {} {}", scaled(*dx, *scale), scaled(*dy, *scale))
        }
        Intent::Press(keys) => format!("press {}", keys.join("+")),
        Intent::Type(text) => format!("type {}", quote(text)),
        Intent::Open(name) => {
            if let Some(e) = link_error(name) {
                return Err(e.into());
            }
            if name.chars().count() > MAX_LINK_CHARS {
                return Err(format!("open address exceeds {MAX_LINK_CHARS} characters"));
            }
            format!("open {}", quote(name))
        }
        Intent::Click { double, right } => {
            if pointer.is_none() {
                return Err("Point at what to click, then hold the talk keys and say “click”: the pointer is not over the screen Freefall sees.".into());
            }
            match (double, right) {
                (true, _) => format!("double {x} {y}"),
                (false, true) => format!("click {x} {y} right"),
                _ => format!("click {x} {y}"),
            }
        }
    }])
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

/// Global point to pixels of `frame`, or None when outside it.
pub fn pointer_in_frame(at: (f64, f64), frame: &Frame, displays: &Map<String, Value>) -> Option<(i64, i64)> {
    let region = frame.meta.get("region").and_then(Value::as_array).and_then(|r| {
        let v: Vec<f64> = r.iter().filter_map(Value::as_f64).collect();
        (r.len() == 4 && v.len() == 4).then(|| (v[0], v[1], v[2], v[3]))
    });
    let (ox, oy, w, h) = match region {
        Some(r) => r,
        None => {
            let d = displays.get(&frame.meta.get("display")?.as_u64()?.to_string())?;
            let origin = d.get("origin")?;
            (
                number(origin.get(0)?)?,
                number(origin.get(1)?)?,
                number(d.get("width_pt")?)?,
                number(d.get("height_pt")?)?,
            )
        }
    };
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    let (lx, ly) = (at.0 - ox, at.1 - oy);
    if !(0.0 <= lx && lx < w && 0.0 <= ly && ly < h) {
        return None;
    }
    Some((
        (lx * f64::from(frame.width) / w) as i64,
        (ly * f64::from(frame.height) / h) as i64,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str, app: Option<&str>) -> Option<Vec<String>> {
        let last = Some((0.0, 0, 360));
        let intent = matches(text, last, 1.0, Platform::Macos, app)?;
        plan(&intent, 1280, 800, Some((10, 20))).ok()
    }

    /// Expected values from `freefall.instant` itself.
    #[test]
    fn the_grammar_is_the_python_one() {
        for (text, app, want) in [
            ("scroll down", None, Some("scroll 10 20 0 360")),
            ("scroll down", Some("Google Chrome"), Some("scroll 10 20 0 360")),
            ("Please scroll up 5 times.", None, Some("scroll 10 20 0 -600")),
            (
                "Please scroll up 5 times.",
                Some("Google Chrome"),
                Some("scroll 10 20 0 -600"),
            ),
            ("page down", None, Some("scroll 10 20 0 680")),
            ("page down", Some("Google Chrome"), Some("scroll 10 20 0 680")),
            ("scroll down half a page", None, Some("scroll 10 20 0 340")),
            (
                "scroll down half a page",
                Some("Google Chrome"),
                Some("scroll 10 20 0 340"),
            ),
            ("a little more", None, Some("scroll 10 20 0 180")),
            ("a little more", Some("Google Chrome"), Some("scroll 10 20 0 180")),
            ("next tab", None, Some("press control+tab")),
            ("next tab", Some("Google Chrome"), Some("press control+tab")),
            ("zoom in", None, Some("press cmd+=")),
            ("zoom in", Some("Google Chrome"), Some("press cmd+=")),
            ("reload", None, None),
            ("reload", Some("Google Chrome"), Some("press cmd+r")),
            ("undo that", None, Some("press cmd+z")),
            ("undo that", Some("Google Chrome"), Some("press cmd+z")),
            ("press\tcmd+t", None, Some("press cmd+t")),
            ("press\tcmd+t", Some("Google Chrome"), Some("press cmd+t")),
            ("double-click here", None, Some("double 10 20")),
            ("double-click here", Some("Google Chrome"), Some("double 10 20")),
            ("right click", None, Some("click 10 20 right")),
            ("right click", Some("Google Chrome"), Some("click 10 20 right")),
            ("type hello", None, Some("type \"hello\"")),
            ("type hello", Some("Google Chrome"), Some("type \"hello\"")),
            ("type a reply to Anna", None, None),
            ("type a reply to Anna", Some("Google Chrome"), None),
            ("open Safari", None, Some("open \"Safari\"")),
            ("open Safari", Some("Google Chrome"), Some("open \"Safari\"")),
            ("Open amazon.com.", None, Some("open \"https://amazon.com\"")),
            (
                "Open amazon.com.",
                Some("Google Chrome"),
                Some("open \"https://amazon.com\""),
            ),
            ("open budget.xlsx", None, Some("open \"budget.xlsx\"")),
            ("open budget.xlsx", Some("Google Chrome"), Some("open \"budget.xlsx\"")),
            ("open the settings and turn on dark mode", None, None),
            ("open the settings and turn on dark mode", Some("Google Chrome"), None),
            ("play some music", None, None),
            ("play some music", Some("Google Chrome"), None),
            ("scroll down a lot", None, Some("scroll 10 20 0 960")),
            ("scroll down a lot", Some("Google Chrome"), Some("scroll 10 20 0 960")),
            ("another page", None, Some("scroll 10 20 0 360")),
            ("another page", Some("Google Chrome"), Some("scroll 10 20 0 360")),
            ("another", None, Some("scroll 10 20 0 360")),
            ("another", Some("Google Chrome"), Some("scroll 10 20 0 360")),
            ("go back", None, None),
            ("go back", Some("Google Chrome"), Some("press cmd+[")),
            ("atrás", None, None),
            ("atrás", Some("Google Chrome"), Some("press cmd+[")),
            ("type 'a b c'", None, Some("type \"a b c\"")),
            ("type 'a b c'", Some("Google Chrome"), Some("type \"a b c\"")),
            (
                "open \"example.org:8443\"",
                None,
                Some("open \"https://example.org:8443\""),
            ),
            (
                "open \"example.org:8443\"",
                Some("Google Chrome"),
                Some("open \"https://example.org:8443\""),
            ),
            ("open com.apple.Safari", None, Some("open \"com.apple.Safari\"")),
            (
                "open com.apple.Safari",
                Some("Google Chrome"),
                Some("open \"com.apple.Safari\""),
            ),
            ("open my Downloads folder", None, Some("open \"Downloads\"")),
            (
                "open my Downloads folder",
                Some("Google Chrome"),
                Some("open \"Downloads\""),
            ),
            ("hey freefall, open Notes app please", None, Some("open \"Notes\"")),
            (
                "hey freefall, open Notes app please",
                Some("Google Chrome"),
                Some("open \"Notes\""),
            ),
            ("press the enter key", None, Some("press return")),
            ("press the enter key", Some("Google Chrome"), Some("press return")),
            ("press ctrl shift t", None, Some("press control+shift+t")),
            (
                "press ctrl shift t",
                Some("Google Chrome"),
                Some("press control+shift+t"),
            ),
            ("click it", None, Some("click 10 20")),
            ("click it", Some("Google Chrome"), Some("click 10 20")),
            ("zoom out", None, Some("press cmd+-")),
            ("zoom out", Some("Google Chrome"), Some("press cmd+-")),
            ("keep scrolling", None, Some("scroll 10 20 0 360")),
            ("keep scrolling", Some("Google Chrome"), Some("scroll 10 20 0 360")),
            ("open mailto:a@b.co", None, Some("open \"mailto:a@b.co\"")),
            (
                "open mailto:a@b.co",
                Some("Google Chrome"),
                Some("open \"mailto:a@b.co\""),
            ),
            ("open file:///etc", None, None),
            ("open file:///etc", Some("Google Chrome"), None),
            ("scroll up 31", None, None),
            ("scroll up 31", Some("Google Chrome"), None),
            ("new tab", None, None),
            ("new tab", Some("Google Chrome"), Some("press cmd+t")),
            ("find", None, None),
            ("find", Some("Google Chrome"), Some("press cmd+f")),
            ("open a new tab", None, None),
            ("open a new tab", Some("Google Chrome"), Some("press cmd+t")),
        ] {
            assert_eq!(lines(text, app), want.map(|w| vec![w.to_string()]), "{text}");
        }
    }
}
