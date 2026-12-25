//! What sends a message, and what kind of request a task is: the word lists
//! of `freefall/brain/loop.py`, patterns unchanged.

use std::sync::LazyLock;

use freefall_gate::Platform;
use freefall_pycompat::pattern::Flags;
use freefall_pycompat::re::PyRe;
use freefall_pycompat::text::{lower, squash, strip};
use freefall_safety::element_names;
use serde_json::Value;

use crate::cmd::{TEXT_ROLES, role};

fn re(p: &str) -> PyRe {
    PyRe::new(
        p,
        Flags {
            ignore_case: true,
            ..Flags::default()
        },
    )
}

pub(crate) static CHAT_APPS: LazyLock<PyRe> = LazyLock::new(|| {
    re(
        r"whatsapp|messages|imessage|slack|telegram|signal|discord|teams|messenger|wechat|skype|mail|outlook|thunderbird|spark|superhuman|mimestream",
    )
});
pub(crate) static SEND_TASK: LazyLock<PyRe> = LazyLock::new(|| {
    re(
        r"\b(send|sends|sent|(?<!error )(?<!commit )(?<!log )message|messages|messaging|reply|replies|respond|responds|responding|answer|answers|answering|write back|write to \w+|e-?mail|mail|dm|chat|post|tweet|text(?! (?:field|box|area|input|editor|file|into|in)\b)|texting|ping|notify|let \w+ know|tell (?!me\b|us\b)\w+|ask (?!me\b|us\b)\w+|whatsapp|imessage|slack|telegram|envoyer|envoie|envoies|envoyez|envoi|réponds|répondre|écris|écrire|dis|dites|enviar|envía|envia|manda|mandar|mensaje|responde|responder|escribe|escribir|dile|senden|schick|schicke|schreib|schreibe|antworte|nachricht)\b",
    )
});
pub(crate) static SEND_TARGET: LazyLock<PyRe> =
    LazyLock::new(|| re(r"\b(send|submit|post|reply|envoyer|enviar|senden|invia)\b"));
pub(crate) static MAIL_APPS: LazyLock<PyRe> =
    LazyLock::new(|| re(r"\b(?:mail|outlook|olk|thunderbird|spark|superhuman|mimestream|airmail|mailspring)\b"));
pub(crate) static MAIL_ONLY_APPS: LazyLock<PyRe> =
    LazyLock::new(|| re(r"\b(?:mail|outlook|olk|superhuman|mimestream|airmail|mailspring)\b"));
pub(crate) static MAIL_FIELD_NAME: LazyLock<PyRe> =
    LazyLock::new(|| re(r"^\W*(?:(?:message |mail |e-?mail )?body|to|cc|bcc|(?:to )?recipients?)\W*$"));
pub(crate) static MAIL_APP_FIELD_NAME: LazyLock<PyRe> = LazyLock::new(|| re(r"^\W*subject\W*$"));
pub(crate) static SEARCH_FIELD: LazyLock<PyRe> =
    LazyLock::new(|| re(r"search|find|filter|look ?up|recherche|buscar|suche"));
pub(crate) static MESSAGE_FIELD: LazyLock<PyRe> =
    LazyLock::new(|| re(r"\b(messag\w*|repl(?:y|ies)|compos\w*|comments?|post)\b"));
pub(crate) static COMPOSER_NAME: LazyLock<PyRe> =
    LazyLock::new(|| re(r"^\W*(?:message|reply|compose|(?:type|write|send) a (?:message|reply))\b"));
pub(crate) static SHOW_TASK: LazyLock<PyRe> = LazyLock::new(|| {
    re(
        r"(?:\b(?:show (?:me|us)|where|circle|highlight|point out|point (?:to|at)|draw|drawing|underline|annotate|diagram|locate|outline|où|montre[zr]?|montre-moi|entoure[zr]?|encercle[zr]?|surligne[zr]?|souligne[zr]?|indique-moi|pointe[zr]?|d[oó]nde|mu[eé]strame|ens[eé][nñ]ame|se[nñ]ala|rodea|resalta|subraya|ind[ií]came|wo|zeig(?:e)?(?: mir)?|umkreise|hebe|unterstreiche)\b|^\W*(?:(?:please|pls|can you|could you)\b\W*)*box\b|\bbox (?:the|it|this|that|them|around|each|every|all)\b)",
    )
});
pub(crate) static FIND_TASK: LazyLock<PyRe> =
    LazyLock::new(|| re(r"\b(?:find|which|trouve[zr]?|quel(?:le)?s?|encuentra|cu[aá]l(?:es)?|finde|welche[rsnm]?)\b"));
pub(crate) static ACTION_AFTER: LazyLock<PyRe> = LazyLock::new(|| {
    re(
        r"\b(?:press|click|tap|open|select|delete|remove|close|skip|play|download|install|send|submit|type|enter|fill|turn|enable|disable|toggle|buy|add|run|launch|start|stop|save|copy|paste|accept|dismiss|change|set|use|clique[zr]?|appuie[zr]?|ouvre[zr]?|ferme[zr]?|supprime[zr]?|lance[zr]?|envoie[zr]?|pulsa|presiona|haz|abre|cierra|borra|elimina|env[ií]a|klicke?|dr[uü]cke?|[oö]ffne|schlie(?:ß|ss)e|l[oö]sche|sende|starte)\b",
    )
});
pub(crate) static MARK_TASK: LazyLock<PyRe> = LazyLock::new(|| re(r"\b(?:mark|marca|markiere)\b"));
pub(crate) static MARK_ACTION: LazyLock<PyRe> = LazyLock::new(|| {
    re(r"\b(?:mark|marca|markiere)\b.*\b(?:as|read|unread|done|complete|spam|como|le[ií]do|als|gelesen)\b")
});
pub(crate) static QUESTION_TASK: LazyLock<PyRe> = LazyLock::new(|| {
    re(
        r"^\W*(?:(?:hey|hi|ok|okay|so|please)\b\W*)*(?:what|what's|whats|which|who|whose|where|why|how|when|is|are|does|do|did|explain|describe|tell me|identify)\b",
    )
});
static APP_SEARCH_MACOS: LazyLock<PyRe> = LazyLock::new(|| re(r"^spotlight$"));
static APP_SEARCH_WINDOWS: LazyLock<PyRe> =
    LazyLock::new(|| re(r"^(search|searchhost|searchapp|start|startmenuexperiencehost)(\.exe)?$"));
static APP_SEARCH_LINUX: LazyLock<PyRe> = LazyLock::new(|| re(r"^(gnome-shell|plasmashell|krunner)$"));

/// The app search itself, by the name the client reports for the app in front.
pub(crate) fn is_app_search(p: Platform, app: &str) -> bool {
    match p {
        Platform::Macos => &APP_SEARCH_MACOS,
        Platform::Windows => &APP_SEARCH_WINDOWS,
        Platform::Linux => &APP_SEARCH_LINUX,
    }
    .is_search(app)
}

/// The task asks to be shown, found or pointed at something: a drawing alone
/// can do it.
pub fn show_task(task: &str) -> bool {
    if SHOW_TASK.is_search(task) || (MARK_TASK.is_search(task) && !MARK_ACTION.is_search(task)) {
        return true;
    }
    FIND_TASK
        .search(task)
        .and_then(|c| c.get(0))
        .is_some_and(|m| !ACTION_AFTER.is_search(&task[m.end()..]))
}

/// A field or text area (keys type into it), not a control Space presses.
pub(crate) fn takes_text(el: Option<&Value>) -> bool {
    let Some(el) = el.filter(|e| e.is_object()) else {
        return false;
    };
    let role = role(el);
    TEXT_ROLES.contains(&role) || ["AXWebArea", "document"].contains(&role) || lower(role).contains("text")
}

fn described(el: &Value) -> String {
    let subrole = el.get("subrole").and_then(Value::as_str).unwrap_or("");
    format!("{} {subrole} {}", role(el), element_names(el).join(" "))
}

/// A field where Return finds something and sends nothing. A composer named
/// for a message ("Message #job-search") never is.
pub(crate) fn is_search_field(el: &Value) -> bool {
    !element_names(el).iter().any(|n| COMPOSER_NAME.is_search(n)) && SEARCH_FIELD.is_search(&described(el))
}

/// A field for writing a message, where Return after typing may send it in
/// any app.
pub(crate) fn is_message_field(el: &Value) -> bool {
    !is_search_field(el) && MESSAGE_FIELD.is_search(&described(el))
}

/// Case and spacing do not make a different message.
pub(crate) fn norm_send(s: &str) -> String {
    lower(&squash(s)).replace('\u{df}', "ss")
}

fn app_name(s: &str) -> String {
    let s = lower(strip(s));
    strip(s.strip_suffix(".app").unwrap_or(&s)).to_string()
}

/// Is `front` (the frontmost app's name) what `open "opened"` asked for?
/// Loose: "Chrome" matches "Google Chrome"; a folder opens in Finder.
pub(crate) fn same_app(opened: &str, front: &str) -> bool {
    let (a, b) = (app_name(opened), app_name(front));
    !a.is_empty() && !b.is_empty() && (b.contains(&a) || a.contains(&b) || b == "finder")
}
