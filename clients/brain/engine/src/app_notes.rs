//! Per-app notes: short instructions the user wants followed in one app only
//! (`freefall/app_notes.py`), in one owner-only JSON file.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use freefall_pycompat::text::{is_printable, len, lower, strip};
use serde_json::{Map, Value, json};

const FILE_NAME: &str = "app-notes.json";
const MAX_APPS: usize = 10;
const MAX_LINES: usize = 5;
const MAX_CHARS: usize = 200;
const MAX_APP_NAME: usize = 256;

type Notes = Vec<(String, Vec<String>)>;

/// How app names are compared: case, spaces and a trailing .app or .exe do
/// not matter. Exact otherwise: notes for "Mail" never reach "Mailspring".
pub fn app_key(name: &str) -> String {
    let key = lower(strip(name));
    let key = key.strip_suffix(".app").unwrap_or(&key);
    strip(key.strip_suffix(".exe").unwrap_or(key)).to_string()
}

fn check_app(name: &str) -> Result<String, String> {
    let shown = strip(name);
    if app_key(name).is_empty() {
        return Err("app name is empty".into());
    }
    if len(shown) > MAX_APP_NAME || !is_printable(shown) {
        return Err(format!(
            "app name must be printable and at most {MAX_APP_NAME} characters"
        ));
    }
    Ok(shown.into())
}

fn check_line(line: &str) -> Result<String, String> {
    let line = strip(line);
    if line.is_empty() {
        return Err("note is empty".into());
    }
    if !is_printable(line) {
        return Err("a note is one line of plain text".into());
    }
    if len(line) > MAX_CHARS {
        return Err(format!("a note is at most {MAX_CHARS} characters"));
    }
    Ok(line.into())
}

#[derive(Debug, Clone)]
pub struct AppNotes {
    path: PathBuf,
}

impl AppNotes {
    pub fn new(path: impl Into<PathBuf>) -> AppNotes {
        AppNotes { path: path.into() }
    }
    pub fn in_data_dir(dir: &Path) -> AppNotes {
        AppNotes::new(dir.join(FILE_NAME))
    }

    /// Every stored note; an error when the file is unreadable.
    pub fn all(&self) -> Result<Notes, String> {
        let bad = |why: &str| format!("cannot read {}: {why}", self.path.display());
        let raw = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(bad(&e.to_string())),
        };
        let raw: Value = serde_json::from_slice(&raw).map_err(|e| bad(&e.to_string()))?;
        let apps = raw
            .get("apps")
            .and_then(Value::as_object)
            .ok_or_else(|| bad("no apps table"))?;
        if raw.get("version").is_some_and(|v| *v != json!(1)) {
            return Err(bad("unsupported app-notes version"));
        }
        // The file can be edited by hand: keep only what the caps allow.
        let mut out: Notes = vec![];
        for (name, lines) in apps {
            let (Some(lines), Ok(name)) = (lines.as_array(), check_app(name)) else {
                continue;
            };
            let kept: Vec<String> = lines
                .iter()
                .filter_map(|l| check_line(l.as_str()?).ok())
                .take(MAX_LINES)
                .collect();
            if out.len() < MAX_APPS && !kept.is_empty() {
                out.push((name, kept));
            }
        }
        Ok(out)
    }

    /// (stored app name, its notes). A broken file means no notes, not a
    /// failed task.
    pub fn for_app(&self, name: &str) -> Option<(String, Vec<String>)> {
        let key = app_key(name);
        if key.is_empty() {
            return None;
        }
        self.all().ok()?.into_iter().find(|(app, _)| app_key(app) == key)
    }

    /// Atomic: a reader never sees half a file.
    fn write(&self, notes: &Notes) -> Result<(), String> {
        if notes.is_empty() {
            return self.clear();
        }
        let apps: Map<String, Value> = notes.iter().map(|(a, l)| (a.clone(), json!(l))).collect();
        let text = serde_json::to_string_pretty(&json!({"version": 1, "apps": apps})).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension(format!("{}.tmp", std::process::id()));
        let save = || -> io::Result<()> {
            if let Some(dir) = self.path.parent() {
                fs::create_dir_all(dir)?;
            }
            let mut open = fs::OpenOptions::new();
            open.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
            open.open(&tmp)?.write_all(text.as_bytes())?;
            fs::rename(&tmp, &self.path)
        };
        save().map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("cannot write {}: {e}", self.path.display())
        })
    }

    /// Append one note; returns the app's stored name and its notes.
    pub fn add(&self, app: &str, line: &str) -> Result<(String, Vec<String>), String> {
        let (app, line) = (check_app(app)?, check_line(line)?);
        let mut notes = self.all()?;
        let i = match notes.iter().position(|(a, _)| app_key(a) == app_key(&app)) {
            Some(i) => i,
            None if notes.len() >= MAX_APPS => {
                return Err(format!("notes are kept for at most {MAX_APPS} apps; remove one first"));
            }
            None => {
                notes.push((app, vec![]));
                notes.len() - 1
            }
        };
        let (stored, lines) = &mut notes[i];
        if lines.contains(&line) {
            return Err(format!("{stored} already has that note"));
        }
        if lines.len() >= MAX_LINES {
            return Err(format!("{stored} already has {MAX_LINES} notes; remove some first"));
        }
        lines.push(line);
        self.write(&notes)?;
        Ok(notes.swap_remove(i))
    }

    /// Forget every note for `app`; its stored name, or None when it had none.
    pub fn remove(&self, app: &str) -> Result<Option<String>, String> {
        let mut notes = self.all()?;
        let key = app_key(app);
        let Some(i) = notes.iter().position(|(a, _)| !key.is_empty() && app_key(a) == key) else {
            return Ok(None);
        };
        let (stored, _) = notes.remove(i);
        self.write(&notes)?;
        Ok(Some(stored))
    }

    pub fn clear(&self) -> Result<(), String> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("cannot delete {}: {e}", self.path.display())),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_kept_per_app() {
        let dir = std::env::temp_dir().join(format!("freefall-notes-{}", std::process::id()));
        let n = AppNotes::in_data_dir(&dir);
        assert_eq!(n.for_app("Mail"), None);
        n.add("Mail", " sign with Sam ").unwrap();
        assert_eq!(n.add("mail.app", "be brief").unwrap().1.len(), 2);
        assert!(n.add("Mail", "be brief").unwrap_err().contains("already has"));
        assert_eq!(n.for_app("MAIL.APP").unwrap().0, "Mail");
        assert_eq!(n.for_app("Mailspring"), None);
        assert_eq!(n.remove("mail").unwrap().as_deref(), Some("Mail"));
        assert!(!dir.join(FILE_NAME).exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
