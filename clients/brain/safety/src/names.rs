//! What a line lands on, by its names: element naming, always-ask targets
//! (credentials, signatures, payments), fields where Return may send, and
//! the names the fast path understands.

use std::collections::BTreeSet;

use freefall_lines::commands::{NAME_KEYS, element_name, quote};
use freefall_pycompat::text::{lower, prefix, strip};
use serde_json::Value;

use crate::local::{BACKS_OUT, MAX_SEARCH, Pattern, normalize, pattern, readings, risky};
use crate::unicode::alpha_script;

pattern!(SENSITIVE_FIELD);
pattern!(SIGNATURE);
pattern!(CREDENTIAL_NAMES);
pattern!(PAYMENT_NAMES);
pattern!(PRICE);
pattern!(WHOLE_PAYMENT);
pattern!(PIN);
pattern!(NOT_ALWAYS);
pattern!(SPLIT_CAMEL);
pattern!(SPLIT_JOINED);
pattern!(NAV_NOUNS);
pattern!(PRESS_ONLY);
pattern!(FREE_TEXT);
pattern!(WEAK);
pattern!(DIALOG_PASSES);
pattern!(DIALOG_SETTINGS);
pattern!(CODE_EDITOR_AREA);
pattern!(CHAT_LIKE);
pattern!(TERMINAL_LIKE);
pattern!(DESCRIBED);

const TEXT_INPUT_ROLES: &[&str] = &[
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "field",
    "combobox",
    "document",
];
const SINGLE_LINE_ROLES: &[&str] = &["AXTextField", "AXSearchField", "AXComboBox", "field", "combobox"];
const ADDRESS_BAR_IDS: &[&str] = &["web_browser_address_and_search_field", "urlbar-input"];
const ADDRESS_BAR_NAMES: &[&str] = &["address and search bar", "search or enter address"];
const DOCUMENT_APPS: &[&str] = &[
    "com.apple.notes",
    "com.apple.textedit",
    "com.apple.iwork.pages",
    "com.microsoft.word",
    "md.obsidian",
    "net.shinyfrog.bear",
];
const CODE_EDITOR_APPS: &[&str] = &[
    "com.apple.dt.xcode",
    "com.microsoft.vscode",
    "com.todesktop.230313mzl4w4u92",
    "com.jetbrains.intellij",
    "com.jetbrains.intellij.ce",
    "com.jetbrains.pycharm",
    "com.jetbrains.pycharm.ce",
    "com.jetbrains.webstorm",
    "com.jetbrains.goland",
    "com.jetbrains.clion",
    "com.jetbrains.rider",
    "com.jetbrains.rubymine",
    "com.jetbrains.phpstorm",
    "com.jetbrains.datagrip",
    "com.jetbrains.rustrover",
    "com.sublimetext.3",
    "com.sublimetext.4",
];
pub(crate) const MULTILINE_ROLES: &[&str] = &["AXTextArea", "document"];
const SECURE_ROLES: &[&str] = &["secure", "password"];
const TEXT_FIELD_ROLES: &[&str] = &[
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "AXSecureTextField",
    "field",
    "combobox",
    "password",
];
const NAV_ROLES: &[&str] = &[
    "link",
    "tab",
    "row",
    "outlinerow",
    "menuitem",
    "menu item",
    "listitem",
    "list item",
    "treeitem",
    "tree item",
];
const FIELD_ROLES: &[&str] = &[
    "textfield",
    "textarea",
    "searchfield",
    "combobox",
    "securetextfield",
    "field",
    "document",
];
const FAST_INPUT_ROLES: &[&str] = &["AXTextField", "AXSearchField"];

/// Python's `str(v or "")`.
fn or_empty(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
        Some(v @ Value::Array(a)) if !a.is_empty() => v.to_string(),
        Some(v @ Value::Object(o)) if !o.is_empty() => v.to_string(),
        _ => String::new(),
    }
}

fn str_in(el: &Value, key: &str, set: &[&str]) -> bool {
    el.get(key).and_then(Value::as_str).is_some_and(|s| set.contains(&s))
}

/// The stripped value of `key`, when it is a string with something in it.
fn text_of<'a>(el: &'a Value, key: &str) -> Option<&'a str> {
    el.get(key).and_then(Value::as_str).map(strip).filter(|s| !s.is_empty())
}

/// AXButton -> button, AXTextField -> textfield.
pub(crate) fn element_role(el: &Value) -> String {
    let r = or_empty(el.get("role"));
    let r = lower(r.strip_prefix("AX").unwrap_or(&r));
    if r.is_empty() { "element".into() } else { r }
}

/// `button "Send"`. Untrusted app text, name capped at 80.
pub fn element_describe(el: &Value) -> String {
    let name = element_name(el);
    if !name.is_empty() {
        return format!("{} {}", element_role(el), quote(prefix(&name, 80)));
    }
    match text_of(el, "ancestor") {
        Some(a) => format!("{} in {}", element_role(el), quote(prefix(a, 80))),
        None => element_role(el),
    }
}

/// Every name the element goes by.
pub fn element_names(el: &Value) -> Vec<String> {
    let mut out: Vec<String> = NAME_KEYS
        .iter()
        .filter_map(|k| text_of(el, k).map(str::to_string))
        .collect();
    if out.is_empty()
        && let Some(a) = text_of(el, "ancestor")
    {
        out.push(a.to_string());
    }
    out
}

/// The title and text of the dialog the element sits in, or "".
pub fn element_dialog(el: &Value) -> &str {
    el.get("dialog").and_then(Value::as_str).map_or("", strip)
}

/// A real search field or a browser's address bar.
pub fn search_or_address_field(el: &Value) -> bool {
    let role = or_empty(el.get("role"));
    if role == "AXSearchField" {
        return true;
    }
    if !SINGLE_LINE_ROLES.contains(&role.as_str()) {
        return false;
    }
    if let Some(id) = el.get("id").and_then(Value::as_str)
        && ADDRESS_BAR_IDS.contains(&lower(strip(id)).as_str())
    {
        return true;
    }
    element_names(el)
        .iter()
        .any(|n| ADDRESS_BAR_NAMES.contains(&lower(n).as_str()))
}

/// Its names and what is around it.
pub fn element_surroundings(el: &Value) -> Vec<String> {
    let mut out = element_names(el);
    for k in ["ancestor", "dialog", "layer", "context"] {
        if let Some(v) = text_of(el, k) {
            out.push(v.to_string());
        }
    }
    out
}

/// A multi-line text area or document where Return starts a new line.
pub fn editor_text_area(el: &Value, app: Option<&str>) -> bool {
    let app = lower(app.unwrap_or(""));
    let code = CODE_EDITOR_APPS.contains(&app.as_str());
    if !(code || DOCUMENT_APPS.contains(&app.as_str())) || !MULTILINE_ROLES.contains(&or_empty(el.get("role")).as_str())
    {
        return false;
    }
    if element_surroundings(el).iter().any(|n| {
        let n = n.replace('_', " ");
        CHAT_LIKE.is_search(&n) || TERMINAL_LIKE.is_search(&n)
    }) {
        return false;
    }
    !code || element_names(el).iter().any(|n| CODE_EDITOR_AREA.is_search(n))
}

/// A text input whose Return can send or submit.
pub fn return_may_send(el: &Value, app: Option<&str>) -> bool {
    if !el.is_object() {
        return false;
    }
    if !TEXT_INPUT_ROLES.contains(&or_empty(el.get("role")).as_str()) || search_or_address_field(el) {
        return false;
    }
    !editor_text_area(el, app)
}

/// `text` with hyphens and underscores as spaces and camelCase split.
pub fn split_name(text: &str) -> String {
    let s = SPLIT_CAMEL.sub(text, " ");
    SPLIT_JOINED.sub(&s, " ")
}

/// The category `text` names (credentials, signature, payment), or "".
fn category(text: &str, masks: &[&Pattern]) -> &'static str {
    // Too long to search: it asks.
    if text.len() > MAX_SEARCH {
        return "credentials";
    }
    let split = split_name(text);
    if PIN.is_search(text) || PIN.is_search(&split) {
        return "credentials";
    }
    let forms: &[&str] = if split == text { &[text] } else { &[text, &split] };
    for t in forms {
        let all = readings(t);
        for (i, r) in all.iter().enumerate() {
            // The same reading again says the same.
            if all[..i].contains(r) {
                continue;
            }
            let mut r = NOT_ALWAYS.sub(r, " ");
            for m in masks {
                r = m.sub(&r, " ");
            }
            for (name, pattern) in [
                ("credentials", &*CREDENTIAL_NAMES),
                ("signature", &*SIGNATURE),
                ("payment", &*PAYMENT_NAMES),
                ("payment", &*PRICE),
                ("payment", &*WHOLE_PAYMENT),
            ] {
                if pattern.is_search(&r) {
                    return name;
                }
            }
        }
    }
    ""
}

pub fn always_ask_category(text: &str) -> &'static str {
    category(text, &[])
}

/// How an element's names count.
#[derive(Clone, Copy, PartialEq)]
enum ElKind {
    Cell,
    Text,
    Nav,
    Field,
    Press,
}

fn kind(el: &Value) -> ElKind {
    let role = element_role(el);
    let role = role.as_str();
    if role == "cell" {
        ElKind::Cell
    } else if ["statictext", "text", "heading", "image"].contains(&role) {
        ElKind::Text
    } else if NAV_ROLES.contains(&role) {
        ElKind::Nav
    } else if FIELD_ROLES.contains(&role) || text_field(el) {
        ElKind::Field
    } else {
        ElKind::Press
    }
}

/// The names that count for an element, and the words taken out of them.
fn named(el: &Value, kind: ElKind) -> (Vec<String>, Vec<&'static Pattern>) {
    match kind {
        ElKind::Cell => (vec![], vec![]),
        ElKind::Field => {
            let own: Vec<String> = NAME_KEYS
                .iter()
                .filter_map(|k| text_of(el, k).map(str::to_string))
                .collect();
            if element_role(el) == "searchfield" || own.iter().any(|n| FREE_TEXT.is_match(n)) {
                return (vec![], vec![]);
            }
            (own, vec![&*PRESS_ONLY])
        }
        ElKind::Text => (element_names(el), vec![&*NAV_NOUNS, &*CREDENTIAL_NAMES]),
        ElKind::Nav => (element_names(el), vec![&*NAV_NOUNS]),
        ElKind::Press => (element_names(el), vec![]),
    }
}

/// The categories elements on the screen name without a weak name. `skip`:
/// the element being judged (the first equal one, Python's `is not el`).
pub(crate) fn strong_categories<'a>(
    screen: impl IntoIterator<Item = &'a Value>,
    skip: Option<&Value>,
) -> BTreeSet<&'static str> {
    let mut out = BTreeSet::new();
    let mut skip = skip;
    for e in screen {
        if !e.is_object() {
            continue;
        }
        if skip == Some(e) {
            skip = None;
            continue;
        }
        if secure_field(e) {
            out.insert("credentials");
        }
        let mut names = element_names(e);
        names.push(element_dialog(e).to_string());
        for n in names {
            if !n.is_empty() {
                let cat = category(&n, &[&WEAK]);
                if !cat.is_empty() {
                    out.insert(cat);
                }
            }
        }
    }
    out
}

fn says(text: &str, cat: &str) -> bool {
    text.len() > MAX_SEARCH || (!text.is_empty() && category(text, &[&WEAK]) == cat)
}

fn number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

/// The smallest button-like element on the screen around `el`'s centre.
fn container<'a>(el: &Value, screen: &'a [Value]) -> Option<&'a Value> {
    let get = |e: &Value, k: &str| number(e.get(k));
    let cx = get(el, "x")? + get(el, "w")? / 2.0;
    let cy = get(el, "y")? + get(el, "h")? / 2.0;
    let mut best: Option<(f64, &Value)> = None;
    for e in screen {
        if !e.is_object() || e == el || !matches!(kind(e), ElKind::Press | ElKind::Nav) {
            continue;
        }
        let (Some(x), Some(y), Some(w), Some(h)) = (get(e, "x"), get(e, "y"), get(e, "w"), get(e, "h")) else {
            continue;
        };
        let inside = x <= cx && cx < x + w && y <= cy && cy < y + h;
        let area = w * h;
        if inside && best.is_none_or(|b| area < b.0) {
            best = Some((area, e));
        }
    }
    best.map(|b| b.1)
}

/// A password field, on any platform.
pub fn secure_field(el: &Value) -> bool {
    if !el.is_object() {
        return false;
    }
    let role = lower(&format!("{} {}", or_empty(el.get("role")), or_empty(el.get("subrole"))));
    SECURE_ROLES.iter().any(|k| role.contains(k)) || el.get("secure") == Some(&Value::Bool(true))
}

/// A field that takes typed text (a password field included).
pub fn text_field(el: &Value) -> bool {
    el.is_object() && (str_in(el, "role", TEXT_FIELD_ROLES) || secure_field(el))
}

/// Why acting on element `el` always asks, or "". `screen`: the other
/// elements on the screen, `context`: the task; either can make a weak name
/// ask. `weak`: count weak names without them.
pub fn always_ask_target(el: &Value, screen: &[Value], context: &str, weak: bool) -> String {
    if !el.is_object() {
        return String::new();
    }
    if secure_field(el) {
        return format!("credentials: {} is a password field", element_describe(el));
    }
    let kind_of = kind(el);
    let (names, masks) = named(el, kind_of);
    let mut strong: Option<BTreeSet<&str>> = None;
    let dialog = element_dialog(el);
    let mut counts = |cat: &str, text: &str| {
        let mut all = masks.clone();
        all.push(&WEAK);
        if weak || !category(text, &all).is_empty() {
            return true;
        }
        strong
            .get_or_insert_with(|| strong_categories(screen, Some(el)))
            .contains(cat)
            || says(dialog, cat)
            || says(context, cat)
    };
    for n in &names {
        let cat = category(n, &masks);
        if !cat.is_empty() && counts(cat, n) {
            return format!("{cat}: {}", element_describe(el));
        }
    }
    if kind_of == ElKind::Text
        && !screen.is_empty()
        && let Some(container) = container(el, screen)
    {
        // Text inside a button: a click on it presses the button.
        let why = always_ask_target(container, &[], context, weak);
        if !why.is_empty() {
            return why;
        }
    }
    let name = element_name(el);
    if !dialog.is_empty()
        && kind_of != ElKind::Cell
        && !BACKS_OUT.is_match(&name)
        && !DIALOG_PASSES.is_match(strip(&name))
        && !DIALOG_SETTINGS.is_search(dialog)
    {
        let cat = category(dialog, &[]);
        if !cat.is_empty() && counts(cat, dialog) {
            return format!(
                "{cat}: {} in dialog {}",
                element_describe(el),
                quote(prefix(dialog, 80))
            );
        }
    }
    String::new()
}

/// `button "Pay now"` as an element: role and title.
pub(crate) fn described(under: &str) -> Option<Value> {
    let [role, title] = DESCRIBED.full_groups(strip(under))?;
    Some(serde_json::json!({"role": role, "title": title}))
}

/// A risky word in the names of the element or of its dialog.
pub(crate) fn floor_element(el: &Value) -> String {
    if element_names(el).iter().any(|n| risky(n)) {
        return format!("target is {}", element_describe(el));
    }
    let dialog = element_dialog(el);
    if !dialog.is_empty() && risky(dialog) && !BACKS_OUT.is_match(&element_name(el)) {
        return format!(
            "target is {} in dialog {}",
            element_describe(el),
            quote(prefix(dialog, 80))
        );
    }
    String::new()
}

/// An ordinary named text field the fast path may act on.
pub fn fast_field(el: &Value) -> bool {
    if !el.is_object() {
        return false;
    }
    let role = or_empty(el.get("role"));
    let both = lower(&format!("{role} {}", or_empty(el.get("subrole"))));
    if !FAST_INPUT_ROLES.contains(&role.as_str()) || both.contains("secure") {
        return false;
    }
    if element_name(el).is_empty() || !element_dialog(el).is_empty() {
        return false;
    }
    let names = element_names(el);
    !names.is_empty() && names.iter().all(|n| fast_name_ok(n))
}

/// The fail-closed stems of credential, payment, identity and recovery
/// fields, in any reading of `text`.
pub fn sensitive(text: &str) -> bool {
    text.len() > MAX_SEARCH || readings(text).iter().any(|r| SENSITIVE_FIELD.is_search(r))
}

/// True only for a field name the fast path understands and that names
/// nothing sensitive.
pub fn fast_name_ok(text: &str) -> bool {
    let n = normalize(text);
    if n.chars().any(|c| freefall_pycompat::text::digit_value(c).is_some()) {
        return false;
    }
    let (mut letters, mut latin, mut cyrillic) = (0, false, false);
    for c in n.chars() {
        // 1 LATIN, 2 CYRILLIC, 0 a script the lists do not cover.
        let Some(script) = alpha_script(c) else { continue };
        if script == 0 {
            return false;
        }
        letters += 1;
        latin |= script == 1;
        cyrillic |= script == 2;
    }
    letters >= 2 && !(latin && cyrillic) && !risky(text) && !sensitive(text)
}
