//! Wording kept identical to the Python brain, so a backend sees one question.

use crate::{Kind, Question};

pub fn addressed_to_agent() -> Question {
    Question {
        name: "addressed_to_agent",
        kind: Kind::Predicate,
        instructions: "Is this transcript chunk a request or instruction addressed to the computer assistant (as opposed to background talk, a phone call, or the user talking to someone else)?",
        options: Vec::new(),
        levels: 0,
    }
}

pub fn step_done() -> Question {
    Question {
        name: "step_done",
        kind: Kind::Predicate,
        instructions: "Looking at the latest screenshot, has the expected effect described in the text happened?",
        options: Vec::new(),
        levels: 0,
    }
}

pub fn risk() -> Question {
    Question {
        name: "risk",
        kind: Kind::Score,
        instructions: "Is executing this computer action right now irreversible and high-risk? High only for: sending a message, email or post (pressing Send, or Return in a message box), deleting files or data, purchases and payments, entering a password or other credentials. Everything else is low, even when it changes something: opening, navigating, scrolling, typing into ordinary fields, editing a draft, saving, closing or quitting an app, dragging, copying, pasting.",
        options: Vec::new(),
        levels: 5,
    }
}

pub fn page_loading() -> Question {
    Question {
        name: "page_loading",
        kind: Kind::Predicate,
        instructions: "Is a page or app in the screenshot still loading? Yes: a spinner, a progress bar, a blank or half-drawn page, or grey placeholder blocks where content will appear. No: the page or window is fully drawn, even if it shows an error.",
        options: Vec::new(),
        levels: 0,
    }
}

pub fn sheet_opening() -> Question {
    Question {
        name: "sheet_opening",
        kind: Kind::Predicate,
        instructions: "Is a dialog, sheet, menu or popover in the screenshot caught partway through opening or closing? Yes: it is faded, cut off at an edge or drawn mid-slide. No: it is fully drawn, or none is on screen.",
        options: Vec::new(),
        levels: 0,
    }
}

pub fn agent_acting() -> Question {
    Question {
        name: "agent_acting",
        kind: Kind::Predicate,
        instructions: "Is an assistant or agent in the screenshot still writing its reply or still working? Yes: a typing indicator, a stop or cancel button next to a reply in progress, or a 'thinking' or 'working' label. No: its reply is finished, or no assistant is on screen.",
        options: Vec::new(),
        levels: 0,
    }
}

pub fn needs_replan() -> Question {
    Question {
        name: "needs_replan",
        kind: Kind::Predicate,
        instructions: "Given the latest screenshot and the plan in the text, is the plan stale (the screen changed in a way that makes the remaining steps wrong, e.g. a dialog, error, login wall or a different app appeared)?",
        options: Vec::new(),
        levels: 0,
    }
}
