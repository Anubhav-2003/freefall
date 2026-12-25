//! The task store (active, queued and done tasks and their notes) and task
//! lists: port of `freefall/tasks/`. In memory: the app's sessions use
//! `:memory:` too.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::LazyLock;

use freefall_pycompat::pattern::Flags;
use freefall_pycompat::re::{PyRe, group};
use freefall_pycompat::text::strip;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Active,
    Queued,
    Done,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Active => "active",
            TaskStatus::Queued => "queued",
            TaskStatus::Done => "done",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub title: String,
    pub status: TaskStatus,
}

#[derive(Default)]
pub struct TaskGraph {
    tasks: RefCell<Vec<Task>>,
    notes: RefCell<Vec<(Option<i64>, String)>>,
    /// One counter for every session of a brain, so an id is never reused.
    next_id: Rc<Cell<i64>>,
}

impl TaskGraph {
    /// Ids count on from `last_id`, shared by the sessions of one brain.
    pub fn with_ids(last_id: Rc<Cell<i64>>) -> TaskGraph {
        TaskGraph {
            next_id: last_id,
            ..TaskGraph::default()
        }
    }
    pub fn add(&self, title: &str, activate: bool) -> Task {
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let active = activate || self.active().is_none();
        if active {
            self.deactivate();
        }
        let task = Task {
            id,
            title: title.into(),
            status: if active { TaskStatus::Active } else { TaskStatus::Queued },
        };
        self.tasks.borrow_mut().push(task.clone());
        task
    }
    fn deactivate(&self) {
        for t in self.tasks.borrow_mut().iter_mut() {
            if t.status == TaskStatus::Active {
                t.status = TaskStatus::Queued;
            }
        }
    }
    fn set(&self, id: i64, status: TaskStatus) -> Option<Task> {
        let mut tasks = self.tasks.borrow_mut();
        let t = tasks.iter_mut().find(|t| t.id == id)?;
        t.status = status;
        Some(t.clone())
    }
    pub fn activate(&self, id: i64) -> Option<Task> {
        self.get(id)?;
        self.deactivate();
        self.set(id, TaskStatus::Active)
    }
    pub fn done(&self, id: i64) -> Option<Task> {
        self.set(id, TaskStatus::Done)
    }
    pub fn get(&self, id: i64) -> Option<Task> {
        self.tasks.borrow().iter().find(|t| t.id == id).cloned()
    }
    pub fn active(&self) -> Option<Task> {
        self.tasks
            .borrow()
            .iter()
            .find(|t| t.status == TaskStatus::Active)
            .cloned()
    }
    pub fn list(&self) -> Vec<Task> {
        self.tasks.borrow().clone()
    }
    /// To the active task.
    pub fn note(&self, text: &str) {
        self.note_for(self.active().map(|t| t.id), text);
    }
    pub fn note_for(&self, id: Option<i64>, text: &str) {
        self.notes.borrow_mut().push((id, text.into()));
    }
    /// The last 10 notes, of one task or of all.
    pub fn notes(&self, id: Option<i64>) -> Vec<String> {
        let notes = self.notes.borrow();
        let of: Vec<&String> = notes
            .iter()
            .filter(|(t, _)| id.is_none() || *t == id)
            .map(|(_, n)| n)
            .collect();
        of[of.len().saturating_sub(10)..]
            .iter()
            .map(|n| n.to_string())
            .collect()
    }
    pub fn summary(&self) -> String {
        let lines: Vec<String> = self
            .tasks
            .borrow()
            .iter()
            .filter(|t| t.status != TaskStatus::Done)
            .map(|t| format!("#{} [{}] {}", t.id, t.status.as_str(), t.title))
            .collect();
        if lines.is_empty() {
            "none".into()
        } else {
            lines.join("\n")
        }
    }
}

const MAX_ITEMS: usize = 20;

fn re(p: &str) -> PyRe {
    PyRe::new(
        p,
        Flags {
            ignore_case: true,
            ..Flags::default()
        },
    )
}
static ITEM: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"^\s*(?:\d{1,2}[.)]|[-*•])\s+(\S.*?)\s*$"));
static HEADING: LazyLock<PyRe> = LazyLock::new(|| {
    re(concat!(
        r"^\s*(?:please[,\s]+)?(?:(?:do|run)\s+(?:these|the following)(?:\s+(?:tasks|things))?",
        r"|(?:my\s+)?(?:tasks|to-?dos|todo list|to do list))",
        r"(?:\s+(?:in order|one (?:after|by) (?:another|one)|for me))?\s*:\s*$",
    ))
});
static KEEP_GOING: LazyLock<PyRe> = LazyLock::new(|| {
    re(concat!(
        r"^\s*(?:please[,\s]+)?(?:keep going|continue|carry on|go on|(?:do not|don'?t|never) stop)",
        r"(?:\s+even)?\s+(?:if|when|on|after)",
        r"(?:\s+(?:one|a task|any task|one of them|any of them|a step|any|anything|something|it))?",
        r"\s+(?:fails?|failed|errors?|failures?|goes wrong|is refused|gets refused|refusals?)[\s.!]*$",
    ))
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskList {
    pub items: Vec<String>,
    /// The list itself says to go on after a failed or refused task.
    pub keep_going: bool,
}

/// The tasks of a list request, or None when `text` is one task.
pub fn split(text: &str) -> Option<TaskList> {
    let mut items = vec![];
    let mut keep_going = false;
    let lines = text.split(['\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}']);
    for (i, line) in lines.filter(|l| !strip(l).is_empty()).enumerate() {
        if let Some(m) = ITEM.match_(line) {
            items.push(group(&m, 1).to_string());
        } else if KEEP_GOING.match_(line).is_some() {
            keep_going = true;
        } else if i != 0 || HEADING.match_(line).is_none() {
            return None;
        }
    }
    (2..=MAX_ITEMS)
        .contains(&items.len())
        .then_some(TaskList { items, keep_going })
}

/// How a task of a list ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// The user dismissed or finished it before it started.
    Skipped,
    Asked,
    Stopped,
    Failed,
}

/// The outcome for a run status ([`crate::Status::as_str`] or "skipped").
pub fn outcome(status: &str) -> Outcome {
    match status {
        "done" => Outcome::Ok,
        "skipped" => Outcome::Skipped,
        "asked" => Outcome::Asked,
        "stopped" => Outcome::Stopped,
        _ => Outcome::Failed,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListResult {
    pub ran: Vec<(String, Outcome)>,
    pub not_run: Vec<String>,
    /// Why the list ended early ("" = every task ran).
    pub why: String,
}

/// Run each task in order with `run_one(index, text)` (it returns the run
/// status). Ends early on a stop, a question for the user (unless
/// `answers(i)`: task i is a request the user typed while the list ran), or a
/// failure the list does not allow past.
pub async fn run_list(
    tasks: &TaskList,
    mut run_one: impl AsyncFnMut(usize, &str) -> String,
    stopped: impl Fn() -> bool,
    answers: impl Fn(usize) -> bool,
) -> ListResult {
    let mut out = ListResult::default();
    for (i, text) in tasks.items.iter().enumerate() {
        if stopped() {
            out.not_run = tasks.items[i..].to_vec();
            out.why = "stopped".into();
            break;
        }
        let result = outcome(&run_one(i, text).await);
        out.ran.push((text.clone(), result));
        let rest = &tasks.items[i + 1..];
        if rest.is_empty() {
            break;
        }
        let why = if result == Outcome::Stopped || stopped() {
            "stopped".into()
        } else if result == Outcome::Asked && !answers(i + 1) {
            format!("task {} asked you a question", i + 1)
        } else if result == Outcome::Failed && !tasks.keep_going {
            format!("task {} did not finish", i + 1)
        } else {
            continue;
        };
        out.not_run = rest.to_vec();
        out.why = why;
        break;
    }
    out
}

/// One plain line for the end of a list.
pub fn report(result: &ListResult, total: usize) -> String {
    let of = |keep: fn(Outcome) -> bool| -> Vec<&str> {
        result
            .ran
            .iter()
            .filter(|(_, o)| keep(*o))
            .map(|(t, _)| t.as_str())
            .collect()
    };
    let mut head = format!("task list: {} of {total} done", of(|o| o == Outcome::Ok).len());
    let dismissed = of(|o| o == Outcome::Skipped);
    if !dismissed.is_empty() {
        head += &format!("; dismissed: {}", dismissed.join("; "));
    }
    if result.not_run.is_empty() {
        let failed = of(|o| !matches!(o, Outcome::Ok | Outcome::Skipped));
        if !failed.is_empty() {
            head += &format!("; not finished: {}", failed.join("; "));
        }
        return head;
    }
    let rest = result.not_run.join("; ");
    if result.why == "stopped" {
        return format!("{head}; stopped, not started: {rest}");
    }
    let hint = if result.why.ends_with("question") {
        ""
    } else {
        " (add \"keep going if one fails\" to the list to go on)"
    };
    format!(
        "{head}; {}, so these did not start: {rest}. Run them again when ready{hint}",
        result.why
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_graph_keeps_one_active_task() {
        let g = TaskGraph::default();
        let (a, b) = (g.add("a", false), g.add("b", false));
        assert_eq!((a.status, b.status), (TaskStatus::Active, TaskStatus::Queued));
        g.note("for a");
        g.activate(b.id);
        g.note("for b");
        assert_eq!(g.summary(), "#1 [queued] a\n#2 [active] b");
        assert_eq!(g.notes(Some(1)), ["for a"]);
        g.done(b.id);
        assert!(g.active().is_none() && g.activate(9).is_none());
        assert_eq!(g.summary(), "#1 [queued] a");
    }

    #[test]
    fn only_a_plain_list_splits() {
        let l = split("Tasks:\n1. open Notes\n- open Mail \nkeep going if one fails").unwrap();
        assert_eq!(
            (l.items, l.keep_going),
            (vec!["open Notes".into(), "open Mail".into()], true)
        );
        for one in ["1. only", "Steps:\n1. a\n2. b", "1. a\n2. b\nthen stop", "open Notes"] {
            assert_eq!(split(one), None, "{one}");
        }
    }

    #[tokio::test]
    async fn a_failure_or_question_ends_the_list() {
        let list = |keep_going| TaskList {
            items: vec!["a".into(), "b".into(), "c".into()],
            keep_going,
        };
        let run = async |keep, statuses: [&str; 3]| {
            let l = list(keep);
            let r = run_list(&l, async |i, _| statuses[i].to_string(), || false, |_| false).await;
            report(&r, 3)
        };
        assert_eq!(run(false, ["done"; 3]).await, "task list: 3 of 3 done");
        assert_eq!(
            run(false, ["done", "timeout", "done"]).await,
            "task list: 1 of 3 done; task 2 did not finish, so these did not start: c. Run them again when ready \
             (add \"keep going if one fails\" to the list to go on)"
        );
        assert_eq!(
            run(true, ["done", "timeout", "done"]).await,
            "task list: 2 of 3 done; not finished: b"
        );
        assert_eq!(
            run(true, ["stopped", "done", "done"]).await,
            "task list: 0 of 3 done; stopped, not started: b; c"
        );
    }
}
