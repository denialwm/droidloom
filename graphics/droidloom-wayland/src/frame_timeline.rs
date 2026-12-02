//! Optional compositor grants. Once selected, exact mode never invents a clock.
use super::{
    AcceptedWireFrame, App, Connection, Dispatch, FrameFeedback, FrameId, OwnedFd,
    PresentationTimeState, PresenterError, Proxy, QueueHandle, SceneFeedback, TaskObjectId,
    monotonic_timestamp_nanos, presentation_timestamp_nanos, readiness, split_point, wl_output,
    wl_surface,
};
use smithay_client_toolkit::globals::GlobalData;
use smithay_client_toolkit::registry::RegistryHandler;
use std::collections::BTreeSet;
use wayland_protocols::wp::presentation_time::client::wp_presentation::{self, WpPresentation};

mod protocol {
    #![allow(
        dead_code,
        non_camel_case_types,
        non_upper_case_globals,
        non_snake_case,
        unused_imports,
        unused_unsafe,
        unused_variables,
        clippy::all,
        clippy::pedantic,
        missing_docs
    )]
    use wayland_client;
    use wayland_client::protocol::*;
    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("../../protocol/denial-frame-timeline-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../../protocol/denial-frame-timeline-v1.xml");
}
pub(super) use protocol::denial_frame_timeline_manager_v1::DenialFrameTimelineManagerV1 as Manager;
pub(super) use protocol::denial_output_frame_timeline_v1::{
    self as output_timeline, DenialOutputFrameTimelineV1 as OutputTimeline,
};
use protocol::denial_surface_frame_timeline_v1::DenialSurfaceFrameTimelineV1;
pub(super) use protocol::denial_surface_frame_timeline_v1::DenialSurfaceFrameTimelineV1 as SurfaceTimelineProxy;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Identity {
    epoch: u64,
    sequence: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Grant {
    identity: Identity,
    pub latch_deadline_ns: u64,
    pub presentation_target_ns: u64,
    pub refresh_period_ns: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Terminal {
    Presented,
    Skipped,
    Missed,
    Configure,
    Epoch,
}

#[derive(Default)]
struct Schedule {
    epoch: Option<u64>,
    last_sequence: u64,
    offered: Option<Grant>,
    consumed: BTreeSet<Identity>,
    // Bounded lifetime counters, independent of GPU reads and buffer ownership.
    terminal: [u64; 5],
}
impl Schedule {
    fn count(&mut self, terminal: Terminal) {
        let count = &mut self.terminal[terminal as usize];
        *count = count.saturating_add(1);
    }
    fn finish(&mut self, identity: Identity, terminal: Terminal) {
        if self.consumed.remove(&identity) {
            self.count(terminal);
        }
    }
    fn clear(&mut self, terminal: Terminal) {
        if self.offered.take().is_some() {
            self.count(terminal);
        }
        while self.consumed.pop_first().is_some() {
            self.count(terminal);
        }
    }
    fn epoch(&mut self, epoch: u64) {
        if self.epoch != Some(epoch) {
            self.clear(Terminal::Epoch);
            self.epoch = Some(epoch);
            self.last_sequence = 0;
        }
    }
    fn offer(&mut self, grant: Grant, now: u64) {
        if self.epoch != Some(grant.identity.epoch)
            || grant.identity.sequence <= self.last_sequence
            || grant.refresh_period_ns == 0
            || grant.latch_deadline_ns >= grant.presentation_target_ns
        {
            return;
        }
        if let Some(previous) = self.offered.take() {
            self.count(if now >= previous.latch_deadline_ns {
                Terminal::Missed
            } else {
                Terminal::Skipped
            });
        }
        self.last_sequence = grant.identity.sequence;
        self.offered = Some(grant);
    }
    fn consume(&mut self, now: u64) -> Option<Grant> {
        let grant = self.offered.take()?;
        if now >= grant.latch_deadline_ns {
            self.count(Terminal::Missed);
            return None;
        }
        self.consumed.insert(grant.identity);
        Some(grant)
    }
}

pub(super) struct Surface(DenialSurfaceFrameTimelineV1);
impl Surface {
    pub fn new<D: Dispatch<DenialSurfaceFrameTimelineV1, ()> + 'static>(
        manager: &Manager,
        surface: &wl_surface::WlSurface,
        qh: &QueueHandle<D>,
    ) -> Self {
        Self(manager.get_surface_timeline(surface, qh, ()))
    }
    /// The frame rate the content is made for (mHz, zero for none).
    pub fn set_frame_rate(&self, millihz: u32) {
        if self.0.version() >= 2 {
            self.0.set_frame_rate(millihz);
        }
    }
    pub fn is(&self, proxy: &DenialSurfaceFrameTimelineV1) -> bool {
        self.0 == *proxy
    }
    /// Hands Denial a cycle counter of thread `tid`, which makes the
    /// content.
    pub fn add_content_thread(&self, tid: u32, counter: std::os::fd::BorrowedFd<'_>) {
        if self.0.version() >= 4 {
            self.0.add_content_thread(tid, counter);
        }
    }
    pub fn remove_content_thread(&self, tid: u32) {
        if self.0.version() >= 4 {
            self.0.remove_content_thread(tid);
        }
    }
    pub fn target(&self, target: &Target) {
        let (epoch_hi, epoch_lo) = split_point(target.identity.epoch);
        let (sequence_hi, sequence_lo) = split_point(target.identity.sequence);
        self.0.set_target(
            &target.timeline,
            epoch_hi,
            epoch_lo,
            sequence_hi,
            sequence_lo,
        );
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

pub(super) struct Target {
    timeline: OutputTimeline,
    pub identity: Identity,
    pub latch_ns: u64,
    pub presentation_ns: u64,
    pub reserved_ns: u64,
}

pub(super) struct Reservation {
    pub target: Option<Target>,
}

// Armed only while Android draws; see clock.rs.
pub(super) struct Subscription {
    pub output: wl_output::WlOutput,
    proxy: OutputTimeline,
    armed: bool,
}
impl Subscription {
    pub fn new(output: wl_output::WlOutput, proxy: OutputTimeline, armed: bool) -> Self {
        if armed {
            proxy.set_active(1);
        }
        Self {
            output,
            proxy,
            armed,
        }
    }
    pub fn arm(&mut self, armed: bool) {
        if self.armed != armed {
            self.proxy.set_active(u32::from(armed));
            self.armed = armed;
        }
    }
    pub fn is(&self, proxy: &OutputTimeline) -> bool {
        self.proxy == *proxy
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        if self.armed {
            self.proxy.set_active(0);
        }
        self.proxy.destroy();
    }
}

pub(super) struct QueuedFrame {
    pub frame: AcceptedWireFrame,
    pub fence: OwnedFd,
}

#[derive(Default)]
pub(super) struct Timeline {
    pub exact: bool,
    pub surface: Option<Surface>,
    subscription: Option<Subscription>,
    schedule: Schedule,
    pub queued: Option<QueuedFrame>,
    // Frames that reached an offered grant after its latch.
    pub late: u64,
    /// The rates the subscribed output switches between (mHz, the user's
    /// first); empty when it shows one.
    pub refresh_rates: Vec<u32>,
    /// The frame rate last given the surface timeline.
    pub frame_rate_sent: u32,
    /// The CPU floor Denial last asked for the task's app.
    pub cpu_floor: u32,
    /// Whether Denial wants the threads that make the content.
    pub content_wanted: bool,
}
impl Timeline {
    pub fn new<D: Dispatch<DenialSurfaceFrameTimelineV1, ()> + 'static>(
        manager: Option<&Manager>,
        surface: Option<&wl_surface::WlSurface>,
        qh: &QueueHandle<D>,
    ) -> Self {
        Self {
            exact: manager.is_some() && surface.is_some(),
            surface: manager.zip(surface).map(|(m, s)| Surface::new(m, s, qh)),
            ..Self::default()
        }
    }
    pub fn finish(&mut self, identity: Option<Identity>, terminal: Terminal) {
        if let Some(identity) = identity {
            self.schedule.finish(identity, terminal);
        }
    }
    pub fn next_grant(&self) -> Option<Grant> {
        if !self.exact || !self.subscription.as_ref()?.armed {
            return None;
        }
        self.schedule.offered
    }

    pub fn reserve(&mut self, now: u64) -> Option<Reservation> {
        if !self.exact {
            return Some(Reservation { target: None });
        }
        let subscription = self.subscription.as_ref()?;
        // Disarmed means Android was idle: show this frame at once, untargeted,
        // while the caller arms grants for the frames after it.
        if !subscription.armed {
            return Some(Reservation { target: None });
        }
        let late = self
            .schedule
            .offered
            .is_some_and(|grant| now >= grant.latch_deadline_ns);
        let Some(grant) = self.schedule.consume(now) else {
            self.late += u64::from(late);
            return None;
        };
        Some(Reservation {
            target: Some(Target {
                timeline: subscription.proxy.clone(),
                identity: grant.identity,
                latch_ns: grant.latch_deadline_ns,
                presentation_ns: grant.presentation_target_ns,
                reserved_ns: now,
            }),
        })
    }
    /// Arm or disarm grant delivery. A grant offered but not taken is dropped.
    pub fn arm(&mut self, armed: bool) {
        if let Some(subscription) = self.subscription.as_mut() {
            subscription.arm(armed);
        }
        if !armed && self.schedule.offered.take().is_some() {
            self.schedule.count(Terminal::Skipped);
        }
    }
    pub fn stop(&mut self) {
        self.subscription = None;
        self.surface = None;
        self.schedule.clear(Terminal::Epoch);
    }
    /// Grant state for stall reports. Terminal counts are in `Terminal` order:
    /// presented, skipped, missed, configure, epoch.
    pub fn describe(&self) -> String {
        format!(
            "exact={} subscribed={} epoch={:?} last grant={} offered={} consumed={} terminals={:?}",
            self.exact,
            self.subscription.is_some(),
            self.schedule.epoch,
            self.schedule.last_sequence,
            self.schedule.offered.is_some(),
            self.schedule.consumed.len(),
            self.schedule.terminal,
        )
    }
}

impl App {
    pub(super) fn queue_present(
        &mut self,
        qh: &QueueHandle<Self>,
        frame: AcceptedWireFrame,
        fence: OwnedFd,
    ) -> Result<(), PresenterError> {
        let object = frame.object;
        let task = self
            .tasks
            .get_mut(&object)
            .ok_or(PresenterError::UnknownTask(object))?;
        if !task.timeline.exact || !task.accepts_present() {
            return self.present(qh, &frame, &fence, None);
        }
        // Preserve fallback/direct ordering across the two Android sockets.
        if let Some(stream) = task.layers.as_mut() {
            stream.abort_timeline_wait()?;
        }
        if let Some(previous) = task.timeline.queued.replace(QueuedFrame { frame, fence }) {
            self.endpoint
                .as_mut()
                .ok_or(PresenterError::Configuration("endpoint disappeared"))?
                .discard_frame(object, previous.frame.frame)?;
        }
        self.task_work.mark(object, readiness::TIMELINE);
        Ok(())
    }

    // Also used for configure, output changes, epoch changes and toplevel teardown.
    // Optional callbacks retain no producer read or release fence.
    pub(super) fn retire_feedback(&mut self, object: TaskObjectId, terminal: Terminal) {
        let Some(task) = self.tasks.get_mut(&object) else {
            return;
        };
        retire_feedback(
            &mut task.timeline,
            &mut task.scene_feedback,
            &mut task.presentation_feedback,
            terminal,
            |frame| {
                if let Some(endpoint) = self.endpoint.as_mut() {
                    endpoint.forget_presentation(object, frame);
                }
            },
        );
    }

    pub(super) fn abort_timeline_work(
        &mut self,
        object: TaskObjectId,
        terminal: Terminal,
    ) -> Result<(), PresenterError> {
        self.retire_feedback(object, terminal);
        let Some(task) = self.tasks.get_mut(&object) else {
            return Ok(());
        };
        task.timeline.schedule.clear(terminal);
        if let Some(queued) = task.timeline.queued.take() {
            if let Some(endpoint) = self.endpoint.as_mut() {
                endpoint.discard_frame(object, queued.frame.frame)?;
            }
        }
        if let Some(stream) = task.layers.as_mut() {
            stream.abort_timeline_wait()?;
        }
        Ok(())
    }

    pub(super) fn refresh_frame_timelines(
        &mut self,
        qh: &QueueHandle<Self>,
    ) -> Result<(), PresenterError> {
        // Droidloom's private host protocol carries CLOCK_MONOTONIC timestamps.
        // Never compare grants from an unannounced or incompatible clock to it.
        if self.frame_timeline_manager.is_some()
            && self.presentation_clock != Some(libc::CLOCK_MONOTONIC as u32)
        {
            if self.presentation_clock.is_some() {
                return Err(PresenterError::Configuration(
                    "exact frame timeline requires CLOCK_MONOTONIC presentation clock",
                ));
            }
            return Ok(());
        }
        let outputs = self.output_state.outputs().collect::<Vec<_>>();
        let objects = self.tasks.keys().copied().collect::<Vec<_>>();
        for object in objects {
            let task = &self.tasks[&object];
            if !task.timeline.exact || !task.accepts_present() {
                continue;
            }
            let output = task
                .presentation_output
                .as_ref()
                .filter(|o| outputs.contains(o))
                .or_else(|| task.entered_outputs.iter().find(|o| outputs.contains(o)))
                .or_else(|| outputs.first())
                .cloned();
            if task.timeline.subscription.as_ref().map(|s| &s.output) == output.as_ref() {
                continue;
            }
            if task.timeline.subscription.is_some() || task.timeline.schedule.epoch.is_some() {
                self.abort_timeline_work(object, Terminal::Epoch)?;
            }
            let task = self.tasks.get_mut(&object).unwrap();
            task.timeline.subscription = None;
            task.timeline.schedule.epoch = None;
            task.timeline.schedule.last_sequence = 0;
            // A new subscription announces its output's rates.
            task.timeline.refresh_rates.clear();
            if let (Some(manager), Some(output)) = (&self.frame_timeline_manager, output) {
                let proxy = manager.get_timeline(&output, qh, object);
                task.timeline.subscription =
                    Some(Subscription::new(output, proxy, self.clock.armed()));
            }
        }
        self.refresh_clock(qh);
        self.update_refresh_rates()
    }

    pub(super) fn flush_timeline_frames(
        &mut self,
        qh: &QueueHandle<Self>,
    ) -> Result<(), PresenterError> {
        while let Some(object) = self.task_work.pop(readiness::TIMELINE) {
            let Some(task) = self.tasks.get_mut(&object) else {
                continue;
            };
            if task.timeline.queued.is_none() || task.presentation_feedback.len() >= 64 {
                continue;
            }
            let now = monotonic_timestamp_nanos()?;
            let Some(target) = task.timeline.reserve(now) else {
                continue;
            };
            let queued = task.timeline.queued.take().unwrap();
            self.android_frame(now, target.target.as_ref());
            self.present(qh, &queued.frame, &queued.fence, target.target)?;
        }
        Ok(())
    }
}

fn retire_feedback(
    timeline: &mut Timeline,
    scenes: &mut Vec<SceneFeedback>,
    frames: &mut Vec<FrameFeedback>,
    terminal: Terminal,
    mut forget: impl FnMut(FrameId),
) {
    for feedback in scenes.drain(..) {
        timeline.finish(feedback.grant, terminal);
    }
    for feedback in frames.drain(..) {
        timeline.finish(feedback.grant, terminal);
        forget(feedback.frame);
    }
}

impl Dispatch<OutputTimeline, TaskObjectId> for App {
    fn event(
        state: &mut Self,
        proxy: &OutputTimeline,
        event: output_timeline::Event,
        object: &TaskObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(task) = state.tasks.get(object) else {
            return;
        };
        if !task
            .timeline
            .subscription
            .as_ref()
            .is_some_and(|s| s.is(proxy))
        {
            return;
        }
        let old_epoch = task.timeline.schedule.epoch;
        let result = (|| {
            match event {
                output_timeline::Event::Epoch { epoch_hi, epoch_lo } => {
                    let epoch = join(epoch_hi, epoch_lo);
                    if old_epoch.is_some_and(|old| old != epoch) {
                        state.abort_timeline_work(*object, Terminal::Epoch)?;
                    }
                    state
                        .tasks
                        .get_mut(object)
                        .unwrap()
                        .timeline
                        .schedule
                        .epoch(epoch);
                }
                event @ output_timeline::Event::Grant { .. } => {
                    let grant = wire_grant(event)?;
                    let now = monotonic_timestamp_nanos()?;
                    let task = state.tasks.get_mut(object).unwrap();
                    task.timeline.schedule.offer(grant, now);
                    // The grant is also the vsync of the apps that send this
                    // task's frames on lanes.
                    if let Some(stream) = task.layers.as_ref()
                        && task
                            .timeline
                            .next_grant()
                            .is_some_and(|offered| offered.identity == grant.identity)
                    {
                        stream.lanes_vsync(
                            now,
                            grant.latch_deadline_ns,
                            grant.presentation_target_ns,
                            grant.refresh_period_ns,
                        );
                    }
                    state
                        .task_work
                        .mark(*object, readiness::TIMELINE | readiness::RELEASES);
                    state.clock_idle_check(now);
                }
                output_timeline::Event::RefreshRates { rates } => {
                    state.tasks.get_mut(object).unwrap().timeline.refresh_rates = rates
                        .chunks_exact(4)
                        .filter_map(|rate| Some(u32::from_ne_bytes(rate.try_into().ok()?)))
                        .filter(|&rate| rate != 0)
                        .take(droidloom_denial_protocol::MAX_REFRESH_RATES)
                        .collect();
                    state.update_refresh_rates()?;
                }
            }
            Ok::<(), PresenterError>(())
        })();
        if let Err(error) = result {
            state.fail(&error);
        }
    }
}

impl Dispatch<WpPresentation, GlobalData> for App {
    fn event(
        state: &mut Self,
        proxy: &WpPresentation,
        event: wp_presentation::Event,
        data: &GlobalData,
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            state.presentation_clock = Some(clk_id);
        }
        <PresentationTimeState as Dispatch<WpPresentation, GlobalData, App>>::event(
            state, proxy, event, data, conn, qh,
        );
    }
}

/// Decode a grant event.
pub(super) fn wire_grant(event: output_timeline::Event) -> Result<Grant, PresenterError> {
    let output_timeline::Event::Grant {
        epoch_hi,
        epoch_lo,
        sequence_hi,
        sequence_lo,
        latch_sec_hi,
        latch_sec_lo,
        latch_nsec,
        target_sec_hi,
        target_sec_lo,
        target_nsec,
        period_ns_hi,
        period_ns_lo,
    } = event
    else {
        return Err(PresenterError::Configuration("expected a frame grant"));
    };
    Ok(Grant {
        identity: Identity {
            epoch: join(epoch_hi, epoch_lo),
            sequence: join(sequence_hi, sequence_lo),
        },
        latch_deadline_ns: presentation_timestamp_nanos(
            join(latch_sec_hi, latch_sec_lo),
            latch_nsec,
        )?,
        presentation_target_ns: presentation_timestamp_nanos(
            join(target_sec_hi, target_sec_lo),
            target_nsec,
        )?,
        refresh_period_ns: join(period_ns_hi, period_ns_lo),
    })
}

fn join(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

wayland_client::delegate_noop!(App: ignore Manager);
impl Dispatch<DenialSurfaceFrameTimelineV1, ()> for App {
    fn event(
        state: &mut Self,
        proxy: &DenialSurfaceFrameTimelineV1,
        event: protocol::denial_surface_frame_timeline_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use protocol::denial_surface_frame_timeline_v1::Event;
        match event {
            Event::CpuFloor { utilization } => state.cpu_floor_asked(proxy, utilization),
            Event::ContentThreads { wanted } => state.content_threads_wanted(proxy, wanted != 0),
            Event::ThreadFloor {
                tid,
                utilization,
                ceiling,
            } => state.thread_floor_asked(proxy, tid, utilization, ceiling),
        }
    }
}

// Removing an exact-mode global pauses its producers; it never selects portable
// mode mid-stream. Output removal similarly waits for a new subscription/epoch.
pub(super) struct Registry;
impl RegistryHandler<App> for Registry {
    fn remove_global(
        state: &mut App,
        _: &Connection,
        _: &QueueHandle<App>,
        _: u32,
        interface: &str,
    ) {
        if interface != Manager::interface().name {
            return;
        }
        if let Some(manager) = state.frame_timeline_manager.take() {
            manager.destroy();
            for object in state.tasks.keys().copied().collect::<Vec<_>>() {
                if state.tasks[&object].timeline.exact {
                    if let Err(error) = state.abort_timeline_work(object, Terminal::Epoch) {
                        state.fail(&error);
                    }
                    state.tasks.get_mut(&object).unwrap().timeline.stop();
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "frame_timeline_test.rs"]
mod tests;
