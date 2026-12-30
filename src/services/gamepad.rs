//! Gamepad input over `gilrs`: DualSense, DualShock 4 and Xbox pads.
//!
//! A thread of its own reads the pad about 30 times a second while the window
//! has the focus and a pad is connected. Without a pad it looks for one once a
//! second, and without the focus it sleeps until the window comes back. `gilrs`
//! polls on a thread of its own, so it only exists while a pad is being read.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gilrs::{Axis, Button, EventType};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

/// What a button means, whatever surface is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Move(Dir),
    /// Cross or A: Enter, select, play or pause.
    Select,
    /// Circle or B: Escape, back, close the panel.
    Back,
    /// L1 or LB: 10 seconds back, or the tab to the left.
    Previous,
    /// R1 or RB: 10 seconds on, or the tab to the right.
    Next,
    /// Square or X: the player's sound and subtitle panel.
    Panel,
    /// Triangle or Y: the search page.
    Search,
}

const READ: Duration = Duration::from_millis(33);
const LOOK: Duration = Duration::from_secs(1);
/// After `gilrs` starts: what is held by then was pressed for another window.
const SETTLE: Duration = Duration::from_millis(100);
/// A held direction repeats after this long, then at the second pace.
const HOLD: Duration = Duration::from_millis(420);
const REPEAT: Duration = Duration::from_millis(130);
/// The stick counts as pushed past the first value and as let go below the second.
const PUSHED: i32 = 18_000;
const LET_GO: i32 = 11_000;

const UP: u16 = 0x0001;
const DOWN: u16 = 0x0002;
const LEFT: u16 = 0x0004;
const RIGHT: u16 = 0x0008;
const BUTTONS: [(u16, Action); 6] = [
    (0x1000, Action::Select),
    (0x2000, Action::Back),
    (0x4000, Action::Panel),
    (0x8000, Action::Search),
    (0x0100, Action::Previous),
    (0x0200, Action::Next),
];

/// One reading of the pad, in XInput's numbers whatever pad it is.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reading {
    pub buttons: u16,
    pub stick: (i16, i16),
}

/// The bit of a button by its place on the pad, so Cross is A. 0: not used.
const fn bit(button: Button) -> u16 {
    match button {
        Button::DPadUp => UP,
        Button::DPadDown => DOWN,
        Button::DPadLeft => LEFT,
        Button::DPadRight => RIGHT,
        Button::South => 0x1000,
        Button::East => 0x2000,
        Button::West => 0x4000,
        Button::North => 0x8000,
        Button::LeftTrigger => 0x0100,
        Button::RightTrigger => 0x0200,
        _ => 0,
    }
}

impl Reading {
    /// Takes in one event. True when a button went down or came up.
    fn apply(&mut self, event: &EventType) -> bool {
        let before = self.buttons;
        match *event {
            EventType::ButtonPressed(b, _) => self.press(b, true),
            EventType::ButtonReleased(b, _) => self.press(b, false),
            EventType::AxisChanged(axis, v, _) => self.push(axis, v),
            _ => {}
        }
        self.buttons != before
    }

    const fn press(&mut self, button: Button, down: bool) {
        if down {
            self.buttons |= bit(button);
        } else {
            self.buttons &= !bit(button);
        }
    }

    /// Right and up are positive, as `gilrs` and XInput both have it.
    fn push(&mut self, axis: Axis, value: f32) {
        #[expect(clippy::cast_possible_truncation, reason = "clamped to the range of i16")]
        let value = (value.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
        match axis {
            Axis::LeftStickX => self.stick.0 = value,
            Axis::LeftStickY => self.stick.1 = value,
            _ => {}
        }
    }
}

/// Turns readings into actions: a button acts once per press, a direction repeats.
#[derive(Default)]
pub struct Pad {
    /// `None` until the first reading after the focus came: what is held then
    /// was pressed for another window.
    buttons: Option<u16>,
    dir: Option<Dir>,
    again: Option<Instant>,
}

impl Pad {
    fn dir(&self, now: Reading) -> Option<Dir> {
        for (bit, dir) in [(UP, Dir::Up), (DOWN, Dir::Down), (LEFT, Dir::Left), (RIGHT, Dir::Right)] {
            if now.buttons & bit != 0 {
                return Some(dir);
            }
        }
        let (x, y) = (i32::from(now.stick.0), i32::from(now.stick.1));
        let dir = match (x.abs() > y.abs(), x > 0, y > 0) {
            (true, true, _) => Dir::Right,
            (true, false, _) => Dir::Left,
            (false, _, true) => Dir::Up,
            (false, _, false) => Dir::Down,
        };
        let limit = if self.dir == Some(dir) { LET_GO } else { PUSHED };
        (x.abs().max(y.abs()) > limit).then_some(dir)
    }

    /// The actions of this reading. Nothing while the window lacks the focus.
    pub fn read(&mut self, now: Reading, focused: bool, at: Instant) -> Vec<Action> {
        if !focused {
            *self = Self::default();
            return Vec::new();
        }
        let dir = self.dir(now);
        let Some(before) = self.buttons.replace(now.buttons) else {
            self.dir = dir;
            return Vec::new();
        };
        let mut out = Vec::new();
        if dir != self.dir {
            self.dir = dir;
            self.again = dir.map(|_| at + HOLD);
            out.extend(dir.map(Action::Move));
        } else if let (Some(dir), Some(again)) = (dir, self.again) {
            if at >= again {
                self.again = Some(at + REPEAT);
                out.push(Action::Move(dir));
            }
        }
        out.extend(BUTTONS.iter().filter(|(bit, _)| now.buttons & bit != 0 && before & bit == 0).map(|(_, a)| *a));
        out
    }
}

/// Tells the reading thread whether the window has the focus.
#[derive(Clone, Default)]
pub struct Focus(Arc<(Mutex<bool>, Condvar)>);

impl Focus {
    pub fn set(&self, focused: bool) {
        *self.0 .0.lock().unwrap_or_else(PoisonError::into_inner) = focused;
        self.0 .1.notify_all();
    }

    fn get(&self) -> bool {
        *self.0 .0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sleeps until the window has the focus.
    fn wait(&self) {
        let guard = self.0 .0.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.0 .1.wait_while(guard, |focused| !*focused));
    }

    /// Sleeps for `time`, or less when the focus leaves.
    fn pause(&self, time: Duration) {
        let guard = self.0 .0.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.0 .1.wait_timeout_while(guard, time, |focused| *focused));
    }
}

/// Whether Windows lists any game controller. Costs no polling thread.
fn connected() -> bool {
    use windows::Gaming::Input::RawGameController;
    RawGameController::RawGameControllers().and_then(|list| list.Size()).is_ok_and(|n| n > 0)
}

/// Reads the pads until the focus or the last pad is gone.
fn read_pads(gilrs: &mut gilrs::Gilrs, focus: &Focus, act: &impl Fn(Action)) {
    focus.pause(SETTLE);
    for (_, pad) in gilrs.gamepads() {
        tracing::info!(name = pad.name(), mapping = ?pad.mapping_source(), "gamepad: connected");
    }
    let mut held: HashMap<gilrs::GamepadId, Reading> = HashMap::new();
    // The pad in use is the one whose button was pressed last.
    let mut used = None;
    let mut pad = Pad::default();
    while focus.get() && gilrs.gamepads().next().is_some() {
        while let Some(event) = gilrs.next_event() {
            if event.event == EventType::Disconnected {
                held.remove(&event.id);
                continue;
            }
            let reading = held.entry(event.id).or_default();
            if !reading.apply(&event.event) {
                continue;
            }
            used = Some(event.id);
            // Here and not only below: a tap can begin and end between two looks.
            for action in pad.read(*reading, focus.get(), Instant::now()) {
                act(action);
            }
        }
        let reading = match used.and_then(|id| held.get(&id)) {
            Some(reading) => *reading,
            None => held.values().next().copied().unwrap_or_default(),
        };
        for action in pad.read(reading, focus.get(), Instant::now()) {
            act(action);
        }
        focus.pause(READ);
    }
}

/// Starts the reading thread; `act` runs on it for every action.
pub fn start(focus: Focus, act: impl Fn(Action) + Send + 'static) {
    let run = move || loop {
        focus.wait();
        if !connected() {
            focus.pause(LOOK);
            continue;
        }
        match gilrs::Gilrs::new() {
            Ok(mut gilrs) => {
                read_pads(&mut gilrs, &focus, &act);
                drop(gilrs);
                // A controller `gilrs` cannot open must not restart it at once.
                focus.pause(LOOK);
            }
            Err(e) => {
                tracing::warn!("gamepad: not available: {e}");
                return;
            }
        }
    };
    if let Err(e) = std::thread::Builder::new().name("gamepad".into()).spawn(run) {
        tracing::warn!("gamepad: thread not started: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(buttons: u16) -> Reading {
        Reading { buttons, stick: (0, 0) }
    }

    fn ready() -> (Pad, Instant) {
        let (mut pad, t) = (Pad::default(), Instant::now());
        assert!(pad.read(held(0), true, t).is_empty());
        (pad, t)
    }

    #[test]
    fn every_button_has_its_action() {
        for (bit, action) in [
            (UP, Action::Move(Dir::Up)),
            (DOWN, Action::Move(Dir::Down)),
            (LEFT, Action::Move(Dir::Left)),
            (RIGHT, Action::Move(Dir::Right)),
            (0x1000, Action::Select),
            (0x2000, Action::Back),
            (0x4000, Action::Panel),
            (0x8000, Action::Search),
            (0x0100, Action::Previous),
            (0x0200, Action::Next),
        ] {
            let (mut pad, t) = ready();
            assert_eq!(pad.read(held(bit), true, t), [action]);
            assert!(pad.read(held(bit), true, t + READ).is_empty(), "once per press");
            assert!(pad.read(held(0), true, t + READ * 2).is_empty());
            assert_eq!(pad.read(held(bit), true, t + READ * 3), [action]);
        }
        // Start, Back and the stick buttons do nothing.
        let (mut pad, t) = ready();
        assert!(pad.read(held(0x00F0), true, t).is_empty());
    }

    #[test]
    fn dualsense_and_xbox_buttons_act_by_their_place() {
        for (button, action) in [
            (Button::South, Action::Select),
            (Button::East, Action::Back),
            (Button::West, Action::Panel),
            (Button::North, Action::Search),
            (Button::LeftTrigger, Action::Previous),
            (Button::RightTrigger, Action::Next),
            (Button::DPadUp, Action::Move(Dir::Up)),
            (Button::DPadDown, Action::Move(Dir::Down)),
            (Button::DPadLeft, Action::Move(Dir::Left)),
            (Button::DPadRight, Action::Move(Dir::Right)),
        ] {
            let ((mut pad, t), mut now) = (ready(), Reading::default());
            now.press(button, true);
            assert_eq!(pad.read(now, true, t), [action], "{button:?}");
            now.press(button, false);
            assert!(pad.read(now, true, t).is_empty() && now.buttons == 0, "{button:?}");
        }
        // L2, R2, the stick clicks, Create, Options, PS and the touchpad do nothing.
        for button in [Button::LeftTrigger2, Button::RightTrigger2, Button::LeftThumb, Button::RightThumb, Button::Select, Button::Start, Button::Mode, Button::C, Button::Unknown] {
            assert_eq!(bit(button), 0, "{button:?}");
        }
    }

    #[test]
    fn the_left_stick_moves_and_the_right_one_does_not() {
        for (axis, value, dir) in [
            (Axis::LeftStickX, 1.0, Some(Dir::Right)),
            (Axis::LeftStickX, -1.0, Some(Dir::Left)),
            (Axis::LeftStickY, 1.0, Some(Dir::Up)),
            (Axis::LeftStickY, -1.0, Some(Dir::Down)),
            // A worn stick at rest, and what is not the left stick.
            (Axis::LeftStickX, 0.2, None),
            (Axis::RightStickX, 1.0, None),
            (Axis::LeftZ, 1.0, None),
        ] {
            let ((mut pad, t), mut now) = (ready(), Reading::default());
            now.push(axis, value);
            assert_eq!(pad.read(now, true, t), dir.map(Action::Move).into_iter().collect::<Vec<_>>(), "{axis:?} {value}");
        }
    }

    #[test]
    fn a_held_direction_repeats_and_a_button_does_not() {
        let (mut pad, t) = ready();
        assert_eq!(pad.read(held(DOWN | 0x1000), true, t).len(), 2);
        assert!(pad.read(held(DOWN | 0x1000), true, t + HOLD / 2).is_empty());
        assert_eq!(pad.read(held(DOWN | 0x1000), true, t + HOLD), [Action::Move(Dir::Down)]);
        assert!(pad.read(held(DOWN | 0x1000), true, t + HOLD + REPEAT / 2).is_empty());
        assert_eq!(pad.read(held(DOWN | 0x1000), true, t + HOLD + REPEAT), [Action::Move(Dir::Down)]);
    }

    #[test]
    fn the_stick_moves_past_its_dead_zone_only() {
        let (mut pad, t) = ready();
        let stick = |x, y| Reading { buttons: 0, stick: (x, y) };
        assert!(pad.read(stick(9_000, -4_000), true, t).is_empty(), "drift");
        assert_eq!(pad.read(stick(25_000, 3_000), true, t), [Action::Move(Dir::Right)]);
        // Easing off is not letting go, so it does not fire again on the way back.
        assert!(pad.read(stick(14_000, 0), true, t + READ).is_empty());
        assert!(pad.read(stick(20_000, 0), true, t + READ * 2).is_empty());
        assert!(pad.read(stick(0, 0), true, t + READ * 3).is_empty());
        assert_eq!(pad.read(stick(0, i16::MIN), true, t + READ * 4), [Action::Move(Dir::Down)]);
    }

    #[test]
    fn nothing_acts_without_the_focus() {
        let (mut pad, t) = ready();
        assert!(pad.read(held(0x1000 | UP), false, t).is_empty());
        // Still held when the window comes back: it was meant for the other one.
        assert!(pad.read(held(0x1000 | UP), true, t + READ).is_empty());
        assert!(pad.read(held(0x1000 | UP), true, t + HOLD * 4).is_empty());
        assert!(pad.read(held(0), true, t + HOLD * 5).is_empty());
        assert_eq!(pad.read(held(0x1000), true, t + HOLD * 6), [Action::Select]);
    }

    #[test]
    fn the_thread_wakes_for_the_focus() {
        let focus = Focus::default();
        assert!(!focus.get());
        let other = focus.clone();
        let waiting = std::thread::spawn(move || {
            other.wait();
            other.get()
        });
        focus.set(true);
        assert!(waiting.join().unwrap_or(false));
        // Losing the focus ends a pause early.
        focus.set(false);
        let started = Instant::now();
        focus.pause(LOOK);
        assert!(started.elapsed() < LOOK / 2);
    }
}
