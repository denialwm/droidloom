//! Pens through `zwp_tablet_v2`. Binding the tablet protocol tells the
//! compositor that this client takes tablet tools as they are, so it stops
//! turning the pen into a virtual finger. Each tool frame becomes one stylus
//! record for the task under the pen: proximity, contact, pressure, distance,
//! tilt, side buttons and eraser. On a widget or a client-drawn title bar the
//! pen's tip acts as a finger.

use super::{App, TaskObjectId, input_time, monotonic_timestamp_nanos};
use droidloom_input_protocol::{StylusFrame, stylus};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, event_created_child,
    globals::GlobalList,
    protocol::{wl_seat::WlSeat, wl_surface::WlSurface},
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
    zwp_tablet_v2::ZwpTabletV2,
};

/// `BTN_STYLUS` and `BTN_STYLUS2`: Android's primary and secondary buttons.
const BTN_STYLUS: u32 = 0x14b;
const BTN_STYLUS2: u32 = 0x14c;
/// The touch identity a pen takes on widgets and title bars. Compositors
/// number touches from zero, so it never meets a finger's.
pub(super) const PEN_TOUCH_ID: i32 = i32::MAX;

#[derive(Default)]
pub(super) struct Tablets {
    manager: Option<ZwpTabletManagerV2>,
    seats: Vec<(WlSeat, ZwpTabletSeatV2)>,
    tools: Vec<(ZwpTabletToolV2, Tool)>,
    /// Frame times: the tablet protocol has no precise timestamps, and the
    /// pen is its own Android device, apart from touch and mouse.
    times: input_time::Stream,
}

/// One tool as the compositor last framed it, and where it went.
struct Tool {
    seat: WlSeat,
    surface: Option<WlSurface>,
    position: (f64, f64),
    axes: Axes,
    /// The serial of a tip down in the frame being built.
    down_serial: Option<u32>,
    /// The serial of the last tip down, for a title bar's release.
    last_serial: u32,
    /// The presenter cancelled the stroke; the tip is ignored until it lifts.
    cancelled: bool,
    routed: Option<Routed>,
}

/// Where a tool's last frame went.
#[derive(Clone, PartialEq)]
enum Routed {
    Task(TaskObjectId),
    /// A widget or title bar, touched by the tip as a finger.
    Finger(WlSurface),
}

impl Tablets {
    /// Version 1: tools and pads only, no dials to follow.
    pub(super) fn bind(globals: &GlobalList, qh: &QueueHandle<App>, seats: &[WlSeat]) -> Self {
        let mut tablets = Self {
            manager: globals.bind(qh, 1..=1, ()).ok(),
            ..Self::default()
        };
        for seat in seats {
            tablets.add_seat(seat, qh);
        }
        tablets
    }

    pub(super) fn add_seat(&mut self, seat: &WlSeat, qh: &QueueHandle<App>) {
        let Some(manager) = &self.manager else {
            return;
        };
        if self.seats.iter().any(|(known, _)| known == seat) {
            return;
        }
        self.seats
            .push((seat.clone(), manager.get_tablet_seat(seat, qh, ())));
    }

    /// The stroke each touching tool holds is over: the presenter cancelled
    /// it with the rest of the contacts.
    pub(super) fn cancel_strokes(&mut self) {
        for (_, tool) in &mut self.tools {
            tool.cancelled |= tool.axes.contact;
            tool.routed = None;
        }
    }

    fn tool(&mut self, proxy: &ZwpTabletToolV2) -> Option<&mut Tool> {
        self.tools
            .iter_mut()
            .find_map(|(known, tool)| (known == proxy).then_some(tool))
    }
}

impl App {
    /// A seat went away: its tools leave whatever they were on.
    pub(super) fn remove_tablet_seat(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: &WlSeat,
    ) {
        let gone: Vec<_> = self
            .tablets
            .tools
            .iter()
            .filter(|(_, tool)| &tool.seat == seat)
            .map(|(proxy, _)| proxy.clone())
            .collect();
        for proxy in gone {
            self.remove_tool(conn, qh, &proxy);
        }
        self.tablets.seats.retain(|(known, tablet_seat)| {
            if known == seat {
                tablet_seat.destroy();
            }
            known != seat
        });
    }

    fn remove_tool(&mut self, conn: &Connection, qh: &QueueHandle<Self>, proxy: &ZwpTabletToolV2) {
        if let Some(tool) = self.tablets.tool(proxy) {
            tool.surface = None;
            tool.axes.contact = false;
            tool.axes.buttons = 0;
            self.tool_frame(conn, qh, proxy, 0);
        }
        self.tablets.tools.retain(|(known, _)| known != proxy);
        proxy.destroy();
    }

    /// Send what one tool frame changed.
    fn tool_frame(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        proxy: &ZwpTabletToolV2,
        millis: u32,
    ) {
        let Some(tool) = self.tablets.tool(proxy) else {
            return;
        };
        let down_serial = tool.down_serial.take();
        if let Some(serial) = down_serial {
            tool.last_serial = serial;
        }
        if tool.cancelled && !tool.axes.contact {
            tool.cancelled = false;
        }
        let (cancelled, contact) = (tool.cancelled, tool.axes.contact);
        let surface = tool.surface.clone();
        let position = tool.position;
        let seat = tool.seat.clone();
        // A task that closed has already cancelled what it held.
        let previous = tool.routed.clone().filter(|routed| match routed {
            Routed::Task(object) => self.tasks.contains_key(object),
            Routed::Finger(_) => true,
        });
        let destination = if cancelled {
            None
        } else if contact && previous.is_some() {
            // A tip stays on what it touched until it lifts, as a finger does.
            previous.clone()
        } else {
            surface.as_ref().and_then(|surface| {
                if let Some(object) = self.task_for_surface(surface) {
                    Some(Routed::Task(object))
                } else if self.widgets.has_surface(surface)
                    || self.title_bar_at(surface, position).is_some()
                {
                    Some(Routed::Finger(surface.clone()))
                } else {
                    None
                }
            })
        };
        if previous != destination {
            match previous {
                Some(Routed::Task(object)) => {
                    self.send_tool(object, StylusFrame::default(), millis);
                }
                Some(Routed::Finger(_)) => self.lift_finger(conn, qh, &seat, proxy, millis),
                None => {}
            }
        }
        if let Some(tool) = self.tablets.tool(proxy) {
            tool.routed.clone_from(&destination);
        }
        match destination {
            Some(Routed::Task(object)) => {
                if let (Some(serial), Some(surface)) = (down_serial, &surface) {
                    self.activation.input(serial, &seat, surface);
                    self.clipboard.serial(serial);
                    self.text_input.note_touch();
                }
                let fixed = self.fixed_position(object, position);
                let Some(tool) = self.tablets.tool(proxy) else {
                    return;
                };
                let frame = tool.axes.frame(fixed);
                self.send_tool(object, frame, millis);
            }
            Some(Routed::Finger(surface)) => {
                if let Some(serial) = down_serial {
                    if !self.widget_touch_down(PEN_TOUCH_ID, &surface, position, millis) {
                        let tip = (serial, millis, PEN_TOUCH_ID);
                        self.title_bar_touched(conn, qh, Some(&seat), &surface, tip, position);
                    }
                } else if contact {
                    self.widget_touch_motion(PEN_TOUCH_ID, position, millis);
                } else {
                    self.lift_finger(conn, qh, &seat, proxy, millis);
                }
            }
            None => {}
        }
    }

    fn lift_finger(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: &WlSeat,
        proxy: &ZwpTabletToolV2,
        millis: u32,
    ) {
        let serial = self.tablets.tool(proxy).map_or(0, |tool| tool.last_serial);
        if !self.widget_touch_up(PEN_TOUCH_ID, millis) {
            self.title_bar_released(conn, qh, Some(seat), (serial, millis, PEN_TOUCH_ID));
        }
    }

    fn send_tool(&mut self, object: TaskObjectId, frame: StylusFrame, millis: u32) {
        let sent = monotonic_timestamp_nanos()
            .map(|now| {
                if millis == 0 {
                    self.tablets.times.received(now)
                } else {
                    self.tablets.times.event(millis, None, now)
                }
            })
            .and_then(|time| self.send_stylus(object, frame, time));
        if let Err(error) = sent {
            self.fail(&error);
        }
    }
}

impl Tool {
    fn new(seat: WlSeat) -> Self {
        Self {
            seat,
            surface: None,
            position: (0.0, 0.0),
            axes: Axes::default(),
            down_serial: None,
            last_serial: 0,
            cancelled: false,
            routed: None,
        }
    }
}

/// A tool's state apart from where it is.
#[derive(Clone, Copy, Debug, Default)]
struct Axes {
    eraser: bool,
    contact: bool,
    /// [`stylus::PRIMARY`] and [`stylus::SECONDARY`].
    buttons: u8,
    pressure: u16,
    distance: u16,
    tilt: (f64, f64),
}

impl Axes {
    /// The record for a tool in range at `position` (16.16, task-local).
    fn frame(&self, (x_fixed, y_fixed): (i32, i32)) -> StylusFrame {
        let mut state = stylus::PROXIMITY | self.buttons;
        if self.contact {
            state |= stylus::CONTACT;
        }
        if self.eraser {
            state |= stylus::ERASER;
        }
        StylusFrame {
            state,
            x_fixed,
            y_fixed,
            pressure: if self.contact { self.pressure } else { 0 },
            distance: if self.contact { 0 } else { self.distance },
            tilt_x: centidegrees(self.tilt.0),
            tilt_y: centidegrees(self.tilt.1),
        }
    }
}

/// Wayland tilt degrees as the wire's hundredths, within the horizon.
#[allow(clippy::cast_possible_truncation)] // Clamped to +-9000 first.
fn centidegrees(degrees: f64) -> i16 {
    let limit = f64::from(stylus::MAX_TILT_CENTIDEGREES);
    (degrees * 100.0).round().clamp(-limit, limit) as i16
}

/// Wayland's normalized axes, 0..=65535, as the wire's.
fn normalized(value: u32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

impl Dispatch<ZwpTabletManagerV2, ()> for App {
    fn event(
        _: &mut Self,
        _: &ZwpTabletManagerV2,
        _: <ZwpTabletManagerV2 as Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTabletSeatV2, ()> for App {
    fn event(
        app: &mut Self,
        tablet_seat: &ZwpTabletSeatV2,
        event: zwp_tablet_seat_v2::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_seat_v2::Event::ToolAdded { id } = event {
            let seat = app
                .tablets
                .seats
                .iter()
                .find_map(|(seat, known)| (known == tablet_seat).then(|| seat.clone()));
            match seat {
                Some(seat) => app.tablets.tools.push((id, Tool::new(seat))),
                None => id.destroy(),
            }
        }
    }

    event_created_child!(App, ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<ZwpTabletToolV2, ()> for App {
    fn event(
        app: &mut Self,
        proxy: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        (): &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwp_tablet_tool_v2::{ButtonState, Event, Type};
        if let Event::Frame { time } = event {
            app.tool_frame(conn, qh, proxy, time);
            return;
        }
        if let Event::Removed = event {
            app.remove_tool(conn, qh, proxy);
            return;
        }
        let Some(tool) = app.tablets.tool(proxy) else {
            return;
        };
        let axes = &mut tool.axes;
        match event {
            Event::Type { tool_type } => {
                axes.eraser = tool_type == WEnum::Value(Type::Eraser);
            }
            Event::ProximityIn { surface, .. } => tool.surface = Some(surface),
            Event::ProximityOut => {
                tool.surface = None;
                axes.contact = false;
                axes.buttons = 0;
            }
            Event::Down { serial } => {
                axes.contact = true;
                tool.down_serial = Some(serial);
            }
            Event::Up => axes.contact = false,
            Event::Motion { x, y } => tool.position = (x, y),
            Event::Pressure { pressure } => axes.pressure = normalized(pressure),
            Event::Distance { distance } => axes.distance = normalized(distance),
            Event::Tilt { tilt_x, tilt_y } => axes.tilt = (tilt_x, tilt_y),
            Event::Button { button, state, .. } => {
                let bit = match button {
                    BTN_STYLUS => stylus::PRIMARY,
                    BTN_STYLUS2 => stylus::SECONDARY,
                    _ => return,
                };
                if state == WEnum::Value(ButtonState::Pressed) {
                    axes.buttons |= bit;
                } else {
                    axes.buttons &= !bit;
                }
            }
            _ => {}
        }
    }
}

/// Tablets and pads are announced with the seat; nothing here reads them.
impl Dispatch<ZwpTabletV2, ()> for App {
    fn event(
        _: &mut Self,
        tablet: &ZwpTabletV2,
        event: <ZwpTabletV2 as Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wayland_protocols::wp::tablet::zv2::client::zwp_tablet_v2::Event::Removed = event {
            tablet.destroy();
        }
    }
}

impl Dispatch<ZwpTabletPadV2, ()> for App {
    fn event(
        _: &mut Self,
        pad: &ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_pad_v2::Event::Removed = event {
            pad.destroy();
        }
    }

    event_created_child!(App, ZwpTabletPadV2, [
        zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadGroupV2, ()> for App {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadGroupV2,
        _: zwp_tablet_pad_group_v2::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(App, ZwpTabletPadGroupV2, [
        zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
        zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
    ]);
}

wayland_client::delegate_noop!(App: ignore ZwpTabletPadRingV2);
wayland_client::delegate_noop!(App: ignore ZwpTabletPadStripV2);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_has_distance_and_contact_has_pressure() {
        let mut axes = Axes {
            eraser: true,
            buttons: stylus::SECONDARY,
            pressure: 40_000,
            distance: 1_000,
            tilt: (10.0, -20.5),
            ..Axes::default()
        };
        let hover = axes.frame((5 << 16, 6 << 16));
        assert_eq!(
            hover,
            StylusFrame {
                state: stylus::PROXIMITY | stylus::ERASER | stylus::SECONDARY,
                x_fixed: 5 << 16,
                y_fixed: 6 << 16,
                pressure: 0,
                distance: 1_000,
                tilt_x: 1_000,
                tilt_y: -2_050,
            }
        );
        axes.contact = true;
        let tip = axes.frame((0, 0));
        assert_eq!(tip.state & stylus::CONTACT, stylus::CONTACT);
        assert_eq!((tip.pressure, tip.distance), (40_000, 0));
    }

    #[test]
    fn tilt_is_hundredths_of_a_degree_within_the_horizon() {
        assert_eq!(centidegrees(0.0), 0);
        assert_eq!(centidegrees(-12.345), -1_235);
        assert_eq!(centidegrees(90.0), 9_000);
        assert_eq!(centidegrees(120.0), 9_000);
        assert_eq!(centidegrees(-91.0), -9_000);
        assert_eq!(normalized(70_000), u16::MAX);
        assert_eq!(normalized(512), 512);
    }
}
