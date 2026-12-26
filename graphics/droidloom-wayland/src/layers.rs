//! Direct Android layers on synchronized Wayland subsurfaces. No pixel copies
//! or rendering occur here. The SHM buffers represent constant colors.
use super::*;
use droidloom_denial_ipc::SeqPacket;
use droidloom_surface_bridge::lane;
use droidloom_surface_bridge::layers::{self as wire, Buffer, Layer, Request};
use std::collections::{BTreeSet, VecDeque};
use std::io::Write;
use std::os::fd::BorrowedFd;
use std::rc::Rc;
use wayland_client::protocol::{wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface};
use wayland_protocols::wp::alpha_modifier::v1::client::{
    wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1, wp_alpha_modifier_v1::WpAlphaModifierV1,
};

fn stage_batch(stream: &mut Stream, layers: Vec<wire::BatchLayer>, fds: Vec<OwnedFd>) {
    let mut descriptors: [Option<OwnedFd>; 4] = [const { None }; 4];
    for (slot, fd) in descriptors.iter_mut().zip(fds) {
        *slot = Some(fd);
    }
    for entry in layers {
        let fence = entry
            .fence_index
            .and_then(|index| descriptors[index].take());
        stream.staged.push(entry.layer, fence);
    }
}

pub(super) struct Globals {
    pub subcompositor: wl_subcompositor::WlSubcompositor,
    pub shm: wl_shm::WlShm,
    pub alpha: Option<WpAlphaModifierV1>,
    /// Denial's exact placement: layer edges on any task pixel.
    pub placement: Option<crate::exact_placement::DenialExactPlacementManagerV1>,
}
struct Source {
    metadata: Buffer,
    buffer: Option<wl_buffer::WlBuffer>,
    lanes: Vec<Lane>,
    ticket: Option<u64>,
    /// The DMA-BUF planes, kept only when the fences ride on them.
    planes: Vec<OwnedFd>,
}

/// One timeline for reads of an allocation. Its points complete in order, so
/// a read starts on it only once its previous read ended. A compositor may
/// keep a detached read until its next frame; a new read of the unchanged
/// allocation then starts on another lane, and its scene brings that frame.
struct Lane {
    sync: BufferSync,
    availability_wakeup: crate::fence_wakeup::FenceWakeup,
}

/// Reads one allocation may have in flight before a new one waits.
const MAX_LANES: usize = 4;

impl Source {
    /// A lane with no read in flight, if any.
    fn free_lane(&self, id: u64, reads: &[Read]) -> Option<usize> {
        (0..self.lanes.len()).find(|&lane| !reads.iter().any(|r| r.buffer == id && r.lane == lane))
    }

    /// Without explicit sync one `wl_buffer.release` ends every read of the
    /// buffer, so a buffer has one read at a time: a second, attached before
    /// a release in flight arrives, would end with the first.
    fn spare_timeline(&self, id: u64, reads: &[Read], explicit: bool) -> bool {
        (explicit && self.lanes.len() < MAX_LANES) || self.free_lane(id, reads).is_some()
    }
}

fn new_lane(
    syncobj: &SyncobjDevice,
    sync_manager: Option<&WpLinuxDrmSyncobjManagerV1>,
    qh: &QueueHandle<App>,
) -> Result<Lane, PresenterError> {
    let timeline = WaylandTimeline::create(syncobj)?;
    let proxy = match sync_manager {
        Some(manager) => {
            Some(manager.import_timeline(timeline.export_descriptor()?.as_fd(), qh, ()))
        }
        None => None,
    };
    // SAFETY: eventfd returns a new owned descriptor without pointers.
    let event = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if event < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(Lane {
        sync: BufferSync {
            timeline,
            proxy,
            next_point: 0,
            // SAFETY: ownership of the successful eventfd transfers once.
            release_wakeup: Some(unsafe { OwnedFd::from_raw_fd(event) }),
            release_due: None,
        },
        availability_wakeup: crate::fence_wakeup::FenceWakeup::default(),
    })
}
struct View {
    timeline: Option<frame_timeline::Surface>,
    surface: wl_surface::WlSurface,
    role: wl_subsurface::WlSubsurface,
    viewport: WpViewport,
    alpha: WpAlphaModifierSurfaceV1,
    placement: Option<crate::exact_placement::DenialExactPlacementV1>,
    sync: Option<WpLinuxDrmSyncobjSurfaceV1>,
    content: Option<Content>,
    solid: Option<(u32, wl_buffer::WlBuffer)>,
    geometry: Option<Geometry>,
    colour: colour::ViewColour,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Content {
    Buffer { id: u64, ticket: u64 },
    Solid(u32),
}

impl Content {
    fn new(layer: &Layer) -> Self {
        if layer.buffer == 0 {
            Self::Solid(layer.color)
        } else {
            Self::Buffer {
                id: layer.buffer,
                ticket: layer.ticket,
            }
        }
    }
}

impl View {
    fn source(&self) -> Option<(u64, u64)> {
        match self.content {
            Some(Content::Buffer { id, ticket }) => Some((id, ticket)),
            _ => None,
        }
    }

    /// The buffer area a new content changes: the sender's damage when it is
    /// relative to the read this view shows in the same place, else all of it.
    fn changed_area(&self, geometry_changed: bool, damage: Option<(u64, [u32; 4])>) -> [i32; 4] {
        match damage {
            Some((base, area))
                if !geometry_changed && self.source().is_some_and(|(_, shown)| shown == base) =>
            {
                area.map(|v| i32::try_from(v).unwrap_or(i32::MAX))
            }
            _ => [0, 0, i32::MAX, i32::MAX],
        }
    }

    fn update(
        &mut self,
        geometry: Geometry,
        content: Content,
        damage: Option<(u64, [u32; 4])>,
        apply: impl FnOnce(&mut Self, bool) -> Result<(), PresenterError>,
    ) -> Result<(), PresenterError> {
        let geometry_changed = self.geometry != Some(geometry);
        if !geometry_changed && self.content == Some(content) {
            // Keep the synchronized child's current state and GPU read. The
            // parent still commits the complete scene, including changed peers.
            return Ok(());
        }
        let [x, y, width, height] = self.changed_area(geometry_changed, damage);
        apply(self, geometry_changed)?;
        self.geometry = Some(geometry);
        self.content = Some(content);
        self.surface.damage_buffer(x, y, width, height);
        self.surface.commit();
        Ok(())
    }

    /// Show `clear`, a transparent pixel, instead of unmapping: a compositor
    /// may show a newly mapped surface's first buffer a frame late, and an
    /// empty full-window layer reads as a black flash.
    fn hide(&mut self, clear: &wl_buffer::WlBuffer) {
        if self.content.take().is_some() {
            if let Some(sync) = self.sync.take() {
                sync.destroy();
            }
            // The pixel neither holds the old crop nor covers what lies
            // below, and it shrinks into the window's corner: an old size
            // or position would stretch the surface tree's bounds past a
            // resized window. Showing again resends all of them.
            self.viewport.set_source(-1.0, -1.0, -1.0, -1.0);
            self.viewport.set_destination(-1, -1);
            self.role.set_position(0, 0);
            if let Some(placement) = self.placement.take() {
                placement.destroy();
            }
            self.surface.set_opaque_region(None);
            self.geometry = None;
            self.colour.clear_representation();
            self.surface.attach(Some(clear), 0, 0);
            self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            self.surface.commit();
        }
    }
}

fn recycle_views(
    views: &mut BTreeMap<u64, View>,
    spare: &mut Vec<View>,
    ids: &BTreeSet<u64>,
    clear: &wl_buffer::WlBuffer,
) {
    let removed: Vec<_> = views
        .keys()
        .filter(|id| !ids.contains(id))
        .copied()
        .collect();
    for id in removed {
        let mut view = views.remove(&id).expect("removed view exists");
        view.hide(clear);
        // Subsurface destruction unmaps immediately, even while the parent's
        // replacement transaction is blocked on an acquire fence. Retain the
        // role and synchronize its hiding/reassignment with that transaction.
        // Reassignment also needs fresh stacking relative to the new peers.
        spare.push(view);
    }
}

fn view_for_layer<'a>(
    views: &'a mut BTreeMap<u64, View>,
    spare: &mut Vec<View>,
    id: u64,
    create: impl FnOnce() -> Result<View, PresenterError>,
) -> Result<&'a mut View, PresenterError> {
    use std::collections::btree_map::Entry;
    match views.entry(id) {
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(entry) => Ok(entry.insert(match spare.pop() {
            Some(view) => view,
            None => create()?,
        })),
    }
}

/// Persistent Wayland state, independent of the producer's rotating buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    above: Option<u64>,
    destination: [i32; 4],
    /// The layer's own rectangle in task pixels, for exact placement.
    pixels: [i32; 4],
    source: [u32; 4],
    transform: u32,
    alpha: u32,
    opaque: bool,
}

impl Geometry {
    fn new(l: &Layer, above: Option<u64>, logical: (u32, u32), physical: (u32, u32)) -> Self {
        let [x, y, w, h] = l.destination;
        let edge = |v: i32, logical: u32, physical: u32| -> i32 {
            ((i64::from(v) * i64::from(logical) + i64::from(physical) / 2) / i64::from(physical))
                as i32
        };
        let dx = edge(x, logical.0, physical.0);
        let dy = edge(y, logical.1, physical.1);
        Self {
            above,
            destination: [
                dx,
                dy,
                (edge(x + w, logical.0, physical.0) - dx).max(1),
                (edge(y + h, logical.1, physical.1) - dy).max(1),
            ],
            pixels: l.destination,
            source: if l.buffer == 0 {
                [0, 0, 256, 256]
            } else {
                l.source
            },
            transform: l.transform,
            alpha: l.alpha,
            opaque: l.opaque && l.alpha == u32::MAX,
        }
    }
}
impl Drop for View {
    fn drop(&mut self) {
        self.timeline = None;
        if let Some(sync) = self.sync.take() {
            sync.destroy();
        }
        self.alpha.destroy();
        if let Some(placement) = self.placement.take() {
            placement.destroy();
        }
        self.viewport.destroy();
        self.role.destroy();
        self.surface.destroy();
        if let Some((_, buffer)) = self.solid.take() {
            buffer.destroy();
        }
    }
}
struct Read {
    buffer: u64,
    lane: usize,
    ticket: u64,
    point: u64,
    fence_sent: bool,
    /// A frame lane's read: its release goes to the app, not SurfaceFlinger.
    app: Option<AppRelease>,
    since: Instant,
    /// Reported as held off screen; each read is reported once.
    hold_reported: bool,
}

/// Frame-lane allocations and reads sit beside SurfaceFlinger's under this
/// bit. Android buffer IDs and SurfaceFlinger's tickets never set it; a scene
/// or allocation from SurfaceFlinger that does is refused.
const LANE_BIT: u64 = 1 << 63;
/// Frames one lane may queue while earlier ones wait for a grant.
const LANE_QUEUE: usize = 8;
/// Frames a lane's app may send `SurfaceFlinger` before one of them shows.
const LANE_COMPOSED: usize = 16;

/// Whether a lane frame is due with a grant presenting at `target`: one with
/// no desired present time is, as is one wanted before the middle of that
/// refresh, or more than a second after it, which SurfaceFlinger treats as
/// no time at all. Untargeted frames show at once.
fn lane_frame_due(present_at: Option<u64>, target: Option<(u64, u64)>) -> bool {
    match (present_at, target) {
        (Some(at), Some((present, period))) => {
            at <= present.saturating_add(period / 2) || at > present.saturating_add(1_000_000_000)
        }
        _ => true,
    }
}

/// Whether a fence has signalled, without waiting.
fn signalled(fence: BorrowedFd<'_>) -> bool {
    let mut poll = libc::pollfd {
        fd: fence.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, no timeout.
    unsafe { libc::poll(&mut poll, 1, 0) == 1 }
}

/// The rhythm of a lane's frames without a desired present time.
/// SurfaceFlinger renders at the app's rate and latches only on the vsyncs of
/// that rate, so a frame finished a little early or late still shows on the
/// same grid. Lanes show at Denial's every refresh: such a frame waits instead
/// until the refresh that keeps the app's whole number of refreshes per frame,
/// one refresh at most: the gaps come from frames the waiting itself slows,
/// and a slow menu leaves long ones. A frame that came late moves the grid
/// later, which gives the next ones more slack.
///
/// The time a frame takes is the app's own: from when the app finished the one
/// before, or got back the buffer it drew this one into if that came later,
/// until it finished this one. An app with no buffer left draws only once an
/// earlier frame leaves the display. Measured from frame to frame, a cadence
/// that makes frames wait would find the rate it imposes itself and keep the
/// app at it (60 fps for an app that draws 120, 30 for a 60 fps game on a
/// 60 Hz output).
#[derive(Default)]
struct Cadence {
    arrived_ns: Option<u64>,
    /// When the app last got each of its buffers back, until it sends a frame
    /// in it.
    returned: BTreeMap<u64, Moment>,
    /// Frames the app may still be drawing, oldest first: when it got the
    /// buffer back, and when the frame is finished.
    drawing: VecDeque<(Option<Moment>, Moment)>,
    /// When the app finished the last frame measured.
    drawn_ns: Option<u64>,
    /// The last eight times the app took for a frame, oldest overwritten.
    gaps_ns: [u64; 8],
    gaps: usize,
    /// When the refresh the last frame was shown for presents.
    shown_ns: Option<u64>,
    /// The frame waiting, and when the first refresh it waited for presents.
    waiting: Option<(u64, u64)>,
}

/// Something that came at `at_ns`, or once its fence signals if later.
struct Moment {
    at_ns: u64,
    fence: Option<OwnedFd>,
}

impl Moment {
    /// `None` while its fence is pending.
    fn ns(&self) -> Option<u64> {
        let Some(fence) = &self.fence else {
            return Some(self.at_ns);
        };
        match droidloom_syncobj::frame_trace::fence_signal_ns(fence.as_fd()) {
            Ok(signal) => signal.map(|at| at.max(self.at_ns)),
            Err(_) => Some(self.at_ns),
        }
    }
}

/// Frames a cadence keeps until their app has finished them: more than an app
/// draws at once.
const CADENCE_DRAWING: usize = 4;

impl Cadence {
    /// A frame in `buffer` arrived, finished once `fence` signals. Returns how
    /// many of the frames finished by now waited for their buffer.
    fn arrived(&mut self, now: u64, buffer: u64, fence: Option<OwnedFd>) -> u64 {
        self.arrived_ns = Some(now);
        let returned = self.returned.remove(&buffer);
        self.drawing
            .push_back((returned, Moment { at_ns: now, fence }));
        let mut waited = 0;
        while let Some((returned, frame)) = self.drawing.front() {
            let Some(done) = frame
                .ns()
                .or((self.drawing.len() > CADENCE_DRAWING).then_some(frame.at_ns))
            else {
                break;
            };
            let returned = returned.as_ref().map(|r| r.ns().unwrap_or(r.at_ns));
            self.drawing.pop_front();
            waited += u64::from(self.drawn(returned, done));
        }
        waited
    }

    /// The app got `buffer` back, free once `fence` signals.
    fn returned(&mut self, now: u64, buffer: u64, fence: Option<OwnedFd>) {
        self.returned.insert(buffer, Moment { at_ns: now, fence });
    }

    /// The app finished a frame at `done`, in a buffer it got back at
    /// `returned`. Returns whether it waited for that buffer.
    fn drawn(&mut self, returned: Option<u64>, done: u64) -> bool {
        let last = self.drawn_ns.replace(done);
        let Some(last) = last.filter(|&l| done.saturating_sub(l) < 1_000_000_000) else {
            return false;
        };
        let from = returned.map_or(last, |r| r.max(last));
        self.gaps_ns[self.gaps % self.gaps_ns.len()] = done.saturating_sub(from);
        self.gaps += 1;
        from > last
    }

    /// Whole refreshes per frame of the median time the app takes for one,
    /// rounded down: a cadence never asks for fewer frames than the app sends.
    /// A median, as a single frame may take long.
    fn refreshes(&self, period: u64) -> u64 {
        let mut gaps = self.gaps_ns;
        let gaps = &mut gaps[..self.gaps.min(self.gaps_ns.len())];
        gaps.sort_unstable();
        let Some(&median) = gaps.get(gaps.len() / 2) else {
            return 1;
        };
        ((median + period / 4) / period.max(1)).max(1)
    }

    fn due(&self, frame: u64, target: Option<(u64, u64)>) -> bool {
        match (self.shown_ns, target) {
            (Some(shown), Some((present, period))) => {
                present + period / 2 >= shown + self.refreshes(period) * period
                    || self
                        .waiting
                        .is_some_and(|(f, first)| f == frame && present > first)
            }
            _ => true,
        }
    }

    /// A frame shows with the refresh presenting at `present`.
    fn shown(&mut self, present: u64) {
        self.shown_ns = Some(present);
    }

    /// `frame` waits for a later refresh than `target`'s.
    fn wait(&mut self, frame: u64, target: Option<(u64, u64)>) {
        if self.waiting.is_none_or(|(f, _)| f != frame) {
            self.waiting = Some((frame, target.map_or(0, |(present, _)| present)));
        }
    }
}

/// A lane's frame that a SurfaceFlinger scene shows in its kept layer's place.
struct MergedLaneFrame {
    layer: u64,
    /// The ID the stream imported the frame's allocation under.
    id: u64,
    frame: lane::Frame,
    fence: Option<OwnedFd>,
}

/// Buffer ID whose layout a frame lane on `layer` should inherit: from the
/// waiting scene while an async commit is parked (SurfaceFlinger sends
/// `BindLane` right after its commit, before the next grant commits it),
/// otherwise from the last shown scene.
fn lane_layout_buffer<T>(
    waiting: bool,
    staged: &wire::Staging<T>,
    last_layers: &[Layer],
    layer: u64,
) -> Option<u64> {
    if waiting {
        if let Some(l) = staged.sent().find(|l| l.id == layer) {
            return (l.buffer != 0).then_some(l.buffer);
        }
        if !staged.kept_ids().any(|id| id == layer) {
            return None;
        }
    }
    last_layers
        .iter()
        .find(|l| l.id == layer && l.buffer != 0)
        .map(|l| l.buffer)
}

/// The newest due, imported frame of each kept layer's lane; due frames
/// older than it go back unshown, as SurfaceFlinger drops them.
fn due_kept_lane_frames(
    stream: &mut Stream,
    target: Option<(u64, u64)>,
) -> Result<Vec<MergedLaneFrame>, PresenterError> {
    let kept: Vec<u64> = stream.staged.kept_ids().collect();
    let mut merged = Vec::new();
    for layer in kept {
        let Some(lane) = stream.lanes.get_mut(&layer) else {
            continue;
        };
        lane.drop_superseded(target);
        let Some((frame, fence)) = lane.queue.front() else {
            continue;
        };
        if !lane.may_show(frame.frame) || !lane_frame_due(frame.present_at, target) {
            continue;
        }
        let Some(&id) = lane.buffers.get(&frame.buffer) else {
            continue;
        };
        if stream.imports.contains(id)
            || !stream.buffers.get(&id).is_some_and(|b| b.buffer.is_some())
        {
            continue;
        }
        merged.push(MergedLaneFrame {
            layer,
            id,
            frame: *frame,
            fence: fence.as_ref().map(OwnedFd::try_clone).transpose()?,
        });
    }
    Ok(merged)
}

/// Where a lane frame's buffer goes back: the app's own release channel.
#[derive(Clone)]
struct AppRelease {
    channel: Rc<SeqPacket>,
    buffer: u64,
    frame: u64,
}

/// One layer's frames, sent by its app without SurfaceFlinger.
struct FrameLane {
    generation: u32,
    socket: SeqPacket,
    releases: Rc<SeqPacket>,
    /// The allocation layout SurfaceFlinger registered for the layer.
    layout: Buffer,
    /// App allocation IDs and the IDs this stream imported them under.
    buffers: BTreeMap<u64, u64>,
    queue: VecDeque<(lane::Frame, Option<OwnedFd>)>,
    /// Frame numbers and buffers of frames the app sent `SurfaceFlinger`
    /// instead, oldest first, until a `SurfaceFlinger` scene shows them.
    /// Lane frames after one wait for that scene.
    composed: VecDeque<(u64, u64)>,
    /// Ticket and frame number of the last frame shown.
    shown: Option<(u64, u64)>,
    cadence: Cadence,
    /// The front frame waits only for its fence: the stream polls it, so the
    /// frame goes the moment its app finishes it, still for the grant it
    /// waited with, not a refresh later with the next grant.
    fence_wait: bool,
    /// Audit: the frame held for its fence and the refresh it missed.
    fence_held: Option<(u64, u64)>,
    /// Audit: frame numbers and when they arrived.
    trace_arrived: VecDeque<(u64, u64)>,
}

impl FrameLane {
    /// The newest frame number the app sent: frames must rise.
    fn newest(&self) -> Option<u64> {
        [
            self.queue.back().map(|(f, _)| f.frame),
            self.composed.back().map(|&(f, _)| f),
            self.shown.map(|(_, f)| f),
        ]
        .into_iter()
        .flatten()
        .max()
    }

    /// Whether a lane frame may show: no frame the app sent `SurfaceFlinger`
    /// before it waits for a scene.
    fn may_show(&self, frame: u64) -> bool {
        self.composed.front().is_none_or(|&(c, _)| frame < c)
    }

    /// Whether `frame` is due with a grant presenting at `target`: at its
    /// desired present time, or without one when the cadence is, or with no
    /// grant to wait for. A frame for every refresh goes unfinished: Denial
    /// waits for its fence, at its latch, or at the flip for a buffer on a
    /// plane, as SurfaceFlinger latches a game's. A slower cadence waits
    /// here until its app has finished drawing it: Denial would show a late
    /// one a refresh after the one the cadence counts from.
    fn due(
        &self,
        frame: &lane::Frame,
        fence: Option<&OwnedFd>,
        target: Option<(u64, u64)>,
    ) -> bool {
        match frame.present_at {
            Some(_) => lane_frame_due(frame.present_at, target),
            // Only a grant looks at a waiting frame again: with none coming,
            // the frame goes at once and Denial waits for its fence.
            None => target.is_none_or(|(_, period)| {
                self.cadence.due(frame.frame, target)
                    && (self.cadence.refreshes(period) == 1
                        || fence.is_none_or(|f| signalled(f.as_fd())))
            }),
        }
    }

    /// Of several due frames that may show, only the newest does; the older
    /// ones go back unshown, as `SurfaceFlinger` drops them.
    fn drop_superseded(&mut self, target: Option<(u64, u64)>) -> u64 {
        let mut dropped = 0;
        while self.queue.get(1).is_some_and(|(next, fence)| {
            self.may_show(next.frame) && self.due(next, fence.as_ref(), target)
        }) {
            let (frame, fence) = self.queue.pop_front().unwrap();
            self.give_back(frame, fence);
            dropped += 1;
        }
        dropped
    }

    /// A `SurfaceFlinger` scene showed `buffer` in this layer. When the app
    /// said it sent that buffer there, that frame and the ones it sent there
    /// before are shown, and lane frames older than it are done; true then.
    fn composed_shown(&mut self, buffer: u64) -> bool {
        let Some(i) = self.composed.iter().position(|&(_, b)| b == buffer) else {
            return false;
        };
        let (frame, _) = self.composed[i];
        self.composed.drain(..=i);
        while self.queue.front().is_some_and(|(f, _)| f.frame < frame) {
            let (old, fence) = self.queue.pop_front().unwrap();
            // Replaced, not refused: the app must not send it again.
            self.send_back(old, fence, true);
        }
        true
    }

    /// Hand back every frame the lane will not show, those still in its
    /// socket too, and tell the app the lane ended. Once the socket is shut
    /// for reading, the app's sends fail and its frames go to SurfaceFlinger.
    fn end(mut self) {
        // SAFETY: shutdown on a socket this lane owns.
        unsafe { libc::shutdown(self.socket.as_fd().as_raw_fd(), libc::SHUT_RD) };
        let mut bytes = [0; lane::MAX_PACKET];
        while let Ok(record) = self.socket.receive_record_into(&mut bytes) {
            if let Ok(lane::Message::Frame(frame)) =
                lane::decode(record.bytes, record.descriptors.len())
            {
                self.queue
                    .push_back((frame, record.descriptors.into_iter().next()));
            }
        }
        while let Some((frame, fence)) = self.queue.pop_front() {
            self.give_back(frame, fence);
        }
        let _ = self
            .socket
            .send_record(&lane::revoked(self.generation), &[]);
    }

    /// A frame this lane will not show: its buffer goes back through the
    /// release channel, behind its own acquire fence, marked refused, so the
    /// app shows it through SurfaceFlinger when it is its newest.
    fn give_back(&mut self, frame: lane::Frame, fence: Option<OwnedFd>) {
        self.send_back(frame, fence, false);
    }

    fn send_back(&mut self, frame: lane::Frame, fence: Option<OwnedFd>, shown: bool) {
        let fences: Vec<_> = fence.iter().map(AsFd::as_fd).collect();
        send_app_release(
            &self.releases,
            &lane::release(frame.buffer, frame.frame, fence.is_some(), shown),
            &fences,
        );
        if let Ok(now) = monotonic_timestamp_nanos() {
            self.cadence.returned(now, frame.buffer, fence);
        }
    }
}

/// Give a lane frame back through its app's release channel. A release that
/// cannot be sent leaves the app a buffer short: say so.
fn send_app_release(channel: &SeqPacket, record: &[u8; 24], fences: &[BorrowedFd<'_>]) {
    if let Err(error) = channel.send_record(record, fences) {
        eprintln!("Droidloom frame lane: a release did not reach its app: {error}");
    }
}

/// The lane `app`'s frame came on got that buffer back, free once `fence`
/// signals.
fn lane_buffer_returned(
    lanes: &mut BTreeMap<u64, FrameLane>,
    app: &AppRelease,
    fence: Option<OwnedFd>,
) -> Result<(), PresenterError> {
    if let Some(lane) = lanes
        .values_mut()
        .find(|lane| Rc::ptr_eq(&lane.releases, &app.channel))
    {
        lane.cadence
            .returned(monotonic_timestamp_nanos()?, app.buffer, fence);
    }
    Ok(())
}

/// A descriptor's size, as the compositor checks planes against it.
fn descriptor_size(fd: &OwnedFd) -> Option<u64> {
    // SAFETY: lseek on a descriptor this function borrows.
    let end = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
    // SAFETY: as above; the compositor reads from the start.
    unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET) };
    u64::try_from(end).ok()
}

/// What became of a scene submitted for a lane frame.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Submitted {
    Shown,
    /// Not now: a grant, an import or an earlier read must come first.
    Later,
    Rejected,
}
impl Stream {
    /// A frame grant this stream's task was offered: the vsync of every app
    /// that draws on a lane of it, and of none that has stopped, so a lane's
    /// socket holds few of them however long its app does not read. One an
    /// app cannot take now is worthless later.
    pub(super) fn lanes_vsync(&self, now: u64, latch_ns: u64, present_ns: u64, period_ns: u64) {
        let record = lane::vsync(latch_ns, present_ns, period_ns);
        for lane in self.lanes.values() {
            if lane
                .cadence
                .arrived_ns
                .is_some_and(|arrived| now.saturating_sub(arrived) < crate::clock::IDLE_NANOS)
            {
                let _ = lane.socket.send_record(&record, &[]);
            }
        }
    }

    /// The display showed `layer`'s lane frame `frame`: its app's frame
    /// timestamps take the time, as they take `SurfaceFlinger`'s for the
    /// frames it presents.
    pub(super) fn lane_presented(
        &self,
        layer: u64,
        frame: u64,
        latch_ns: u64,
        present_ns: u64,
        period_ns: u64,
    ) {
        if let Some(lane) = self.lanes.get(&layer) {
            let _ = lane.socket.send_record(
                &lane::presented(frame, latch_ns, present_ns, period_ns),
                &[],
            );
        }
    }

    /// Whether a lane holds its front frame for a later refresh: grants must
    /// go on until it shows.
    pub(super) fn holds_lane_frame(&self) -> bool {
        self.lanes.values().any(|lane| {
            lane.queue.front().is_some_and(|(frame, _)| {
                lane.cadence.waiting.is_some_and(|(f, _)| f == frame.frame)
            })
        })
    }
}

pub(super) struct Stream {
    requests: SeqPacket,
    events: SeqPacket,
    buffers: BTreeMap<u64, Source>,
    staged: wire::Staging<OwnedFd>,
    waiting: Option<PendingCommit>,
    parked: Option<Parked>,
    views: BTreeMap<u64, View>,
    spare_views: Vec<View>,
    reads: Vec<Read>,
    imports: imports::Imports<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1>,
    /// The carrier's size and whether it is clear.
    root: Option<((u32, u32), bool, wl_buffer::WlBuffer)>,
    /// Transparent pixel hidden views show.
    clear: Option<wl_buffer::WlBuffer>,
    root_logical_size: Option<(u32, u32)>,
    active: bool,
    connected: bool,
    last_ticket: u64,
    /// When a turned-down scene was last logged.
    refusal_logged: Option<Instant>,
    lane_hold_logged: Option<Instant>,
    last_scene: u64,
    last_import: u64,
    configuration: wire::ConfigPublisher,
    lanes: BTreeMap<u64, FrameLane>,
    /// The layers last shown and the configure serial and size they were
    /// committed under: a lane frame changes one layer of this scene.
    last_layers: Vec<Layer>,
    last_commit: Option<(u32, u32, u32)>,
    last_lane_ticket: u64,
    /// The last ID a lane allocation was imported under, without `LANE_BIT`.
    last_lane_buffer: u64,
    /// The lane frames a submitted scene carries: their layers and releases.
    lane_frames: Vec<(u64, AppRelease)>,
    /// `COLOR_DESCRIPTIONS`: each ID's description, and the last serial given.
    pub(super) descriptions: BTreeMap<u32, colour::Described>,
    description_serial: u64,
}

#[derive(Clone, Copy)]
struct PendingCommit {
    scene: Option<u64>,
    serial: u32,
    width: u32,
    height: u32,
    count: u32,
    /// A lane frame's scene: never parked, never acknowledged to SurfaceFlinger.
    lane: bool,
}

/// Why the stream's scene waits, kept from the first park until the wait ends.
struct Parked {
    object: TaskObjectId,
    scene: Option<u64>,
    since: Instant,
    reason: &'static str,
    reported: bool,
}

/// A parked scene freezes its window. A wait this long is reported while it
/// lasts, with what holds it, and again when it ends.
const PARKED_SCENE_REPORT: Duration = Duration::from_millis(500);

impl Stream {
    pub(super) fn abort_timeline_wait(&mut self) -> Result<(), PresenterError> {
        if let Some(commit) = self.waiting.take() {
            self.staged.clear();
            if let Some(scene) = commit.scene {
                self.events
                    .send_record(&wire::commit_result(scene, wire::SCENE_RETRY), &[])?;
            } else {
                self.ack(wire::SCENE_RETRY)?;
            }
        }
        self.end_wait("aborted");
        Ok(())
    }

    fn park(&mut self, object: TaskObjectId, commit: PendingCommit, reason: &'static str) {
        let since = self.parked.as_ref().map_or_else(Instant::now, |p| p.since);
        let reported = self.parked.as_ref().is_some_and(|p| p.reported);
        self.parked = Some(Parked {
            object,
            scene: commit.scene,
            since,
            reason,
            reported,
        });
        self.waiting = Some(commit);
    }

    /// A colour description is being built: later records may name it.
    fn describing(&self) -> bool {
        self.descriptions.values().any(|d| d.ready.is_none())
    }

    /// Whether the compositor took the colour of every buffer layer staged.
    fn colours_ready(&self, colour: &colour::Colour) -> bool {
        self.staged.layers().iter().all(|(l, _)| {
            if l.buffer == 0 {
                return true;
            }
            let described = self.descriptions.get(&l.color);
            if l.color != 0 && described.is_none_or(|d| d.ready != Some(true)) {
                return false;
            }
            self.buffers.get(&l.buffer).is_none_or(|b| {
                !colour::is_ycbcr(b.metadata.fourcc)
                    || colour.takes(colour::ycbcr(
                        described.map_or(0, |d| d.dataspace),
                        b.metadata.height,
                    ))
            })
        })
    }

    fn stall_deadline(&self) -> Option<Instant> {
        self.parked
            .as_ref()
            .filter(|p| !p.reported)
            .map(|p| p.since + PARKED_SCENE_REPORT)
    }

    /// Each staged read whose allocation still has an earlier read
    /// outstanding: where that read stands, and which layer still shows it.
    fn busy_detail(&self) -> String {
        use std::fmt::Write as _;
        let mut detail = String::new();
        for (l, _) in self.staged.layers() {
            let Some(b) = self.buffers.get(&l.buffer) else {
                continue;
            };
            let Some(held) = b.ticket.filter(|held| *held != l.ticket) else {
                continue;
            };
            let read = self
                .reads
                .iter()
                .find(|r| r.buffer == l.buffer && r.ticket == held)
                .map(|r| (r.lane, r.point, r.fence_sent));
            let signalled =
                read.and_then(|(lane, ..)| b.lanes[lane].sync.timeline.signalled_point().ok());
            let lanes = b.lanes.len();
            let shown_by = self
                .views
                .iter()
                .find(|(_, v)| v.source() == Some((l.buffer, held)))
                .map(|(id, _)| *id);
            let in_scene =
                shown_by.is_some_and(|id| self.staged.layers().iter().any(|(x, _)| x.id == id));
            let _ = write!(
                detail,
                "; layer {} wants buffer {} as ticket {} but ticket {held} is unreleased \
                 (read lane, point and fence sent {read:?}, signalled point {signalled:?}, \
                 lanes {lanes}, shown by layer {shown_by:?}, that layer in this scene: \
                 {in_scene})",
                l.id, l.buffer, l.ticket,
            );
        }
        detail
    }

    fn end_wait(&mut self, outcome: &str) {
        if self.waiting.is_some() {
            return;
        }
        let Some(parked) = self.parked.take() else {
            return;
        };
        let waited = parked.since.elapsed();
        if parked.reported || waited >= PARKED_SCENE_REPORT {
            eprintln!(
                "Droidloom task {}: scene {} {outcome} after waiting {} ms ({})",
                parked.object.0,
                parked.scene.unwrap_or(0),
                waited.as_millis(),
                parked.reason,
            );
        }
    }
    pub fn busy(&self) -> bool {
        !self.reads.is_empty()
    }
    /// The window's surfaces show Android's buffers.
    pub fn shows_android(&self) -> bool {
        self.active
    }
    pub fn fds(&self) -> impl Iterator<Item = (i32, u8)> + '_ {
        (self.connected && !self.imports.blocked())
            .then_some((self.requests.as_fd().as_raw_fd(), readiness::REQUESTS))
            .into_iter()
            .chain(
                self.lanes
                    .values()
                    .map(|l| (l.socket.as_fd().as_raw_fd(), readiness::REQUESTS)),
            )
            .chain(
                self.lanes
                    .values()
                    .filter(|l| l.fence_wait)
                    .filter_map(|l| {
                        let (_, fence) = l.queue.front()?;
                        Some((fence.as_ref()?.as_raw_fd(), readiness::REQUESTS))
                    }),
            )
            .chain(self.reads.iter().flat_map(|read| {
                let lane = self.buffers.get(&read.buffer).map(|b| &b.lanes[read.lane]);
                let available = lane
                    .and_then(|lane| lane.availability_wakeup.fd())
                    .filter(|_| self.connected && !read.fence_sent);
                let released = lane
                    .and_then(|lane| lane.sync.release_wakeup.as_ref())
                    .map(AsFd::as_fd);
                [available, released]
                    .into_iter()
                    .flatten()
                    .map(|event| (event.as_raw_fd(), readiness::RELEASES))
            }))
    }
    pub fn poll_fallback(&self) -> bool {
        self.reads.iter().any(|r| {
            let lane = self.buffers.get(&r.buffer).map(|b| &b.lanes[r.lane]);
            (self.connected
                && !r.fence_sent
                && lane.is_some_and(|lane| lane.availability_wakeup.fd().is_none()))
                || lane.is_some_and(|lane| lane.sync.release_wakeup.is_none())
        })
    }
    fn ack(&self, code: i32) -> Result<(), PresenterError> {
        self.requests
            .send_record(&wire::response(0x8001, &[code as u32]), &[])?;
        Ok(())
    }
    /// Detach children in the parent's pending transaction. Their original
    /// read records survive until the compositor releases each buffer.
    pub fn hide(&mut self) -> bool {
        if !self.active {
            return false;
        }
        let clear = self
            .clear
            .as_ref()
            .expect("an active stream has its clear pixel");
        for view in self.views.values_mut() {
            view.hide(clear);
        }
        self.active = false;
        true
    }
    /// `wl_buffer.release` without explicit sync: every read of the buffer
    /// ended. False when the buffer is not one of this stream's.
    pub(super) fn buffer_released(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
    ) -> Result<bool, PresenterError> {
        let Some(source) = self
            .buffers
            .values_mut()
            .find(|source| source.buffer.as_ref() == Some(buffer))
        else {
            return Ok(false);
        };
        for lane in &mut source.lanes {
            lane.sync.released(&source.planes)?;
        }
        Ok(true)
    }
    fn release(&mut self) -> Result<(), PresenterError> {
        // Poll drains only signalled eventfds. Readiness selects the task;
        // the real timeline below still decides ownership and safe reuse.
        let mut index = 0;
        while index < self.reads.len() {
            let read = &self.reads[index];
            let (buffer, lane, ticket, point, fence_sent) = (
                read.buffer,
                read.lane,
                read.ticket,
                read.point,
                read.fence_sent,
            );
            let source = self.buffers.get_mut(&buffer).expect("read owns source");
            let timeline = &mut source.lanes[lane].sync.timeline;
            if let Some(app) = self.reads[index].app.clone() {
                // A lane read goes back to the app as SurfaceFlinger would give
                // it: in the app's release channel, with the compositor's fence.
                // Read once: a read that ends between two looks would go
                // without its release, and its app would be a buffer short.
                let ended = timeline.signalled_point()? >= point;
                if !fence_sent {
                    if let Some(fence) = timeline.try_export_release_fence(point)? {
                        send_app_release(
                            &app.channel,
                            &lane::release(app.buffer, app.frame, true, true),
                            &[fence.as_fd()],
                        );
                        self.reads[index].fence_sent = true;
                        lane_buffer_returned(&mut self.lanes, &app, Some(fence))?;
                    } else if ended {
                        send_app_release(
                            &app.channel,
                            &lane::release(app.buffer, app.frame, false, true),
                            &[],
                        );
                        self.reads[index].fence_sent = true;
                        lane_buffer_returned(&mut self.lanes, &app, None)?;
                    }
                }
                if !ended {
                    index += 1;
                    continue;
                }
                if source.ticket == Some(ticket) {
                    source.ticket = None;
                }
                self.reads.swap_remove(index);
                continue;
            }
            if self.connected && !fence_sent {
                if let Some(fence) = timeline.try_export_release_fence(point)? {
                    // A point exports once. Relabelled reads share it, so this
                    // fence serves every ticket still waiting for one there.
                    for read in self.reads.iter_mut().filter(|r| {
                        r.buffer == buffer && r.lane == lane && r.point == point && !r.fence_sent
                    }) {
                        self.events
                            .send_record(&wire::release_fence(read.ticket), &[fence.as_fd()])?;
                        read.fence_sent = true;
                    }
                }
            }
            if timeline.signalled_point()? < point {
                index += 1;
                continue;
            }
            // Completion comes from the actual Wayland buffer read. Neither
            // presentation timing nor socket acknowledgements release sources.
            let packet = wire::response(0x8003, &[ticket as u32, (ticket >> 32) as u32]);
            if self.connected {
                self.events.send_record(&packet, &[])?;
            } else {
                // Retiring a task closes only SF's request socket; its event
                // reader stays open for the reads it still tracks. Each app's
                // releases are ordered, so a read left unresolved here would
                // hold every later release of that app. A reader that is gone
                // too has nothing left to release.
                let _ = self.events.send_record(&packet, &[]);
            }
            // A relabelled read shares this point and completes in this pass.
            if source.ticket == Some(ticket) {
                source.ticket = None;
            }
            self.reads.swap_remove(index);
        }
        self.report_lane_holds()?;
        self.retire_lane_imports();
        Ok(())
    }

    /// Lane frames off screen but not released for more than a second,
    /// once a second: the compositor still reads them, and their app waits.
    fn report_lane_holds(&mut self) -> Result<(), PresenterError> {
        if self
            .lane_hold_logged
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return Ok(());
        }
        let mut held = String::new();
        for read in &mut self.reads {
            let Some(app) = &read.app else { continue };
            if read.hold_reported || read.since.elapsed() < Duration::from_secs(1) {
                continue;
            }
            let source = &self.buffers[&read.buffer];
            let signalled = source.lanes[read.lane].sync.timeline.signalled_point()?;
            if self
                .views
                .values()
                .any(|v| v.source() == Some((read.buffer, read.ticket)))
            {
                continue;
            }
            held += &format!(
                " frame {} ({} ms, point {}/{}, fence {})",
                app.frame,
                read.since.elapsed().as_millis(),
                signalled,
                read.point,
                if read.fence_sent { "sent" } else { "not sent" },
            );
            read.hold_reported = true;
        }
        if !held.is_empty() {
            for (layer, lane) in &self.lanes {
                held += &format!(
                    "; layer {layer} lane {} shown {:?} queued {:?}",
                    lane.generation,
                    lane.shown.map(|(_, f)| f),
                    lane.queue.iter().map(|(f, _)| f.frame).collect::<Vec<_>>()
                );
            }
            self.lane_hold_logged = Some(Instant::now());
            eprintln!("Droidloom lane frames off screen, unreleased over a second:{held}");
        }
        Ok(())
    }

    /// Destroy lane imports no lane owns any more once nothing reads or
    /// shows them.
    fn retire_lane_imports(&mut self) {
        let orphans: Vec<u64> = self
            .buffers
            .keys()
            .copied()
            .filter(|id| {
                id & LANE_BIT != 0
                    && !self
                        .lanes
                        .values()
                        .any(|l| l.buffers.values().any(|b| b == id))
                    && !self.imports.contains(*id)
                    && !self.reads.iter().any(|r| r.buffer == *id)
                    && !self
                        .views
                        .values()
                        .any(|v| v.source().is_some_and(|(b, _)| b == *id))
            })
            .collect();
        for id in orphans {
            if let Some(mut source) = self.buffers.remove(&id)
                && let Some(b) = source.buffer.take()
            {
                b.destroy();
            }
        }
    }

    /// Allocation layout `SurfaceFlinger` registered for `layer`, including
    /// when its first or updated scene is still parked in `waiting`.
    fn lane_layout(&self, layer: u64) -> Option<Buffer> {
        let buffer = lane_layout_buffer(
            self.waiting.is_some(),
            &self.staged,
            &self.last_layers,
            layer,
        )?;
        self.buffers.get(&buffer).map(|b| b.metadata.clone())
    }

    /// End one lane here, say why, and tell `SurfaceFlinger`, which revokes
    /// it.
    fn end_lane(&mut self, layer: u64, why: &str) -> Result<(), PresenterError> {
        if let Some(lane) = self.lanes.remove(&layer) {
            let generation = lane.generation;
            eprintln!("Droidloom frame lane {generation} for layer {layer} ended here: {why}");
            lane.end();
            self.events
                .send_record(&wire::lane_ended(layer, generation), &[])?;
        }
        Ok(())
    }

    /// End every lane, as when SurfaceFlinger's stream goes away.
    fn end_lanes(&mut self) {
        for (_, lane) in std::mem::take(&mut self.lanes) {
            lane.end();
        }
        self.retire_lane_imports();
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.views.clear();
        self.spare_views.clear();
        for source in self.buffers.values_mut() {
            if let Some(b) = source.buffer.take() {
                b.destroy();
            }
        }
        if let Some((_, _, b)) = self.root.take() {
            b.destroy();
        }
        if let Some(b) = self.clear.take() {
            b.destroy();
        }
        for pending in self.imports.drain() {
            pending.params.destroy();
        }
    }
}

fn pixel(
    globals: &Globals,
    qh: &QueueHandle<App>,
    color: u32,
) -> Result<wl_buffer::WlBuffer, PresenterError> {
    let mut file = tempfile::tempfile()?;
    file.write_all(&color.to_ne_bytes())?;
    let pool = globals.shm.create_pool(file.as_fd(), 4, qh, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Ok(buffer)
}

fn carrier_size(width: u32, height: u32) -> Result<(u32, u32), PresenterError> {
    if width == 0 || height == 0 {
        return Err(PresenterError::Configuration("empty layer task size"));
    }
    // Mobile shells can use the root buffer's aspect when fitting the whole
    // surface tree. Preserve that aspect for the constant backing.
    // Reduce the dimensions to avoid allocating a full task-sized blank image.
    let (mut a, mut b) = (width, height);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Ok((width / a, height / a))
}

fn covered_by_opaque_layer<'a>(
    mut layers: impl Iterator<Item = &'a Layer>,
    width: u32,
    height: u32,
) -> bool {
    let (Ok(width), Ok(height)) = (i32::try_from(width), i32::try_from(height)) else {
        return false;
    };
    width > 0
        && height > 0
        && layers.any(|layer| {
            layer.opaque
                && layer.alpha == u32::MAX
                && (layer.buffer != 0 || layer.color >> 24 == 0xff)
                && layer.destination == [0, 0, width, height]
        })
}

/// Dark gray #0d1117 beneath the layers. SurfaceFlinger composes tasks over
/// the same colour, so a gap reads as the window's background.
const BACKING: u32 = 0x000d_1117;

/// The root buffer beneath the layers: the backing, or clear for a task that
/// shows what it opened over.
fn carrier(
    globals: &Globals,
    qh: &QueueHandle<App>,
    (width, height): (u32, u32),
    clear: bool,
) -> Result<wl_buffer::WlBuffer, PresenterError> {
    let stride = width.checked_mul(4);
    let bytes = stride
        .and_then(|stride| stride.checked_mul(height))
        .and_then(|bytes| i32::try_from(bytes).ok())
        .ok_or(PresenterError::Configuration("layer root buffer too large"))?;
    let mut file = tempfile::tempfile()?;
    let (color, format) = if clear {
        (0, wl_shm::Format::Argb8888)
    } else {
        (BACKING, wl_shm::Format::Xrgb8888)
    };
    file.write_all(&color.to_ne_bytes().repeat(bytes as usize / 4))?;
    let pool = globals.shm.create_pool(file.as_fd(), bytes, qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride.unwrap() as i32,
        format,
        qh,
        (),
    );
    pool.destroy();
    Ok(buffer)
}

impl App {
    fn layer_config(&self, object: TaskObjectId) -> Option<[u32; 6]> {
        let task = self.tasks.get(&object)?;
        let enabled =
            self.layer_globals.alpha.is_some() && task.accepts_present() && !task.suspended;
        // The grid submit_layer_scene checks edges against; none where the
        // compositor places layers on any task pixel.
        let (logical_width, logical_height) = if self.layer_globals.placement.is_some() {
            (0, 0)
        } else {
            task.logical_size.unwrap_or_default()
        };
        Some([
            if enabled {
                wire::SUPPORTED | self.colour.capabilities()
            } else {
                wire::CONFIG_EVENTS
            },
            task.configure_serial,
            task.buffer_size.0,
            task.buffer_size.1,
            logical_width,
            logical_height,
        ])
    }
    pub(super) fn bind_layers(
        &mut self,
        object: TaskObjectId,
        sockets: Vec<OwnedFd>,
    ) -> Result<(), PresenterError> {
        let task = self
            .tasks
            .get_mut(&object)
            .ok_or(PresenterError::UnknownTask(object))?;
        if task.layers.is_some() || sockets.len() != 2 || task.headless() {
            return Err(PresenterError::Configuration(
                "invalid layer stream binding",
            ));
        }
        let mut sockets = sockets.into_iter();
        let requests = SeqPacket::from_owned_fd(sockets.next().unwrap())?;
        let events = SeqPacket::from_owned_fd(sockets.next().unwrap())?;
        requests.set_nonblocking(true)?;
        // Releases are bounded by MAX_BUFFERS, far below the socket send queue.
        events.set_nonblocking(true)?;
        task.layers = Some(Stream {
            requests,
            events,
            buffers: BTreeMap::new(),
            staged: wire::Staging::default(),
            waiting: None,
            parked: None,
            views: BTreeMap::new(),
            spare_views: Vec::new(),
            clear: None,
            reads: Vec::new(),
            imports: imports::Imports::default(),
            root: None,
            root_logical_size: None,
            active: false,
            connected: true,
            last_ticket: 0,
            refusal_logged: None,
            lane_hold_logged: None,
            last_scene: 0,
            last_import: 0,
            configuration: wire::ConfigPublisher::default(),
            lanes: BTreeMap::new(),
            last_layers: Vec::new(),
            last_commit: None,
            last_lane_ticket: 0,
            last_lane_buffer: 0,
            lane_frames: Vec::new(),
            descriptions: BTreeMap::new(),
            description_serial: 0,
        });
        self.task_work.streams.insert(object);
        self.task_work
            .mark(object, readiness::REQUESTS | readiness::CONFIG);
        Ok(())
    }
    pub(super) fn stalled_scene_deadline(&self) -> Option<Instant> {
        self.tasks
            .values()
            .filter_map(|task| task.layers.as_ref()?.stall_deadline())
            .min()
    }
    /// Report each scene parked for PARKED_SCENE_REPORT once, while its
    /// window is still frozen, with the state that decides how it can resume.
    pub(super) fn report_stalled_scenes(&mut self, now: Instant) {
        for task in self.tasks.values_mut() {
            let Some(stream) = task.layers.as_mut() else {
                continue;
            };
            if stream.stall_deadline().is_none_or(|due| now < due) {
                continue;
            }
            let parked = stream.parked.as_ref().expect("a stall deadline is parked");
            let line = format!(
                "Droidloom task {}: scene {} still waiting after {} ms ({}){}; direct={}, \
                 queued composed frame={}, scene feedback={}, presentation feedback={}, \
                 configure={}, timeline: {}",
                parked.object.0,
                parked.scene.unwrap_or(0),
                now.saturating_duration_since(parked.since).as_millis(),
                parked.reason,
                stream.busy_detail(),
                stream.active,
                task.timeline.queued.is_some(),
                task.scene_feedback.len(),
                task.presentation_feedback.len(),
                task.configure_serial,
                task.timeline.describe(),
            );
            stream.parked.as_mut().unwrap().reported = true;
            eprintln!("{line}");
        }
    }
    pub(super) fn drain_layers(
        &mut self,
        qh: &QueueHandle<Self>,
        objects: &mut Vec<TaskObjectId>,
    ) -> Result<(), PresenterError> {
        let mut receive_buffer = [0; droidloom_surface_bridge::layers::MAX_LAYER_PACKET];
        while let Some(object) = self.task_work.pop(readiness::RELEASES) {
            if let Some(mut stream) = self.tasks.get_mut(&object).and_then(|t| t.layers.take()) {
                stream.release()?;
                let result = if let Some(commit) = stream.waiting.take() {
                    self.submit_layer_scene(qh, object, &mut stream, commit)
                        .map(|_| ())
                } else {
                    Ok(())
                }
                .and_then(|()| self.pump_lanes(qh, object, &mut stream));
                stream.end_wait("retried");
                self.task_work
                    .layer_fallback(object, stream.poll_fallback());
                self.tasks.get_mut(&object).unwrap().layers = Some(stream);
                result?;
                if self.tasks[&object].closing {
                    self.task_work.mark(object, readiness::CLEANUP);
                }
            }
        }
        self.task_work.take(readiness::REQUESTS, objects);
        for object in objects.iter().copied() {
            for _ in 0..128 {
                let Some(stream) = self.tasks.get_mut(&object).and_then(|t| t.layers.as_mut())
                else {
                    break;
                };
                if !stream.connected || stream.imports.blocked() || stream.describing() {
                    break;
                }
                let record = match stream.requests.receive_record_into(&mut receive_buffer) {
                    Ok(r) => r,
                    Err(IpcError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(IpcError::PeerClosed) => {
                        stream.connected = false;
                        stream.end_lanes();
                        stream.waiting = None;
                        stream.end_wait("dropped at disconnect");
                        stream.staged.clear();
                        stream.hide();
                        if let Some(surface) = self.tasks[&object].surface() {
                            surface.commit();
                        }
                        break;
                    }
                    Err(e) => return Err(e.into()),
                };
                let request = wire::decode(record.bytes, record.descriptors.len())
                    .map_err(|_| PresenterError::Configuration("invalid layer stream record"))?;
                if matches!(
                    request,
                    Request::Commit { .. }
                        | Request::CommitAsync { .. }
                        | Request::CommitBatch { .. }
                        | Request::Config
                        | Request::SubscribeConfig { .. }
                ) {
                    // A legacy target is sent on Composer's socket before SF
                    // receives its ack and can send this request. Drain that
                    // socket AFTER receiving the barrier, while task.layers
                    // is still attached, so fallback/direct mode cannot reorder
                    // across the two file descriptors.
                    self.drain_endpoint(qh)?;
                }
                let commit = matches!(
                    request,
                    Request::Commit { .. }
                        | Request::CommitAsync { .. }
                        | Request::CommitBatch { .. }
                );
                let Some(mut stream) = self.tasks.get_mut(&object).and_then(|t| t.layers.take())
                else {
                    break;
                };
                // An app tells its lane about a frame before it sends that
                // frame to SurfaceFlinger: read the lanes before its scene.
                let result = if commit {
                    self.read_lanes(qh, &mut stream)
                } else {
                    Ok(())
                }
                .and_then(|()| {
                    self.layer_request(qh, object, &mut stream, request, record.descriptors)
                });
                self.tasks.get_mut(&object).unwrap().layers = Some(stream);
                result?;
            }
            if let Some(mut stream) = self.tasks.get_mut(&object).and_then(|t| t.layers.take()) {
                let result = self
                    .read_lanes(qh, &mut stream)
                    .and_then(|()| self.pump_lanes(qh, object, &mut stream));
                self.task_work
                    .layer_fallback(object, stream.poll_fallback());
                self.tasks.get_mut(&object).unwrap().layers = Some(stream);
                result?;
            }
        }
        // A barrier above may drain endpoint changes for any task. Publish
        // after all barriers so no configuration waits for a future wakeup.
        while let Some(object) = self.task_work.pop(readiness::CONFIG) {
            let Some(config) = self.layer_config(object) else {
                continue;
            };
            if let Some(stream) = self.tasks.get_mut(&object).and_then(|t| t.layers.as_mut())
                && stream.connected
            {
                if stream.waiting.is_some() {
                    // Revalidate stale geometry or a closing window without
                    // waiting for an unrelated GPU release.
                    self.task_work.mark(object, readiness::RELEASES);
                }
                let update = stream.configuration.update(config).map_err(|_| {
                    PresenterError::Configuration("layer configuration revision exhausted")
                })?;
                if let Some(words) = update {
                    stream
                        .events
                        .send_record(&wire::response(0x8005, &words), &[])?;
                }
            }
        }
        Ok(())
    }
    fn layer_request(
        &mut self,
        qh: &QueueHandle<Self>,
        object: TaskObjectId,
        stream: &mut Stream,
        request: Request,
        fds: Vec<OwnedFd>,
    ) -> Result<(), PresenterError> {
        // A waiting commit owns the bounded staging area. Continue observing
        // disconnects and servicing configuration/cancellation on this socket;
        // a peer cannot overwrite its pending scene or queue a second one.
        if stream.waiting.is_some()
            && !matches!(
                request,
                Request::Config
                    | Request::SubscribeConfig { .. }
                    | Request::Abort
                    | Request::BindLane { .. }
                    | Request::RevokeLane { .. }
                    | Request::Describe(_)
            )
        {
            return Err(PresenterError::Configuration("layer scene already waiting"));
        }
        let async_scene = if let Request::CommitAsync { scene, .. }
        | Request::CommitBatch { scene, .. } = &request
        {
            if *scene <= stream.last_scene {
                return Err(PresenterError::Configuration("layer scene identity reused"));
            }
            stream.last_scene = *scene;
            Some(*scene)
        } else {
            None
        };
        let import_attempt = if let Request::RegisterAsync { attempt, .. } = &request {
            if *attempt <= stream.last_import {
                return Err(PresenterError::Configuration(
                    "layer import identity reused",
                ));
            }
            stream.last_import = *attempt;
            Some(*attempt)
        } else {
            None
        };
        // Chunks stay invisible in the same bounded staging area as legacy
        // records. Move each FD once; decoding proved unique, exhaustive indices.
        let (request, fds) = match request {
            Request::StageBatch(layers) => {
                stage_batch(stream, layers, fds);
                return Ok(());
            }
            Request::CommitBatch {
                scene,
                serial,
                width,
                height,
                count,
                layers,
            } => {
                stage_batch(stream, layers, fds);
                (
                    Request::CommitAsync {
                        scene,
                        serial,
                        width,
                        height,
                        count,
                    },
                    Vec::new(),
                )
            }
            request => (request, fds),
        };
        match request {
            Request::StageBatch(_) | Request::CommitBatch { .. } => {
                unreachable!("normalized batch")
            }
            Request::SubscribeConfig { placement } => {
                let words = stream
                    .configuration
                    .subscribe(
                        self.layer_config(object)
                            .ok_or(PresenterError::UnknownTask(object))?,
                        placement,
                    )
                    .map_err(|_| {
                        PresenterError::Configuration("layer configuration revision exhausted")
                    })?;
                stream
                    .requests
                    .send_record(&wire::response(0x8005, &words), &[])?;
            }
            Request::Config => {
                let config = self
                    .layer_config(object)
                    .ok_or(PresenterError::UnknownTask(object))?;
                stream
                    .requests
                    .send_record(&wire::response(0x8002, &config[..4]), &[])?;
            }
            Request::Register(metadata)
            | Request::RegisterAsync {
                buffer: metadata, ..
            } => {
                self.import_source(qh, stream, metadata, fds, import_attempt, false)?;
                // Ack only after the compositor confirms import. Failure is a
                // normal capability fallback, never a fatal Wayland error.
            }
            Request::Describe(d) => {
                // Requests wait while the compositor builds it; one it cannot
                // take makes the scenes naming it unplaceable.
                stream.description_serial += 1;
                let unspecified = colour::unspecified(&d);
                let image = (!unspecified).then(|| self.colour.create(qh, &d)).flatten();
                stream.descriptions.insert(
                    d.id,
                    colour::Described {
                        ready: if unspecified {
                            Some(true)
                        } else if image.is_some() {
                            None
                        } else {
                            Some(false)
                        },
                        image,
                        serial: stream.description_serial,
                        dataspace: d.dataspace,
                    },
                );
            }
            Request::BindLane { layer, generation } => {
                let mut fds = fds.into_iter();
                let socket = SeqPacket::from_owned_fd(fds.next().unwrap())?;
                let releases = SeqPacket::from_owned_fd(fds.next().unwrap())?;
                socket.set_nonblocking(true)?;
                releases.set_nonblocking(true)?;
                // Lane allocations match what SurfaceFlinger sent for the layer,
                // including a newly added or updated layer in a parked scene.
                let layout = stream.lane_layout(layer);
                let full =
                    stream.lanes.len() >= wire::MAX_LAYERS && !stream.lanes.contains_key(&layer);
                let lane = FrameLane {
                    generation,
                    socket,
                    releases: Rc::new(releases),
                    layout: layout.clone().unwrap_or(Buffer {
                        id: 0,
                        width: 0,
                        height: 0,
                        fourcc: 0,
                        modifier: 0,
                        planes: Vec::new(),
                    }),
                    buffers: BTreeMap::new(),
                    queue: VecDeque::new(),
                    composed: VecDeque::new(),
                    cadence: Cadence::default(),
                    fence_wait: false,
                    fence_held: None,
                    trace_arrived: VecDeque::new(),
                    shown: None,
                };
                if layout.is_none() || full {
                    let why = if full {
                        "too many lanes"
                    } else {
                        "layer has no buffer"
                    };
                    eprintln!(
                        "Droidloom frame lane {generation} for layer {layer} ended here: {why}"
                    );
                    lane.end();
                    stream
                        .events
                        .send_record(&wire::lane_ended(layer, generation), &[])?;
                } else if let Some(old) = stream.lanes.insert(layer, lane) {
                    old.end();
                }
                stream.retire_lane_imports();
                self.task_work.mark(object, readiness::REQUESTS);
            }
            Request::RevokeLane { layer, generation } => {
                if stream
                    .lanes
                    .get(&layer)
                    .is_some_and(|l| l.generation == generation)
                {
                    stream.lanes.remove(&layer).unwrap().end();
                    stream.retire_lane_imports();
                }
            }
            Request::Unregister(id) => {
                // Any read in flight keeps the allocation, not only the newest.
                if stream.imports.contains(id)
                    || !stream.buffers.contains_key(&id)
                    || stream.reads.iter().any(|r| r.buffer == id)
                {
                    return stream.ack(-16);
                }
                if let Some(mut source) = stream.buffers.remove(&id) {
                    if let Some(b) = source.buffer.take() {
                        b.destroy();
                    }
                }
                stream.ack(0)?;
            }
            Request::Stage(layer) => {
                let accepted = stream.staged.push(layer, fds.into_iter().next());
                stream.ack(if accepted { 0 } else { -7 })?;
            }
            Request::StageAsync(layer) => {
                // No per-layer reply. The failure remains sticky until the
                // Commit/Abort barrier; an overflowing prefix cannot be shown.
                stream.staged.push(layer, fds.into_iter().next());
            }
            Request::Abort => {
                stream.staged.clear();
                if let Some(scene) = stream.waiting.take().and_then(|commit| commit.scene) {
                    stream
                        .events
                        .send_record(&wire::commit_result(scene, wire::SCENE_RETRY), &[])?;
                }
                stream.end_wait("aborted by SurfaceFlinger");
                stream.ack(0)?;
            }
            Request::Commit {
                serial,
                width,
                height,
                count,
            }
            | Request::CommitAsync {
                serial,
                width,
                height,
                count,
                ..
            } => {
                self.submit_layer_scene(
                    qh,
                    object,
                    stream,
                    PendingCommit {
                        scene: async_scene,
                        serial,
                        width,
                        height,
                        count,
                        lane: false,
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Start a compositor import. SurfaceFlinger's refusals are answered
    /// here; a lane's are silent, and its frames naming the allocation are
    /// refused. False when the import did not start.
    fn import_source(
        &mut self,
        qh: &QueueHandle<Self>,
        stream: &mut Stream,
        metadata: Buffer,
        fds: Vec<OwnedFd>,
        attempt: Option<u64>,
        lane: bool,
    ) -> Result<bool, PresenterError> {
        let supported = self.feedback.as_ref().is_some_and(|f| {
            f.tranches()
                .iter()
                .flat_map(|t| t.formats.iter())
                .filter_map(|i| f.format_table().get(*i as usize))
                .any(|f| f.format == metadata.fourcc && f.modifier == metadata.modifier)
        });
        if !supported
            // Lanes have their own allocation bound and leave SurfaceFlinger
            // half of the import queue: its imports never fail for theirs.
            || (!lane && metadata.id & LANE_BIT != 0)
            || (!lane && stream.buffers.range(..LANE_BIT).count() >= wire::MAX_BUFFERS)
            || stream.buffers.contains_key(&metadata.id)
            || stream.imports.full()
            || (lane && stream.imports.len() >= wire::MAX_IMPORTS / 2)
        {
            if lane {
                return Ok(false);
            }
            if let Some(attempt) = attempt {
                stream
                    .events
                    .send_record(&wire::import_result(attempt, metadata.id, -95), &[])?;
                return Ok(false);
            }
            stream.ack(-95)?;
            return Ok(false);
        }
        let params = self.dmabuf_state.create_params(qh)?;
        for (i, (p, fd)) in metadata.planes.iter().zip(&fds).enumerate() {
            params.add(fd.as_fd(), i as u32, p.offset, p.stride, metadata.modifier);
        }
        let timeline = new_lane(&self.syncobj, self.sync_manager.as_ref(), qh)?;
        let id = metadata.id;
        let params = params.create(
            metadata.width as i32,
            metadata.height as i32,
            metadata.fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        stream.buffers.insert(
            id,
            Source {
                metadata,
                buffer: None,
                lanes: vec![timeline],
                ticket: None,
                planes: if self.sync_manager.is_none() {
                    fds
                } else {
                    Vec::new()
                },
            },
        );
        assert!(stream.imports.insert(imports::Pending {
            buffer: id,
            attempt,
            lane,
            params
        }));
        Ok(true)
    }

    /// Read what each lane's app sent: imports, frames and retirements. A
    /// malformed record or a closed socket ends that lane. Every frame read
    /// is shown or handed back.
    fn read_lanes(
        &mut self,
        qh: &QueueHandle<Self>,
        stream: &mut Stream,
    ) -> Result<(), PresenterError> {
        let mut bytes = [0; lane::MAX_PACKET];
        let layers: Vec<u64> = stream.lanes.keys().copied().collect();
        for layer in layers {
            let mut ended = None;
            for _ in 0..64 {
                let lane_ref = &stream.lanes[&layer];
                let record = match lane_ref.socket.receive_record_into(&mut bytes) {
                    Ok(r) => r,
                    Err(IpcError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        ended = Some("its socket closed");
                        break;
                    }
                };
                let descriptors = record.descriptors;
                let Ok(message) = lane::decode(record.bytes, descriptors.len()) else {
                    ended = Some("a malformed record");
                    break;
                };
                match message {
                    lane::Message::Register(mut metadata) => {
                        let app_id = metadata.id;
                        let lane = stream.lanes.get_mut(&layer).unwrap();
                        let sizes: Vec<Option<u64>> =
                            descriptors.iter().map(descriptor_size).collect();
                        let refused = if lane.buffers.contains_key(&app_id) {
                            Some("an allocation registered twice")
                        } else if lane.buffers.len() >= lane::MAX_BUFFERS {
                            Some("too many allocations")
                        } else if !lane::fits(&lane.layout, &metadata, &sizes) {
                            Some("an allocation unlike the layer's")
                        } else {
                            None
                        };
                        if refused.is_some() {
                            ended = refused;
                            break;
                        }
                        stream.last_lane_buffer += 1;
                        let id = LANE_BIT | stream.last_lane_buffer;
                        metadata.id = id;
                        if self.import_source(qh, stream, metadata, descriptors, None, true)? {
                            stream
                                .lanes
                                .get_mut(&layer)
                                .unwrap()
                                .buffers
                                .insert(app_id, id);
                        }
                    }
                    lane::Message::Frame(frame) => {
                        let fence = descriptors.into_iter().next();
                        let lane = stream.lanes.get_mut(&layer).unwrap();
                        if lane.queue.len() >= LANE_QUEUE
                            || lane.newest().is_some_and(|l| l >= frame.frame)
                        {
                            lane.give_back(frame, fence);
                            ended = Some(if lane.queue.len() >= LANE_QUEUE {
                                "its queue is full"
                            } else {
                                "a frame out of order"
                            });
                            break;
                        }
                        if lane.buffers.contains_key(&frame.buffer) {
                            let now = monotonic_timestamp_nanos()?;
                            let drawn = fence.as_ref().map(OwnedFd::try_clone).transpose()?;
                            let waited = lane.cadence.arrived(now, frame.buffer, drawn);
                            if lane.trace_arrived.len() >= 8 {
                                lane.trace_arrived.pop_front();
                            }
                            lane.trace_arrived.push_back((frame.frame, now));
                            lane.queue.push_back((frame, fence));
                            self.lane_starved_audit(waited);
                        } else {
                            // Its import failed: SurfaceFlinger shows it.
                            lane.give_back(frame, fence);
                        }
                    }
                    lane::Message::Unregister(app_id) => {
                        let lane = stream.lanes.get_mut(&layer).unwrap();
                        if lane.queue.iter().any(|(f, _)| f.buffer == app_id) {
                            ended = Some("an unregistered allocation still queued");
                            break;
                        }
                        lane.buffers.remove(&app_id);
                        lane.cadence.returned.remove(&app_id);
                    }
                    lane::Message::Composed { buffer, frame } => {
                        let lane = stream.lanes.get_mut(&layer).unwrap();
                        if lane.composed.len() >= LANE_COMPOSED
                            || lane.newest().is_some_and(|l| l >= frame)
                        {
                            ended = Some(if lane.composed.len() >= LANE_COMPOSED {
                                "too many frames waiting for SurfaceFlinger"
                            } else {
                                "a composed frame out of order"
                            });
                            break;
                        }
                        lane.composed.push_back((frame, buffer));
                        // A scene that already shows that buffer settles it
                        // now: its app took a grant after SurfaceFlinger
                        // sent that frame here.
                        if stream.last_layers.iter().any(|l| {
                            l.id == layer && l.buffer == buffer && l.ticket & LANE_BIT == 0
                        }) {
                            stream.lanes.get_mut(&layer).unwrap().composed_shown(buffer);
                        }
                    }
                }
            }
            if let Some(why) = ended {
                stream.end_lane(layer, why)?;
            }
        }
        stream.retire_lane_imports();
        Ok(())
    }

    /// Show queued lane frames, oldest first: one scene carries the front
    /// frame of every lane, in the last scene with only those layers' buffers
    /// changed. They wait while SurfaceFlinger stages or parks a scene of its
    /// own, and for grants as its scenes do.
    fn pump_lanes(
        &mut self,
        qh: &QueueHandle<Self>,
        object: TaskObjectId,
        stream: &mut Stream,
    ) -> Result<(), PresenterError> {
        // A lane is polled for its fence only while this finds the fence alone
        // holds its frame: never for a frame it no longer looks at.
        for lane in stream.lanes.values_mut() {
            lane.fence_wait = false;
        }
        loop {
            let Some((serial, width, height)) = stream.last_commit.filter(|_| {
                stream.active && stream.waiting.is_none() && stream.staged.layers().is_empty()
            }) else {
                return Ok(());
            };
            // Each lane's front frame: shown in this scene, waiting for its
            // import, or handed back when its allocation or layer is gone.
            let mut frames = Vec::new();
            let mut refused = false;
            let target = self
                .tasks
                .get(&object)
                .and_then(|t| t.timeline.next_grant())
                .map(|g| (g.presentation_target_ns, g.refresh_period_ns));
            for (&layer, lane) in &mut stream.lanes {
                // A frame shows from its desired present time on, and after
                // the SurfaceFlinger scene of any frame its app sent there
                // before it. Of several due, the newest shows and the older
                // ones go back unshown, as SurfaceFlinger drops them.
                let dropped = lane.drop_superseded(target);
                self.lane_dropped_audit(dropped);
                lane.fence_wait = false;
                let Some((frame, fence)) = lane.queue.front() else {
                    continue;
                };
                let frame = *frame;
                if !lane.may_show(frame.frame) {
                    continue;
                }
                if !lane.due(&frame, fence.as_ref(), target) {
                    // Audit: a frame its cadence would show, held for its fence.
                    let fence_only = frame.present_at.is_none()
                        && lane.cadence.due(frame.frame, target)
                        && target.is_some();
                    lane.cadence.wait(frame.frame, target);
                    lane.fence_wait = fence_only;
                    if fence_only {
                        if lane.fence_held.is_none_or(|(f, _)| f != frame.frame) {
                            lane.fence_held = target.map(|(present, _)| (frame.frame, present));
                        }
                        self.lane_fence_held_audit();
                    } else {
                        self.lane_held_audit();
                    }
                    continue;
                }
                let id = lane.buffers.get(&frame.buffer).copied();
                if id.is_some_and(|id| stream.imports.contains(id)) {
                    continue;
                }
                let shown = id.filter(|id| {
                    stream.buffers.get(id).is_some_and(|b| b.buffer.is_some())
                        && stream.last_layers.iter().any(|l| l.id == layer)
                });
                let (frame, fence) = lane.queue.front_mut().unwrap();
                match shown {
                    Some(id) => {
                        let fence = fence.as_ref().map(OwnedFd::try_clone).transpose()?;
                        self.lane_frame_audit(
                            frame.present_at,
                            target,
                            lane.cadence.shown_ns,
                            target.map(|(_, period)| lane.cadence.refreshes(period)),
                        );
                        if let Some((held, missed)) = lane.fence_held.take()
                            && held == frame.frame
                            && let Some(Ok(Some(signal))) = fence
                                .as_ref()
                                .map(|f| droidloom_syncobj::frame_trace::fence_signal_ns(f.as_fd()))
                        {
                            self.lane_fence_signal_audit(missed as i128 - signal as i128);
                        }
                        frames.push((layer, id, *frame, fence));
                        if let Some((present, _)) = target {
                            lane.cadence.shown(present);
                        }
                    }
                    None => {
                        let (frame, fence) = lane.queue.pop_front().unwrap();
                        lane.give_back(frame, fence);
                        refused = true;
                    }
                }
            }
            if frames.is_empty() {
                if refused {
                    continue;
                }
                return Ok(());
            }
            let first_ticket = stream.last_lane_ticket + 1;
            let ticket = |i: usize| LANE_BIT | (first_ticket + i as u64);
            for l in &stream.last_layers {
                let mut l = l.clone();
                let mut acquire = None;
                if let Some(i) = frames.iter().position(|f| f.0 == l.id) {
                    let (layer, id, frame, fence) = &mut frames[i];
                    let base = stream.lanes[layer]
                        .shown
                        .filter(|(_, shown)| shown.checked_add(1) == Some(frame.frame))
                        .map(|(t, _)| t);
                    l.buffer = *id;
                    l.ticket = ticket(i);
                    l.damage = base.zip(frame.damage);
                    acquire = fence.take();
                }
                stream.staged.push(l, acquire);
            }
            stream.lane_frames = frames
                .iter()
                .map(|(layer, _, frame, _)| {
                    (
                        *layer,
                        AppRelease {
                            channel: stream.lanes[layer].releases.clone(),
                            buffer: frame.buffer,
                            frame: frame.frame,
                        },
                    )
                })
                .collect();
            let count = stream.last_layers.len() as u32;
            let submitted = self.submit_layer_scene(
                qh,
                object,
                stream,
                PendingCommit {
                    scene: None,
                    serial,
                    width,
                    height,
                    count,
                    lane: true,
                },
            )?;
            stream.lane_frames.clear();
            match submitted {
                Submitted::Shown => {
                    for (i, (layer, _, frame, _)) in frames.iter().enumerate() {
                        let lane = stream.lanes.get_mut(layer).unwrap();
                        lane.queue.pop_front();
                        if lane.shown.is_none() {
                            stream
                                .events
                                .send_record(&wire::lane_shown(*layer, lane.generation), &[])?;
                        }
                        lane.shown = Some((ticket(i), frame.frame));
                    }
                    stream.last_lane_ticket += frames.len() as u64;
                }
                Submitted::Later => return Ok(()),
                Submitted::Rejected => {
                    for (layer, ..) in &frames {
                        let lane = stream.lanes.get_mut(layer).unwrap();
                        if let Some((frame, fence)) = lane.queue.pop_front() {
                            lane.give_back(frame, fence);
                        }
                    }
                }
            }
        }
    }

    fn submit_layer_scene(
        &mut self,
        qh: &QueueHandle<Self>,
        object: TaskObjectId,
        stream: &mut Stream,
        commit: PendingCommit,
    ) -> Result<Submitted, PresenterError> {
        let PendingCommit {
            scene,
            serial,
            width,
            height,
            count,
            lane,
        } = commit;
        // A kept layer shows what its view shows: SurfaceFlinger's last frame
        // or one its app sent on the lane since, filled again each time a
        // waiting scene is tried. SurfaceFlinger never names a lane's
        // allocations or tickets itself.
        let named_lane = !lane
            && stream
                .staged
                .sent()
                .any(|l| l.buffer & LANE_BIT != 0 || l.ticket & LANE_BIT != 0);
        // A kept layer whose lane has a newer frame due shows it in this
        // scene. While a layer moves, SurfaceFlinger sends a scene for every
        // refresh and each takes that refresh's grant: a lane frame waiting
        // for a grant of its own would wait until the layer stops.
        let mut merged = if lane || named_lane {
            Vec::new()
        } else {
            let target = self
                .tasks
                .get(&object)
                .and_then(|t| t.timeline.next_grant())
                .map(|g| (g.presentation_target_ns, g.refresh_period_ns));
            due_kept_lane_frames(stream, target)?
        };
        let mut merged_fences: Vec<_> = merged.iter_mut().map(|m| m.fence.take()).collect();
        let views = &stream.views;
        let first_lane_ticket = stream.last_lane_ticket + 1;
        let kept = !named_lane
            && stream
                .staged
                .fill_kept_with(|id| match merged.iter().position(|m| m.layer == id) {
                    Some(i) => Some((
                        merged[i].id,
                        LANE_BIT | (first_lane_ticket + i as u64),
                        merged_fences[i].take(),
                    )),
                    None => views
                        .get(&id)
                        .and_then(View::source)
                        .map(|(buffer, ticket)| (buffer, ticket, None)),
                });
        let task = &self.tasks[&object];
        let exact_geometry = self.layer_globals.placement.is_some()
            || stream.staged.layers().iter().all(|(l, _)| {
                let Some((lw, lh)) = task.logical_size else {
                    return false;
                };
                let [x, y, w, h] = l.destination;
                [
                    (i64::from(x), lw, width),
                    (i64::from(y), lh, height),
                    (i64::from(x) + i64::from(w), lw, width),
                    (i64::from(y) + i64::from(h), lh, height),
                ]
                .iter()
                .all(|&(edge, logical, physical)| {
                    physical > 0 && edge * i64::from(logical) % i64::from(physical) == 0
                })
            });
        let colours_ready = stream.colours_ready(&self.colour);
        let refusal = if named_lane {
            Some("SurfaceFlinger named a lane's buffer")
        } else if !kept {
            Some("a kept layer has nothing to keep")
        } else if !colours_ready {
            Some("colour descriptions pending")
        } else if stream.staged.failed() {
            Some("staging failed")
        } else if self.layer_globals.alpha.is_none() {
            Some("no alpha modifier")
        } else if !task.accepts_present() {
            Some("the task does not present")
        } else if task.suspended {
            Some("the task is suspended")
        } else if task.configure_serial != serial {
            Some("an older configure")
        } else if task.buffer_size != (width, height) {
            Some("an older size")
        } else if !exact_geometry {
            Some("an edge off the logical grid")
        } else {
            None
        };
        let valid = refusal.is_none();
        let status = if valid {
            wire::assess_scene(
                stream
                    .staged
                    .layers()
                    .iter()
                    .map(|(l, fd)| (l, fd.is_some())),
                count,
                width,
                height,
                stream.last_ticket,
                |id| {
                    stream.buffers.get(&id).map(|b| wire::SourceState {
                        buffer: &b.metadata,
                        imported: b.buffer.is_some(),
                        ticket: b.ticket,
                        spare_timeline: b.spare_timeline(
                            id,
                            &stream.reads,
                            self.sync_manager.is_some(),
                        ),
                    })
                },
                |id| stream.views.get(&id).and_then(View::source),
            )
        } else {
            wire::SceneStatus::Invalid
        };
        if lane && status != wire::SceneStatus::Ready {
            // A lane frame never holds SurfaceFlinger's admission: it waits
            // for a release, or SurfaceFlinger shows it.
            stream.staged.clear();
            return Ok(if status == wire::SceneStatus::Busy {
                Submitted::Later
            } else {
                Submitted::Rejected
            });
        }
        if status == wire::SceneStatus::Busy && scene.is_some() {
            // Keep the current scene visible and retain this scene's
            // metadata/acquire FDs. SF's one outstanding Commit bounds
            // admission and pins producer reads until actual attachment
            // or explicit rejection. Real release eventfds retry it;
            // no wait, polling spin, or fallback render is introduced.
            stream.park(object, commit, "busy: a reused buffer is not released yet");
            return Ok(Submitted::Later);
        }
        if status != wire::SceneStatus::Ready {
            stream.staged.clear();
            // Turned-down scenes cost a composed frame: say why, once a second.
            if !lane
                && stream
                    .refusal_logged
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
            {
                stream.refusal_logged = Some(Instant::now());
                eprintln!(
                    "Droidloom task {}: scene turned down: {}",
                    object.0,
                    refusal.unwrap_or(match status {
                        wire::SceneStatus::Busy => "a reused buffer is not released yet",
                        _ => "invalid layers",
                    })
                );
            }
            // Off-grid edges or a missing alpha global refuse the arrangement
            // itself; anything else may pass with the next scene.
            let code = if !exact_geometry || !colours_ready || self.layer_globals.alpha.is_none() {
                wire::SCENE_UNPLACEABLE
            } else {
                wire::SCENE_RETRY
            };
            if let Some(scene) = scene {
                stream
                    .events
                    .send_record(&wire::commit_result(scene, code), &[])?;
                return Ok(Submitted::Rejected);
            }
            stream.ack(code)?;
            return Ok(Submitted::Rejected);
        }
        let task = self.tasks.get_mut(&object).unwrap();
        if lane && task.timeline.queued.is_some() {
            // A composed frame waits for a grant: SurfaceFlinger is composing,
            // and revokes the lane.
            stream.staged.clear();
            return Ok(Submitted::Later);
        }
        // A newer accepted direct scene supersedes a composed frame which has
        // not yet consumed a grant; never display that old fallback afterward.
        if let Some(queued) = task.timeline.queued.take() {
            self.endpoint
                .as_mut()
                .ok_or(PresenterError::Configuration("endpoint disappeared"))?
                .discard_frame(object, queued.frame.frame)?;
        }
        if task.timeline.exact && task.scene_feedback.len() >= MAX_SCENE_FEEDBACK {
            if lane {
                stream.staged.clear();
                return Ok(Submitted::Later);
            }
            stream.park(object, commit, "presentation feedback limit");
            return Ok(Submitted::Later);
        }
        let now = monotonic_timestamp_nanos()?;
        let Some(target) = task.timeline.reserve(now) else {
            if lane {
                stream.staged.clear();
                return Ok(Submitted::Later);
            }
            stream.park(object, commit, "no frame grant");
            return Ok(Submitted::Later);
        };
        self.android_frame(now, target.target.as_ref());
        // A new SurfaceFlinger buffer for a layer with a lane: a frame its
        // app sent there and said so on the lane, settled once this scene
        // shows; otherwise, after lane frames showed, its app went back to
        // SurfaceFlinger, whose frame is newer.
        let mut composed = Vec::new();
        if !lane {
            let mut left = Vec::new();
            for l in stream.staged.sent() {
                let Some(frames) = stream.lanes.get(&l.id) else {
                    continue;
                };
                if l.ticket & LANE_BIT != 0 || l.buffer == 0 {
                    continue;
                }
                if frames.composed.iter().any(|&(_, b)| b == l.buffer) {
                    composed.push((l.id, l.buffer));
                } else if frames.shown.is_some() {
                    left.push(l.id);
                }
            }
            for layer in left {
                stream.end_lane(layer, "its app went back to SurfaceFlinger")?;
            }
        }
        if !merged.is_empty() {
            stream.lane_frames = merged
                .iter()
                .map(|m| {
                    (
                        m.layer,
                        AppRelease {
                            channel: stream.lanes[&m.layer].releases.clone(),
                            buffer: m.frame.buffer,
                            frame: m.frame.frame,
                        },
                    )
                })
                .collect();
        }
        let committed = self.commit_layers(
            qh,
            object,
            stream,
            (width, height),
            scene,
            target.target.as_ref(),
        );
        if !merged.is_empty() {
            stream.lane_frames.clear();
        }
        committed?;
        for (layer, buffer) in composed {
            if let Some(frames) = stream.lanes.get_mut(&layer) {
                frames.composed_shown(buffer);
            }
        }
        for (i, m) in merged.iter().enumerate() {
            let lane = stream.lanes.get_mut(&m.layer).unwrap();
            lane.queue.pop_front();
            if lane.shown.is_none() {
                stream
                    .events
                    .send_record(&wire::lane_shown(m.layer, lane.generation), &[])?;
            }
            lane.shown = Some((LANE_BIT | (first_lane_ticket + i as u64), m.frame.frame));
        }
        stream.last_lane_ticket += merged.len() as u64;
        stream.last_commit = Some((serial, width, height));
        match (lane, scene) {
            (true, _) => {}
            (false, Some(scene)) => stream
                .events
                .send_record(&wire::commit_result(scene, 0), &[])?,
            (false, None) => stream.ack(0)?,
        }
        Ok(Submitted::Shown)
    }
    fn commit_layers(
        &mut self,
        qh: &QueueHandle<Self>,
        object: TaskObjectId,
        stream: &mut Stream,
        size: (u32, u32),
        scene: Option<u64>,
        target_grant: Option<&frame_timeline::Target>,
    ) -> Result<(), PresenterError> {
        let (width, height) = size;
        let timing = droidloom_timing::Span::new(
            "timing_presenter_commit",
            object.0,
            stream.last_scene,
            stream.staged.layers().len() as u64,
        );
        let task = self.tasks.get_mut(&object).unwrap();
        let root = task.surface().unwrap().clone();
        let (lw, lh) = task.logical_size.ok_or(PresenterError::Configuration(
            "layer task has no logical size",
        ))?;
        // Retain the last composed image when direct children fully cover it.
        // Some compositors publish root textures and child layouts separately;
        // replacing the root with the backing can expose it during that handoff.
        // Partial/transparent scenes still require the backing, and an initial direct
        // scene needs a carrier to map its XDG root. No target is copied or
        // released here: normal compositor release fences retain ownership.
        // Once the composition targets were released, the kept frame's target
        // waits only for this root to let it go.
        let preserve_composed = task.composed_root
            && task.targets_used.is_some()
            && covered_by_opaque_layer(
                stream.staged.layers().iter().map(|(layer, _)| layer),
                width,
                height,
            );
        let backing = if preserve_composed {
            None
        } else {
            let size = carrier_size(lw, lh)?;
            let clear = task.see_through;
            let changed = stream
                .root
                .as_ref()
                .is_none_or(|(old, was_clear, _)| (*old, *was_clear) != (size, clear));
            if changed {
                let buffer = carrier(&self.layer_globals, qh, size, clear)?;
                if let Some((_, _, old)) = stream.root.replace((size, clear, buffer)) {
                    old.destroy();
                }
            }
            Some((size, changed || !stream.active || task.composed_root))
        };
        let mut staged = stream.staged.take();
        stream.last_layers.clear();
        stream.last_layers.extend(staged.iter().map(|(l, _)| Layer {
            damage: None,
            ..l.clone()
        }));
        // Observe one changed child in the synchronized scene. The carrier root
        // may be fully occluded, so asking for its feedback could be discarded
        // even while the game is displayed. Never force unchanged children to
        // commit solely for timing, and bound callbacks independently of credits.
        // A scene with lane frames is observed too: their apps are told when
        // the display showed them.
        let feedback_layer = if target_grant.is_some()
            || task.scene_feedback.len() < MAX_SCENE_FEEDBACK
                && (!stream.lane_frames.is_empty()
                    || scene.is_some()
                        && self
                            .endpoint
                            .as_ref()
                            .is_some_and(|e| e.scene_presentation()))
        {
            staged
                .iter()
                .rev()
                .find(|(layer, _)| {
                    layer.alpha != 0
                        && stream
                            .views
                            .get(&layer.id)
                            .is_none_or(|view| view.content != Some(Content::new(layer)))
                })
                .map(|(layer, _)| layer.id)
        } else {
            None
        };
        let ids: BTreeSet<_> = staged.iter().map(|(l, _)| l.id).collect();
        // The lane frames this scene shows, for the one feedback it asks.
        let mut lane_frames: Vec<_> = stream
            .lane_frames
            .iter()
            .map(|(layer, app)| {
                let arrived = if droidloom_timing::traced(droidloom_timing::Diagnostic::Presents) {
                    stream
                        .lanes
                        .get(layer)
                        .and_then(|lane| {
                            lane.trace_arrived
                                .iter()
                                .rev()
                                .find(|(f, _)| *f == app.frame)
                        })
                        .map_or(0, |&(_, ns)| ns)
                } else {
                    0
                };
                (*layer, app.frame, arrived)
            })
            .collect();
        if stream.clear.is_none() {
            stream.clear = Some(pixel(&self.layer_globals, qh, 0)?);
        }
        recycle_views(
            &mut stream.views,
            &mut stream.spare_views,
            &ids,
            stream.clear.as_ref().unwrap(),
        );
        let mut previous = root.clone();
        let mut previous_id = None;
        for (l, acquire) in staged.drain(..) {
            let v = view_for_layer(&mut stream.views, &mut stream.spare_views, l.id, || {
                let surface = self.compositor.create_surface(qh);
                let role = self
                    .layer_globals
                    .subcompositor
                    .get_subsurface(&surface, &root, qh, ());
                role.set_sync();
                let viewport = self.viewporter.get_viewport(&surface, qh, ());
                let alpha =
                    self.layer_globals
                        .alpha
                        .as_ref()
                        .unwrap()
                        .get_surface(&surface, qh, ());
                let sync = None;
                let timeline = self
                    .frame_timeline_manager
                    .as_ref()
                    .map(|m| frame_timeline::Surface::new(m, &surface, qh));
                // Route input to the root, retaining task-relative Android coordinates.
                let empty = Region::new(&self.compositor)?;
                surface.set_input_region(Some(empty.wl_region()));
                Ok(View {
                    timeline,
                    surface,
                    role,
                    viewport,
                    alpha,
                    placement: None,
                    sync,
                    content: None,
                    solid: None,
                    geometry: None,
                    colour: colour::ViewColour::default(),
                })
            })?;
            let geometry = Geometry::new(&l, previous_id, (lw, lh), (width, height));
            v.update(
                geometry,
                Content::new(&l),
                l.damage,
                |v, geometry_changed| {
                    if feedback_layer == Some(l.id) {
                        let proxy = self.presentation_time.feedback(&v.surface, qh)?;
                        task.scene_feedback.push(SceneFeedback {
                            grant: target_grant.map(|g| g.identity),
                            latch_ns: target_grant.map_or(0, |g| g.latch_ns),
                            target_ns: target_grant.map_or(0, |g| g.presentation_ns),
                            reserved_ns: target_grant.map_or(0, |g| g.reserved_ns),
                            proxy,
                            scene: scene.unwrap_or(0),
                            lane_frames: std::mem::take(&mut lane_frames),
                            configure_serial: task.configure_serial,
                        });
                    }
                    // A new ticket for the read this view shows relabels it. Any
                    // other new ticket is a new read of the allocation.
                    let held = stream
                        .buffers
                        .get(&l.buffer)
                        .and_then(|b| b.ticket)
                        .filter(|held| *held != l.ticket);
                    let relabel = held.filter(|held| v.source() == Some((l.buffer, *held)));
                    let new_read = l.buffer != 0
                        && relabel.is_none()
                        && stream
                            .buffers
                            .get(&l.buffer)
                            .is_some_and(|b| b.ticket != Some(l.ticket));
                    if (l.buffer == 0 || new_read)
                        && let (Some(timeline), Some(grant)) = (&v.timeline, target_grant)
                    {
                        timeline.target(grant);
                    }
                    if geometry_changed {
                        v.role.place_above(&previous);
                        let [dx, dy, dw, dh] = geometry.destination;
                        v.role.set_position(dx, dy);
                        v.viewport.set_destination(dw, dh);
                        if let Some(manager) = &self.layer_globals.placement {
                            let placement = v
                                .placement
                                .get_or_insert_with(|| manager.get_placement(&v.surface, qh, ()));
                            let [x, y, w, h] = geometry.pixels;
                            placement.set_rectangle(x, y, w, h, width, height);
                        }
                        v.alpha.set_multiplier(geometry.alpha);
                        if geometry.opaque {
                            let r = Region::new(&self.compositor)?;
                            r.add(0, 0, dw, dh);
                            v.surface.set_opaque_region(Some(r.wl_region()));
                        } else {
                            v.surface.set_opaque_region(None);
                        }
                        v.surface.set_buffer_transform(
                            wl_output::Transform::try_from(geometry.transform)
                                .map_err(|_| PresenterError::Configuration("layer transform"))?,
                        );
                        v.viewport.set_source(
                            f64::from(geometry.source[0]) / 256.0,
                            f64::from(geometry.source[1]) / 256.0,
                            f64::from(geometry.source[2]) / 256.0,
                            f64::from(geometry.source[3]) / 256.0,
                        );
                    }
                    if l.buffer == 0 {
                        if let Some(sync) = v.sync.take() {
                            sync.destroy();
                        }
                        if v.solid.as_ref().is_none_or(|(color, _)| *color != l.color) {
                            let b = pixel(&self.layer_globals, qh, l.color)?;
                            if let Some((_, old)) = v.solid.replace((l.color, b)) {
                                old.destroy();
                            }
                        }
                        v.colour.set(&self.colour, qh, &v.surface, None, None);
                        v.surface.attach(v.solid.as_ref().map(|(_, b)| b), 0, 0);
                    } else {
                        let b = stream.buffers.get_mut(&l.buffer).unwrap();
                        let described = stream.descriptions.get(&l.color).filter(|_| l.color != 0);
                        let pair = colour::is_ycbcr(b.metadata.fourcc).then(|| {
                            colour::ycbcr(described.map_or(0, |d| d.dataspace), b.metadata.height)
                        });
                        v.colour.set(&self.colour, qh, &v.surface, described, pair);
                        if new_read {
                            // A read still in flight keeps its lane, such as one
                            // whose view the compositor has not released since
                            // composition hid it. assess_scene admitted this read
                            // only with a free lane or room for one.
                            let lane = match b.free_lane(l.buffer, &stream.reads) {
                                Some(lane) => lane,
                                None => {
                                    b.lanes.push(new_lane(
                                        &self.syncobj,
                                        self.sync_manager.as_ref(),
                                        qh,
                                    )?);
                                    b.lanes.len() - 1
                                }
                            };
                            let s = &mut b.lanes[lane];
                            let acquire_point =
                                s.sync.next_point.checked_add(1).ok_or(
                                    PresenterError::Configuration("layer timeline exhausted"),
                                )?;
                            let release = acquire_point
                                .checked_add(1)
                                .ok_or(PresenterError::Configuration("layer timeline exhausted"))?;
                            if let Some(fd) = &acquire {
                                if let Some(target) = target_grant {
                                    // Give the producer time to finish before the host
                                    // commits the flip for this grant.
                                    droidloom_syncobj::dmabuf::set_fence_deadline(
                                        fd.as_fd(),
                                        target.latch_ns,
                                    );
                                }
                                s.sync
                                    .timeline
                                    .import_acquire_fence(acquire_point, fd.as_fd())?;
                            } else {
                                s.sync.timeline.signal_acquire(acquire_point)?;
                            }
                            s.sync.next_point = release;
                            s.sync.arm_release_wakeup(release)?;
                            // Fence availability unblocks Android callbacks. Completion
                            // separately permits this allocation/timeline to be reused.
                            s.availability_wakeup.arm(&s.sync.timeline, release)?;
                            if let (Some(manager), Some(proxy)) =
                                (&self.sync_manager, &s.sync.proxy)
                            {
                                let sync = v
                                    .sync
                                    .get_or_insert_with(|| manager.get_surface(&v.surface, qh, ()));
                                let (hi, lo) = split_point(acquire_point);
                                sync.set_acquire_point(proxy, hi, lo);
                                let (hi, lo) = split_point(release);
                                sync.set_release_point(proxy, hi, lo);
                            } else {
                                if let Some(fd) = acquire {
                                    droidloom_syncobj::dmabuf::attach_write_fence(
                                        &b.planes,
                                        fd.as_fd(),
                                    )?;
                                }
                                s.sync.release_due = Some(release);
                            }
                            v.surface.attach(b.buffer.as_ref(), 0, 0);
                            b.ticket = Some(l.ticket);
                            if l.ticket & LANE_BIT == 0 {
                                stream.last_ticket = stream.last_ticket.max(l.ticket);
                            }
                            stream.reads.push(Read {
                                buffer: l.buffer,
                                lane,
                                ticket: l.ticket,
                                point: release,
                                fence_sent: false,
                                app: stream
                                    .lane_frames
                                    .iter()
                                    .find(|(layer, _)| *layer == l.id)
                                    .map(|(_, app)| app.clone()),
                                since: Instant::now(),
                                hold_reported: false,
                            });
                        } else if let Some(held) = relabel {
                            // SurfaceFlinger forgets its attachments when it falls
                            // back to composition and re-sends the read this view
                            // shows under a new ticket. Keep the attachment: a new
                            // acquire point on this lane would sit behind the
                            // unsignalled release point it replaces. The new
                            // ticket ends with the read it relabels.
                            let (lane, point, fence_sent) = stream
                                .reads
                                .iter()
                                .find(|r| r.buffer == l.buffer && r.ticket == held)
                                .map(|r| (r.lane, r.point, r.fence_sent))
                                .ok_or(PresenterError::Configuration(
                                    "relabelled layer read is not outstanding",
                                ))?;
                            b.ticket = Some(l.ticket);
                            stream.last_ticket = stream.last_ticket.max(l.ticket);
                            // A point exports one fence. If the relabelled read's
                            // went out already, this ticket ends by completion.
                            stream.reads.push(Read {
                                buffer: l.buffer,
                                lane,
                                ticket: l.ticket,
                                point,
                                fence_sent,
                                app: None,
                                since: Instant::now(),
                                hold_reported: false,
                            });
                        }
                    }
                    Ok(())
                },
            )?;
            previous = v.surface.clone();
            previous_id = Some(l.id);
        }
        // Retain the bounded layer capacity across buffer-only frames.
        stream.staged.recycle(staged);
        // Hidden roles remain reusable until the task retires. Their total is
        // bounded by the largest accepted scene (MAX_LAYERS), not frame count.
        if !stream.active
            || backing.is_some_and(|(_, attach)| attach)
            || stream.root_logical_size != Some((lw, lh))
        {
            if task.see_through {
                root.set_opaque_region(None);
            } else {
                let region = Region::new(&self.compositor)?;
                region.add(0, 0, lw as i32, lh as i32);
                root.set_opaque_region(Some(region.wl_region()));
            }
            root.set_buffer_transform(wl_output::Transform::Normal);
            task.viewport
                .as_ref()
                .unwrap()
                .set_destination(lw as i32, lh as i32);
            stream.root_logical_size = Some((lw, lh));
        }
        if let Some((size, true)) = backing {
            if let Some(sync) = task.sync_surface.take() {
                sync.destroy();
            }
            task.viewport.as_ref().unwrap().set_source(
                0.0,
                0.0,
                f64::from(size.0),
                f64::from(size.1),
            );
            root.attach(stream.root.as_ref().map(|(_, _, buffer)| buffer), 0, 0);
            root.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
            if let (Some(timeline), Some(grant)) = (&task.timeline.surface, target_grant) {
                timeline.target(grant);
            }
            task.composed_root = false;
        }
        if let Some(grant) = target_grant {
            if feedback_layer.is_none() {
                if backing.is_some_and(|(_, attach)| attach) {
                    task.scene_feedback.push(SceneFeedback {
                        proxy: self.presentation_time.feedback(&root, qh)?,
                        scene: scene.unwrap_or(0),
                        lane_frames: std::mem::take(&mut lane_frames),
                        configure_serial: task.configure_serial,
                        grant: Some(grant.identity),
                        latch_ns: grant.latch_ns,
                        target_ns: grant.presentation_ns,
                        reserved_ns: grant.reserved_ns,
                    });
                } else {
                    task.timeline
                        .finish(Some(grant.identity), frame_timeline::Terminal::Skipped);
                }
            }
        }
        root.commit();
        self.activation.mapped(object, &root);
        if !stream.active && droidloom_timing::traced(droidloom_timing::Diagnostic::Audit) {
            eprintln!(
                "Droidloom task {}: direct Wayland composition, {} layers, backing={}",
                object.0,
                ids.len(),
                if preserve_composed {
                    "composed"
                } else {
                    "carrier"
                },
            );
        }
        task.applied_opaque = Some(true);
        stream.active = true;
        timing.finish(1);
        Ok(())
    }
    /// Put the backing under a direct scene in place of the composed frame
    /// kept there, so that frame's composition target can be released. Only
    /// for a scene shown long enough that its hand-over is over.
    pub(super) fn replace_composed_root(
        &mut self,
        qh: &QueueHandle<Self>,
        object: TaskObjectId,
    ) -> Result<(), PresenterError> {
        let Some(task) = self.tasks.get_mut(&object) else {
            return Ok(());
        };
        let (Some(root), Some((lw, lh))) = (task.surface().cloned(), task.logical_size) else {
            return Ok(());
        };
        let Some(stream) = task.layers.as_mut().filter(|stream| stream.active) else {
            return Ok(());
        };
        if !task.composed_root {
            return Ok(());
        }
        let size = carrier_size(lw, lh)?;
        let clear = task.see_through;
        if stream
            .root
            .as_ref()
            .is_none_or(|(old, was_clear, _)| (*old, *was_clear) != (size, clear))
        {
            let buffer = carrier(&self.layer_globals, qh, size, clear)?;
            if let Some((_, _, old)) = stream.root.replace((size, clear, buffer)) {
                old.destroy();
            }
        }
        if let Some(sync) = task.sync_surface.take() {
            sync.destroy();
        }
        task.viewport
            .as_ref()
            .unwrap()
            .set_source(0.0, 0.0, f64::from(size.0), f64::from(size.1));
        root.attach(stream.root.as_ref().map(|(_, _, buffer)| buffer), 0, 0);
        root.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        root.commit();
        task.composed_root = false;
        Ok(())
    }

    pub(super) fn layer_imported(
        &mut self,
        params: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        buffer: Option<wl_buffer::WlBuffer>,
    ) -> bool {
        for (object, task) in &mut self.tasks {
            let Some(s) = task.layers.as_mut() else {
                continue;
            };
            let Some(pending) = s.imports.finish(params) else {
                continue;
            };
            let id = pending.buffer;
            pending.params.destroy();
            let code = if let Some(buffer) = buffer {
                s.buffers.get_mut(&id).unwrap().buffer = Some(buffer);
                0
            } else {
                s.buffers.remove(&id);
                -95
            };
            if pending.lane {
                // Its frames wait in the lane's queue for this.
                self.task_work.mark(*object, readiness::REQUESTS);
                return true;
            }
            if s.connected {
                let result = if let Some(attempt) = pending.attempt {
                    s.events
                        .send_record(&wire::import_result(attempt, id, code), &[])
                        .map_err(PresenterError::from)
                } else {
                    s.ack(code)
                };
                if let Err(e) = result {
                    self.fatal = Some(e.to_string());
                }
            }
            // Only legacy imports pause request polling. Resume any commands
            // already queued without relying on another peer write.
            if pending.attempt.is_none() {
                self.task_work.mark(*object, readiness::REQUESTS);
            }
            return true;
        }
        // A window can retire while compositor import callbacks are queued.
        // Such callbacks carry no read ownership and must not revive the task.
        if let Some(buffer) = buffer {
            buffer.destroy();
        }
        false
    }
}
wayland_client::delegate_noop!(App: ignore wl_subcompositor::WlSubcompositor);
wayland_client::delegate_noop!(App: ignore wl_subsurface::WlSubsurface);
wayland_client::delegate_noop!(App: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(App: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(App: ignore WpAlphaModifierV1);
wayland_client::delegate_noop!(App: ignore WpAlphaModifierSurfaceV1);

#[cfg(test)]
#[path = "layer_updates_test.rs"]
mod update_tests;

#[cfg(test)]
mod tests {
    use super::{
        BTreeMap, Buffer, Cadence, FrameLane, Geometry, LANE_BIT, Layer, Rc, SeqPacket, VecDeque,
        carrier_size, covered_by_opaque_layer, lane, lane_frame_due, lane_layout_buffer, wire,
    };

    #[test]
    fn untimed_frames_keep_the_apps_whole_number_of_refreshes() {
        let period = 8_333_333; // 120 Hz
        let mut cadence = Cadence::default();
        // Nothing shown yet, or no grant: due.
        assert!(cadence.due(7, Some((100 * period, period))));
        // A 60 fps app.
        for i in 0..16 {
            cadence.arrived(i * 16_666_667, 0, None);
        }
        assert_eq!(cadence.refreshes(period), 2);
        cadence.shown_ns = Some(100 * period);
        assert!(cadence.due(7, None));
        // The very next refresh waits; the one after is due, as are later ones.
        assert!(!cadence.due(7, Some((101 * period, period))));
        assert!(cadence.due(7, Some((102 * period, period))));
        assert!(cadence.due(7, Some((103 * period, period))));
        // A 45 fps app gets every second refresh, never fewer frames than it sends.
        let mut cadence = Cadence::default();
        for i in 0..16 {
            cadence.arrived(i * 22_222_222, 0, None);
        }
        assert_eq!(cadence.refreshes(period), 2);
        // An app at the refresh rate never waits.
        let mut cadence = Cadence::default();
        for i in 0..16 {
            cadence.arrived(i * period, 0, None);
        }
        cadence.shown_ns = Some(100 * period);
        assert!(cadence.due(7, Some((101 * period, period))));

        // A slow menu taught it long gaps: a frame waits one refresh at most.
        let mut cadence = Cadence::default();
        for i in 0..16 {
            cadence.arrived(i * 500_000_000, 0, None);
        }
        cadence.shown_ns = Some(100 * period);
        assert!(!cadence.due(8, Some((101 * period, period))));
        cadence.wait(8, Some((101 * period, period)));
        assert!(!cadence.due(8, Some((101 * period, period))));
        assert!(cadence.due(8, Some((102 * period, period))));
        // Another frame waits afresh.
        assert!(!cadence.due(9, Some((102 * period, period))));
    }

    /// An app that goes round three buffers sends 24 frames, `apart` from one
    /// to the next, each `after` it got back the buffer it is in.
    fn round_of_three(cadence: &mut Cadence, start: u64, apart: u64, after: u64) -> u64 {
        (0..24)
            .map(|frame| {
                let now = start + frame * apart;
                cadence.returned(now.saturating_sub(after), frame % 3, None);
                cadence.arrived(now, frame % 3, None)
            })
            .sum()
    }

    #[test]
    fn an_app_out_of_buffers_is_not_held_to_the_rate_its_waits_impose() {
        // A 60 fps game whose loading screen ran at 30 fps on a 60 Hz output.
        // Each frame then waited a refresh, and the game drew the next only
        // once that frame showed: its frames came two refreshes apart.
        let period = 16_666_667;
        let mut cadence = Cadence::default();
        for i in 0..8 {
            cadence.arrived(i * 2 * period, 0, None);
        }
        assert_eq!(cadence.refreshes(period), 2);
        round_of_three(&mut cadence, 16 * period, 2 * period, 9_000_000);
        assert_eq!(cadence.refreshes(period), 1);

        // Telegram's chats on a 120 Hz phone, as recorded: 60 fps, each frame
        // 5 ms after the buffer it waited for.
        let period = 8_333_333;
        let mut cadence = Cadence::default();
        assert_eq!(
            round_of_three(&mut cadence, 0, 2 * period, 5_000_000),
            23,
            "every frame after the first waited"
        );
        assert_eq!(cadence.refreshes(period), 1);
    }

    #[test]
    fn an_app_with_a_buffer_left_keeps_its_own_rate() {
        // A 60 fps game on 120 Hz whose buffers come back before it finishes
        // the frame before.
        let period = 8_333_333;
        let mut cadence = Cadence::default();
        assert_eq!(
            round_of_three(&mut cadence, 0, 2 * period, 2 * period + 3_000_000),
            0
        );
        assert_eq!(cadence.refreshes(period), 2);
    }

    #[test]
    fn a_frame_counts_from_when_its_app_finishes_it() {
        let mut cadence = Cadence::default();
        cadence.arrived(1_000_000, 0, None);
        cadence.arrived(9_000_000, 1, None);
        assert_eq!(cadence.gaps_ns[0], 8_000_000);
        // A buffer returned after the frame before was finished: the app's
        // time starts there.
        assert!(cadence.drawn(Some(20_000_000), 24_000_000));
        assert_eq!(cadence.gaps_ns[1], 4_000_000);
        // One returned earlier: from the frame before.
        assert!(!cadence.drawn(Some(23_000_000), 34_000_000));
        assert_eq!(cadence.gaps_ns[2], 10_000_000);
        // After a pause the next frame says nothing about the rate.
        assert!(!cadence.drawn(None, 2_000_000_000));
        assert_eq!(cadence.gaps, 3);
    }

    fn fixture() -> Layer {
        Layer {
            id: 1,
            buffer: 10,
            ticket: 1,
            destination: [0, 0, 800, 600],
            source: [0, 0, 800 * 256, 600 * 256],
            transform: 0,
            alpha: u32::MAX,
            opaque: true,
            color: 0,
            damage: None,
            keep: false,
        }
    }

    #[test]
    fn composed_backing_requires_proven_opaque_coverage_of_the_entire_task() {
        let layer = fixture();
        let covered = |layer: &Layer| covered_by_opaque_layer([layer].into_iter(), 800, 600);
        assert!(covered(&layer));
        let mut translucent_peer = layer.clone();
        translucent_peer.id = 2;
        translucent_peer.opaque = false;
        translucent_peer.destination = [10, 10, 20, 20];
        assert!(covered_by_opaque_layer(
            [&layer, &translucent_peer].into_iter(),
            800,
            600
        ));
        for change in 0..5 {
            let mut changed = layer.clone();
            match change {
                0 => changed.opaque = false,
                1 => changed.alpha -= 1,
                2 => changed.destination[0] = 1,
                3 => changed.destination[2] -= 1,
                _ => changed.destination[3] -= 1,
            }
            assert!(!covered(&changed));
        }
        let mut solid = layer.clone();
        solid.buffer = 0;
        solid.color = 0xff00ff00;
        assert!(covered(&solid));
        solid.color = 0xfe00ff00;
        assert!(!covered(&solid));
        assert!(!covered_by_opaque_layer([&layer].into_iter(), 801, 600));
        assert!(!covered_by_opaque_layer([&layer].into_iter(), 0, 600));
        assert!(!covered_by_opaque_layer(
            [&layer].into_iter(),
            u32::MAX,
            600
        ));
        assert!(!covered_by_opaque_layer(std::iter::empty(), 800, 600));
    }

    #[test]
    fn rotating_producer_buffers_preserves_wayland_geometry() {
        let mut layer = fixture();
        let original = Geometry::new(&layer, None, (400, 300), (800, 600));
        assert_eq!(original.destination, [0, 0, 400, 300]);
        for frame in 2..100 {
            layer.buffer = 10 + frame % 3;
            layer.ticket = frame;
            assert_eq!(
                Geometry::new(&layer, None, (400, 300), (800, 600)),
                original
            );
        }
        assert_ne!(
            Geometry::new(&layer, None, (800, 600), (800, 600)),
            original
        );
        assert_ne!(
            Geometry::new(&layer, Some(2), (400, 300), (800, 600)),
            original
        );
        for change in 0..5 {
            let mut changed = layer.clone();
            match change {
                0 => changed.opaque = false,
                1 => changed.alpha /= 2,
                2 => changed.transform = 2,
                3 => changed.source[2] /= 2,
                _ => changed.destination[2] /= 2,
            }
            assert_ne!(
                Geometry::new(&changed, None, (400, 300), (800, 600)),
                original
            );
        }
    }

    #[test]
    fn lane_frames_wait_for_their_desired_present_time() {
        let period = 6_944_444; // 144 Hz
        let target = Some((1_000_000_000, period));
        // No desired time, or nothing to target: show now.
        assert!(lane_frame_due(None, target));
        assert!(lane_frame_due(Some(5_000_000_000), None));
        // Wanted by the middle of the targeted refresh: due.
        assert!(lane_frame_due(Some(1_000_000_000 + period / 2), target));
        assert!(lane_frame_due(Some(900_000_000), target));
        // Wanted a refresh later: waits.
        assert!(!lane_frame_due(Some(1_000_000_000 + period), target));
        // More than a second ahead is no time at all.
        assert!(lane_frame_due(Some(2_000_000_001), target));
    }
    #[test]
    fn a_frame_for_every_refresh_goes_before_its_app_finishes_it() {
        use std::io::Write as _;
        let period = 16_666_667;
        let lane = |refreshes: u64| {
            let (socket, _app) = SeqPacket::pair().unwrap();
            let (releases, _app_releases) = SeqPacket::pair().unwrap();
            let mut cadence = Cadence::default();
            for n in 0..9 {
                cadence.arrived(n * refreshes * period, 0, None);
            }
            cadence.shown(100 * period);
            FrameLane {
                generation: 1,
                socket,
                releases: Rc::new(releases),
                layout: Buffer {
                    id: 0,
                    width: 0,
                    height: 0,
                    fourcc: 0,
                    modifier: 0,
                    planes: Vec::new(),
                },
                buffers: BTreeMap::new(),
                queue: VecDeque::new(),
                composed: VecDeque::new(),
                shown: None,
                cadence,
                fence_wait: false,
                fence_held: None,
                trace_arrived: VecDeque::new(),
            }
        };
        let frame = lane::Frame {
            buffer: 1,
            frame: 1,
            present_at: None,
            damage: None,
        };
        // A socket's end reads only once written: a fence not yet signalled.
        let (fence, mut producer) = std::os::unix::net::UnixStream::pair().unwrap();
        let fence = std::os::fd::OwnedFd::from(fence);
        // 60 fps on 60 Hz: Denial waits for the fence, at the latch or flip.
        let every = lane(1);
        assert!(every.due(&frame, Some(&fence), Some((101 * period, period))));
        // 30 fps: its refresh, but only once drawn.
        let other = lane(2);
        assert!(!other.due(&frame, Some(&fence), Some((101 * period, period))));
        assert!(!other.due(&frame, Some(&fence), Some((102 * period, period))));
        producer.write_all(&[1]).unwrap();
        assert!(other.due(&frame, Some(&fence), Some((102 * period, period))));
    }

    #[test]
    fn lane_frames_wait_behind_a_frame_sent_to_surfaceflinger() {
        let (socket, _app) = SeqPacket::pair().unwrap();
        let (releases, app_releases) = SeqPacket::pair().unwrap();
        app_releases.set_nonblocking(true).unwrap();
        let frame = |n: u64, buffer: u64| {
            (
                lane::Frame {
                    buffer,
                    frame: n,
                    present_at: None,
                    damage: None,
                },
                None,
            )
        };
        let mut lane = FrameLane {
            generation: 1,
            socket,
            releases: Rc::new(releases),
            layout: Buffer {
                id: 0,
                width: 0,
                height: 0,
                fourcc: 0,
                modifier: 0,
                planes: Vec::new(),
            },
            buffers: BTreeMap::new(),
            queue: VecDeque::from([frame(10, 1), frame(11, 2)]),
            composed: VecDeque::from([(12, 3)]),
            shown: Some((LANE_BIT | 1, 9)),
            cadence: Cadence::default(),
            fence_wait: false,
            fence_held: None,
            trace_arrived: VecDeque::new(),
        };
        lane.queue.push_back(frame(13, 4));
        assert_eq!(lane.newest(), Some(13));
        // Frames before the one sent to SurfaceFlinger show; 13 waits for
        // the scene that shows buffer 3.
        assert!(lane.may_show(11));
        assert!(!lane.may_show(13));
        lane.drop_superseded(None);
        assert_eq!(
            lane.queue.iter().map(|(f, _)| f.frame).collect::<Vec<_>>(),
            [11, 13],
            "10 is replaced by 11; 13 stays behind frame 12"
        );
        // A scene showing another buffer settles nothing.
        assert!(!lane.composed_shown(7));
        // The scene showing buffer 3: 11 is done, released as shown, and 13
        // may show.
        assert!(lane.composed_shown(3));
        assert!(lane.composed.is_empty());
        assert_eq!(
            lane.queue.iter().map(|(f, _)| f.frame).collect::<Vec<_>>(),
            [13]
        );
        assert!(lane.may_show(13));
        let mut bytes = [0; 64];
        let mut releases = Vec::new();
        while let Ok(record) = app_releases.receive_record_into(&mut bytes) {
            let word =
                |i: usize| u32::from_le_bytes(record.bytes[i * 4..i * 4 + 4].try_into().unwrap());
            releases.push((word(3), word(5)));
        }
        assert_eq!(
            releases,
            [(10, lane::REFUSED), (11, lane::SHOWN)],
            "a frame SurfaceFlinger's newer one replaced goes back shown"
        );
    }

    #[test]
    fn solid_buffer_transitions_restore_the_correct_viewport_source() {
        let mut layer = fixture();
        let buffered = Geometry::new(&layer, None, (400, 300), (800, 600));
        layer.buffer = 0;
        let solid = Geometry::new(&layer, None, (400, 300), (800, 600));
        assert_eq!(solid.source, [0, 0, 256, 256]);
        assert_ne!(solid, buffered);
        layer.color = 0xffaabbcc;
        assert_eq!(Geometry::new(&layer, None, (400, 300), (800, 600)), solid);
        layer.buffer = 11;
        assert_eq!(
            Geometry::new(&layer, None, (400, 300), (800, 600)),
            buffered
        );
    }

    #[test]
    fn root_backing_preserves_task_aspect_through_resize_and_rotation() {
        // The Moto task is 610 x 1356 logical pixels. A 1 x 1 carrier made
        // the mobile shell fit its portrait surface tree into a square first.
        for (width, height) in [(610, 1356), (1356, 610), (611, 1357), (800, 600)] {
            let (root_width, root_height) = carrier_size(width, height).unwrap();
            assert!(root_width > 0 && root_height > 0);
            assert_eq!(
                u64::from(root_width) * u64::from(height),
                u64::from(root_height) * u64::from(width),
                "root aspect changed for {width} x {height}",
            );
            assert!(root_width <= width && root_height <= height);
        }
        assert!(carrier_size(0, 1356).is_err());
        assert!(carrier_size(610, 0).is_err());
    }

    #[test]
    fn lane_layout_uses_parked_scene_when_commit_is_waiting() {
        let mut kept_prev = fixture();
        kept_prev.id = 1;
        kept_prev.buffer = 10;

        let mut updated_prev = fixture();
        updated_prev.id = 2;
        updated_prev.buffer = 20;

        let mut solid_prev = fixture();
        solid_prev.id = 3;
        solid_prev.buffer = 30;

        let mut removed_prev = fixture();
        removed_prev.id = 4;
        removed_prev.buffer = 40;

        let last_layers = vec![kept_prev, updated_prev, solid_prev, removed_prev];

        let mut staged = wire::Staging::<()>::default();
        let mut kept = fixture();
        kept.id = 1;
        kept.buffer = 0;
        kept.ticket = 0;
        kept.keep = true;
        assert!(staged.push(kept, None));

        let mut updated = fixture();
        updated.id = 2;
        updated.buffer = 21;
        assert!(staged.push(updated, None));

        let mut solid = fixture();
        solid.id = 3;
        solid.buffer = 0;
        assert!(staged.push(solid, None));

        let mut added = fixture();
        added.id = 5;
        added.buffer = 50;
        assert!(staged.push(added, None));

        // Matches submit_layer_scene: fill_kept runs before the scene parks.
        assert!(staged.fill_kept(|id| (id == 1).then_some((10, 1))));

        // While parked, BindLane sees newly added and updated layers from the
        // parked scene, kept layers from last_layers, and rejects solid/removed.
        assert_eq!(lane_layout_buffer(true, &staged, &last_layers, 5), Some(50));
        assert_eq!(lane_layout_buffer(true, &staged, &last_layers, 2), Some(21));
        assert_eq!(lane_layout_buffer(true, &staged, &last_layers, 1), Some(10));
        assert_eq!(lane_layout_buffer(true, &staged, &last_layers, 3), None);
        assert_eq!(lane_layout_buffer(true, &staged, &last_layers, 4), None);

        // Without a waiting commit, staged is ignored and last_layers decides.
        assert_eq!(lane_layout_buffer(false, &staged, &last_layers, 5), None);
        assert_eq!(lane_layout_buffer(false, &staged, &last_layers, 2), Some(20));
        assert_eq!(lane_layout_buffer(false, &staged, &last_layers, 3), Some(30));
        assert_eq!(lane_layout_buffer(false, &staged, &last_layers, 4), Some(40));
    }
}
