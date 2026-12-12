//! `wp_presentation` feedback, in place of SCTK's presentation-time state.
//!
//! SCTK unwraps the clock the compositor announces at bind time. Hyprland
//! before February 2026 (0.53, still in Ubuntu 26.04) never announced one, so
//! the first presented frame panicked the presenter. Its timestamps come from
//! `steady_clock`, CLOCK_MONOTONIC, the clock every compositor uses: an
//! unannounced clock is taken as that one for presented times. Exact frame
//! timelines still require an announced clock (`App::presentation_clock`).

use std::sync::Mutex;

use smithay_client_toolkit::error::GlobalError;
use smithay_client_toolkit::globals::GlobalData;
use smithay_client_toolkit::presentation_time::PresentTime;
use smithay_client_toolkit::registry::GlobalProxy;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_output, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::presentation_time::client::wp_presentation::WpPresentation;
use wayland_protocols::wp::presentation_time::client::wp_presentation_feedback::{
    self, WpPresentationFeedback,
};

use super::App;

/// The bound `wp_presentation` global, if the compositor has one.
#[derive(Debug)]
pub(super) struct Presentation(GlobalProxy<WpPresentation>);

impl Presentation {
    pub(super) fn bind(globals: &GlobalList, qh: &QueueHandle<App>) -> Self {
        Self(GlobalProxy::from(globals.bind(qh, 1..=1, GlobalData)))
    }

    /// Feedback for the surface's next commit.
    pub(super) fn feedback(
        &self,
        surface: &wl_surface::WlSurface,
        qh: &QueueHandle<App>,
    ) -> Result<WpPresentationFeedback, GlobalError> {
        let data = FeedbackData {
            surface: surface.clone(),
            sync_outputs: Mutex::new(Vec::new()),
        };
        Ok(self.0.get()?.feedback(surface, qh, data))
    }
}

/// What one feedback object reports about.
#[derive(Debug)]
pub(super) struct FeedbackData {
    surface: wl_surface::WlSurface,
    sync_outputs: Mutex<Vec<wl_output::WlOutput>>,
}

impl Dispatch<WpPresentationFeedback, FeedbackData> for App {
    fn event(
        state: &mut Self,
        feedback: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        data: &FeedbackData,
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::SyncOutput { output } => {
                data.sync_outputs.lock().unwrap().push(output);
            }
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                seq_hi,
                seq_lo,
                flags,
            } => {
                let outputs = std::mem::take(&mut *data.sync_outputs.lock().unwrap());
                let time = PresentTime {
                    clk_id: state
                        .presentation_clock
                        .unwrap_or(libc::CLOCK_MONOTONIC as u32),
                    tv_sec: (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo),
                    tv_nsec,
                };
                let sequence = (u64::from(seq_hi) << 32) | u64::from(seq_lo);
                state.presented(
                    conn,
                    qh,
                    feedback,
                    &data.surface,
                    outputs,
                    time,
                    refresh,
                    sequence,
                    flags,
                );
            }
            wp_presentation_feedback::Event::Discarded => {
                state.discarded(conn, qh, feedback, &data.surface);
            }
            _ => {}
        }
    }
}

