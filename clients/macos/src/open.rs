//! `open "name"`: which app, plain folder, web link or mail draft a name
//! means (the Swift client's `OpenTarget` and `ApplicationNames`). Pure: the
//! file system is passed in, and nothing here launches anything.

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Folder(String),
    App(String),
    /// An http(s) link or a mailto draft.
    Link(String),
}

impl Target {
    /// `observed.open`.
    pub fn kind(&self) -> &'static str {
        match self {
            Target::Folder(_) => "folder",
            Target::App(_) => "app",
            Target::Link(url) if url.to_ascii_lowercase().starts_with("mailto:") => "draft",
            Target::Link(_) => "url",
        }
    }
}

const SCHEME_REFUSED: &str = "open_scheme_refused";
const INVALID_URL: &str = "open_invalid_url";

/// Percent decoding; None on a bad escape or bytes that are not UTF-8.
fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `^[^@/:,;?&%]+@[\w.-]+$`: one plain address.
fn one_address(s: &str) -> bool {
    s.split_once('@').is_some_and(|(user, host)| {
        !user.is_empty()
            && !user.contains(['/', ':', ',', ';', '?', '&', '%'])
            && !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
    })
}

fn valid_web(rest: &str) -> bool {
    let Some(rest) = rest.strip_prefix("//") else {
        return false;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') || tail.contains(['[', ']']) || tail.matches('#').count() > 1 {
        return false;
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((h, p)) if h.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.') => (h, p),
            _ => return false,
        },
        None => {
            let at = authority.find(':').unwrap_or(authority.len());
            let (h, p) = authority.split_at(at);
            if h.contains(['%', '[', ']']) {
                return false;
            }
            (h, p)
        }
    };
    let port_ok = match port.strip_prefix(':') {
        Some("") => true,
        Some(n) => n.bytes().all(|c| c.is_ascii_digit()) && n.parse::<u16>().is_ok_and(|p| p > 0),
        None => port.is_empty(),
    };
    !host.is_empty() && port_ok
}

/// The link `name` is, when it has a scheme. A refused scheme never falls
/// through to an application lookup.
pub fn link_url(name: &str) -> Result<Option<String>, &'static str> {
    let text = name.trim();
    let Some((scheme, rest)) = text.split_once(':') else {
        return Ok(None);
    };
    if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    {
        return Ok(None);
    }
    let scheme = scheme.to_ascii_lowercase();
    if !["http", "https", "mailto"].contains(&scheme.as_str()) {
        return Err(SCHEME_REFUSED);
    }
    let legal = |c: char| c.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(c);
    if text.chars().count() > 200
        || !text.chars().all(legal)
        || decode(text).is_none_or(|d| d.chars().any(char::is_control))
    {
        return Err(INVALID_URL);
    }
    let ok = if scheme == "mailto" {
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        !rest.contains('#')
            && one_address(path)
            && (query.is_empty()
                || query.split('&').all(|item| {
                    item.split_once('=').is_some_and(|(k, _)| {
                        decode(k).is_some_and(|k| ["subject", "body"].contains(&k.to_lowercase().as_str()))
                    })
                }))
    } else {
        valid_web(rest)
    };
    if ok {
        Ok(Some(text.to_string()))
    } else {
        Err(INVALID_URL)
    }
}

/// Spoken folder names: under the home folder ("" is home), or absolute.
const FOLDERS: [(&str, &str); 10] = [
    ("home", ""),
    ("home folder", ""),
    ("desktop", "Desktop"),
    ("documents", "Documents"),
    ("downloads", "Downloads"),
    ("pictures", "Pictures"),
    ("music", "Music"),
    ("movies", "Movies"),
    ("public", "Public"),
    ("applications", "/Applications"),
];

pub fn app_directories(home: &str) -> [String; 5] {
    [
        "/Applications".into(),
        "/Applications/Utilities".into(),
        "/System/Applications".into(),
        "/System/Applications/Utilities".into(),
        format!("{home}/Applications"),
    ]
}

/// Remove `.`, `..` and repeated or trailing slashes from an absolute path.
fn standardize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

/// A folder or an application by name or path. `is_folder`: an existing plain
/// folder (not a package). `list`: the entry names of a directory.
pub fn resolve(
    name: &str,
    home: &str,
    is_folder: impl Fn(&str) -> bool,
    list: impl Fn(&str) -> Vec<String>,
) -> Option<Target> {
    let n = name.trim();
    if n.is_empty() || n.contains('\0') {
        return None;
    }
    if n.starts_with('/') || n == "~" || n.starts_with("~/") {
        let raw = match n.strip_prefix('~') {
            Some(rest) => format!("{home}{rest}"),
            None => n.to_string(),
        };
        let path = standardize(&raw);
        return is_folder(&path).then_some(Target::Folder(path));
    }
    let low = n.to_lowercase();
    if let Some((_, sub)) = FOLDERS.iter().find(|f| f.0 == low) {
        let path = if sub.starts_with('/') {
            sub.to_string()
        } else if sub.is_empty() {
            home.to_string()
        } else {
            format!("{home}/{sub}")
        };
        if is_folder(&path) {
            return Some(Target::Folder(path));
        }
    }
    if n.contains('/') {
        return None;
    }
    let want = if low.ends_with(".app") {
        low
    } else {
        format!("{low}.app")
    };
    app_directories(home).iter().find_map(|dir| {
        let hit = list(dir).into_iter().find(|e| e.to_lowercase() == want)?;
        Some(Target::App(format!("{dir}/{hit}")))
    })
}

/// The names one bundle publishes: its bundle identifier and Info.plist
/// names (`identity`), and its translated names (`localized`).
#[derive(Debug, Default, Clone)]
pub struct Names {
    pub identity: Vec<String>,
    pub localized: Vec<String>,
}

/// The one installed bundle with this exact name, in any language (case
/// ignored). A translated name never wins over another bundle's own name,
/// and two matches at the deciding level resolve to nothing.
pub fn installed(
    name: &str,
    home: &str,
    list: impl Fn(&str) -> Vec<String>,
    names: impl Fn(&str) -> Names,
) -> Option<Target> {
    let query = name.trim().to_lowercase();
    if query.is_empty() || query.contains('/') || query.starts_with('~') {
        return None;
    }
    let is = |s: &String| s.to_lowercase() == query;
    let (mut identity, mut localized) = (Vec::new(), Vec::new());
    for dir in app_directories(home) {
        for entry in list(&dir) {
            let low = entry.to_lowercase();
            let Some(stem) = low.strip_suffix(".app") else {
                continue;
            };
            let path = format!("{dir}/{entry}");
            if low == query || stem == query {
                identity.push(path);
                continue;
            }
            let n = names(&path);
            if n.identity.iter().any(is) {
                identity.push(path);
            } else if n.localized.iter().any(is) {
                localized.push(path);
            }
        }
    }
    let mut hits = if identity.is_empty() { localized } else { identity };
    (hits.len() == 1).then(|| Target::App(hits.remove(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_http_https_or_one_mail_draft() {
        for ok in [
            "https://example.com/a?b=1#c",
            "HTTP://[::1]:8080/x",
            "mailto:a@example.com?subject=Hi%20there&body=x",
        ] {
            assert_eq!(link_url(ok), Ok(Some(ok.into())), "{ok}");
        }
        for scheme in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "x-apple.systempreferences:x",
            "vnc://h",
        ] {
            assert_eq!(link_url(scheme), Err(SCHEME_REFUSED), "{scheme}");
        }
        for bad in [
            "https://",
            "https:example.com",
            "https://user@host/",
            "https://a b",
            "https://ex%61mple.com/",
            "https://h:0/",
            "https://h:99999/",
            "https://h/%0a",
            "https://h/\\x",
            "mailto:a@b.com,c@d.com",
            "mailto:a@b.com?cc=x@y.com",
            "mailto:a@b.com?attach=/etc/passwd",
            "mailto://a@b.com",
            "mailto:a%40b.com@c.com",
        ] {
            assert_eq!(link_url(bad), Err(INVALID_URL), "{bad}");
        }
        assert_eq!(link_url("TextEdit"), Ok(None));
        assert_eq!(link_url("/tmp/a:b"), Ok(None));
    }

    #[test]
    fn names_resolve_to_plain_folders_or_one_app() {
        let folder = |p: &str| ["/u/Music", "/u/Desktop", "/u"].contains(&p);
        let list = |d: &str| match d {
            "/Applications" => vec!["Safari.app".into(), "Notes Pro.app".into(), "notes.txt".into()],
            "/System/Applications" => vec!["Music.app".into(), "Calculator.app".into()],
            _ => Vec::new(),
        };
        let r = |n: &str| resolve(n, "/u", folder, list);
        assert_eq!(r("safari"), Some(Target::App("/Applications/Safari.app".into())));
        assert_eq!(r("Music"), Some(Target::Folder("/u/Music".into())));
        assert_eq!(r("~/x/../Desktop/"), Some(Target::Folder("/u/Desktop".into())));
        assert_eq!(r("/etc/hosts"), None);
        assert_eq!(r("../Safari"), None);
        let names = |p: &str| match p {
            "/System/Applications/Calculator.app" => Names {
                identity: vec!["com.apple.calculator".into()],
                localized: vec!["Rechner".into()],
            },
            "/Applications/Safari.app" => Names {
                identity: vec!["Rechner".into()],
                localized: Vec::new(),
            },
            _ => Names::default(),
        };
        let i = |n: &str, f: fn(&str) -> Names| installed(n, "/u", list, f);
        assert_eq!(
            installed("com.apple.Calculator", "/u", list, names).unwrap().kind(),
            "app"
        );
        // Another app's own name wins over a translated one.
        assert_eq!(
            installed("rechner", "/u", list, names),
            Some(Target::App("/Applications/Safari.app".into()))
        );
        assert_eq!(
            i("x", |_| Names {
                identity: vec!["x".into()],
                localized: Vec::new()
            }),
            None,
            "ambiguous"
        );
        assert_eq!(Target::Link("mailto:a@b".into()).kind(), "draft");
    }
}
