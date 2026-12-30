//! Direct, nonblocking input writer. Composer only delegates the socket once.
use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_denial_protocol::{InputEvent, TouchAction};
use droidloom_input_protocol::{
    LOCK_CAPS, LOCK_NUM, MAX_POINTER_ID, PROTOCOL_MAJOR, RECORD_BYTES, StylusFrame,
    encode_controller, encode_controller_focus, encode_display_power, encode_key, encode_scroll,
    encode_stylus, encode_touch, scale_fixed, stylus,
};
use std::{
    collections::{BTreeMap, VecDeque},
    os::fd::{AsFd, AsRawFd, OwnedFd, RawFd},
};

const QUEUE_LIMIT: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Route {
    pub task: u64,
    pub display: u32,
    pub incarnation: u64,
}

#[derive(Default)]
pub(super) struct DirectInput {
    socket: Option<SeqPacket>,
    /// Records, an arriving controller's with a duplicate of its descriptor.
    queue: VecDeque<([u8; RECORD_BYTES], Option<OwnedFd>)>,
    pointers: BTreeMap<(u32, u32), (u32, Route)>,
    generation: u64,
    requested: bool,
    power: Option<bool>,
    /// Host game controllers, kept to hand over again after a reconnect.
    controllers: BTreeMap<u32, OwnedFd>,
    /// The task controllers go to, as task and incarnation.
    controller_focus: Option<(u64, u64)>,
    /// The route Android shows the stylus in, hovering or touching.
    stylus: Option<Route>,
    /// The host keyboard's lock state, sent with each key.
    locks: u16,
}

impl DirectInput {
    pub fn next_request(&mut self) -> Option<u64> {
        if self.socket.is_some() || self.requested {
            return None;
        }
        self.generation = self
            .generation
            .checked_add(1)
            .expect("input generation exhausted");
        self.requested = true;
        Some(self.generation)
    }

    pub fn attach(&mut self, generation: u64, wire: u16, fd: OwnedFd) -> Result<bool, String> {
        if generation != self.generation || !self.requested {
            return Ok(false);
        }
        if wire != PROTOCOL_MAJOR {
            return Err(format!("native input wire ABI {wire} != {PROTOCOL_MAJOR}"));
        }
        let socket = SeqPacket::from_owned_fd(fd).map_err(|e| e.to_string())?;
        if socket.peer_credentials().map_err(|e| e.to_string())?.pid == 0 {
            return Err("native input descriptor is not connected".into());
        }
        socket.set_nonblocking(true).map_err(|e| e.to_string())?;
        self.disconnect();
        self.socket = Some(socket);
        if let Some(power) = self.power {
            self.enqueue(encode_display_power(power))?;
        }
        // A new connection starts with no controllers and none focused.
        let ids: Vec<u32> = self.controllers.keys().copied().collect();
        for id in ids {
            self.enqueue_controller(id)?;
        }
        if self.controller_focus.is_some() {
            self.enqueue(
                encode_controller_focus(self.controller_focus).map_err(|e| e.to_string())?,
            )?;
        }
        Ok(true)
    }

    /// A host controller arrived; Android receives it now or on connection.
    pub fn add_controller(&mut self, id: u32, fd: OwnedFd) -> Result<(), String> {
        self.controllers.insert(id, fd);
        if self.socket.is_some() {
            self.enqueue_controller(id)?;
        }
        Ok(())
    }

    pub fn remove_controller(&mut self, id: u32) -> Result<(), String> {
        if self.controllers.remove(&id).is_some() && self.socket.is_some() {
            self.enqueue(encode_controller(id, false).map_err(|e| e.to_string())?)?;
        }
        Ok(())
    }

    /// The host keyboard's Caps Lock and Num Lock.
    pub fn set_locks(&mut self, caps: bool, num: bool) {
        self.locks = if caps { LOCK_CAPS } else { 0 } | if num { LOCK_NUM } else { 0 };
    }

    /// Name the task that has the keyboard and so receives controller input,
    /// or none. Android cancels the keys any other task still holds.
    pub fn set_controller_focus(&mut self, route: Option<Route>) -> Result<(), String> {
        let focus = route.map(|route| (route.task, route.incarnation));
        if focus == self.controller_focus {
            return Ok(());
        }
        self.controller_focus = focus;
        if self.socket.is_some() {
            self.enqueue(encode_controller_focus(focus).map_err(|e| e.to_string())?)?;
        }
        Ok(())
    }

    fn enqueue_controller(&mut self, id: u32) -> Result<(), String> {
        let Some(fd) = self.controllers.get(&id) else {
            return Ok(());
        };
        let duplicate = fd.try_clone().map_err(|e| e.to_string())?;
        let record = encode_controller(id, true).map_err(|e| e.to_string())?;
        self.enqueue_with(record, Some(duplicate))
    }

    pub fn disconnect(&mut self) {
        self.socket = None; // EOF makes InputFlinger cancel held input.
        self.queue.clear();
        self.pointers.clear();
        self.stylus = None;
        self.requested = false;
    }

    pub fn set_power(&mut self, power: bool) -> Result<(), String> {
        if self.power == Some(power) {
            return Ok(());
        }
        self.power = Some(power);
        if self.socket.is_some() {
            self.enqueue(encode_display_power(power))?;
        }
        if !power {
            // The receiver resets its shared gesture and the stylus on power-off.
            self.pointers.clear();
            self.stylus = None;
        }
        Ok(())
    }

    pub fn cancel_all(&mut self, timestamp: u64) -> Result<(), String> {
        while let Some((_, (_, route))) = self.pointers.first_key_value() {
            let display = route.display;
            self.cancel_display(display, timestamp)?;
        }
        self.cancel_stylus(timestamp)
    }

    pub fn retire_route(&mut self, route: Route, timestamp: u64) -> Result<(), String> {
        if self.pointers.values().any(|(_, owner)| *owner == route) {
            self.cancel_display(route.display, timestamp)?;
        }
        if self.stylus == Some(route) {
            self.cancel_stylus(timestamp)?;
        }
        Ok(())
    }

    /// Whether Android shows the stylus in `route`.
    pub fn holds_stylus(&self, route: Route) -> bool {
        self.stylus == Some(route)
    }

    /// End the stylus where Android shows it: a stroke is cancelled, a hover
    /// left, held buttons released.
    fn cancel_stylus(&mut self, timestamp: u64) -> Result<(), String> {
        let Some(route) = self.stylus.take() else {
            return Ok(());
        };
        let frame = StylusFrame {
            state: stylus::CANCEL,
            ..StylusFrame::default()
        };
        let record = encode_stylus(
            route.display,
            route.task,
            timestamp,
            &frame,
            route.incarnation,
        )
        .map_err(|e| e.to_string())?;
        self.enqueue(record)
    }

    /// Send one stylus frame: logical coordinates become buffer pixels, the
    /// rest travels as the presenter read it from the tablet tool.
    pub fn send_stylus(
        &mut self,
        route: Route,
        scale: (u32, u32),
        timestamp: u64,
        mut frame: StylusFrame,
    ) -> Result<(), String> {
        if self.socket.is_none() {
            return Err("native input is reconnecting".into());
        }
        if frame.state & stylus::PROXIMITY == 0 && self.stylus != Some(route) {
            return Ok(()); // Android shows no stylus there to take away.
        }
        let (Ok(x), Ok(y)) = (
            scale_fixed(frame.x_fixed, scale.0, scale.1),
            scale_fixed(frame.y_fixed, scale.0, scale.1),
        ) else {
            return self.fail("invalid stylus scale or coordinates");
        };
        (frame.x_fixed, frame.y_fixed) = (x, y);
        let record = encode_stylus(
            route.display,
            route.task,
            timestamp,
            &frame,
            route.incarnation,
        )
        .or_else(|error| self.fail(&format!("invalid native input: {error}")))?;
        self.stylus = (frame.state & stylus::PROXIMITY != 0).then_some(route);
        self.enqueue(record)
    }

    fn cancel_display(&mut self, display: u32, timestamp: u64) -> Result<(), String> {
        // Android's injected device/verifier stream is shared across task routes.
        // Cancel each route, including the accepted owner and any ignored
        // cross-task lifetimes. Mouse-as-touch participates in the same stream.
        let mut routes = Vec::new();
        for ((owned_display, _), (id, route)) in &self.pointers {
            if *owned_display == display && !routes.iter().any(|(_, owner)| owner == route) {
                routes.push((*id, *route));
            }
        }
        for (id, route) in routes {
            let record = encode_touch(
                display,
                route.task,
                timestamp,
                TouchAction::Cancel as u8,
                id,
                0,
                0,
                0,
                route.incarnation,
            )
            .map_err(|e| e.to_string())?;
            self.enqueue(record)?;
        }
        self.pointers
            .retain(|(owned_display, _), _| *owned_display != display);
        Ok(())
    }

    pub fn send(
        &mut self,
        mut route: Route,
        scale: (u32, u32),
        serial: u64,
        timestamp: u64,
        event: InputEvent,
    ) -> Result<(), String> {
        if self.socket.is_none() {
            return Err("native input is reconnecting".into());
        }
        let record = match event {
            InputEvent::Touch {
                action,
                pointer_id,
                x_fixed,
                y_fixed,
                pressure,
            } => {
                if action == TouchAction::Cancel {
                    return self.cancel_display(route.display, timestamp);
                }
                // Validate before changing ownership; invalid input must not leave
                // a local pointer that was never delivered to the receiver.
                let (x, y) = match (
                    scale_fixed(x_fixed, scale.0, scale.1),
                    scale_fixed(y_fixed, scale.0, scale.1),
                ) {
                    (Ok(x), Ok(y)) => (x, y),
                    _ => return self.fail("invalid touch scale or coordinates"),
                };
                let key = (route.display, pointer_id);
                let android_id = match action {
                    TouchAction::Down => {
                        if self.pointers.contains_key(&key) {
                            return self.fail("duplicate touch down");
                        }
                        let Some(id) = (0..=MAX_POINTER_ID).find(|candidate| {
                            !self.pointers.iter().any(|((display, _), (id, _))| {
                                *display == route.display && id == candidate
                            })
                        }) else {
                            return self.fail("touch identities exhausted");
                        };
                        self.pointers.insert(key, (id, route));
                        id
                    }
                    TouchAction::Motion | TouchAction::Up | TouchAction::Cancel => {
                        let Some((id, original)) = self.pointers.get(&key).copied() else {
                            return Ok(());
                        };
                        route = original;
                        if action == TouchAction::Up {
                            self.pointers.remove(&key);
                        }
                        id
                    }
                };
                encode_touch(
                    route.display,
                    route.task,
                    timestamp,
                    action as u8,
                    android_id,
                    x,
                    y,
                    pressure,
                    route.incarnation,
                )
            }
            InputEvent::Key {
                action,
                keycode,
                repeat,
            } => encode_key(
                route.display,
                route.task,
                timestamp,
                action as u8,
                keycode,
                repeat,
                self.locks,
                serial,
                route.incarnation,
            ),
            InputEvent::Scroll {
                x_fixed,
                y_fixed,
                vertical_fixed,
                horizontal_fixed,
            } => {
                let (x, y) = match (
                    scale_fixed(x_fixed, scale.0, scale.1),
                    scale_fixed(y_fixed, scale.0, scale.1),
                ) {
                    (Ok(x), Ok(y)) => (x, y),
                    _ => return self.fail("invalid scroll scale or coordinates"),
                };
                encode_scroll(
                    route.display,
                    route.task,
                    timestamp,
                    x,
                    y,
                    vertical_fixed,
                    horizontal_fixed,
                    route.incarnation,
                )
            }
            InputEvent::Navigation { .. } => {
                return Err("navigation injection is not implemented".into());
            }
        }
        .or_else(|error| self.fail(&format!("invalid native input: {error}")))?;
        self.enqueue(record)
    }

    fn enqueue(&mut self, record: [u8; RECORD_BYTES]) -> Result<(), String> {
        self.enqueue_with(record, None)
    }

    fn enqueue_with(
        &mut self,
        record: [u8; RECORD_BYTES],
        descriptor: Option<OwnedFd>,
    ) -> Result<(), String> {
        self.flush()?;
        if self.queue.len() == QUEUE_LIMIT {
            return self.fail("native input queue exhausted; cancelling stream");
        }
        self.queue.push_back((record, descriptor));
        self.flush()
    }

    pub fn flush(&mut self) -> Result<(), String> {
        while let (Some(socket), Some((record, descriptor))) =
            (self.socket.as_ref(), self.queue.front())
        {
            let descriptors: &[_] = match descriptor {
                Some(fd) => &[fd.as_fd()],
                None => &[],
            };
            match socket.send_record(record, descriptors) {
                Ok(()) => {
                    self.queue.pop_front();
                }
                Err(IpcError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(IpcError::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return self.fail(&format!("native input disconnected: {error}")),
            }
        }
        Ok(())
    }

    fn fail<T>(&mut self, message: &str) -> Result<T, String> {
        self.disconnect();
        Err(message.into())
    }

    pub fn fd(&self) -> Option<(RawFd, i16)> {
        self.socket.as_ref().map(|s| {
            (
                s.as_fd().as_raw_fd(),
                libc::POLLIN
                    | if self.queue.is_empty() {
                        0
                    } else {
                        libc::POLLOUT
                    },
            )
        })
    }

    pub fn notify_ready(&mut self, descriptors: &[libc::pollfd]) {
        if let Some((fd, _)) = self.fd() {
            if descriptors.iter().any(|p| {
                p.fd == fd
                    && p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)
                        != 0
            }) {
                self.disconnect();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use droidloom_denial_ipc::ProtocolSocket;
    use droidloom_denial_protocol::{AndroidMessage, KeyAction};
    use droidloom_input_protocol::{Payload, Record, decode};

    fn route() -> Route {
        Route {
            task: 42,
            display: 0,
            incarnation: 7,
        }
    }
    fn key() -> InputEvent {
        InputEvent::Key {
            action: KeyAction::Down,
            keycode: 30,
            repeat: 0,
        }
    }
    fn touch(id: u32, action: TouchAction) -> InputEvent {
        InputEvent::Touch {
            action,
            pointer_id: id,
            x_fixed: 2 << 16,
            y_fixed: -(3 << 16),
            pressure: u16::MAX,
        }
    }
    fn connected() -> (DirectInput, SeqPacket) {
        let (writer, receiver) = SeqPacket::pair().unwrap();
        receiver
            .set_io_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let mut input = DirectInput::default();
        let generation = input.next_request().unwrap();
        input
            .attach(
                generation,
                PROTOCOL_MAJOR,
                writer.as_fd().try_clone_to_owned().unwrap(),
            )
            .unwrap();
        (input, receiver)
    }
    fn sample(receiver: &SeqPacket) -> droidloom_input_protocol::Sample {
        let record = receiver.receive_record().unwrap();
        let Record::Input(sample) = decode(&record.bytes).unwrap() else {
            panic!("expected input");
        };
        sample
    }
    fn small_send_buffer(input: &DirectInput) {
        let fd = input.fd().unwrap().0;
        let size: i32 = 4096;
        // SAFETY: live socket, exact initialized integer buffer and size.
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const size).cast(),
                    libc::socklen_t::try_from(std::mem::size_of_val(&size)).unwrap(),
                )
            },
            0
        );
    }

    #[test]
    fn handoff_transfers_the_writer_and_does_not_retain_a_composer_duplicate() {
        let (composer, host) = SeqPacket::pair().unwrap();
        let composer = ProtocolSocket::new(composer);
        let host = ProtocolSocket::new(host);
        let (writer, receiver) = SeqPacket::pair().unwrap();
        let mut input = DirectInput::default();
        let generation = input.next_request().unwrap();
        composer
            .send_android(
                &AndroidMessage::BindInputChannel {
                    generation,
                    wire: PROTOCOL_MAJOR,
                },
                &[writer.as_fd()],
            )
            .unwrap();
        drop(writer);
        let handoff = host.receive_android().unwrap();
        input
            .attach(
                generation,
                PROTOCOL_MAJOR,
                handoff.descriptors.into_iter().next().unwrap().fd,
            )
            .unwrap();
        input.set_locks(false, true);
        input.send(route(), (1, 1), 55, 100, key()).unwrap();
        assert_eq!(
            sample(&receiver).payload,
            Payload::Key {
                repeat: 0,
                locks: LOCK_NUM,
                serial: 55
            }
        );
        input.disconnect();
        assert!(receiver.receive_record().is_err()); // Native receiver can now cancel held input.
    }

    #[test]
    fn controllers_and_their_focus_are_handed_over_again_on_each_connection() {
        let mut input = DirectInput::default();
        let (device, _peer) = SeqPacket::pair().unwrap();
        // Known before any connection: sent once one exists.
        input
            .add_controller(4, device.as_fd().try_clone_to_owned().unwrap())
            .unwrap();
        input.set_controller_focus(Some(route())).unwrap();
        for _ in 0..2 {
            let (writer, receiver) = SeqPacket::pair().unwrap();
            receiver
                .set_io_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let generation = input.next_request().unwrap();
            input
                .attach(
                    generation,
                    PROTOCOL_MAJOR,
                    writer.as_fd().try_clone_to_owned().unwrap(),
                )
                .unwrap();
            let attach = receiver.receive_record().unwrap();
            assert_eq!(
                decode(&attach.bytes),
                Ok(Record::Controller {
                    id: 4,
                    attached: true
                })
            );
            assert_eq!(attach.descriptors.len(), 1);
            let focus = receiver.receive_record().unwrap();
            assert_eq!(
                decode(&focus.bytes),
                Ok(Record::ControllerFocus(Some((42, 7))))
            );
            assert!(focus.descriptors.is_empty());
            input.disconnect();
        }
        let (mut input, receiver) = {
            let (writer, receiver) = SeqPacket::pair().unwrap();
            receiver
                .set_io_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let generation = input.next_request().unwrap();
            input
                .attach(
                    generation,
                    PROTOCOL_MAJOR,
                    writer.as_fd().try_clone_to_owned().unwrap(),
                )
                .unwrap();
            (input, receiver)
        };
        receiver.receive_record().unwrap();
        receiver.receive_record().unwrap();
        // Unchanged focus sends nothing; a change and a removal do.
        input.set_controller_focus(Some(route())).unwrap();
        input.set_controller_focus(None).unwrap();
        input.remove_controller(4).unwrap();
        input.remove_controller(4).unwrap();
        assert_eq!(
            decode(&receiver.receive_record().unwrap().bytes),
            Ok(Record::ControllerFocus(None))
        );
        assert_eq!(
            decode(&receiver.receive_record().unwrap().bytes),
            Ok(Record::Controller {
                id: 4,
                attached: false
            })
        );
        input.disconnect();
        assert!(receiver.receive_record().is_err());
    }

    #[test]
    fn scroll_is_scaled_to_buffer_pixels_and_keeps_its_notches() {
        let (mut input, receiver) = connected();
        let scroll = InputEvent::Scroll {
            x_fixed: 10 << 16,
            y_fixed: 4 << 16,
            vertical_fixed: -(1 << 15),
            horizontal_fixed: 1 << 16,
        };
        input.send(route(), (3, 2), 1, 100, scroll).unwrap();
        let sample = sample(&receiver);
        assert_eq!((sample.task, sample.incarnation), (42, 7));
        assert_eq!(
            sample.payload,
            Payload::Scroll {
                x: 15.0,
                y: 6.0,
                vertical: -0.5,
                horizontal: 1.0
            }
        );
    }

    #[test]
    fn stylus_frames_are_scaled_and_cancelled_where_android_shows_the_pen() {
        let (mut input, receiver) = connected();
        let frame = StylusFrame {
            state: stylus::PROXIMITY | stylus::CONTACT | stylus::PRIMARY,
            x_fixed: 10 << 16,
            y_fixed: 4 << 16,
            pressure: u16::MAX,
            distance: 0,
            tilt_x: 1_500,
            tilt_y: -2_000,
        };
        input.send_stylus(route(), (3, 2), 100, frame).unwrap();
        let sent = sample(&receiver);
        assert_eq!((sent.task, sent.action), (42, frame.state));
        assert_eq!(
            sent.payload,
            Payload::Stylus {
                x: 15.0,
                y: 6.0,
                pressure: 1.0,
                distance: 0.0,
                tilt_x: 15.0,
                tilt_y: -20.0
            }
        );
        assert!(input.holds_stylus(route()));
        // Another task's retirement leaves the pen alone; its own cancels it.
        let other = Route {
            task: 43,
            ..route()
        };
        input.retire_route(other, 110).unwrap();
        assert!(input.holds_stylus(route()));
        input.cancel_all(120).unwrap();
        let cancelled = sample(&receiver);
        assert_eq!((cancelled.task, cancelled.action), (42, stylus::CANCEL));
        assert!(!input.holds_stylus(route()));
        // Out of range where Android shows no pen sends nothing.
        let away = StylusFrame::default();
        input.send_stylus(route(), (1, 1), 130, away).unwrap();
        input.send(route(), (1, 1), 1, 140, key()).unwrap();
        assert!(matches!(sample(&receiver).payload, Payload::Key { .. }));
    }

    #[test]
    fn fractional_scale_pointer_ids_and_original_incarnations_survive_focus_changes() {
        let (mut input, receiver) = connected();
        input
            .send(route(), (3, 2), 1, 100, touch(u32::MAX, TouchAction::Down))
            .unwrap();
        let down = sample(&receiver);
        assert_eq!((down.task, down.incarnation, down.code), (42, 7, 0));
        assert_eq!(
            down.payload,
            Payload::Touch {
                x: 3.0,
                y: -4.5,
                pressure: 1.0
            }
        );
        input
            .send(route(), (1, 1), 2, 101, touch(99, TouchAction::Down))
            .unwrap();
        assert_eq!(sample(&receiver).code, 1);
        input
            .send(
                Route {
                    task: 43,
                    incarnation: 8,
                    ..route()
                },
                (1, 1),
                3,
                102,
                touch(u32::MAX, TouchAction::Up),
            )
            .unwrap();
        let up = sample(&receiver);
        assert_eq!((up.task, up.incarnation, up.code), (42, 7, 0));
    }

    #[test]
    fn backpressure_keeps_fifo_order_and_wakes_for_writability_only_while_queued() {
        let (mut input, receiver) = connected();
        small_send_buffer(&input);
        assert_eq!(input.fd().unwrap().1 & libc::POLLOUT, 0);
        for serial in 1..=80 {
            input.send(route(), (1, 1), serial, serial, key()).unwrap();
        }
        assert!(!input.queue.is_empty());
        assert_ne!(input.fd().unwrap().1 & libc::POLLOUT, 0);
        for serial in 1..=80 {
            assert_eq!(
                sample(&receiver).payload,
                Payload::Key {
                    repeat: 0,
                    locks: 0,
                    serial
                }
            );
            input.flush().unwrap();
        }
        assert!(input.queue.is_empty());
        assert_eq!(input.fd().unwrap().1 & libc::POLLOUT, 0);
    }

    #[test]
    fn overflow_cancels_the_connection_and_stale_handoffs_cannot_rebind_it() {
        let (mut input, _receiver) = connected();
        small_send_buffer(&input);
        let previous = input.generation;
        let mut cancelled = false;
        for serial in 1..=1000 {
            if input.send(route(), (1, 1), serial, serial, key()).is_err() {
                cancelled = true;
                break;
            }
        }
        assert!(cancelled && input.fd().is_none() && input.queue.is_empty());
        let generation = input.next_request().unwrap();
        assert!(generation > previous);
        let (writer, _) = SeqPacket::pair().unwrap();
        assert!(
            !input
                .attach(
                    previous,
                    PROTOCOL_MAJOR,
                    writer.as_fd().try_clone_to_owned().unwrap()
                )
                .unwrap()
        );
        assert!(
            input
                .attach(
                    generation,
                    PROTOCOL_MAJOR + 1,
                    writer.as_fd().try_clone_to_owned().unwrap()
                )
                .is_err()
        );
    }

    #[test]
    fn disconnect_replays_power_on_the_new_connection_and_has_no_idle_write_wakeup() {
        let (mut input, receiver) = connected();
        input.set_power(false).unwrap();
        assert_eq!(
            decode(&receiver.receive_record().unwrap().bytes).unwrap(),
            Record::DisplayPower(false)
        );
        let fd = input.fd().unwrap().0;
        drop(receiver);
        input.notify_ready(&[libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: libc::POLLHUP,
        }]);
        let generation = input.next_request().unwrap();
        let (writer, receiver) = SeqPacket::pair().unwrap();
        input
            .attach(
                generation,
                PROTOCOL_MAJOR,
                writer.as_fd().try_clone_to_owned().unwrap(),
            )
            .unwrap();
        assert_eq!(
            decode(&receiver.receive_record().unwrap().bytes).unwrap(),
            Record::DisplayPower(false)
        );
        assert_eq!(input.fd().unwrap().1, libc::POLLIN);
    }

    #[test]
    fn route_retirement_cancels_shared_display_routes_and_pointer_but_not_other_displays() {
        let (mut input, receiver) = connected();
        let other = Route {
            task: 43,
            incarnation: 8,
            ..route()
        };
        let separate = Route {
            display: 1,
            ..route()
        };
        // Owner's ID is deliberately not the first key in the contact map.
        for (owner, id) in [(route(), 9), (route(), u32::MAX), (other, 1), (separate, 3)] {
            input
                .send(owner, (1, 1), 0, 100, touch(id, TouchAction::Down))
                .unwrap();
            sample(&receiver);
        }
        input.retire_route(other, 101).unwrap();
        let first = sample(&receiver);
        let second = sample(&receiver);
        assert_eq!(
            (first.action, second.action),
            (TouchAction::Cancel as u8, TouchAction::Cancel as u8)
        );
        assert_eq!((first.task, second.task), (43, 42));
        assert_eq!((first.incarnation, second.incarnation), (8, 7));
        assert_eq!(input.pointers.len(), 1);
        assert!(input.pointers.contains_key(&(1, 3)));
        for (owner, id) in [(route(), 9), (route(), u32::MAX), (other, 1)] {
            input
                .send(owner, (1, 1), 0, 102, touch(id, TouchAction::Up))
                .unwrap();
        }
        input
            .send(route(), (1, 1), 0, 103, touch(9, TouchAction::Down))
            .unwrap();
        let next = sample(&receiver);
        assert_eq!((next.action, next.code), (TouchAction::Down as u8, 0));
        input
            .send(route(), (1, 1), 0, 104, touch(9, TouchAction::Up))
            .unwrap();
        assert_eq!(sample(&receiver).action, TouchAction::Up as u8);
        input.retire_route(other, 105).unwrap(); // Already retired, no duplicate CANCEL.
        receiver.set_nonblocking(true).unwrap();
        assert!(
            matches!(receiver.receive_record(), Err(IpcError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn cancel_after_two_completed_down_records_retires_all_contacts_and_mouse() {
        let (mut input, receiver) = connected();
        for id in [0, 1, u32::MAX] {
            input
                .send(route(), (1, 1), 0, 100, touch(id, TouchAction::Down))
                .unwrap();
            sample(&receiver); // Each event is fully flushed, like down; frame().
        }
        input
            .send(route(), (0, 0), 0, 101, touch(99, TouchAction::Cancel))
            .unwrap();
        assert_eq!(sample(&receiver).action, TouchAction::Cancel as u8);
        assert!(input.pointers.is_empty());
        input
            .send(route(), (1, 1), 0, 102, touch(0, TouchAction::Down))
            .unwrap();
        assert_eq!(sample(&receiver).code, 0);
        input
            .send(route(), (1, 1), 0, 103, touch(0, TouchAction::Up))
            .unwrap();
        assert_eq!(sample(&receiver).action, TouchAction::Up as u8);
    }

    #[test]
    fn capability_or_seat_retirement_orders_cancel_after_queued_downs() {
        let (mut input, receiver) = connected();
        small_send_buffer(&input);
        for serial in 1..=80 {
            input.send(route(), (1, 1), serial, serial, key()).unwrap();
        }
        for id in [0, 1, u32::MAX] {
            input
                .send(route(), (1, 1), 0, 100, touch(id, TouchAction::Down))
                .unwrap();
        }
        input.cancel_all(101).unwrap();
        assert!(input.pointers.is_empty());
        input
            .send(route(), (1, 1), 0, 102, touch(0, TouchAction::Down))
            .unwrap();
        for _ in 0..80 {
            sample(&receiver);
            input.flush().unwrap();
        }
        for code in 0..3 {
            let down = sample(&receiver);
            assert_eq!((down.action, down.code), (TouchAction::Down as u8, code));
            input.flush().unwrap();
        }
        assert_eq!(sample(&receiver).action, TouchAction::Cancel as u8);
        let down = sample(&receiver);
        assert_eq!((down.action, down.code), (TouchAction::Down as u8, 0));
    }

    #[test]
    fn duplicate_and_invalid_downs_disconnect_without_phantom_contacts_then_recover() {
        for failure in 0..4 {
            let (mut input, receiver) = connected();
            input
                .send(route(), (1, 1), 0, 100, touch(0, TouchAction::Down))
                .unwrap();
            sample(&receiver);
            let (owner, scale, id) = match failure {
                0 => (route(), (1, 1), 0), // Duplicate identity.
                1 => (route(), (0, 1), 1),
                2 => (route(), (u32::MAX, 1), 1),
                _ => (
                    Route {
                        incarnation: 0,
                        ..route()
                    },
                    (1, 1),
                    1,
                ),
            };
            assert!(
                input
                    .send(owner, scale, 0, 101, touch(id, TouchAction::Down))
                    .is_err()
            );
            assert!(input.fd().is_none() && input.pointers.is_empty() && input.queue.is_empty());
            assert!(receiver.receive_record().is_err()); // EOF retires receiver's stream.
            let generation = input.next_request().unwrap();
            let (writer, next_receiver) = SeqPacket::pair().unwrap();
            input
                .attach(
                    generation,
                    PROTOCOL_MAJOR,
                    writer.as_fd().try_clone_to_owned().unwrap(),
                )
                .unwrap();
            input
                .send(route(), (1, 1), 0, 102, touch(0, TouchAction::Down))
                .unwrap();
            assert_eq!(sample(&next_receiver).code, 0);
            input
                .send(route(), (1, 1), 0, 103, touch(0, TouchAction::Up))
                .unwrap();
            assert_eq!(sample(&next_receiver).action, TouchAction::Up as u8);
        }
    }

    #[test]
    fn power_off_retires_contacts_and_pointer_then_accepts_a_fresh_down() {
        let (mut input, receiver) = connected();
        for id in [0, u32::MAX] {
            input
                .send(route(), (1, 1), 0, 100, touch(id, TouchAction::Down))
                .unwrap();
            sample(&receiver);
        }
        input.set_power(false).unwrap();
        assert_eq!(
            decode(&receiver.receive_record().unwrap().bytes).unwrap(),
            Record::DisplayPower(false)
        );
        assert!(input.pointers.is_empty());
        input.set_power(true).unwrap();
        assert_eq!(
            decode(&receiver.receive_record().unwrap().bytes).unwrap(),
            Record::DisplayPower(true)
        );
        input
            .send(route(), (1, 1), 0, 102, touch(0, TouchAction::Down))
            .unwrap();
        assert_eq!(sample(&receiver).code, 0);
    }
}
