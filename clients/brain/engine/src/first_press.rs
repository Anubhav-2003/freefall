//! The first press of a task, guessed while the planner writes its reply
//! (`freefall/brain/first_press.py`): the one pressable element whose name
//! shares the most words with the request. Only its risk question is asked
//! ahead; nothing runs differently.

use std::collections::BTreeSet;

use freefall_lines::commands::element_name;
use freefall_pycompat::text::lower;
use serde_json::Value;

use crate::cmd::role;
use crate::table::Table;

const MAX_CANDIDATES: usize = 24;
const PRESSABLE: &[&str] = &[
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXMenuItem",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXDisclosureTriangle",
    "AXTab",
    "AXCell",
    "AXRow",
    "button",
    "link",
    "tab",
    "menuitem",
    "cell",
    "row",
    "checkbox",
    "radio",
];
const STOP: &[&str] = &[
    "a", "an", "the", "to", "of", "in", "on", "for", "and", "or", "my", "this", "that", "it", "is", "be",
];

fn words(text: &str) -> BTreeSet<String> {
    lower(text)
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty() && !STOP.contains(w))
        .map(str::to_string)
        .collect()
}

/// None when no name shares a word with the request, or two share as many.
pub fn guess(task: &str, table: &Table) -> Option<i64> {
    let said = words(task);
    let mut best: Option<(usize, i64)> = None;
    let mut tied = false;
    let numbers = table.table.elements.iter().map(|(n, _)| *n);
    for (n, name) in numbers
        .zip(&table.screen)
        .filter(|(_, el)| PRESSABLE.contains(&role(el)) && el.get("enabled") != Some(&Value::Bool(false)))
        .map(|(n, el)| (n, element_name(el)))
        .filter(|(_, name)| !name.is_empty())
        .take(MAX_CANDIDATES)
    {
        let shared = words(&name).intersection(&said).count();
        match best {
            Some((b, _)) if shared < b => {}
            Some((b, _)) if shared == b => tied = true,
            _ => (best, tied) = (Some((shared, n)), false),
        }
    }
    best.filter(|(shared, _)| *shared > 0 && !tied).map(|(_, n)| n)
}
