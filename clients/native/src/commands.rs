//! The brain subcommands the Mac app's Settings runs besides `serve`, with the
//! Python brain's output (`cli.cmd_notes`, `cli.cmd_speech_model`).

use std::path::Path;

use freefall_engine::AppNotes;
use freefall_server::Config;
use serde_json::{Value, json};

/// `notes [--json] [list | add APP NOTE | remove APP | clear]`.
pub fn notes(args: &[String]) -> i32 {
    let as_json = args.first().is_some_and(|a| a == "--json");
    let words: Vec<&str> = args
        .iter()
        .skip(usize::from(as_json))
        .map(String::as_str)
        .filter(|a| *a != "--")
        .collect();
    let Some(dir) = Config::new(Default::default()).data_dir else {
        eprintln!("error: no home folder for the notes");
        return 2;
    };
    let out = run_notes(&dir, &words);
    if as_json {
        println!("{out}");
    } else if let Some(error) = out["error"].as_str() {
        eprintln!("error: {error}");
    } else {
        for (app, lines) in out["apps"].as_object().into_iter().flatten() {
            println!("{app}:");
            for line in lines.as_array().into_iter().flatten() {
                println!("  - {}", line.as_str().unwrap_or(""));
            }
        }
    }
    i32::from(out["ok"] != true)
}

/// One action on the notes in `dir`, answered as Freefall.app reads it.
fn run_notes(dir: &Path, words: &[&str]) -> Value {
    let store = AppNotes::in_data_dir(dir);
    let done: Result<Option<String>, String> = match *words {
        [] | ["list"] => Ok(None),
        ["add", app, note] => private_dir(dir).and_then(|()| Ok(Some(store.add(app, note)?.0))),
        ["remove", app] => match store.remove(app) {
            Ok(None) => Err(format!("no notes for {}", app.trim())),
            other => other,
        },
        ["clear"] => store.clear().map(|()| None),
        _ => Err("usage: freefall notes [--json] [list | add APP NOTE | remove APP | clear]".into()),
    };
    let (app, mut error) = match done {
        Ok(app) => (app, None),
        Err(e) => (None, Some(e)),
    };
    let apps: serde_json::Map<String, Value> = match store.all() {
        Ok(all) => all.into_iter().map(|(app, lines)| (app, lines.into())).collect(),
        Err(e) => {
            error.get_or_insert(e);
            Default::default()
        }
    };
    json!({"ok": error.is_none(), "error": error, "app": app, "apps": apps, "enabled": true})
}

/// The data folder is the user's alone, as the Python brain makes it.
fn private_dir(dir: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

/// `speech-model status|install|remove`: this build runs no speech model.
pub fn speech_model(args: &[String]) -> i32 {
    const WHY: &str = "on-device speech models are not in this build";
    if args.first().is_some_and(|a| a == "status") {
        println!("unavailable");
        eprintln!("{WHY}");
        return 0;
    }
    println!("error {WHY}");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_answer_as_the_app_reads_them() {
        let dir = std::env::temp_dir().join(format!("freefall-app-notes-{}", std::process::id()));
        let added = run_notes(&dir, &["add", "Mail", "-sign with Sam"]);
        assert_eq!(
            (added["ok"].as_bool(), added["app"].as_str()),
            (Some(true), Some("Mail"))
        );
        assert_eq!(run_notes(&dir, &["list"])["apps"]["Mail"][0], "-sign with Sam");
        assert_eq!(run_notes(&dir, &["remove", "Music"])["error"], "no notes for Music");
        assert_eq!(run_notes(&dir, &["remove", "mail"])["apps"], json!({}));
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// `freefall models`: what the signed-in ChatGPT plan offers, as JSON.
pub fn plan_models() -> i32 {
    let found = crate::models(|_| {}).and_then(|cfg| {
        crate::runtime()?.block_on(async { freefall_providers::plan_models(&cfg).await.map_err(|e| e.message) })
    });
    match found {
        Ok(models) => {
            let list: Vec<_> = models
                .iter()
                .map(|m| serde_json::json!({"id": m.id, "name": m.name, "about": m.about}))
                .collect();
            println!("{}", serde_json::Value::from(list));
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}
