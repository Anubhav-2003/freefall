//! Planned events to macOS event operations, and what the agent holds. The
//! OS side ([`Sink`]) creates and posts one CGEvent per operation.

use std::collections::HashMap;

use freefall_client_core::backend::Input;
use freefall_client_core::lines::Button;
use freefall_client_core::plan::{Held, PlannedEvent, mouse_button};
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;

use crate::keys::{self, Stroke};

/// Where an operation goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The HID stream (drive mode): moves the real pointer.
    Hid,
    /// One process: the real pointer does not move.
    Pid(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Move {
        x: f64,
        y: f64,
    },
    Drag {
        x: f64,
        y: f64,
        button: Button,
    },
    Button {
        x: Option<(f64, f64)>,
        button: Button,
        down: bool,
        clicks: i64,
    },
    Scroll {
        at: Option<(f64, f64)>,
        dx: i32,
        dy: i32,
    },
    Key {
        code: u16,
        down: bool,
    },
    Text(Vec<u16>),
    Sleep(u64),
}

/// The OS side of input.
pub trait Sink {
    /// The keyboard layout in use now (empty: ANSI).
    fn layout(&mut self) -> HashMap<String, Stroke>;
    /// Post one operation with these modifier flags, tagged as the agent's.
    fn post(&mut self, op: &Op, flags: u64, route: Route) -> Result<(), String>;
    /// Modifier flags physically down now.
    fn user_flags(&mut self) -> u64;
    fn process_alive(&mut self, target: TargetBinding) -> bool;
    /// Whether the target owns the frontmost normal window.
    fn is_front(&mut self, pid: u32) -> bool;
    /// Whether the window on top at this point is the target's.
    fn point_on_target(&mut self, pid: u32, x: f64, y: f64) -> bool;
}

pub const USER_MODIFIER: &str = "bad_command: the user holds a modifier key";
const DRAG_STEPS: u32 = 8;

pub struct MacInput<S: Sink> {
    pub sink: S,
    held: Held,
    /// Codes the held keys went down with, so a layout switch releases the same key.
    down_codes: HashMap<String, Stroke>,
    pointer: Option<(f64, f64)>,
    last_route: Route,
    /// Where keys went (Private Drive sends them to the app, not the HID stream).
    key_route: Route,
}

impl<S: Sink> MacInput<S> {
    pub fn new(sink: S) -> Self {
        MacInput {
            sink,
            held: Held::default(),
            down_codes: HashMap::new(),
            pointer: None,
            last_route: Route::Hid,
            key_route: Route::Hid,
        }
    }

    fn button_held(&self) -> Option<Button> {
        self.held.names().iter().find_map(|n| mouse_button(n))
    }

    /// Check the whole batch before anything is sent.
    fn check(
        &mut self,
        events: &[PlannedEvent],
        layout: &HashMap<String, Stroke>,
        app_only: bool,
    ) -> Result<(), String> {
        let mut down: Vec<String> = self.held.keys().to_vec();
        for e in events {
            match e {
                PlannedEvent::KeyDown { key } => {
                    keys::stroke(key, layout)?;
                    down.push(key.clone());
                    if let Some(why) = keys::refused_chord(&down, app_only) {
                        return Err(why.into());
                    }
                }
                PlannedEvent::KeyUp { key } => down.retain(|k| k != key),
                PlannedEvent::Unicode { .. } if keys::flags_for(&down) & (keys::CMD | keys::CONTROL) != 0 => {
                    return Err(keys::MODIFIED_TYPE_REFUSED.into());
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// One planned event: post its operations, then record what is held.
    fn send(
        &mut self,
        event: &PlannedEvent,
        layout: &HashMap<String, Stroke>,
        clicks: &mut i64,
        pointer_route: Route,
        key_route: Route,
    ) -> Result<(), String> {
        let flags = keys::flags_for(self.held.keys());
        match event {
            PlannedEvent::MouseMove { x, y } => {
                *clicks = 0;
                match (self.button_held(), self.pointer) {
                    (Some(button), Some((fx, fy))) if (fx - x).abs() + (fy - y).abs() > 1.0 => {
                        // Apps need to see a drag travel, not jump.
                        self.sink.post(&Op::Sleep(50), flags, pointer_route)?;
                        for i in 1..=DRAG_STEPS {
                            let t = f64::from(i) / f64::from(DRAG_STEPS);
                            let op = Op::Drag {
                                x: fx + (x - fx) * t,
                                y: fy + (y - fy) * t,
                                button,
                            };
                            self.sink.post(&op, flags, pointer_route)?;
                            self.sink.post(&Op::Sleep(12), flags, pointer_route)?;
                        }
                    }
                    (Some(button), _) => self
                        .sink
                        .post(&Op::Drag { x: *x, y: *y, button }, flags, pointer_route)?,
                    (None, _) => self.sink.post(&Op::Move { x: *x, y: *y }, flags, pointer_route)?,
                }
                self.pointer = Some((*x, *y));
            }
            PlannedEvent::MouseDown { button } | PlannedEvent::MouseUp { button } => {
                let down = matches!(event, PlannedEvent::MouseDown { .. });
                if down {
                    *clicks += 1;
                }
                let op = Op::Button {
                    x: self.pointer,
                    button: *button,
                    down,
                    clicks: (*clicks).max(1),
                };
                self.sink.post(&op, flags, pointer_route)?;
            }
            PlannedEvent::Scroll { dx, dy } => {
                let clamp = |v: i64| v.clamp(-1000, 1000) as i32;
                let op = Op::Scroll {
                    at: self.pointer,
                    dx: clamp(*dx),
                    dy: clamp(*dy),
                };
                self.sink.post(&op, flags, pointer_route)?;
            }
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                let down = matches!(event, PlannedEvent::KeyDown { .. });
                let stroke = match self.down_codes.get(key) {
                    Some(s) => *s,
                    None => keys::stroke(key, layout)?,
                };
                let own = keys::modifier_flag(key).unwrap_or(0);
                let flags = if down {
                    flags | own
                } else {
                    let rest: Vec<&String> = self.held.keys().iter().filter(|k| *k != key).collect();
                    keys::flags_for(&rest)
                };
                let op = Op::Key {
                    code: stroke.code,
                    down,
                };
                self.sink.post(&op, flags | stroke.flags, key_route)?;
                if down {
                    self.down_codes.insert(key.clone(), stroke);
                } else {
                    self.down_codes.remove(key);
                }
            }
            PlannedEvent::Unicode { text } => {
                for chunk in keys::unicode_chunks(text) {
                    if let Route::Pid(pid) = key_route
                        && pointer_route == Route::Hid
                        && !self.sink.is_front(pid)
                    {
                        return Err("target_changed: the shared app left the front while typing".into());
                    }
                    self.sink.post(&Op::Text(chunk), flags, key_route)?;
                }
            }
            PlannedEvent::Sleep { ms } => self.sink.post(&Op::Sleep(*ms), flags, pointer_route)?,
        }
        self.held.apply(event);
        Ok(())
    }

    fn release(&mut self, events: Vec<PlannedEvent>) -> Result<Vec<String>, String> {
        if self.held.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.held.names();
        let layout = HashMap::new(); // held keys keep their recorded codes
        let (mut clicks, mut first_err) = (1, None);
        for e in &events {
            if let Err(err) = self.send(e, &layout, &mut clicks, self.last_route, self.key_route) {
                first_err.get_or_insert(err);
            }
        }
        self.held.clear();
        self.down_codes.clear();
        first_err.map_or(Ok(names), Err)
    }
}

impl<S: Sink> Input for MacInput<S> {
    fn name(&self) -> &'static str {
        "cgevent"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        if let Some(t) = target
            && !self.sink.process_alive(t)
        {
            return Err("no_target_app".into());
        }
        let (route, keys_route, via) = match (mode, target) {
            (Mode::Background, Some(t)) => (Route::Pid(t.pid), Route::Pid(t.pid), "pid-events"),
            (Mode::Background, None) => return Err("no_target_app".into()),
            (Mode::Drive, Some(t)) => (Route::Hid, Route::Pid(t.pid), "hid-events"),
            (Mode::Drive, None) => (Route::Hid, Route::Hid, "hid-events"),
            (Mode::DryRun | Mode::Guide, _) => return Err("bad_command: this mode posts nothing".into()),
        };
        if mode == Mode::Drive && self.sink.user_flags() & !keys::flags_for(self.held.keys()) != 0 {
            return Err(USER_MODIFIER.into());
        }
        let layout = self.sink.layout();
        self.check(events, &layout, target.is_some())?;
        // Private Drive: clicks and keys may only reach the shared app.
        if mode == Mode::Drive
            && let Some(t) = target
        {
            let mut at = self.pointer;
            for e in events {
                match e {
                    PlannedEvent::MouseMove { x, y } => at = Some((*x, *y)),
                    PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. } => {
                        if !at.is_some_and(|(x, y)| self.sink.point_on_target(t.pid, x, y)) {
                            return Err("off_target_window".into());
                        }
                    }
                    PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. }
                        if !events.iter().any(|e| matches!(e, PlannedEvent::MouseDown { .. }))
                            && !self.sink.is_front(t.pid) =>
                    {
                        return Err(
                            "target_not_front: the shared app is not in front; keys would reach another app".into(),
                        );
                    }
                    _ => {}
                }
            }
        }
        (self.last_route, self.key_route) = (route, keys_route);
        let mut clicks = 0;
        for e in events {
            if let Err(err) = self.send(e, &layout, &mut clicks, route, keys_route) {
                let _ = self.let_go();
                return Err(err);
            }
        }
        Ok(via)
    }

    fn held(&self) -> Vec<String> {
        self.held.names()
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        let ups = self.held.release_events();
        self.release(ups)
    }

    fn let_go(&mut self) -> Result<Vec<String>, String> {
        let ups = self.held.let_go_events();
        self.release(ups)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        sent: Vec<(Op, u64, Route)>,
        user: u64,
        front: bool,
        fail_on_text: bool,
    }

    impl Sink for Fake {
        fn layout(&mut self) -> HashMap<String, Stroke> {
            HashMap::new()
        }
        fn post(&mut self, op: &Op, flags: u64, route: Route) -> Result<(), String> {
            if self.fail_on_text && matches!(op, Op::Text(_)) {
                return Err("boom".into());
            }
            self.sent.push((op.clone(), flags, route));
            Ok(())
        }
        fn user_flags(&mut self) -> u64 {
            self.user
        }
        fn process_alive(&mut self, t: TargetBinding) -> bool {
            t.start_time == 1
        }
        fn is_front(&mut self, _pid: u32) -> bool {
            self.front
        }
        fn point_on_target(&mut self, _pid: u32, x: f64, _y: f64) -> bool {
            x < 100.0
        }
    }

    const APP: TargetBinding = TargetBinding { pid: 7, start_time: 1 };

    fn key(k: &str, down: bool) -> PlannedEvent {
        if down {
            PlannedEvent::KeyDown { key: k.into() }
        } else {
            PlannedEvent::KeyUp { key: k.into() }
        }
    }

    #[test]
    fn chords_carry_flags_and_background_goes_to_the_pid() {
        let mut i = MacInput::new(Fake::default());
        let ev = [key("cmd", true), key("a", true), key("a", false), key("cmd", false)];
        assert_eq!(i.post(&ev, Mode::Background, Some(APP)), Ok("pid-events"));
        let flags: Vec<u64> = i.sink.sent.iter().map(|s| s.1).collect();
        assert_eq!(flags, [keys::CMD, keys::CMD, keys::CMD, 0]);
        assert!(i.sink.sent.iter().all(|s| s.2 == Route::Pid(7)));
        assert!(i.held().is_empty());
        assert_eq!(i.post(&ev, Mode::Background, None), Err("no_target_app".into()));
        let dead = TargetBinding { pid: 7, start_time: 2 };
        assert_eq!(i.post(&ev, Mode::Background, Some(dead)), Err("no_target_app".into()));
        assert!(i.post(&ev, Mode::DryRun, None).is_err());
    }

    #[test]
    fn a_held_button_drags_and_a_stop_returns_it() {
        let mut i = MacInput::new(Fake::default());
        let b = Button::Left;
        let ev = [
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::MouseDown { button: b },
            PlannedEvent::MouseMove { x: 50.0, y: 10.0 },
        ];
        assert_eq!(i.post(&ev, Mode::Drive, None), Ok("hid-events"));
        assert_eq!(i.sink.sent.iter().filter(|s| matches!(s.0, Op::Drag { .. })).count(), 8);
        assert_eq!(i.held(), ["mouse_left"]);
        i.sink.sent.clear();
        assert_eq!(i.let_go(), Ok(vec!["mouse_left".to_string()]));
        let last = &i.sink.sent.last().unwrap().0;
        assert_eq!(
            *last,
            Op::Button {
                x: Some((10.0, 10.0)),
                button: b,
                down: false,
                clicks: 1
            }
        );
        assert!(i.held().is_empty());
    }

    #[test]
    fn double_clicks_count_up() {
        let mut i = MacInput::new(Fake::default());
        let b = Button::Left;
        let click = [
            PlannedEvent::MouseDown { button: b },
            PlannedEvent::MouseUp { button: b },
        ];
        let ev: Vec<_> = [PlannedEvent::MouseMove { x: 1.0, y: 1.0 }]
            .into_iter()
            .chain(click.clone())
            .chain(click)
            .collect();
        i.post(&ev, Mode::Drive, None).unwrap();
        let counts: Vec<i64> = i
            .sink
            .sent
            .iter()
            .filter_map(|s| match s.0 {
                Op::Button { clicks, .. } => Some(clicks),
                _ => None,
            })
            .collect();
        assert_eq!(counts, [1, 1, 2, 2]);
    }

    #[test]
    fn refusals_happen_before_anything_is_posted() {
        let mut i = MacInput::new(Fake {
            user: keys::SHIFT,
            ..Default::default()
        });
        let text = [PlannedEvent::Unicode { text: "x".into() }];
        assert_eq!(i.post(&text, Mode::Drive, None), Err(USER_MODIFIER.into()));
        // The agent's own held Shift does not count.
        i.sink.user = 0;
        i.post(&[key("shift", true)], Mode::Drive, None).unwrap();
        i.sink.user = keys::SHIFT;
        assert!(i.post(&text, Mode::Drive, None).is_ok());
        i.sink.user = 0;
        i.release_all().unwrap();
        i.sink.sent.clear();
        let quit = [key("control", true), key("cmd", true), key("q", true)];
        assert_eq!(
            i.post(&quit, Mode::Drive, None),
            Err(keys::SESSION_CHORD_REFUSED.into())
        );
        let typed = [key("cmd", true), text[0].clone()];
        assert_eq!(
            i.post(&typed, Mode::Drive, None),
            Err(keys::MODIFIED_TYPE_REFUSED.into())
        );
        let click = [
            PlannedEvent::MouseMove { x: 500.0, y: 1.0 },
            PlannedEvent::MouseDown { button: Button::Left },
        ];
        assert_eq!(i.post(&click, Mode::Drive, Some(APP)), Err("off_target_window".into()));
        assert!(
            i.post(&text, Mode::Drive, Some(APP))
                .unwrap_err()
                .starts_with("target_not_front")
        );
        assert!(i.sink.sent.is_empty());
    }

    #[test]
    fn a_failed_post_lets_go() {
        let mut i = MacInput::new(Fake {
            fail_on_text: true,
            ..Default::default()
        });
        let ev = [key("shift", true), PlannedEvent::Unicode { text: "x".into() }];
        assert_eq!(i.post(&ev, Mode::Drive, None), Err("boom".into()));
        assert!(i.held().is_empty());
        assert!(matches!(i.sink.sent.last().unwrap().0, Op::Key { down: false, .. }));
    }
}
