//! Droidloom's own window: whether Android runs, with Start and Stop, its
//! apps with Open, and a page per app with how it may run. It talks to
//! droidloomd's control socket and, to start and stop the runtime, to
//! droidloomctl.

mod displays;
mod droidloom;
mod window;

use gpui::{
    App, Bounds, Focusable, KeyBinding, TitlebarOptions, WindowBackgroundAppearance, WindowBounds,
    WindowOptions, prelude::*, px, size,
};
use gpui_platform::application;

use crate::window::{Back, Droidloom};

/// The window's app ID, which its launcher entry names.
const APP_ID: &str = "org.droidloom.Droidloom";

fn main() {
    application()
        .with_assets(denial_look_gpui::Assets)
        .run(|cx: &mut App| {
            denial_look_gpui::zoom_app(denial_look::Surface::Window);
            denial_look_gpui::input::bind_keys(cx);
            // Denial's Back gesture arrives as KEY_BACK, which GPUI names `back`.
            cx.bind_keys([
                KeyBinding::new("back", Back, None),
                KeyBinding::new("escape", Back, None),
            ]);
            let bounds = Bounds::centered(None, size(px(480.), px(820.)), cx);
            let open = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_background: WindowBackgroundAppearance::Transparent,
                    titlebar: Some(TitlebarOptions {
                        title: Some("Droidloom".into()),
                        ..Default::default()
                    }),
                    app_id: Some(APP_ID.into()),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| Droidloom::new(window, cx)),
            );
            cx.spawn(async move |cx| {
                let Ok(window) = open.await else {
                    return;
                };
                let _ = window.update(cx, |view, window, cx| {
                    window.focus(&view.focus_handle(cx), cx);
                });
            })
            .detach();
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            cx.activate(true);
        });
}
