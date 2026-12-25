//! Scenarios from the Python tests that drive the planner loop, on the native
//! engine and gate: order, refusals, stops, repeats, sends and the done check.

mod common;

use std::cell::Cell;
use std::rc::Rc;

use common::*;
use freefall_brain_api::ProviderError;
use freefall_engine::*;
use freefall_gate::Platform;
use serde_json::json;

fn drive(replies: Vec<Vec<Step>>) -> World {
    World::new(config(Mode::Drive), replies)
}
fn background(replies: Vec<Vec<Step>>) -> World {
    World::new(config(Mode::Background), replies)
}
fn send_button() -> serde_json::Value {
    json!([
        {"n": 1, "role": "AXTextField", "title": "Message", "x": 10, "y": 10, "w": 200, "h": 30},
        {"n": 2, "role": "AXButton", "title": "Send", "x": 300, "y": 10, "w": 60, "h": 30},
        {"n": 3, "role": "AXButton", "title": "Bold", "x": 400, "y": 10, "w": 60, "h": 30},
    ])
}

// ------------------------------------------------------------------ order

#[test]
fn a_line_runs_while_the_model_still_writes() {
    play(async {
        let w = drive(vec![vec![
            Text("move 10 10\nmo"),
            Ms(700),
            Text("ve 20 20\n"),
            Ms(700),
            Text("done \"ok\""),
        ]]);
        let r = w.engine.run("look").await;
        assert_eq!((r.status, r.summary.as_str(), r.commands), (Status::Done, "ok", 3));
        let ran = w.client.ran.borrow();
        assert!(ran[0].0 < 0.05 && (0.7..0.75).contains(&ran[1].0), "{ran:?}");
    });
}

#[test]
fn risk_checks_overlap_and_lines_stay_in_order() {
    play(async {
        let w = drive(vec![vec![Text(
            "click 10 10\nclick 20 20\nmove 5 5\nclick 30 30\ndone",
        )]]);
        w.judges.ms.set(400);
        w.engine.run("open the three pages").await;
        assert_eq!(
            w.client.lines()[..4],
            ["click 10 10", "click 20 20", "move 5 5", "click 30 30"]
        );
        let asked = w.judges.asked.borrow();
        let risks: Vec<f64> = asked.iter().filter(|a| a.1 == "risk").map(|a| a.0).collect();
        assert_eq!(risks.len(), 3);
        assert!(risks.iter().all(|t| *t < 0.01), "all at once: {risks:?}");
    });
}

#[test]
fn nothing_after_done_or_a_rejected_line_runs() {
    play(async {
        let w = drive(vec![vec![Text("move 1 1\ndone \"yes\"\nmove 2 2\n")]]);
        assert_eq!(w.engine.run("t").await.status, Status::Done);
        assert_eq!(w.client.lines(), ["move 1 1", "done \"yes\""]);

        let w = drive(vec![
            vec![Text("move 1 1\nclick 5000 5000\npress return\n")],
            vec![Text("done")],
        ]);
        w.engine.run("t").await;
        assert_eq!(w.client.lines(), ["move 1 1", "done"]);
        let c = w.context(1);
        assert!(c.contains("rejected 'click 5000 5000': "), "{c}");
        assert!(
            c.contains(
                "The 1 line(s) after the rejected line did not run: 'press return'. Look at the new screenshot and \
                 plan from there."
            ),
            "{c}"
        );
    });
}

#[test]
fn a_line_cut_at_the_token_limit_never_runs() {
    play(async {
        let w = drive(vec![vec![Text("move 1 1\nclick 640 3"), Truncated], vec![Text("done")]]);
        w.engine.run("t").await;
        assert_eq!(w.client.lines(), ["move 1 1", "done"]);
        assert!(w.context(1).contains("so its last line 'click 640 3' did not run."));
    });
}

#[test]
fn a_repeated_or_restarted_stream_runs_each_line_once() {
    play(async {
        let w = drive(vec![vec![
            Raw("move 1 1\n", 0, 0),
            Raw("move 1 1\n", 0, 0),
            Raw("move 1 1\nmove 2 2\n", 0, 1),
            Raw("done", 18, 1),
        ]]);
        w.engine.run("t").await;
        assert_eq!(w.client.lines(), ["move 1 1", "move 2 2", "done"]);

        let w = drive(vec![
            vec![Raw("move 1 1\n", 0, 0), Ms(5), Raw("move 9 9\ndone\n", 0, 1)],
            vec![Text("done")],
        ]);
        w.engine.run("t").await;
        assert_eq!(w.client.lines(), ["move 1 1", "done"]);
        assert!(w.context(1).contains("Your reply started over with different lines"));
    });
}

// ------------------------------------------------------ stops and interrupts

#[test]
fn a_stop_closes_the_model_stream_at_once() {
    play(async {
        let w = drive(vec![vec![Text("move 1 1\n"), Hang]]);
        let run = w.engine.run("t");
        let stop = async {
            w.at(300).await;
            w.engine.stop("Esc twice");
        };
        let (r, ()) = tokio::join!(run, stop);
        tokio::task::yield_now().await;
        assert_eq!((r.status, r.summary.as_str()), (Status::Stopped, "Esc twice"));
        assert_eq!(*w.planner.closed.lock().unwrap(), 1);
        assert!(w.client.clock.now() < 0.35 && w.client.released.get() > 0);
    });
}

#[test]
fn a_stop_while_the_user_is_asked_sends_nothing() {
    play(async {
        let w = drive(vec![vec![Text("press cmd+return\nmove 1 1\ndone")]]);
        w.user_says(|_| None);
        let stop = async {
            w.at(500).await;
            w.engine.stop("Esc twice");
        };
        let (r, ()) = tokio::join!(w.engine.run("t"), stop);
        assert_eq!(r.status, Status::Stopped);
        assert_eq!(w.questions.borrow().len(), 1);
        assert_eq!(w.client.lines(), Vec::<String>::new());
        assert!(w.engine.confirmed()[0].contains("(skipped: interrupted)"));
    });
}

#[test]
fn a_takeover_drops_the_rest_of_the_turn_and_looks_again() {
    play(async {
        let w = drive(vec![
            vec![Text("move 1 1\nmove 2 2\nmove 3 3\n"), Hang],
            vec![Text("done")],
        ]);
        w.client.ms.set(200);
        let user = async {
            w.at(100).await;
            w.engine.interrupt("user mouse");
        };
        let (r, ()) = tokio::join!(w.engine.run("t"), user);
        assert_eq!((r.status, r.turns), (Status::Done, 2));
        assert_eq!(w.client.lines(), ["move 1 1", "done"]);
        assert_eq!(*w.planner.closed.lock().unwrap(), 1);
        assert!(
            w.context(1)
                .contains("The user interrupted; re-check the screen before acting.")
        );
    });
}

#[test]
fn a_takeover_on_the_last_turn_ends_the_run_as_stopped() {
    play(async {
        let mut cfg = config(Mode::Drive);
        cfg.max_turns = 1;
        let w = World::new(cfg, vec![vec![Text("move 1 1\n"), Hang]]);
        let user = async {
            w.at(100).await;
            w.engine.interrupt("user mouse");
        };
        let (r, ()) = tokio::join!(w.engine.run("t"), user);
        assert_eq!((r.status, r.summary.as_str()), (Status::Stopped, "the user took over"));
    });
}

#[test]
fn a_held_button_goes_back_where_it_went_down() {
    play(async {
        let w = drive(vec![vec![Text("move 100 100\nhold mouse\nmove 500 500\n"), Hang]]);
        let stop = async {
            w.at(300).await;
            w.engine.stop("Esc twice");
        };
        tokio::join!(w.engine.run("draw a line"), stop);
        assert_eq!(w.client.lines()[2..], ["move 500 500", "move 100 100", "release mouse"]);
        assert!(w.gate.held.borrow().is_empty());
    });
}

#[test]
fn a_stalled_move_back_still_posts_the_release() {
    play(async {
        let w = drive(vec![vec![Text("move 100 100\nhold mouse\nmove 500 500\n"), Hang]]);
        let stop = async {
            w.at(300).await;
            w.client.ms.set(60_000);
            w.engine.stop("Esc twice");
        };
        tokio::join!(w.engine.run("draw a line"), stop);
        assert_eq!(w.client.lines().last().unwrap(), "move 100 100");
        assert_eq!(w.client.posted_releases.get(), 1);
        assert!(w.client.clock.now() < 4.0);
    });
}

#[test]
fn a_dropped_run_lets_go_and_closes_the_stream() {
    play(async {
        let w = drive(vec![vec![Text("move 1 1\n"), Hang]]);
        tokio::select! {
            _ = w.engine.run("t") => panic!("it hangs"),
            _ = w.at(100) => {}
        }
        tokio::task::yield_now().await;
        assert_eq!((w.client.released.get(), *w.planner.closed.lock().unwrap()), (1, 1));
    });
}

// ----------------------------------------------------------------- refusals

#[test]
fn background_refuses_a_system_shortcut_built_with_held_keys() {
    play(async {
        let w = background(vec![
            vec![Text("hold cmd\npress space\ntype \"Notes\"\npress return\ndone")],
            vec![Text("say \"which app?\"")],
        ]);
        let r = w.engine.run("open the notes app").await;
        assert_eq!(r.status, Status::Asked);
        assert_eq!(w.client.lines(), ["hold cmd", "release cmd", "say \"which app?\""]);
        assert!(w.gate.held.borrow().is_empty());
        let c = w.context(1);
        assert!(
            c.contains("press space refused: in Background mode keys reach only the app in front"),
            "{c}"
        );
        assert!(c.contains("To launch or switch to an app write open \"App Name\"."));
        assert!(c.contains("press return (skipped: an earlier line was refused)"), "{c}");
    });
}

#[test]
fn a_run_whose_every_line_is_refused_is_stuck() {
    play(async {
        let mut cfg = config(Mode::Background);
        cfg.platform = Platform::Windows;
        let w = World::new(cfg, vec![vec![Text("press win+r\n")]]);
        let r = w.engine.run("t").await;
        assert_eq!((r.status, w.turns()), (Status::Stuck, 3));
        assert_eq!(
            r.error.unwrap(),
            "every line was refused in 3 turns in a row, so nothing ran"
        );
        assert!(w.client.lines().is_empty());
    });
}

#[test]
fn private_drive_refuses_a_screenshot_chord() {
    play(async {
        let mut cfg = config(Mode::Drive);
        cfg.target_app = Some("Notes".into());
        cfg.private_capture = true;
        let w = World::new(cfg, vec![vec![Text("press cmd+shift+4\n")], vec![Text("done")]]);
        w.engine.run("t").await;
        assert_eq!(w.client.lines(), ["done"]);
        assert!(w.context(1).contains("in Private mode keys go only to the shared app"));
    });
}

#[test]
fn guide_never_acts() {
    play(async {
        let w = World::new(
            config(Mode::Guide),
            vec![
                vec![Text("click 5 5\n")],
                vec![Text("point 5 5 \"here\"\nsay \"Press it.\"\n")],
            ],
        );
        let r = w.engine.run("where is it").await;
        assert_eq!((r.status, r.summary.as_str(), r.turns), (Status::Done, "Press it.", 2));
        assert_eq!(w.client.lines(), ["point 5 5 \"here\"", "say \"Press it.\""]);
        assert!(w.context(1).contains("click 5 5 refused: Guide mode never acts."));
    });
}

#[test]
fn a_client_refusal_is_explained_in_background_and_stops_drive() {
    play(async {
        for (mode, status, turns) in [(Mode::Background, Status::Done, 2), (Mode::Drive, Status::Stopped, 1)] {
            let w = World::new(
                config(mode),
                vec![vec![Text("open \"Nope\"\ntype \"hi\"\ndone")], vec![Text("done")]],
            );
            w.answer(|l| {
                if l.starts_with("open") {
                    ExecResult::failed("open_not_found: Nope")
                } else {
                    ExecResult::ok()
                }
            });
            let r = w.engine.run("t").await;
            assert_eq!((r.status, w.turns()), (status, turns), "{mode:?}");
            assert!(!w.client.lines().contains(&"type \"hi\"".to_string()));
            if turns == 2 {
                let c = w.context(1);
                assert!(
                    c.contains("open \"Nope\" did not run (open_not_found): no app or folder has that name"),
                    "{c}"
                );
                assert!(c.contains("Your last line was rejected and did not run;"));
            } else {
                assert_eq!(r.summary, "command failed or denied");
            }
        }
    });
}

#[test]
fn a_line_without_an_answer_may_have_run() {
    play(async {
        let w = drive(vec![vec![Text("click 5 5\ndone")]]);
        w.answer(|_| ExecResult::failed(NO_ACKNOWLEDGEMENT));
        let r = w.engine.run("t").await;
        assert_eq!(r.status, Status::Stopped);
        assert_eq!(
            w.engine.confirmed()[0],
            "click 5 5 (sent, no acknowledgement: it may have run)"
        );
        assert_eq!(w.client.lines(), ["click 5 5"]);
    });
}

#[test]
fn a_stale_target_waits_for_a_fresh_frame() {
    play(async {
        let w = drive(vec![vec![Text("click 5 5\n")], vec![Text("done")]]);
        w.answer(|l| {
            if l.starts_with("click") {
                ExecResult::not_sent(STALE_TARGET)
            } else {
                ExecResult::ok()
            }
        });
        let show = async {
            w.at(900).await;
            w.client.show();
        };
        let (r, ()) = tokio::join!(w.engine.run("t"), show);
        assert_eq!((r.status, r.turns), (Status::Done, 2));
        assert!(w.context(1).contains("captured at t=0.90s"), "{}", w.context(1));

        let w = drive(vec![vec![Text("click 5 5\n")]]);
        w.answer(|_| ExecResult::not_sent(STALE_TARGET));
        assert_eq!(w.engine.run("t").await.summary, "no fresh frame");
    });
}

// --------------------------------------------------------- the user's answer

#[test]
fn a_declined_line_stops_the_run() {
    play(async {
        let w = drive(vec![vec![Text("press cmd+return\nmove 1 1\ndone")]]);
        let r = w.engine.run("t").await;
        assert_eq!(
            (r.status, r.summary.as_str()),
            (Status::Stopped, "command failed or denied")
        );
        assert!(w.client.lines().is_empty());
        assert!(w.engine.confirmed()[0].ends_with("(not confirmed))"));
    });
}

#[test]
fn a_password_field_the_client_finds_asks_and_is_never_logged() {
    play(async {
        let w = drive(vec![vec![Text("type \"hunter22\"\ndone")]]);
        let first = Cell::new(true);
        w.answer(move |l| {
            if l.starts_with("type") && first.replace(false) {
                ExecResult::not_sent("secure_field: the focused field is a password field")
            } else {
                ExecResult::ok()
            }
        });
        w.user_says(|_| Some(true));
        let r = w.engine.run("sign in").await;
        assert_eq!(r.status, Status::Done);
        assert_eq!(w.client.lines(), ["type \"hunter22\"", "type \"hunter22\"", "done"]);
        assert!(w.client.verdicts.borrow()[1].confirmed);
        assert!(
            w.questions.borrow()[0]
                .1
                .contains("password field, or could not be read")
        );
        let log = format!("{:?}", w.log.0.borrow());
        assert!(
            !log.contains("hunter22") && log.contains("[typed 8 chars: password]"),
            "{log}"
        );
    });
}

#[test]
fn a_failed_fast_path_is_checked_the_normal_way() {
    play(async {
        let w = drive(vec![vec![Text("press #1\ndone")]]);
        w.client.elements(send_button());
        let first = Cell::new(true);
        w.answer(move |_| {
            if first.replace(false) {
                ExecResult::failed("ax_focus_failed")
            } else {
                ExecResult::ok()
            }
        });
        assert_eq!(w.engine.run("focus the field").await.status, Status::Done);
        let v = w.client.verdicts.borrow();
        assert!(v[0].fast && !v[1].fast);
        assert_eq!(w.client.lines(), ["press #1", "press #1", "done"]);
    });
}

#[test]
fn a_retry_the_user_declines_is_not_sent() {
    play(async {
        let w = drive(vec![vec![Text("type \"swordfish9\"\npress return\ndone")]]);
        w.answer(|_| ExecResult::not_sent("secure_field: a password field"));
        let r = w.engine.run("sign in").await;
        assert_eq!(r.status, Status::Stopped);
        assert_eq!(w.client.lines(), ["type \"swordfish9\""]);
        assert!(!format!("{:?}", w.log.0.borrow()).contains("swordfish9"));
    });
}

// ------------------------------------------------------- repeats and resends

#[test]
fn a_third_copy_of_a_turn_that_changes_nothing_is_stuck() {
    play(async {
        let w = drive(vec![vec![Text("click 5 5\n")]]);
        w.client.moves.set(false);
        let r = w.engine.run("t").await;
        assert_eq!((r.status, r.turns), (Status::Stuck, 3));
        assert_eq!(
            r.error.unwrap(),
            "skipped a third attempt at the same actions: click 5 5"
        );
        assert_eq!(w.client.lines(), ["click 5 5", "click 5 5"]);
        assert!(
            w.context(1)
                .contains("No visible screen change after click 5 5. Verify the target position")
        );
        assert!(
            w.context(2)
                .contains("You wrote exactly the same actions as last turn: click 5 5.")
        );
    });
}

#[test]
fn the_same_click_that_moves_the_screen_is_progress() {
    play(async {
        let w = drive(vec![vec![Text("click 5 5\n")]]);
        let r = w.engine.run("t").await;
        assert_eq!((r.status, w.client.lines().len()), (Status::MaxTurns, 6));
    });
}

#[test]
fn a_message_is_never_sent_twice_without_a_yes() {
    play(async {
        let w = drive(vec![
            vec![Text("type #1 \"see you\"\npress #2\n")],
            vec![Text("press #2\ndone")],
        ]);
        w.client.elements(send_button());
        w.user_says({
            let n = Rc::new(Cell::new(0));
            move |_| {
                n.set(n.get() + 1);
                Some(n.get() == 1)
            }
        });
        let r = w.engine.run("send Ann a message: see you").await;
        let sent = w.client.lines().iter().filter(|l| *l == "press #2").count();
        assert_eq!(sent, 1, "{:?}", w.client.lines());
        assert_eq!(r.status, Status::Stopped);
        assert_eq!(r.summary, "not sent again: the user did not confirm a second send");
        let asked = w.questions.borrow();
        assert!(asked.last().unwrap().1.contains("sends again: "), "{asked:?}");
    });
}

#[test]
fn a_send_without_an_answer_counts_as_sent() {
    play(async {
        let earlier = drive(vec![vec![Text("type #1 \"see you\"\npress #2\n")]]);
        earlier.client.elements(send_button());
        earlier.user_says(|_| Some(true));
        earlier.answer(|l| {
            if l == "press #2" {
                ExecResult::failed(NO_ACKNOWLEDGEMENT)
            } else {
                ExecResult::ok()
            }
        });
        earlier.engine.run("message Ann: see you").await;

        let w = drive(vec![vec![Text("type #1 \"see you\"\npress #2\n")]]);
        w.client.elements(send_button());
        w.engine.carry_sends(&earlier.engine);
        w.engine.run("message Ann: see you").await;
        assert!(w.questions.borrow()[0].1.contains("sends again: "));
        assert!(!w.client.lines().contains(&"press #2".to_string()));
    });
}

#[test]
fn an_address_is_not_opened_twice() {
    play(async {
        let w = drive(vec![
            vec![Text("open \"https://example.com\"\n")],
            vec![Text("open \"https://EXAMPLE.com/\"\n")],
        ]);
        let r = w.engine.run("open example.com").await;
        assert_eq!((r.status, r.turns), (Status::Stuck, 3));
        assert_eq!(w.client.lines(), ["open \"https://example.com\""]);
        assert!(r.stuck_reason.starts_with("the page was already open"));
        assert!(w.context(2).contains("each open makes a new tab"));
    });
}

#[test]
fn one_reply_cannot_click_the_same_place_forever() {
    play(async {
        let mut reply = vec![];
        for _ in 0..12 {
            reply.extend([Text("click 5 5\n"), Ms(200)]);
        }
        let w = drive(vec![reply, vec![Text("done")]]);
        w.client.moves.set(false);
        w.engine.run("pick the text tool").await;
        assert_eq!(w.client.lines().iter().filter(|l| *l == "click 5 5").count(), 8);
        assert!(
            w.context(1)
                .contains("It ran 8 times in a row with no change on screen")
        );
    });
}

// --------------------------------------------------------------------- done

#[test]
fn a_done_the_verifier_refuses_gets_another_turn() {
    play(async {
        let w = drive(vec![
            vec![Text("click 5 5\ndone \"a\"")],
            vec![Text("click 6 6\ndone \"b\"")],
        ]);
        w.judge(|q, text| {
            Some(if q == "step_done" && text.contains("effect: a") {
                0.2
            } else {
                0.9
            })
        });
        w.user_says(|_| Some(true));
        let r = w.engine.run("t").await;
        assert_eq!(
            (r.status, r.summary.as_str(), r.verified_p),
            (Status::Done, "b", Some(0.9))
        );
        assert!(
            w.context(1)
                .contains("Verifier thinks the task is not done yet (p=0.20).")
        );
    });
}

#[test]
fn a_done_without_a_verdict_is_unverified_after_one_retry() {
    play(async {
        let w = drive(vec![vec![Text("done \"a\"")]]);
        w.judge(|_, _| None);
        let r = w.engine.run("t").await;
        assert_eq!(r.status, Status::Unverified);
        assert_eq!(r.error.unwrap(), "model said done but step_done returned no verdict");
        assert_eq!(w.judges.asked.borrow().len(), 2);
    });
}

#[test]
fn a_done_whose_click_changed_nothing_does_not_count() {
    play(async {
        let w = drive(vec![vec![Text("click 5 5\ndone \"a\"")], vec![Text("done \"b\"")]]);
        w.client.moves.set(false);
        assert_eq!(w.engine.run("t").await.summary, "b");
        assert!(
            w.context(1)
                .contains("You wrote done, but your last action changed nothing on screen")
        );
    });
}

#[test]
fn a_drawing_alone_does_not_do_an_action() {
    play(async {
        let w = drive(vec![vec![Text("circle 50 50 20\ndone \"Skipped the ad.\"")]]);
        let r = w.engine.run("skip the ad").await;
        assert_eq!(r.status, Status::Stuck);
        assert!(w.context(1).contains("You wrote done, but you only drew on the screen"));
        assert_eq!(w.engine_status("circle the skip button").await, Status::Done);
    });
}

impl World {
    async fn engine_status(&self, task: &str) -> Status {
        drive(vec![vec![Text("circle 50 50 20\ndone")]])
            .engine
            .run(task)
            .await
            .status
    }
}

#[test]
fn an_early_verdict_drops_the_overlapped_turn_unrun() {
    play(async {
        let mut cfg = config(Mode::Drive);
        cfg.early_done_threshold = Some(0.8);
        let w = World::new(cfg, vec![vec![Text("click 5 5\n")], vec![Text("click 6 6\n"), Hang]]);
        w.judge(|q, _| Some(if q == "step_done" { 0.95 } else { 0.0 }));
        w.judges.ms.set(300);
        let r = w.engine.run("t").await;
        assert_eq!((r.status, r.turns), (Status::Done, 1));
        assert_eq!(
            r.summary,
            "verified complete by step_done (p=0.95) without another planner turn"
        );
        assert_eq!((w.client.lines(), w.turns()), (vec!["click 5 5".to_string()], 2));
        tokio::task::yield_now().await;
        assert_eq!(*w.planner.closed.lock().unwrap(), 1);
    });
}

#[test]
fn a_loading_page_plans_the_turn_again() {
    play(async {
        let mut cfg = config(Mode::Drive);
        cfg.early_done_threshold = Some(0.8);
        let w = World::new(
            cfg,
            vec![vec![Text("click 5 5\n")], vec![Text("click 6 6\n")], vec![Text("done")]],
        );
        // The overlapped request goes out before the check answers.
        w.judges.ms.set(100);
        let asks = Cell::new(0);
        w.judge(move |q, text| {
            Some(match q {
                "step_done" if text.contains("everything the task asks for") => 0.1,
                "step_done" => 0.9,
                "page_loading" => {
                    asks.set(asks.get() + 1);
                    if asks.get() == 1 { 0.9 } else { 0.0 }
                }
                _ => 0.0,
            })
        });
        let r = w.engine.run("t").await;
        assert_eq!((r.status, r.turns), (Status::Done, 2));
        assert_eq!(w.client.lines(), ["click 5 5", "done"]);
        assert_eq!(w.context(1).lines().last(), w.context(2).lines().last());
    });
}

// ------------------------------------------------------- frames and the model

#[test]
fn held_frames_pause_the_run_and_then_end_it() {
    play(async {
        let w = drive(vec![vec![Text("done")]]);
        *w.client.held_frames.borrow_mut() = Some("a password field".into());
        let resume = async {
            w.at(4000).await;
            assert_eq!(w.turns(), 0);
            *w.client.held_frames.borrow_mut() = None;
            w.client.show();
        };
        let (r, ()) = tokio::join!(w.engine.run("t"), resume);
        assert_eq!(r.status, Status::Done);

        let w = drive(vec![vec![Text("done")]]);
        *w.client.held_frames.borrow_mut() = Some("a password field".into());
        let r = w.engine.run("t").await;
        assert_eq!((r.status, w.turns()), (Status::Error, 0));
        assert_eq!(r.error.unwrap(), "the app stopped sending the screen: a password field");
        assert!((30.0..31.0).contains(&w.client.clock.now()));
    });
}

#[test]
fn a_model_blip_plans_the_turn_once_more() {
    play(async {
        let busy = || {
            Fail(ProviderError {
                message: "HTTP 503 from host".into(),
                status: Some(503),
                retry_after: Some(2.0),
            })
        };
        let w = drive(vec![vec![Text("click 9999 1\n")], vec![busy()], vec![Text("done")]]);
        let r = w.engine.run("t").await;
        assert_eq!((r.status, r.turns), (Status::Done, 2));
        assert_eq!(w.context(1), w.context(2));
        assert!(w.client.clock.now() >= 2.0);

        let w = drive(vec![vec![busy()]]);
        let r = w.engine.run("t").await;
        assert_eq!(
            (r.status, w.turns(), r.failed_model.as_str()),
            (Status::Error, 2, "fake:script")
        );
        assert_eq!(
            r.error.unwrap(),
            "Try again in a minute or pick another model. (the model call failed after one retry: HTTP 503 from host)"
        );

        // A line already ran: never planned again.
        let w = drive(vec![vec![Text("move 1 1\n"), Ms(50), busy()]]);
        assert_eq!((w.engine.run("t").await.status, w.turns()), (Status::Error, 1));
    });
}

#[test]
fn a_changed_screen_replans_mid_stream() {
    play(async {
        let mut cfg = config(Mode::Drive);
        cfg.replan_check = None;
        let w = World::new(cfg, vec![vec![Ms(3000), Text("click 5 5\n")], vec![Text("done")]]);
        w.judge(|_, _| Some(0.9));
        let popup = async {
            w.at(500).await;
            w.client.show();
        };
        let (r, ()) = tokio::join!(w.engine.run("t"), popup);
        assert_eq!((r.status, w.client.lines()), (Status::Done, vec!["done".to_string()]));
        assert!(w.client.clock.now() < 1.0);
        let c = w.context(1);
        assert!(
            c.contains("The screen changed unexpectedly; re-plan from the new screenshot."),
            "{c}"
        );
        assert!(!c.contains("The user interrupted"));
    });
}

#[test]
fn a_run_ends_at_its_time_limit() {
    play(async {
        let mut cfg = config(Mode::Drive);
        cfg.max_seconds = 5.0;
        let w = World::new(cfg, vec![vec![Ms(3000), Text("scroll down\n")]]);
        assert_eq!(w.engine.run("t").await.status, Status::Timeout);
        assert_eq!(w.turns(), 2);
    });
}

// ------------------------------------------------------------ direct commands

#[test]
fn a_batch_runs_whole_or_not_at_all() {
    play(async {
        let lines = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let w = drive(vec![vec![Text("done")]]);
        let bad = w.engine.run_lines(&lines(&["move 1 1", "nonsense here"]), true).await;
        assert_eq!(bad.unwrap_err(), "invalid command batch");
        let many = w.engine.run_lines(&lines(&["move 1 1"; 13]), true).await;
        assert!(
            many.unwrap_err()
                .contains("13 lines; one act call takes at most 12 and none ran")
        );
        assert!(w.client.lines().is_empty());
        let ran = w
            .engine
            .run_lines(&lines(&["move 1 1", "press cmd+return", "move 2 2"]), true)
            .await;
        assert_eq!(ran.unwrap().len(), 2);
        assert_eq!(w.client.lines(), ["move 1 1"]);
        assert!(!w.gate.untasked.get());
    });
}
