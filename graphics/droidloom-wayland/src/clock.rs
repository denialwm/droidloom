//! Android's vsync from Denial's frame grants, and when to ask for grants.
//!
//! A clock subscription on the pacesetter output forwards every grant to
//! Composer, which hands it to SurfaceFlinger as a vsync. Android then runs on
//! Denial's phase-locked grid instead of a timer of its own. The pacesetter is
//! the output that sets the bootstrap display's refresh.
//!
//! Every timeline subscription, the clock's and the tasks', is armed only while
//! Android draws. After `IDLE_NANOS` without a frame they all disarm together,
//! so idle Android wakes neither Denial, the presenter, Composer nor
//! SurfaceFlinger. They disarm together because a disarm can end Denial's
//! epoch for every subscription; with all of them idle nothing is in flight.
//! The first frame after idle is shown untargeted at once and arms them again.
use super::frame_timeline::{OutputTimeline, Subscription, Target, output_timeline, wire_grant};
use super::{
    App, Connection, Dispatch, QueueHandle, endpoint_would_block, monotonic_timestamp_nanos,
    select_surface_output, wl_output,
};

pub(super) const IDLE_NANOS: u64 = 250_000_000;
const AUDIT_NANOS: u64 = 1_000_000_000;

/// User data of the clock subscription.
pub(super) struct ClockTimeline;

#[derive(Default)]
pub(super) struct Clock {
    subscription: Option<Subscription>,
    armed: bool,
    last_frame_nanos: u64,
    /// Only with the `audit` diagnostic.
    pub(super) audit: Option<Audit>,
}

impl Clock {
    pub fn new() -> Self {
        Self {
            audit: droidloom_timing::traced(droidloom_timing::Diagnostic::Audit)
                .then(Audit::default),
            ..Self::default()
        }
    }

    pub fn armed(&self) -> bool {
        self.armed
    }
}

// With the `audit` diagnostic, once a second while armed: grants forwarded, frames, frames shown untargeted
// after idle, frames late for their grant, and how long before the latch
// targeted frames arrived.
#[derive(Default)]
pub(super) struct Audit {
    started_nanos: u64,
    grants: u64,
    frames: u64,
    untargeted: u64,
    late_seen: u64,
    lead_count: u64,
    lead_total_nanos: u64,
    lead_min_nanos: Option<u64>,
    lane_untimed: u64,
    lane_untargeted: u64,
    /// Desired present time less the grant's presentation target, in
    /// refresh periods rounded to the nearest half: index 0 is -2 or less,
    /// index 8 is +2 or more.
    lane_offsets: [u64; 9],
    lane_period_ns: u64,
    /// Untimed lane frames by refreshes since the lane's last shown frame,
    /// index 0 for none before, 5 for five or more.
    lane_gaps: [u64; 6],
    /// Their cadences in refreshes, the same way.
    lane_cadences: [u64; 6],
    lane_held: u64,
    /// Lane frames whose app waited for the buffer they are in.
    lane_starved: u64,
    /// Lane frames their cadence would show, held for their fence.
    lane_fence_held: u64,
    /// Of those, when the fence signalled against the refresh they missed:
    /// after it, then 0-2, 2-4, 4-8, 8-12 and 12+ ms before it.
    lane_fence_signal: [u64; 6],
    /// Due lane frames dropped for a newer due one.
    lane_dropped: u64,
    /// Grants' presentation target less their latch deadline.
    latch_lead_total: u64,
}

impl Audit {
    fn frame(&mut self, now: u64, target: Option<&Target>) {
        self.frames += 1;
        match target {
            Some(target) => {
                let lead = target.latch_ns.saturating_sub(now);
                self.lead_count += 1;
                self.lead_total_nanos += lead;
                self.lead_min_nanos = Some(self.lead_min_nanos.map_or(lead, |min| min.min(lead)));
            }
            None => self.untargeted += 1,
        }
    }

    fn lane(
        &mut self,
        present_at: Option<u64>,
        target: Option<(u64, u64)>,
        shown: Option<u64>,
        cadence: Option<u64>,
    ) {
        match (present_at, target) {
            (None, _) => {
                self.lane_untimed += 1;
                if let Some((present, period)) = target {
                    let gap = shown.map_or(0, |s| {
                        (present.saturating_sub(s) + period / 2) / period.max(1)
                    });
                    self.lane_gaps[gap.min(5) as usize] += 1;
                }
                if let Some(c) = cadence {
                    self.lane_cadences[c.min(5) as usize] += 1;
                }
            }
            (Some(_), None) => self.lane_untargeted += 1,
            (Some(at), Some((present, period))) => {
                self.lane_period_ns = period;
                let halves = ((at as i128 - present as i128) * 2 + period as i128 / 2)
                    .div_euclid(period.max(1) as i128);
                self.lane_offsets[(halves.clamp(-4, 4) + 4) as usize] += 1;
            }
        }
    }

    fn log(&mut self, now: u64, late_total: u64, force: bool) {
        if self.started_nanos == 0 {
            self.started_nanos = now;
        }
        let elapsed = now.saturating_sub(self.started_nanos);
        if elapsed < AUDIT_NANOS && !force {
            return;
        }
        eprintln!(
            "Droidloom clock audit: interval_ms={} grants={} frames={} untargeted={} late={} lead_avg_us={} lead_min_us={}",
            elapsed / 1_000_000,
            self.grants,
            self.frames,
            self.untargeted,
            late_total.saturating_sub(self.late_seen),
            self.lead_total_nanos
                .checked_div(self.lead_count)
                .unwrap_or(0)
                / 1_000,
            self.lead_min_nanos.unwrap_or(0) / 1_000,
        );
        eprintln!(
            "Droidloom lane audit: untimed={} untargeted={} period_us={} offsets_half_periods(-2..+2)={:?} untimed_gaps(0..5)={:?} cadences(0..5)={:?} held={} starved={} fence_held={} fence_signal_ms(after,0-2,2-4,4-8,8-12,12+)={:?} dropped={} latch_lead_us={}",
            self.lane_untimed,
            self.lane_untargeted,
            self.lane_period_ns / 1_000,
            self.lane_offsets,
            self.lane_gaps,
            self.lane_cadences,
            self.lane_held,
            self.lane_starved,
            self.lane_fence_held,
            self.lane_fence_signal,
            self.lane_dropped,
            self.latch_lead_total.checked_div(self.grants).unwrap_or(0) / 1_000,
        );
        *self = Self {
            started_nanos: now,
            late_seen: late_total,
            ..Self::default()
        };
    }
}

impl App {
    fn late_frames(&self) -> u64 {
        self.tasks.values().map(|task| task.timeline.late).sum()
    }

    fn arm_timelines(&mut self, armed: bool) {
        self.clock.armed = armed;
        if let Some(subscription) = self.clock.subscription.as_mut() {
            subscription.arm(armed);
        }
        for task in self.tasks.values_mut() {
            task.timeline.arm(armed);
        }
    }

    /// An Android frame is being shown; `target` is its grant, if any.
    pub(super) fn android_frame(&mut self, now: u64, target: Option<&Target>) {
        self.clock.last_frame_nanos = now;
        if !self.clock.armed {
            if self.clock.audit.is_some() {
                self.clock.audit = Some(Audit {
                    started_nanos: now,
                    late_seen: self.late_frames(),
                    ..Audit::default()
                });
            }
            self.arm_timelines(true);
        }
        if let Some(audit) = self.clock.audit.as_mut() {
            audit.frame(now, target);
        }
    }

    /// A lane frame is going into a scene for the grant presenting at
    /// `target`. Audit only.
    pub(super) fn lane_frame_audit(
        &mut self,
        present_at: Option<u64>,
        target: Option<(u64, u64)>,
        shown: Option<u64>,
        cadence: Option<u64>,
    ) {
        if let Some(audit) = self.clock.audit.as_mut() {
            audit.lane(present_at, target, shown, cadence);
        }
    }

    /// A lane frame waited for its cadence. Audit only.
    pub(super) fn lane_held_audit(&mut self) {
        if let Some(audit) = self.clock.audit.as_mut() {
            audit.lane_held += 1;
        }
    }

    /// A lane frame its cadence would show waited for its fence. Audit only.
    pub(super) fn lane_fence_held_audit(&mut self) {
        if let Some(audit) = self.clock.audit.as_mut() {
            audit.lane_fence_held += 1;
        }
    }

    /// A frame held for its fence shows; `before` is how long before the
    /// refresh it missed its fence signalled. Audit only.
    pub(super) fn lane_fence_signal_audit(&mut self, before: i128) {
        if let Some(audit) = self.clock.audit.as_mut() {
            let ms = before / 1_000_000;
            let bucket = match before {
                ..0 => 0,
                _ if ms < 2 => 1,
                _ if ms < 4 => 2,
                _ if ms < 8 => 3,
                _ if ms < 12 => 4,
                _ => 5,
            };
            audit.lane_fence_signal[bucket] += 1;
        }
    }

    /// Due lane frames dropped for a newer one. Audit only.
    pub(super) fn lane_dropped_audit(&mut self, dropped: u64) {
        if let Some(audit) = self.clock.audit.as_mut() {
            audit.lane_dropped += dropped;
        }
    }

    /// `frames` lane frames waited for a buffer to come back. Audit only.
    pub(super) fn lane_starved_audit(&mut self, frames: u64) {
        if let Some(audit) = self.clock.audit.as_mut() {
            audit.lane_starved += frames;
        }
    }

    /// Called for each received grant: disarm once Android has gone idle.
    pub(super) fn clock_idle_check(&mut self, now: u64) {
        if !self.clock.armed {
            return;
        }
        // A lane frame waiting for a later refresh shows only with a grant.
        let idle = now.saturating_sub(self.clock.last_frame_nanos) >= IDLE_NANOS
            && !self.tasks.values().any(|task| {
                task.layers
                    .as_ref()
                    .is_some_and(|stream| stream.holds_lane_frame())
            });
        if self.clock.audit.is_some() {
            let late = self.late_frames();
            if let Some(audit) = self.clock.audit.as_mut() {
                audit.log(now, late, idle);
            }
        }
        if idle {
            self.arm_timelines(false);
        }
    }

    /// The output whose refresh the bootstrap display takes: the fastest
    /// output showing an Android task.
    fn pacesetter_output(&self) -> Option<wl_output::WlOutput> {
        self.tasks
            .values()
            .filter(|task| !task.headless() && !task.closing)
            .filter_map(|task| {
                select_surface_output(
                    &task.entered_outputs,
                    task.presentation_output.as_ref(),
                    |output| self.output_refresh_millihz(output),
                )
            })
            .max_by_key(|output| self.output_refresh_millihz(output))
            .cloned()
    }

    /// Keep the clock subscription on the pacesetter while Composer takes
    /// its vsync from the host.
    pub(super) fn refresh_clock(&mut self, qh: &QueueHandle<Self>) {
        let host_clock = self
            .endpoint
            .as_ref()
            .is_some_and(|endpoint| endpoint.host_clock());
        let output = if host_clock {
            self.pacesetter_output()
        } else {
            None
        };
        if self.clock.subscription.as_ref().map(|s| &s.output) == output.as_ref() {
            return;
        }
        self.clock.subscription = None;
        if let (Some(manager), Some(output)) = (&self.frame_timeline_manager, output) {
            let proxy = manager.get_timeline(&output, qh, ClockTimeline);
            self.clock.subscription = Some(Subscription::new(output, proxy, self.clock.armed));
        }
    }
}

impl Dispatch<OutputTimeline, ClockTimeline> for App {
    fn event(
        state: &mut Self,
        proxy: &OutputTimeline,
        event: output_timeline::Event,
        _: &ClockTimeline,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !matches!(event, output_timeline::Event::Grant { .. })
            || !state
                .clock
                .subscription
                .as_ref()
                .is_some_and(|s| s.is(proxy))
        {
            return;
        }
        let result = (|| {
            let grant = wire_grant(event)?;
            if let Some(endpoint) = state.endpoint.as_ref() {
                // A grant Composer cannot take now is worthless later.
                match endpoint.send_frame_grant(
                    grant.latch_deadline_ns,
                    grant.presentation_target_ns,
                    grant.refresh_period_ns,
                ) {
                    Err(error) if !endpoint_would_block(&error) => return Err(error.into()),
                    _ => {}
                }
            }
            if let Some(audit) = state.clock.audit.as_mut() {
                audit.grants += 1;
                audit.latch_lead_total += grant
                    .presentation_target_ns
                    .saturating_sub(grant.latch_deadline_ns);
            }
            state.clock_idle_check(monotonic_timestamp_nanos()?);
            Ok::<(), super::PresenterError>(())
        })();
        if let Err(error) = result {
            state.fail(&error);
        }
    }
}
