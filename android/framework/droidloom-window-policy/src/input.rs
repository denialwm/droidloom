//! Routed input state, independent of JNI, Binder and Android event objects.

use crate::input_keys::android_keycode;
use droidloom_input_protocol::{stylus, Payload, Sample, LOCK_CAPS, LOCK_NUM};
use std::collections::{BTreeMap, BTreeSet};

const FLAG_CANCELED: i32 = 0x20;
/// Event kinds the Android adapter builds: a touchscreen motion, a key, a
/// mouse scroll and a stylus motion.
pub const KIND_TOUCH: i32 = 1;
pub const KIND_KEY: i32 = 2;
pub const KIND_SCROLL: i32 = 7;
pub const KIND_STYLUS: i32 = 10;
/// `AMOTION_EVENT_ACTION_*`.
const ACTION_DOWN: i32 = 0;
const ACTION_UP: i32 = 1;
const ACTION_MOVE: i32 = 2;
const ACTION_CANCEL: i32 = 3;
const ACTION_HOVER_MOVE: i32 = 7;
const ACTION_SCROLL: i32 = 8;
const ACTION_HOVER_ENTER: i32 = 9;
const ACTION_HOVER_EXIT: i32 = 10;
const ACTION_BUTTON_PRESS: i32 = 11;
const ACTION_BUTTON_RELEASE: i32 = 12;
/// `AMOTION_EVENT_BUTTON_STYLUS_PRIMARY` and `_SECONDARY`.
pub const BUTTON_STYLUS_PRIMARY: i32 = 0x20;
pub const BUTTON_STYLUS_SECONDARY: i32 = 0x40;
/// `AMOTION_EVENT_TOOL_TYPE_STYLUS` and `_ERASER`.
pub const TOOL_TYPE_STYLUS: i32 = 2;
pub const TOOL_TYPE_ERASER: i32 = 4;
/// `AMETA_CAPS_LOCK_ON`, `_NUM_LOCK_ON` and `_SCROLL_LOCK_ON`.
const META_CAPS_LOCK: i32 = 0x10_0000;
const META_NUM_LOCK: i32 = 0x20_0000;
const META_SCROLL_LOCK: i32 = 0x40_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub task: i32,
    pub display: i32,
    pub incarnation: u64,
    pub token: u64,
    pub left: i32,
    pub top: i32,
}

impl Target {
    fn identity(self) -> (i32, i32, u64, u64) {
        (self.task, self.display, self.incarnation, self.token)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct Pointer {
    pub id: i32,
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

/// Stack-only C ABI to the small Android dispatch adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
#[allow(clippy::struct_field_names)] // Android's eventTime/downTime terminology.
pub struct Event {
    pub kind: i32,
    pub display: i32,
    pub action: i32,
    pub key_code: i32,
    pub scan_code: i32,
    pub meta: i32,
    pub repeat: i32,
    pub flags: i32,
    pub count: i32,
    pub down_time: u64,
    pub event_time: u64,
    pub serial: u64,
    pub pointers: [Pointer; 32],
    /// Scroll notches, positive up (`AXIS_VSCROLL`) and right (`AXIS_HSCROLL`).
    pub vertical_scroll: f32,
    pub horizontal_scroll: f32,
    /// Stylus only: `MotionEvent` button state and action button, the tool
    /// type, and the pointer's `AXIS_TILT`, `AXIS_ORIENTATION` (radians) and
    /// `AXIS_DISTANCE`.
    pub button_state: i32,
    pub action_button: i32,
    pub tool_type: i32,
    pub tilt: f32,
    pub orientation: f32,
    pub distance: f32,
}

/// What Android has been shown of the stylus: whether it hovers or touches,
/// the buttons it holds, and the last pointer sample.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StylusView {
    pub task: i32,
    pub hovering: bool,
    pub touching: bool,
    pub eraser: bool,
    pub buttons: i32,
    pub down_time: u64,
    pub last_time: u64,
    pub point: StylusPoint,
}

impl StylusView {
    fn active(&self) -> bool {
        self.hovering || self.touching
    }
}

/// One stylus pointer sample in Android's terms.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StylusPoint {
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
    pub distance: f32,
    pub tilt: f32,
    pub orientation: f32,
}

/// Android's own mapping of evdev tilt (`TouchInputMapper::cookPointerData`):
/// tilt is the angle from the screen's normal, orientation the direction the
/// pen leans, zero pointing up and positive clockwise, both in radians.
pub fn stylus_tilt(tilt_x_degrees: f32, tilt_y_degrees: f32) -> (f32, f32) {
    let (across, down) = (tilt_x_degrees.to_radians(), tilt_y_degrees.to_radians());
    if across == 0.0 && down == 0.0 {
        return (0.0, 0.0);
    }
    (
        (across.cos() * down.cos()).clamp(-1.0, 1.0).acos(),
        (-across.sin()).atan2(down.sin()),
    )
}

#[derive(Clone, Copy, Debug)]
pub struct RoutedEvent {
    pub target: Target,
    pub event: Event,
    /// Stylus events: Android's view of the stylus once it accepts this one.
    pub stylus: Option<StylusView>,
}

#[derive(Clone)]
struct Gesture {
    down_time: u64,
    last_time: u64,
    pointers: BTreeMap<u32, Pointer>,
}

#[derive(Clone, Copy)]
struct Key {
    down_time: u64,
    last_time: u64,
    code: i32,
}

#[derive(Clone, Default)]
pub struct Engine {
    targets: BTreeMap<i32, Target>,
    gestures: BTreeMap<i32, Gesture>,
    keys: BTreeMap<(i32, u32), Key>,
    /// Lock bits of the meta state. Caps Lock and Num Lock are the host's, as
    /// the last key carried them; Scroll Lock toggles here, since a Wayland
    /// keyboard has no state for it.
    locks: i32,
    // Android resolves injected touchscreen input to one device per display,
    // not one device per task. Keep the first task's ownership until release;
    // contacts begun on another task must never become a new DOWN mid-contact.
    suppressed: BTreeSet<(i32, u32)>,
    /// The one host stylus, as Android has accepted it so far.
    stylus: Option<StylusView>,
}

impl Engine {
    /// Update coordinates without interrupting a gesture; replacing its actual
    /// application or task incarnation cancels the old input before rebinding.
    pub fn publish(&mut self, target: Target, now: u64) -> Vec<RoutedEvent> {
        let cancelled = if self
            .targets
            .get(&target.task)
            .is_some_and(|old| old.identity() != target.identity())
        {
            self.cancel_task(target.task, now)
        } else {
            Vec::new()
        };
        self.targets.insert(target.task, target);
        cancelled
    }

    pub fn retire(&mut self, task: i32, incarnation: u64, now: u64) -> Vec<RoutedEvent> {
        if self
            .targets
            .get(&task)
            .is_none_or(|target| target.incarnation != incarnation)
        {
            return Vec::new();
        }
        let cancelled = self.cancel_task(task, now);
        self.targets.remove(&task);
        cancelled
    }

    pub fn reset(&mut self, now: u64) -> Vec<RoutedEvent> {
        self.suppressed.clear();
        let tasks: Vec<_> = self.targets.keys().copied().collect();
        tasks
            .into_iter()
            .flat_map(|task| self.cancel_task(task, now))
            .collect()
    }

    /// Android events for one sample, in order. A stylus sample may need
    /// several (a hover exit before a down, button presses after it); each
    /// carries the stylus state it leaves, which [`Self::settle_stylus`]
    /// records as soon as Android accepts it.
    #[allow(clippy::cast_precision_loss)] // Native MotionEvent coordinates are f32.
    pub fn process(&mut self, sample: Sample) -> Result<Vec<RoutedEvent>, &'static str> {
        let Some(target) = self.targets.get(&sample.task).copied().filter(|target| {
            target.display == sample.display && target.incarnation == sample.incarnation
        }) else {
            return Ok(Vec::new());
        };
        if let Payload::Stylus {
            x,
            y,
            pressure,
            distance,
            tilt_x,
            tilt_y,
        } = sample.payload
        {
            let (tilt, orientation) = stylus_tilt(tilt_x, tilt_y);
            let touching = sample.action & stylus::CONTACT != 0;
            let point = StylusPoint {
                x: x + target.left as f32,
                y: y + target.top as f32,
                pressure: if touching { pressure } else { 0.0 },
                distance: if touching { 0.0 } else { distance },
                tilt,
                orientation,
            };
            return Ok(self.stylus(target, sample.action, sample.timestamp, point));
        }
        let event = match sample.payload {
            Payload::Touch { x, y, pressure } => {
                if self.suppress_touch(sample) {
                    return Ok(Vec::new());
                }
                self.touch(sample, target, x, y, pressure)?
            }
            Payload::Scroll {
                x,
                y,
                vertical,
                horizontal,
            } => self.scroll(sample, target, x, y, vertical, horizontal),
            Payload::Key {
                repeat,
                locks,
                serial,
            } => {
                // Like Android's own reader, ignore a key that is not down: it
                // was pressed in another window, or cancelled when this one
                // lost the keyboard.
                let down = sample.action == 0 && repeat == 0;
                if !down && !self.keys.contains_key(&(sample.task, sample.code)) {
                    return Ok(Vec::new());
                }
                self.key(sample, repeat, locks, serial)?
            }
            Payload::Stylus { .. } => unreachable!("handled above"),
        };
        Ok(vec![RoutedEvent {
            target,
            event,
            stylus: None,
        }])
    }

    /// Record a stylus event Android accepted.
    pub fn settle_stylus(&mut self, event: &RoutedEvent) {
        if event.event.kind == KIND_STYLUS {
            self.stylus = event.stylus.filter(StylusView::active);
        }
    }

    /// The transitions from what Android has seen of the stylus to the host's
    /// new state, in the order Android's own reader sends them: releases,
    /// hover exit, the contact, hover enter or move, then presses.
    fn stylus(
        &mut self,
        target: Target,
        state: u8,
        time: u64,
        point: StylusPoint,
    ) -> Vec<RoutedEvent> {
        let mut events = Vec::new();
        let mut view = self.stylus.unwrap_or_default();
        // The stylus left another task, or the host swapped pen and eraser:
        // end the old stream before starting the new one.
        if view.active()
            && (view.task != target.task || (state & stylus::ERASER != 0) != view.eraser)
        {
            let owner = self.targets.get(&view.task).copied().unwrap_or(target);
            Self::stylus_end(owner, &mut view, time, false, &mut events);
        }
        if state & (stylus::PROXIMITY | stylus::CANCEL) != stylus::PROXIMITY {
            if view.active() {
                Self::stylus_end(
                    target,
                    &mut view,
                    time,
                    state == stylus::CANCEL,
                    &mut events,
                );
            }
            self.stylus = Some(view).filter(StylusView::active);
            return events;
        }
        let touching = state & stylus::CONTACT != 0;
        let buttons = (if state & stylus::PRIMARY != 0 {
            BUTTON_STYLUS_PRIMARY
        } else {
            0
        }) | (if state & stylus::SECONDARY != 0 {
            BUTTON_STYLUS_SECONDARY
        } else {
            0
        });
        view.task = target.task;
        view.eraser = state & stylus::ERASER != 0;
        view.last_time = time.max(view.last_time);
        for button in [BUTTON_STYLUS_PRIMARY, BUTTON_STYLUS_SECONDARY] {
            if view.buttons & button != 0 && buttons & button == 0 {
                view.buttons &= !button;
                Self::stylus_push(
                    target,
                    &mut view,
                    ACTION_BUTTON_RELEASE,
                    button,
                    &mut events,
                );
            }
        }
        if view.hovering && touching {
            view.hovering = false;
            Self::stylus_push(target, &mut view, ACTION_HOVER_EXIT, 0, &mut events);
        }
        view.point = point;
        match (view.touching, touching) {
            (false, true) => {
                view.touching = true;
                view.down_time = view.last_time;
                Self::stylus_push(target, &mut view, ACTION_DOWN, 0, &mut events);
            }
            (true, true) => Self::stylus_push(target, &mut view, ACTION_MOVE, 0, &mut events),
            (true, false) => {
                view.touching = false;
                view.point.pressure = 0.0;
                Self::stylus_push(target, &mut view, ACTION_UP, 0, &mut events);
                view.point = point;
            }
            (false, false) => {}
        }
        if !touching {
            let action = if view.hovering {
                ACTION_HOVER_MOVE
            } else {
                ACTION_HOVER_ENTER
            };
            view.hovering = true;
            Self::stylus_push(target, &mut view, action, 0, &mut events);
        }
        for button in [BUTTON_STYLUS_PRIMARY, BUTTON_STYLUS_SECONDARY] {
            if buttons & button != 0 && view.buttons & button == 0 {
                view.buttons |= button;
                Self::stylus_push(target, &mut view, ACTION_BUTTON_PRESS, button, &mut events);
            }
        }
        self.stylus = Some(view);
        events
    }

    /// Release the held buttons, then lift (or cancel) the tip or leave hover,
    /// at the last position Android saw.
    fn stylus_end(
        target: Target,
        view: &mut StylusView,
        time: u64,
        cancel: bool,
        events: &mut Vec<RoutedEvent>,
    ) {
        view.last_time = time.max(view.last_time);
        for button in [BUTTON_STYLUS_PRIMARY, BUTTON_STYLUS_SECONDARY] {
            if view.buttons & button != 0 {
                view.buttons &= !button;
                Self::stylus_push(target, view, ACTION_BUTTON_RELEASE, button, events);
            }
        }
        if view.touching {
            view.touching = false;
            view.point.pressure = 0.0;
            let action = if cancel { ACTION_CANCEL } else { ACTION_UP };
            Self::stylus_push(target, view, action, 0, events);
        }
        if view.hovering {
            view.hovering = false;
            Self::stylus_push(target, view, ACTION_HOVER_EXIT, 0, events);
        }
    }

    fn stylus_push(
        target: Target,
        view: &mut StylusView,
        action: i32,
        action_button: i32,
        events: &mut Vec<RoutedEvent>,
    ) {
        let point = view.point;
        let mut event = Event {
            kind: KIND_STYLUS,
            display: target.display,
            action,
            flags: if action == ACTION_CANCEL {
                FLAG_CANCELED
            } else {
                0
            },
            count: 1,
            down_time: if view.touching || action == ACTION_UP || action == ACTION_CANCEL {
                view.down_time
            } else {
                view.last_time
            },
            event_time: view.last_time,
            button_state: view.buttons,
            action_button,
            tool_type: if view.eraser {
                TOOL_TYPE_ERASER
            } else {
                TOOL_TYPE_STYLUS
            },
            tilt: point.tilt,
            orientation: point.orientation,
            distance: point.distance,
            ..Event::default()
        };
        event.pointers[0] = Pointer {
            id: 0,
            x: point.x,
            y: point.y,
            pressure: point.pressure,
        };
        events.push(RoutedEvent {
            target,
            event,
            stylus: Some(*view),
        });
    }

    fn suppress_touch(&mut self, sample: Sample) -> bool {
        let identity = (sample.task, sample.code);
        if self.suppressed.contains(&identity) {
            if sample.action == 2 {
                self.suppressed.remove(&identity);
            } else if sample.action == 3 {
                self.suppressed.retain(|(task, _)| *task != sample.task);
            }
            return true;
        }
        if self.gestures.keys().any(|task| {
            *task != sample.task
                && self
                    .targets
                    .get(task)
                    .is_some_and(|t| t.display == sample.display)
        }) {
            if sample.action == 0 {
                self.suppressed.insert(identity);
            }
            return true;
        }
        false
    }

    /// Commit only the retirement Android accepted. Failed cancellations keep
    /// their original pointer set/token available for a later reset attempt.
    pub fn acknowledge_cancel(&mut self, event: &RoutedEvent) {
        self.settle_stylus(event);
        if event.event.kind == KIND_TOUCH {
            self.gestures.remove(&event.target.task);
        } else if event.event.kind == KIND_KEY {
            if let Ok(scan_code) = u32::try_from(event.event.scan_code) {
                self.keys.remove(&(event.target.task, scan_code));
            }
        }
    }

    fn touch(
        &mut self,
        sample: Sample,
        target: Target,
        x: f32,
        y: f32,
        pressure: f32,
    ) -> Result<Event, &'static str> {
        if sample.code > droidloom_input_protocol::MAX_POINTER_ID || sample.action > 3 {
            return Err("invalid touch sample");
        }
        if sample.action == 0 {
            if self
                .gestures
                .get(&sample.task)
                .is_some_and(|g| g.pointers.contains_key(&sample.code))
            {
                return Err("duplicate touch down");
            }
            self.gestures.entry(sample.task).or_insert_with(|| Gesture {
                down_time: sample.timestamp,
                last_time: sample.timestamp,
                pointers: BTreeMap::new(),
            });
        }
        let gesture = self
            .gestures
            .get_mut(&sample.task)
            .ok_or("touch has no down")?;
        if sample.action != 0 && !gesture.pointers.contains_key(&sample.code) {
            return Err("touch pointer has no down");
        }
        gesture.pointers.insert(
            sample.code,
            Pointer {
                id: i32::try_from(sample.code).map_err(|_| "pointer id")?,
                x,
                y,
                pressure,
            },
        );
        let index = gesture
            .pointers
            .keys()
            .position(|id| *id == sample.code)
            .ok_or("pointer missing")?;
        let count = gesture.pointers.len();
        let action = match (sample.action, count) {
            (0, 1) => 0,
            (0, _) => 5 | (i32::try_from(index).unwrap() << 8),
            (1, _) => 2,
            (2, 1) => 1,
            (2, _) => 6 | (i32::try_from(index).unwrap() << 8),
            (3, _) => 3,
            _ => return Err("touch action"),
        };
        let event = Self::motion(target, gesture, action, sample.timestamp);
        if sample.action == 2 {
            gesture.pointers.remove(&sample.code);
        }
        if sample.action == 3 || gesture.pointers.is_empty() {
            self.gestures.remove(&sample.task);
        }
        Ok(event)
    }

    /// A mouse scroll is one event with no contact: nothing to hold or cancel.
    /// It carries the held modifier keys, as Android's own mouse does.
    #[allow(clippy::cast_precision_loss)] // Native MotionEvent coordinates are f32.
    fn scroll(
        &self,
        sample: Sample,
        target: Target,
        x: f32,
        y: f32,
        vertical: f32,
        horizontal: f32,
    ) -> Event {
        let mut event = Event {
            kind: KIND_SCROLL,
            display: target.display,
            action: ACTION_SCROLL,
            count: 1,
            down_time: sample.timestamp,
            event_time: sample.timestamp,
            vertical_scroll: vertical,
            horizontal_scroll: horizontal,
            meta: self.meta(sample.task),
            ..Event::default()
        };
        event.pointers[0] = Pointer {
            id: 0,
            x: x + target.left as f32,
            y: y + target.top as f32,
            pressure: 0.0,
        };
        event
    }

    #[allow(clippy::cast_precision_loss)] // Native MotionEvent coordinates are f32.
    fn motion(target: Target, gesture: &mut Gesture, action: i32, now: u64) -> Event {
        gesture.last_time = now.max(gesture.last_time);
        let mut event = Event {
            kind: KIND_TOUCH,
            display: target.display,
            action,
            flags: if action == 3 { FLAG_CANCELED } else { 0 },
            count: i32::try_from(gesture.pointers.len()).unwrap(),
            down_time: gesture.down_time,
            event_time: gesture.last_time,
            ..Event::default()
        };
        for (slot, pointer) in event.pointers.iter_mut().zip(gesture.pointers.values()) {
            *slot = Pointer {
                x: pointer.x + target.left as f32,
                y: pointer.y + target.top as f32,
                pressure: if action == 1 || action == 3 {
                    0.0
                } else {
                    pointer.pressure
                },
                ..*pointer
            };
        }
        event
    }

    fn key(
        &mut self,
        sample: Sample,
        repeat: u16,
        locks: u16,
        serial: u64,
    ) -> Result<Event, &'static str> {
        let code = android_keycode(sample.code);
        let identity = (sample.task, sample.code);
        let previous = self.keys.get(&identity).copied();
        let pressed = sample.action == 0;
        if pressed && repeat == 0 && previous.is_some() {
            return Err("duplicate key down");
        }
        let key = Key {
            down_time: previous.map_or(sample.timestamp, |key| key.down_time),
            last_time: previous.map_or(sample.timestamp, |key| sample.timestamp.max(key.last_time)),
            code,
        };
        self.locks &= META_SCROLL_LOCK;
        if locks & LOCK_CAPS != 0 {
            self.locks |= META_CAPS_LOCK;
        }
        if locks & LOCK_NUM != 0 {
            self.locks |= META_NUM_LOCK;
        }
        if pressed {
            self.keys.insert(identity, key);
        } else {
            self.keys.remove(&identity);
            if code == 116 {
                self.locks ^= META_SCROLL_LOCK;
            }
        }
        Ok(Event {
            kind: KIND_KEY,
            display: sample.display,
            action: i32::from(!pressed),
            key_code: code,
            scan_code: i32::try_from(sample.code).map_err(|_| "key scan code")?,
            repeat: i32::from(repeat),
            meta: self.meta(sample.task),
            flags: 0x48,
            down_time: key.down_time,
            event_time: key.last_time,
            serial,
            ..Event::default()
        })
    }

    fn meta(&self, task: i32) -> i32 {
        let mut meta = self.locks;
        for ((owner, _), key) in &self.keys {
            if *owner != task {
                continue;
            }
            meta |= match key.code {
                59 => 0x41,
                60 => 0x81,
                57 => 0x12,
                58 => 0x22,
                113 => 0x3000,
                114 => 0x5000,
                117 => 0x3_0000,
                118 => 0x5_0000,
                119 => 0x8,
                _ => 0,
            };
        }
        meta
    }

    fn cancel_task(&mut self, task: i32, now: u64) -> Vec<RoutedEvent> {
        self.suppressed.retain(|(owner, _)| *owner != task);
        let Some(target) = self.targets.get(&task).copied() else {
            return Vec::new();
        };
        let mut cancelled = Vec::new();
        if let Some(mut gesture) = self.gestures.remove(&task) {
            cancelled.push(RoutedEvent {
                target,
                event: Self::motion(target, &mut gesture, 3, now),
                stylus: None,
            });
        }
        if let Some(mut view) = self.stylus.filter(|view| view.task == task) {
            // Each cancelled event also settles on its own as Android accepts
            // it, so a partly rejected cancellation retries only the rest.
            Self::stylus_end(target, &mut view, now, true, &mut cancelled);
            self.stylus = None;
        }
        self.cancel_keys(target, now, &mut cancelled);
        cancelled
    }

    /// Cancel the keys of every task but the one that has the host's keyboard:
    /// their releases go to another window, and a modifier left held would
    /// change every later key and scroll.
    pub fn focus_keyboard(&mut self, focused: Option<i32>, now: u64) -> Vec<RoutedEvent> {
        let mut cancelled = Vec::new();
        for (task, target) in self.targets.clone() {
            if Some(task) != focused {
                self.cancel_keys(target, now, &mut cancelled);
            }
        }
        cancelled
    }

    fn cancel_keys(&mut self, target: Target, now: u64, cancelled: &mut Vec<RoutedEvent>) {
        let keys: Vec<_> = self
            .keys
            .keys()
            .filter(|(owner, _)| *owner == target.task)
            .copied()
            .collect();
        for identity in keys {
            let key = self.keys.remove(&identity).unwrap();
            cancelled.push(RoutedEvent {
                target,
                event: Event {
                    kind: KIND_KEY,
                    display: target.display,
                    action: 1,
                    key_code: key.code,
                    scan_code: i32::try_from(identity.1).unwrap(),
                    flags: 0x68,
                    meta: self.meta(target.task),
                    down_time: key.down_time,
                    event_time: now.max(key.last_time),
                    ..Event::default()
                },
                stylus: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target() -> Target {
        Target {
            task: 42,
            display: 0,
            incarnation: 7,
            token: 9,
            left: 30,
            top: 40,
        }
    }
    fn touch(id: u32, action: u8) -> Sample {
        Sample {
            display: 0,
            task: 42,
            incarnation: 7,
            timestamp: 100,
            action,
            code: id,
            payload: Payload::Touch {
                x: 2.5,
                y: 3.0,
                pressure: 1.0,
            },
        }
    }
    fn key(scan: u32, action: u8, repeat: u16) -> Sample {
        Sample {
            payload: Payload::Key {
                repeat,
                locks: 0,
                serial: 55,
            },
            code: scan,
            action,
            ..touch(0, 0)
        }
    }
    fn pen(state: u8, x: f32, timestamp: u64) -> Sample {
        Sample {
            timestamp,
            action: state,
            code: 0,
            payload: Payload::Stylus {
                x,
                y: 3.0,
                pressure: 0.75,
                distance: 0.25,
                tilt_x: 0.0,
                tilt_y: 30.0,
            },
            ..touch(0, 0)
        }
    }
    const HOVER: u8 = stylus::PROXIMITY;
    const TIP: u8 = stylus::PROXIMITY | stylus::CONTACT;
    /// Process and settle every event, as the receiver does when Android
    /// accepts them all; returns (action, button state, action button).
    fn run(engine: &mut Engine, sample: Sample) -> Vec<(i32, i32, i32)> {
        let events = engine.process(sample).unwrap();
        for event in &events {
            engine.settle_stylus(event);
        }
        events
            .iter()
            .map(|e| (e.event.action, e.event.button_state, e.event.action_button))
            .collect()
    }

    #[test]
    fn a_stroke_hovers_touches_and_leaves_as_android_readers_send_it() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        let enter = engine.process(pen(HOVER, 2.5, 100)).unwrap();
        assert_eq!(enter.len(), 1);
        let event = enter[0].event;
        assert_eq!((event.kind, event.action, event.count), (KIND_STYLUS, 9, 1));
        assert_eq!(event.tool_type, TOOL_TYPE_STYLUS);
        assert_eq!((event.pointers[0].x, event.pointers[0].y), (32.5, 43.0));
        // Hovering has no pressure but a distance; touching the reverse.
        assert_eq!((event.pointers[0].pressure, event.distance), (0.0, 0.25));
        assert!((event.tilt - 30_f32.to_radians()).abs() < 1e-6);
        engine.settle_stylus(&enter[0]);
        assert_eq!(run(&mut engine, pen(HOVER, 3.0, 110)), [(7, 0, 0)]);
        let down = engine.process(pen(TIP, 4.0, 120)).unwrap();
        let actions: Vec<_> = down.iter().map(|e| e.event.action).collect();
        assert_eq!(actions, [10, 0]);
        let tip = down[1].event;
        assert_eq!((tip.pointers[0].pressure, tip.distance), (0.75, 0.0));
        assert_eq!((tip.down_time, tip.event_time), (120, 120));
        for event in &down {
            engine.settle_stylus(event);
        }
        let moved = engine.process(pen(TIP, 5.0, 130)).unwrap();
        assert_eq!((moved[0].event.action, moved[0].event.down_time), (2, 120));
        engine.settle_stylus(&moved[0]);
        let lifted = engine.process(pen(HOVER, 5.0, 140)).unwrap();
        let actions: Vec<_> = lifted.iter().map(|e| e.event.action).collect();
        assert_eq!(actions, [1, 9]);
        assert!(lifted[0].event.pointers[0].pressure.abs() < f32::EPSILON);
        for event in &lifted {
            engine.settle_stylus(event);
        }
        assert_eq!(run(&mut engine, pen(0, 0.0, 150)), [(10, 0, 0)]);
        // Out of range, the pen holds nothing to cancel.
        assert!(engine.reset(200).is_empty());
        assert!(engine.process(pen(0, 0.0, 160)).unwrap().is_empty());
    }

    #[test]
    fn side_buttons_press_and_release_around_the_contact() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        let primary = HOVER | stylus::PRIMARY;
        assert_eq!(run(&mut engine, pen(HOVER, 1.0, 100)), [(9, 0, 0)]);
        assert_eq!(
            run(&mut engine, pen(primary, 1.0, 110)),
            [
                (7, 0, 0),
                (11, BUTTON_STYLUS_PRIMARY, BUTTON_STYLUS_PRIMARY)
            ]
        );
        assert_eq!(
            run(&mut engine, pen(primary | stylus::CONTACT, 1.0, 120)),
            [(10, 0x20, 0), (0, 0x20, 0)]
        );
        // Primary up, secondary down in one frame, while touching.
        assert_eq!(
            run(&mut engine, pen(TIP | stylus::SECONDARY, 1.0, 130)),
            [(12, 0, 0x20), (2, 0, 0), (11, 0x40, 0x40)]
        );
        // Leaving range releases the button first, at the last position.
        assert_eq!(
            run(&mut engine, pen(0, 0.0, 140)),
            [(12, 0, 0x40), (1, 0, 0)]
        );
    }

    #[test]
    fn the_eraser_is_its_own_tool_and_a_switch_ends_the_pen_first() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        run(&mut engine, pen(TIP, 1.0, 100));
        let switched = engine.process(pen(TIP | stylus::ERASER, 2.0, 110)).unwrap();
        let summary: Vec<_> = switched
            .iter()
            .map(|e| (e.event.action, e.event.tool_type))
            .collect();
        assert_eq!(summary, [(1, TOOL_TYPE_STYLUS), (0, TOOL_TYPE_ERASER)]);
        // The pen lifts where Android last saw it.
        assert!((switched[0].event.pointers[0].x - 31.0).abs() < f32::EPSILON);
    }

    #[test]
    fn cancel_and_retirement_end_the_stylus_without_lifting_it() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        run(&mut engine, pen(TIP | stylus::SECONDARY, 1.0, 100));
        let cancelled = engine.process(pen(stylus::CANCEL, 0.0, 110)).unwrap();
        let summary: Vec<_> = cancelled
            .iter()
            .map(|e| (e.event.action, e.event.flags))
            .collect();
        assert_eq!(summary, [(12, 0), (3, FLAG_CANCELED)]);
        for event in &cancelled {
            engine.settle_stylus(event);
        }

        run(&mut engine, pen(TIP, 1.0, 120));
        let mut next = engine.clone();
        let retired = next.retire(42, 7, 130);
        assert_eq!(retired.len(), 1);
        assert_eq!(
            (retired[0].event.action, retired[0].event.flags),
            (3, FLAG_CANCELED)
        );
        // A rejected cancellation leaves the stylus held for the next reset.
        assert_eq!(engine.clone().reset(140).len(), 1);
        engine.acknowledge_cancel(&retired[0]);
        assert!(engine.reset(140).is_empty());
        assert!(next.reset(140).is_empty());
    }

    #[test]
    fn the_stylus_moving_to_another_task_leaves_the_first() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        engine.publish(
            Target {
                task: 43,
                token: 10,
                ..target()
            },
            1,
        );
        run(&mut engine, pen(HOVER, 1.0, 100));
        let moved = engine
            .process(Sample {
                task: 43,
                ..pen(HOVER, 1.0, 110)
            })
            .unwrap();
        let summary: Vec<_> = moved
            .iter()
            .map(|e| (e.event.action, e.target.task))
            .collect();
        assert_eq!(summary, [(10, 42), (9, 43)]);
    }

    #[test]
    fn tilt_maps_to_android_tilt_and_orientation() {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-5;
        assert_eq!(stylus_tilt(0.0, 0.0), (0.0, 0.0));
        let (tilt, orientation) = stylus_tilt(0.0, 45.0);
        assert!(close(tilt, std::f32::consts::FRAC_PI_4) && close(orientation, 0.0));
        let (tilt, orientation) = stylus_tilt(45.0, 0.0);
        assert!(close(tilt, std::f32::consts::FRAC_PI_4));
        assert!(close(orientation, -std::f32::consts::FRAC_PI_2));
        let (tilt, orientation) = stylus_tilt(-30.0, -40.0);
        let (x, y) = (-30_f32.to_radians(), -40_f32.to_radians());
        assert!(close(tilt, (x.cos() * y.cos()).acos()));
        assert!(close(orientation, (-x.sin()).atan2(y.sin())));
        let (tilt, _) = stylus_tilt(90.0, 0.0);
        assert!(close(tilt, std::f32::consts::FRAC_PI_2));
    }

    #[test]
    fn a_scroll_is_one_mouse_event_at_the_window_position() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        let held = engine.process(touch(7, 0)).unwrap().pop().unwrap().event;
        let scroll = engine
            .process(Sample {
                payload: Payload::Scroll {
                    x: 2.5,
                    y: 3.0,
                    vertical: -1.5,
                    horizontal: 0.25,
                },
                ..touch(0, 0)
            })
            .unwrap()
            .pop()
            .unwrap()
            .event;
        assert_eq!(
            (scroll.kind, scroll.action, scroll.count),
            (KIND_SCROLL, 8, 1)
        );
        assert_eq!((scroll.pointers[0].x, scroll.pointers[0].y), (32.5, 43.0));
        assert_eq!(
            (scroll.vertical_scroll, scroll.horizontal_scroll),
            (-1.5, 0.25)
        );
        assert_eq!((scroll.down_time, scroll.event_time), (100, 100));
        // A scroll holds nothing: the touch still lifts as its own gesture.
        let lifted = engine.process(touch(7, 2)).unwrap().pop().unwrap().event;
        assert_eq!((lifted.action, lifted.down_time), (1, held.down_time));
        assert!(engine.reset(200).is_empty());
    }

    #[test]
    fn a_scroll_carries_held_modifiers_until_the_keyboard_leaves_the_task() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        let scroll = |engine: &mut Engine| {
            let sample = Sample {
                payload: Payload::Scroll {
                    x: 0.0,
                    y: 0.0,
                    vertical: 1.0,
                    horizontal: 0.0,
                },
                ..touch(0, 0)
            };
            engine.process(sample).unwrap()[0].event.meta
        };
        assert_eq!(scroll(&mut engine), 0);
        engine.process(key(29, 0, 0)).unwrap();
        assert_eq!(scroll(&mut engine), 0x3000);
        engine.process(key(29, 1, 0)).unwrap();
        assert_eq!(scroll(&mut engine), 0);

        engine.process(key(29, 0, 0)).unwrap();
        engine.process(touch(7, 0)).unwrap();
        assert!(engine.focus_keyboard(Some(42), 200).is_empty());
        assert_eq!(scroll(&mut engine), 0x3000);
        let cancelled = engine.focus_keyboard(Some(43), 200);
        assert_eq!(cancelled.len(), 1);
        let up = cancelled[0].event;
        assert_eq!((up.kind, up.action, up.scan_code), (KIND_KEY, 1, 29));
        assert_eq!(up.flags & FLAG_CANCELED, FLAG_CANCELED);
        assert_eq!(scroll(&mut engine), 0);
        // Its release may still come, once the window has the keyboard again,
        // and must not disturb the finger that is down.
        assert!(engine.process(key(29, 1, 0)).unwrap().is_empty());
        assert_eq!(engine.process(touch(7, 2)).unwrap()[0].event.action, 1);
    }

    #[test]
    fn multi_touch_indices_and_bounds_follow_the_same_live_task() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        let first = engine.process(touch(7, 0)).unwrap().pop().unwrap().event;
        assert_eq!((first.action, first.count), (0, 1));
        assert_eq!((first.pointers[0].x, first.pointers[0].y), (32.5, 43.0));
        let second = engine.process(touch(2, 0)).unwrap().pop().unwrap().event;
        assert_eq!((second.action, second.count), (5, 2));
        assert_eq!((second.pointers[0].id, second.pointers[1].id), (2, 7));
        assert!(engine
            .publish(
                Target {
                    left: 50,
                    ..target()
                },
                101
            )
            .is_empty());
        let moved = engine
            .process(Sample {
                timestamp: 90,
                ..touch(7, 1)
            })
            .unwrap()
            .pop()
            .unwrap()
            .event;
        assert_eq!((moved.pointers[1].x, moved.event_time), (52.5, 100));
        let up = engine.process(touch(7, 2)).unwrap().pop().unwrap().event;
        assert_eq!(up.action, 6 | 1 << 8);
        assert_eq!(
            engine
                .process(touch(2, 2))
                .unwrap()
                .pop()
                .unwrap()
                .event
                .action,
            1
        );
        assert!(engine.process(touch(2, 1)).is_err());
    }
    #[test]
    fn token_and_incarnation_changes_cancel_old_input_and_reject_stale_samples() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        engine.process(touch(0, 0)).unwrap();
        engine.process(key(30, 0, 0)).unwrap();
        let new = Target {
            incarnation: 8,
            token: 10,
            ..target()
        };
        let cancelled = engine.publish(new, 200);
        assert_eq!(cancelled.len(), 2);
        assert!(cancelled.iter().all(|event| event.target.token == 9));
        assert_eq!(cancelled[0].event.action, 3);
        assert_eq!(cancelled[0].event.flags & FLAG_CANCELED, FLAG_CANCELED);
        assert_eq!(cancelled[1].event.flags & 0x20, 0x20);
        assert!(engine.process(touch(0, 0)).unwrap().is_empty());
        assert!(engine.retire(42, 7, 201).is_empty());
        assert!(engine
            .process(Sample {
                incarnation: 8,
                ..touch(0, 0)
            })
            .unwrap()
            .pop()
            .is_some());
        assert_eq!(engine.publish(Target { token: 11, ..new }, 202).len(), 1);
    }
    #[test]
    fn modifiers_are_isolated_and_releasing_one_shift_keeps_the_other() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        engine.publish(
            Target {
                task: 43,
                ..target()
            },
            1,
        );
        engine.process(key(42, 0, 0)).unwrap();
        engine.process(key(54, 0, 0)).unwrap();
        let left_up = engine.process(key(42, 1, 0)).unwrap().pop().unwrap().event;
        assert_eq!(left_up.meta, 0x81);
        let other = engine
            .process(Sample {
                task: 43,
                ..key(30, 0, 0)
            })
            .unwrap()
            .pop()
            .unwrap()
            .event;
        assert_eq!(other.meta, 0);
        assert_eq!(engine.reset(200).len(), 2);
        assert!(engine.process(key(54, 1, 0)).unwrap().is_empty());
    }
    #[test]
    fn every_key_a_host_can_send_reaches_the_app() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        for scan in 0..=droidloom_input_protocol::MAX_EVDEV_KEYCODE {
            for action in [0, 1] {
                let event = engine.process(key(scan, action, 0)).unwrap()[0].event;
                assert_eq!(u32::try_from(event.scan_code), Ok(scan));
            }
        }
        // KEY_WLAN means nothing to Android, whose reader sends it unnamed.
        let unnamed = engine.process(key(238, 0, 0)).unwrap()[0].event;
        assert_eq!((unnamed.key_code, unnamed.scan_code), (0, 238));
        let pad = [
            (55, 155), // *
            (69, 143), // Num Lock
            (71, 151), // 7
            (72, 152),
            (73, 153),
            (74, 156), // -
            (75, 148), // 4
            (76, 149),
            (77, 150),
            (78, 157), // +
            (79, 145), // 1
            (80, 146),
            (81, 147),
            (82, 144), // 0
            (83, 158), // .
            (96, 160), // Enter
            (98, 154), // /
        ];
        for (scan, code) in pad {
            assert_eq!(android_keycode(scan), code, "scan code {scan}");
        }
    }
    #[test]
    fn caps_and_num_lock_are_the_hosts_and_scroll_lock_toggles() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        let mut meta = |scan, action, locks| {
            let sample = Sample {
                payload: Payload::Key {
                    repeat: 0,
                    locks,
                    serial: 55,
                },
                ..key(scan, action, 0)
            };
            engine.process(sample).unwrap()[0].event.meta
        };
        // On before the window had the keyboard: the pad types a digit.
        assert_eq!(meta(71, 0, LOCK_NUM), META_NUM_LOCK);
        assert_eq!(meta(71, 1, LOCK_NUM), META_NUM_LOCK);
        // The lock key's press still has the old state, its release the new
        // one, and the pad navigates.
        assert_eq!(meta(69, 0, LOCK_NUM), META_NUM_LOCK);
        assert_eq!(meta(69, 1, 0), 0);
        assert_eq!(meta(71, 0, 0), 0);
        assert_eq!(meta(71, 1, LOCK_CAPS), META_CAPS_LOCK);
        assert_eq!(meta(70, 0, 0), 0);
        assert_eq!(meta(70, 1, 0), META_SCROLL_LOCK);
        assert_eq!(meta(30, 0, LOCK_CAPS), META_SCROLL_LOCK | META_CAPS_LOCK);
    }
    #[test]
    fn repeats_keep_down_time_and_route_trace_serial() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        assert!(engine.process(key(30, 0, 1)).unwrap().is_empty());
        engine.process(key(30, 0, 0)).unwrap();
        let repeated = engine
            .process(Sample {
                timestamp: 300,
                ..key(30, 0, 2)
            })
            .unwrap()
            .pop()
            .unwrap()
            .event;
        assert_eq!(
            (
                repeated.down_time,
                repeated.event_time,
                repeated.repeat,
                repeated.serial
            ),
            (100, 300, 2, 55)
        );
        let up = engine.process(key(30, 1, 0)).unwrap().pop().unwrap().event;
        assert_eq!(up.event_time, 300);
    }
    #[test]
    fn retirement_only_cancels_the_selected_app() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        engine.publish(
            Target {
                task: 43,
                ..target()
            },
            1,
        );
        engine.process(key(30, 0, 0)).unwrap();
        engine
            .process(Sample {
                task: 43,
                ..touch(0, 0)
            })
            .unwrap();
        assert_eq!(engine.retire(42, 7, 200).len(), 1);
        assert!(engine
            .process(Sample {
                task: 43,
                ..touch(0, 1)
            })
            .unwrap()
            .pop()
            .is_some());
        assert!(engine
            .process(Sample {
                display: 1,
                task: 43,
                ..touch(0, 1)
            })
            .unwrap()
            .is_empty());
    }

    #[test]
    fn cross_task_contacts_keep_one_display_owner_until_their_physical_up() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        engine.publish(
            Target {
                task: 43,
                ..target()
            },
            1,
        );
        engine.process(touch(0, 0)).unwrap();
        let other = |id, action| Sample {
            task: 43,
            ..touch(id, action)
        };
        // A second app cannot start another DeviceId(-1) stream or contribute
        // coordinates to the first app's pointer set.
        assert!(engine.process(other(1, 0)).unwrap().is_empty());
        assert!(engine.process(other(1, 1)).unwrap().is_empty());
        let second = engine.process(touch(2, 0)).unwrap().pop().unwrap().event;
        assert_eq!((second.action, second.count), (5 | 1 << 8, 2));
        let cancelled = engine.retire(42, 7, 200);
        assert_eq!(
            (cancelled[0].event.count, cancelled[0].event.flags),
            (2, FLAG_CANCELED)
        );
        assert!(engine.process(other(1, 1)).unwrap().is_empty());
        assert!(engine.process(other(1, 2)).unwrap().is_empty());
        assert_eq!(
            engine
                .process(other(1, 0))
                .unwrap()
                .pop()
                .unwrap()
                .event
                .action,
            0
        );
        assert_eq!(
            engine
                .process(other(1, 2))
                .unwrap()
                .pop()
                .unwrap()
                .event
                .action,
            1
        );
    }

    #[test]
    fn separate_displays_can_hold_independent_gestures_and_reset_exact_sets() {
        let mut engine = Engine::default();
        engine.publish(target(), 1);
        engine.publish(
            Target {
                task: 43,
                display: 1,
                ..target()
            },
            1,
        );
        engine.process(touch(0, 0)).unwrap();
        engine.process(touch(1, 0)).unwrap();
        let other = Sample {
            task: 43,
            display: 1,
            ..touch(0, 0)
        };
        assert_eq!(
            engine.process(other).unwrap().pop().unwrap().event.action,
            0
        );
        let cancelled = engine.reset(200);
        assert_eq!(cancelled.len(), 2);
        assert_eq!(cancelled[0].event.count, 2);
        assert_eq!(cancelled[1].event.count, 1);
        assert!(cancelled.iter().all(|e| e.event.flags == FLAG_CANCELED));
        assert_eq!(
            engine
                .process(touch(0, 0))
                .unwrap()
                .pop()
                .unwrap()
                .event
                .action,
            0
        );
    }
}
