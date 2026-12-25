//! `prefetch_risk`: the early answer counts only for the identical question
//! on the same frame, and unused ones are cancelled.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use freefall_brain_api::{Answer, BoxFuture, DecideError, Decider, Frame, Question};
use freefall_gate::{Action, Platform};
use freefall_lines::Command;
use freefall_safety::{Gate, GateConfig, Plan};

#[derive(Default)]
struct Counting {
    calls: Cell<u32>,
}

impl Decider for Counting {
    fn name(&self) -> &str {
        "counting"
    }
    fn decide<'a>(
        &'a self,
        _: &'a [Question],
        _: &'a str,
        _: &'a [Arc<Frame>],
    ) -> BoxFuture<'a, Result<Vec<Answer>, DecideError>> {
        self.calls.set(self.calls.get() + 1);
        let score = Some(f64::from(self.calls.get() - 1));
        Box::pin(async move {
            tokio::task::yield_now().await;
            Ok(vec![Answer {
                name: "risk".into(),
                score,
                ..Answer::default()
            }])
        })
    }
}

fn click() -> Command {
    let args = serde_json::json!({"x": 1, "y": 1});
    Command::new("click", args.as_object().unwrap().clone(), "click 1 1", 0)
}

#[test]
fn the_early_answer_needs_the_same_question_and_frame() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let decider = Rc::new(Counting::default());
        let cfg = GateConfig {
            platform: Platform::Macos,
            threshold: 0.6,
            timeout_s: 1.0,
            mode: "mutating".into(),
            levels: 5,
            live: false,
            confirmations: true,
            fast_path: true,
            ease: false,
            confirm: None,
        };
        let gate = Gate::new(cfg, Some(decider.clone() as Rc<dyn Decider>), Default::default());
        let plan = Plan::default();
        let frame = Arc::new(Frame::default());
        let other = Arc::new(Frame::default());

        // Same frame: the early call (score 0) answers, no second call.
        gate.prefetch_risk(&click(), Some(frame.clone()), "task", &plan);
        let v = gate.assess(&click(), Some(&frame), "task", &plan).await;
        assert_eq!((decider.calls.get(), v.risk, v.action), (1, Some(0.0), Action::Allow));

        // Another frame: asked again.
        gate.prefetch_risk(&click(), Some(frame.clone()), "task", &plan);
        tokio::task::yield_now().await;
        let v = gate.assess(&click(), Some(&other), "task", &plan).await;
        assert_eq!((decider.calls.get(), v.risk), (3, Some(0.5)));

        // Another question, then dropped: neither answers.
        gate.prefetch_risk(&click(), Some(frame.clone()), "task", &plan);
        gate.drop_prefetched();
        let v = gate.assess(&click(), Some(&frame), "task", &plan).await;
        assert_eq!(v.action, Action::Confirm);
        assert_eq!(decider.calls.get(), 4);

        // Assessments run at once on one thread.
        let click = click();
        let (a, b) = tokio::join!(
            gate.assess(&click, None, "a", &plan),
            gate.assess(&click, None, "b", &plan)
        );
        assert_eq!((a.action, b.action), (Action::Confirm, Action::Confirm));
    });
}
