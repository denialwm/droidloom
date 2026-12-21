//! The title bar of a window on a compositor that draws none, such as GNOME's.
//!
//! It hangs above the window's surface, which stays the Android app's alone:
//! buffers, layers and direct scanout are the same as under a titlebar the
//! compositor draws.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use droidloom_denial_protocol::TaskObjectId;
use droidloom_window_policy::LogicalSize;
use sctk_adwaita::{AdwaitaFrame, FrameConfig};
use smithay_client_toolkit::compositor::CompositorState;
use smithay_client_toolkit::reexports::csd_frame::{
    CursorIcon, DecorationsFrame, FrameAction, FrameClick, ResizeEdge, WindowManagerCapabilities,
};
use smithay_client_toolkit::seat::pointer::{
    BTN_LEFT, BTN_RIGHT, PointerData, PointerEvent, PointerEventKind, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::touch::TouchData;
use smithay_client_toolkit::seat::SeatError;
use smithay_client_toolkit::shell::xdg::XdgSurface;
use smithay_client_toolkit::shell::xdg::window::{Window, WindowConfigure};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::subcompositor::SubcompositorState;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_pointer, wl_seat, wl_surface, wl_touch};
use wayland_client::{Connection, Proxy, QueueHandle};
use wayland_protocols::xdg::shell::client::xdg_toplevel;

use crate::App;

/// glibc 2.43 gave `acosf` a new version, and a program linked to it starts on
/// no older system. The title bar's drawing is all that calls it.
#[unsafe(no_mangle)]
extern "C" fn acosf(value: f32) -> f32 {
    f64::from(value).acos() as f32
}

/// Present only where the compositor has no xdg-decoration.
pub struct TitleBars {
    compositor: Arc<CompositorState>,
    subcompositor: Arc<SubcompositorState>,
    pointer: Option<ThemedPointer>,
    /// The window whose title bar or border the pointer is on.
    hovered: Option<TaskObjectId>,
    /// The finger on a title bar, and its window.
    touched: Option<(i32, TaskObjectId)>,
}

impl TitleBars {
    pub fn new(globals: &GlobalList, qh: &QueueHandle<App>) -> Option<Self> {
        let compositor = CompositorState::bind(globals, qh).ok()?;
        let subcompositor =
            SubcompositorState::bind(compositor.wl_compositor().clone(), globals, qh).ok()?;
        Some(Self {
            compositor: Arc::new(compositor),
            subcompositor: Arc::new(subcompositor),
            pointer: None,
            hovered: None,
            touched: None,
        })
    }

    pub fn create(
        &self,
        window: &Window,
        shm: &Shm,
        title: &str,
        qh: &QueueHandle<App>,
    ) -> Option<TitleBar> {
        let mut frame = AdwaitaFrame::new(
            window,
            shm,
            self.compositor.clone(),
            self.subcompositor.clone(),
            qh.clone(),
            FrameConfig::auto(),
        )
        .inspect_err(|error| eprintln!("Droidloom: no title bar: {error}"))
        .ok()?;
        frame.set_title(title);
        Some(TitleBar {
            frame,
            shown: None,
            capabilities: None,
        })
    }
}

pub struct TitleBar {
    frame: AdwaitaFrame<App>,
    /// The content size and scale the frame was laid out for.
    shown: Option<(LogicalSize, u32)>,
    /// What the compositor said its windows can do, as the frame has it.
    capabilities: Option<WindowManagerCapabilities>,
}

impl TitleBar {
    /// What is left for Android of a size the compositor gave the window.
    pub fn content(&mut self, configure: &WindowConfigure) -> (Option<u32>, Option<u32>) {
        // sctk-adwaita makes its buttons again for new capabilities, at the
        // frame's corner until the next resize places them. Configures that
        // only change focus or state keep the buttons where they are.
        if self.capabilities != Some(configure.capabilities) {
            self.capabilities = Some(configure.capabilities);
            self.frame.update_wm_capabilities(configure.capabilities);
            self.shown = None;
        }
        self.frame.update_state(configure.state);
        let (width, height) = configure.new_size;
        let height = height.map(|height| self.frame.subtract_borders(NonZeroU32::MIN, height).1);
        (
            width.map(NonZeroU32::get),
            height.map(|height| height.map_or(1, NonZeroU32::get)),
        )
    }

    pub fn bounds(&self, (width, height): (u32, u32)) -> (u32, u32) {
        let (_, title) = self.frame.add_borders(0, 0);
        (width, height.saturating_sub(title).max(1))
    }

    /// Fit the content. The window's next frame applies it.
    pub fn fit(&mut self, window: &Window, size: LogicalSize, scale_120: u32) {
        if self.shown != Some((size, scale_120)) {
            let (Some(width), Some(height)) =
                (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            else {
                return;
            };
            self.shown = Some((size, scale_120));
            self.frame.set_scaling_factor(f64::from(scale_120) / 120.0);
            self.frame.resize(width, height);
        }
        let (x, y) = self.frame.location();
        let (width, height) = self.frame.add_borders(size.width, size.height);
        window
            .xdg_surface()
            .set_window_geometry(x, y, width.cast_signed(), height.cast_signed());
        self.redraw();
    }

    fn redraw(&mut self) {
        if self.shown.is_some() && self.frame.is_dirty() {
            self.frame.draw();
        }
    }
}

impl App {
    /// A title bar needs pointer shapes, for its edges.
    pub(super) fn open_pointer(
        &mut self,
        qh: &QueueHandle<Self>,
        seat: &wl_seat::WlSeat,
    ) -> Result<wl_pointer::WlPointer, SeatError> {
        let Some(bars) = &mut self.title_bars else {
            return self.seat_state.get_pointer(qh, seat);
        };
        let themed = self.seat_state.get_pointer_with_theme(
            qh,
            seat,
            self.shm.wl_shm(),
            self.compositor.create_surface(qh),
            ThemeSpec::System,
        )?;
        let pointer = themed.pointer().clone();
        bars.pointer = Some(themed);
        Ok(pointer)
    }

    pub(super) fn forget_title_bar_pointer(&mut self) {
        if let Some(bars) = &mut self.title_bars {
            bars.pointer = None;
            bars.hovered = None;
        }
    }

    fn set_pointer_shape(&self, conn: &Connection, icon: CursorIcon) {
        if let Some(pointer) = self.title_bars.as_ref().and_then(|bars| bars.pointer.as_ref()) {
            // A theme without the shape leaves the pointer as it is.
            let _ = pointer.set_cursor(conn, icon);
        }
    }

    /// The window whose title bar or border `surface` is, told where it is pointed at.
    fn title_bar_at(
        &mut self,
        surface: &wl_surface::WlSurface,
        (x, y): (f64, f64),
    ) -> Option<(TaskObjectId, CursorIcon)> {
        let id = surface.id();
        self.tasks.iter_mut().find_map(|(object, task)| {
            let bar = task.title_bar.as_mut()?;
            let icon = bar.frame.click_point_moved(Duration::ZERO, &id, x, y)?;
            bar.redraw();
            Some((*object, icon))
        })
    }

    /// Whether the event was a title bar's, and not for Android.
    pub(super) fn title_bar_event(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        event: &PointerEvent,
    ) -> bool {
        let Some(hovered) = self.title_bars.as_ref().map(|bars| bars.hovered) else {
            return false;
        };
        let (button, time, serial, pressed) = match event.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                let entered = matches!(event.kind, PointerEventKind::Enter { .. });
                if !entered && hovered.is_none() {
                    return false;
                }
                let found = self.title_bar_at(&event.surface, event.position);
                if entered || found.is_some() {
                    let icon = found.map_or(CursorIcon::Default, |(_, icon)| icon);
                    self.set_pointer_shape(conn, icon);
                }
                self.title_bars.as_mut().expect("checked").hovered = found.map(|found| found.0);
                return found.is_some();
            }
            PointerEventKind::Leave { .. } => {
                let Some(object) = hovered else { return false };
                self.title_bars.as_mut().expect("checked").hovered = None;
                if let Some(bar) = self.title_bar(object) {
                    bar.frame.click_point_left();
                    bar.redraw();
                }
                return true;
            }
            PointerEventKind::Press { button, time, serial } => (button, time, serial, true),
            PointerEventKind::Release { button, time, serial } => (button, time, serial, false),
            PointerEventKind::Axis { .. } => return hovered.is_some(),
        };
        let Some(object) = hovered else { return false };
        let click = match button {
            BTN_LEFT => FrameClick::Normal,
            BTN_RIGHT => FrameClick::Alternate,
            _ => return true,
        };
        let Some(seat) = pointer.data::<PointerData>().map(PointerData::seat) else {
            return true;
        };
        self.click_title_bar(conn, qh, object, seat, serial, (click, time, pressed));
        true
    }

    /// Whether the finger went down on a title bar.
    pub(super) fn title_bar_touched(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        touch: &wl_touch::WlTouch,
        surface: &wl_surface::WlSurface,
        (serial, time, id): (u32, u32, i32),
        position: (f64, f64),
    ) -> bool {
        if self.title_bars.is_none() {
            return false;
        }
        let Some((object, _)) = self.title_bar_at(surface, position) else {
            return false;
        };
        self.title_bars.as_mut().expect("checked").touched = Some((id, object));
        if let Some(data) = touch.data::<TouchData>() {
            let click = (FrameClick::Normal, time, true);
            self.click_title_bar(conn, qh, object, data.seat(), serial, click);
        }
        true
    }

    /// Whether the finger that went up had gone down on a title bar.
    pub(super) fn title_bar_released(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        touch: &wl_touch::WlTouch,
        (serial, time, id): (u32, u32, i32),
    ) -> bool {
        let Some((_, object)) = self
            .title_bars
            .as_mut()
            .and_then(|bars| bars.touched.take_if(|(finger, _)| *finger == id))
        else {
            return false;
        };
        if let Some(data) = touch.data::<TouchData>() {
            let click = (FrameClick::Normal, time, false);
            self.click_title_bar(conn, qh, object, data.seat(), serial, click);
        }
        if let Some(bar) = self.title_bar(object) {
            bar.frame.click_point_left();
            bar.redraw();
        }
        true
    }

    fn title_bar(&mut self, object: TaskObjectId) -> Option<&mut TitleBar> {
        self.tasks.get_mut(&object)?.title_bar.as_mut()
    }

    fn click_title_bar(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        object: TaskObjectId,
        seat: &wl_seat::WlSeat,
        serial: u32,
        (click, time, pressed): (FrameClick, u32, bool),
    ) {
        let time = Duration::from_millis(time.into());
        let Some(action) = self
            .title_bar(object)
            .and_then(|bar| bar.frame.on_click(time, click, pressed))
        else {
            return;
        };
        let Some(window) = self.tasks.get(&object).and_then(|task| task.window.clone()) else {
            return;
        };
        match action {
            FrameAction::Close => {
                use smithay_client_toolkit::shell::xdg::window::WindowHandler;
                self.request_close(conn, qh, &window);
            }
            FrameAction::Minimize => window.set_minimized(),
            FrameAction::Maximize => window.set_maximized(),
            FrameAction::UnMaximize => window.unset_maximized(),
            FrameAction::ShowMenu(x, y) => window.show_window_menu(seat, serial, (x, y)),
            FrameAction::Move => window.move_(seat, serial),
            FrameAction::Resize(edge) => window.resize(seat, serial, toplevel_edge(edge)),
            _ => {}
        }
    }
}

fn toplevel_edge(edge: ResizeEdge) -> xdg_toplevel::ResizeEdge {
    match edge {
        ResizeEdge::Top => xdg_toplevel::ResizeEdge::Top,
        ResizeEdge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
        ResizeEdge::Left => xdg_toplevel::ResizeEdge::Left,
        ResizeEdge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
        ResizeEdge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
        ResizeEdge::Right => xdg_toplevel::ResizeEdge::Right,
        ResizeEdge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
        ResizeEdge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
        _ => xdg_toplevel::ResizeEdge::None,
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

smithay_client_toolkit::delegate_shm!(App);
smithay_client_toolkit::delegate_subcompositor!(App);
