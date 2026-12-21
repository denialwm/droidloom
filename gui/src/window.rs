//! Droidloom's window, drawn to Denial's mobile materials (Islands,
//! denial/docs/MOBILE_APP_MATERIALS.md): whether Android runs, with Start
//! and Stop, its apps, and a page per app with how it may run.
//!
//! Everything shown is worked out when Droidloom's answers arrive; render
//! only reads it (denial-apps AGENTS.md, "Performance"). The app list is a
//! virtual island list. Droidloom is asked off the main thread, and only
//! while the window shows.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use denial_look::mobile::{CONTENT_EDGE, GROUP_HEIGHT, ISLAND_GAP, content_bottom, content_top};
use denial_look::{INSET, Look, SettingsWatch};
use denial_look_gpui::{
    Icon, Item, Segment, backing, color, control_fill, control_radius, glass_group, icon, island,
    island_list, keep_count, list_state, solid,
};
use gpui::{
    AnyElement, App, AsyncApp, Context, Div, FocusHandle, Focusable, Font, FontWeight, ListState,
    ObjectFit, SharedString, Stateful, Subscription, Task, WeakEntity, Window, actions, div, img,
    prelude::*, px, relative,
};

use crate::droidloom::{self, Action, Details, State};

actions!(droidloom_gui, [Back]);

/// How often the window asks whether Android runs, while it shows.
const POLL: Duration = Duration::from_secs(2);
/// An app's icon in the list, and on its page.
const ROW_ICON: f32 = 40.0;
const PAGE_ICON: f32 = 56.0;
/// Where a row's text starts, for the separator under it.
const ROW_TEXT: f32 = 14.0 + ROW_ICON + 12.0;
/// The column's widest, for a wide window.
const COLUMN: f32 = 640.0;

/// One app in the list, as it is shown.
#[derive(Clone)]
struct Row {
    app: droidloom::App,
    name: SharedString,
    package: SharedString,
    icon: Option<Arc<Path>>,
}

/// The apps, as far as they are known.
enum Apps {
    /// Android is not ready.
    None,
    Reading,
    Read(Vec<Row>),
    Failed(SharedString),
}

/// One app's page.
struct Page {
    row: Row,
    details: Option<Result<Details, SharedString>>,
    /// A switch was flipped and Droidloom has not answered yet.
    asking: bool,
}

enum Screen {
    Home,
    App(Page),
}

pub struct Droidloom {
    look: Look,
    font: Font,
    focus_handle: FocusHandle,
    status_top: f32,
    state: State,
    /// What the status island says, worked out with `state`.
    headline: SharedString,
    detail: Option<SharedString>,
    /// Starting or stopping, until droidloomctl is done.
    busy: Option<&'static str>,
    /// The last thing that went wrong, until the next change.
    note: Option<SharedString>,
    apps: Apps,
    list: ListState,
    screen: Screen,
    visible: bool,
    /// Wakes the poll at once, after a start or a stop.
    poke: async_channel::Sender<()>,
    _poll: Task<()>,
    _settings: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for Droidloom {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Droidloom {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let look = Look::load();
        let font = gpui::font(look.font_family(&cx.text_system().all_font_names()));
        let (poke, poked) = async_channel::unbounded();
        let mut subscriptions =
            vec![
                cx.observe_window_visibility(window, |this, visibility, _, _| {
                    this.visible = visibility.is_visible();
                    if this.visible {
                        let _ = this.poke.try_send(());
                    }
                }),
            ];
        let (status_top, insets) =
            denial_look_gpui::under_status_bar(window, cx, |this: &mut Self| &mut this.status_top);
        subscriptions.extend(insets);
        let state = State::Off;
        let (headline, detail) = describe(&state);
        Self {
            look,
            font,
            focus_handle: cx.focus_handle(),
            status_top,
            state,
            headline,
            detail,
            busy: None,
            note: None,
            apps: Apps::None,
            list: list_state(2),
            screen: Screen::Home,
            visible: window.visibility().is_visible(),
            poke,
            _poll: cx.spawn(async move |this, cx| Self::poll(this, poked, cx).await),
            _settings: cx.spawn(async move |this, cx| Self::follow_settings(this, cx).await),
            _subscriptions: subscriptions,
        }
    }

    /// Asks whether Android runs every `POLL` while the window shows, and
    /// at once when poked.
    async fn poll(this: WeakEntity<Self>, poked: async_channel::Receiver<()>, cx: &mut AsyncApp) {
        loop {
            let visible = this.update(cx, |view, _| view.visible);
            match visible {
                Err(_) => return,
                Ok(true) => {
                    let state = cx.background_spawn(async { droidloom::state() }).await;
                    if this
                        .update(cx, |view, cx| view.take_state(state, cx))
                        .is_err()
                    {
                        return;
                    }
                }
                Ok(false) => {}
            }
            futures_lite::future::or(
                async {
                    async_io::Timer::after(POLL).await;
                },
                async {
                    let _ = poked.recv().await;
                },
            )
            .await;
        }
    }

    /// Takes Denial's look afresh whenever its settings change.
    async fn follow_settings(this: WeakEntity<Self>, cx: &mut AsyncApp) {
        let mut watch = match SettingsWatch::new() {
            Ok(watch) => watch,
            Err(error) => return eprintln!("droidloom-gui: following Denial's settings: {error}"),
        };
        loop {
            if let Err(error) = watch.changed().await {
                return eprintln!("droidloom-gui: following Denial's settings: {error}");
            }
            let look = cx.background_spawn(async { Look::load() }).await;
            let taken = this.update(cx, |view, cx| {
                view.font = gpui::font(look.font_family(&cx.text_system().all_font_names()));
                view.look = look;
                cx.notify();
            });
            if taken.is_err() {
                return;
            }
        }
    }

    fn take_state(&mut self, state: State, cx: &mut Context<Self>) {
        if state == self.state {
            return;
        }
        let was_ready = matches!(self.state, State::Ready(_));
        let ready = matches!(state, State::Ready(_));
        (self.headline, self.detail) = describe(&state);
        self.state = state;
        if ready && !was_ready {
            self.read_apps(cx);
        } else if !ready {
            self.apps = Apps::None;
            if let Screen::App(page) = &mut self.screen {
                page.details = None;
            }
        }
        if ready
            && !was_ready
            && let Screen::App(page) = &self.screen
        {
            let package = page.row.app.package.clone();
            self.read_details(package, cx);
        }
        self.fit_list();
        cx.notify();
    }

    fn read_apps(&mut self, cx: &mut Context<Self>) {
        self.apps = Apps::Reading;
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async {
                    droidloom::apps().map(|apps| {
                        apps.into_iter()
                            .map(|app| Row {
                                name: app.name.clone().into(),
                                package: app.package.clone().into(),
                                icon: droidloom::icon(&app.component).map(Arc::from),
                                app,
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                // Android stopped meanwhile: the list is gone with it.
                if !matches!(view.state, State::Ready(_)) {
                    return;
                }
                view.apps = match read {
                    Ok(rows) => Apps::Read(rows),
                    Err(why) => Apps::Failed(why.into()),
                };
                view.fit_list();
                cx.notify();
            });
        })
        .detach();
    }

    /// The home list's items: the status island, then the apps' rows or
    /// one island about them.
    fn home_count(&self) -> usize {
        match &self.apps {
            Apps::Read(rows) if !rows.is_empty() => 1 + rows.len(),
            Apps::None => 1,
            _ => 2,
        }
    }

    fn fit_list(&self) {
        keep_count(&self.list, self.home_count());
    }

    fn start_stop(&mut self, start: bool, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(if start { "Starting…" } else { "Stopping…" });
        self.note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_spawn(async move {
                    if start {
                        droidloom::start()
                    } else {
                        droidloom::stop()
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                if let Err(why) = done {
                    view.note = Some(why.into());
                }
                let _ = view.poke.try_send(());
                cx.notify();
            });
        })
        .detach();
    }

    fn open_app(&mut self, row: Row, cx: &mut Context<Self>) {
        self.note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let opened = cx
                .background_spawn(async move { droidloom::open(&row.app) })
                .await;
            if let Err(why) = opened {
                let _ = this.update(cx, |view, cx| {
                    view.note = Some(why.into());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn show_page(&mut self, row: Row, cx: &mut Context<Self>) {
        let package = row.app.package.clone();
        self.note = None;
        self.screen = Screen::App(Page {
            row,
            details: None,
            asking: false,
        });
        self.read_details(package, cx);
        cx.notify();
    }

    fn read_details(&mut self, package: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let asked = package.clone();
            let details = cx
                .background_spawn(async move { droidloom::details(&asked) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Screen::App(page) = &mut view.screen
                    && page.row.app.package == package
                {
                    page.details = Some(details.map_err(SharedString::from));
                    page.asking = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Takes `action` on the page's app, then reads its details again.
    fn act(&mut self, action: Action, cx: &mut Context<Self>) {
        let Screen::App(page) = &mut self.screen else {
            return;
        };
        if page.asking {
            return;
        }
        page.asking = true;
        let package = page.row.app.package.clone();
        self.note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let asked = package.clone();
            let done = cx
                .background_spawn(async move { droidloom::act(&asked, action) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Err(why) = done {
                    view.note = Some(why.into());
                }
                view.read_details(package, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Denial's Back gesture and Escape: from an app's page to the list,
    /// and from the list out of the window.
    fn back(&mut self, _: &Back, window: &mut Window, cx: &mut Context<Self>) {
        match self.screen {
            Screen::App(_) => {
                self.screen = Screen::Home;
                self.note = None;
                cx.notify();
            }
            Screen::Home => window.remove_window(),
        }
    }

    // Drawing.

    fn secondary(&self, text: impl Into<SharedString>) -> Div {
        div()
            .text_size(px(13.))
            .text_color(solid(self.look.palette.secondary))
            .child(text.into())
    }

    /// A button: the accent for what the screen is for, a control's fill
    /// otherwise; faint while it cannot be pressed.
    fn button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: &'static str,
        accent: bool,
        enabled: bool,
    ) -> Stateful<Div> {
        let (fill, text) = if accent {
            (solid(self.look.accent), solid(self.look.on_accent))
        } else {
            (
                control_fill(&self.look),
                solid(self.look.palette.foreground),
            )
        };
        div()
            .id(id)
            .flex_none()
            .h(px(36.))
            .px(px(16.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(control_radius(&self.look))
            .bg(fill)
            .text_color(text)
            .font_weight(FontWeight::SEMIBOLD)
            .child(label)
            .when(enabled, |button| button.cursor_pointer())
            .when(!enabled, |button| button.opacity(0.4))
    }

    fn toggle(&self, on: bool) -> Div {
        let (track, knob) = if on {
            (solid(self.look.accent), self.look.on_accent)
        } else {
            (control_fill(&self.look), self.look.palette.secondary)
        };
        div()
            .w(px(45.))
            .h(px(26.))
            .p(px(3.))
            .flex()
            .when(on, |toggle| toggle.justify_end())
            .rounded_full()
            .bg(track)
            .child(div().size(px(20.)).rounded_full().bg(solid(knob)))
    }

    fn app_icon(&self, icon_path: Option<&Arc<Path>>, size: f32) -> AnyElement {
        match icon_path {
            Some(path) => img(path.clone())
                .size(px(size))
                .object_fit(ObjectFit::Contain)
                .flex_none()
                .into_any_element(),
            None => div()
                .flex_none()
                .size(px(size))
                .flex()
                .items_center()
                .justify_center()
                .rounded(control_radius(&self.look))
                .bg(control_fill(&self.look))
                .child(icon(
                    Icon::Android,
                    px(size * 0.55),
                    solid(self.look.palette.foreground),
                ))
                .into_any_element(),
        }
    }

    fn note_line(&self) -> Option<Div> {
        self.note.clone().map(|note| {
            div()
                .text_size(px(13.))
                .text_color(solid(self.look.palette.error))
                .child(note)
        })
    }

    /// Whether Android runs, and Start or Stop.
    fn status_island(&self, cx: &mut Context<Self>) -> Div {
        let running = matches!(self.state, State::Starting | State::Ready(_));
        let (label, start) = match (self.busy, running) {
            (Some(busy), _) => (busy, !running),
            (None, true) => ("Stop", false),
            (None, false) => ("Start", true),
        };
        let mut button = self.button("start-stop", label, start, self.busy.is_none());
        if self.busy.is_none() {
            button = button.on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.start_stop(start, cx);
            }));
        }
        island(&self.look)
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(self.app_icon(None, ROW_ICON))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.headline.clone()),
                            )
                            .children(self.detail.clone().map(|detail| self.secondary(detail))),
                    )
                    .child(button),
            )
            .children(self.note_line())
    }

    /// One island that says something about the apps.
    fn apps_island(&self, text: SharedString) -> Div {
        island(&self.look)
            .p(px(16.))
            .text_color(solid(self.look.palette.secondary))
            .child(text)
    }

    fn app_row(&self, ix: usize, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let ready = matches!(self.state, State::Ready(_));
        let mut open = self.button(("open", ix), "Open", false, ready);
        if ready {
            let opened = row.clone();
            open = open.on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.open_app(opened.clone(), cx);
            }));
        }
        let shown = row.clone();
        div()
            .id(("app", ix))
            .flex()
            .items_center()
            .gap(px(12.))
            .px(px(14.))
            .py(px(10.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.show_page(shown.clone(), cx)))
            .child(self.app_icon(row.icon.as_ref(), ROW_ICON))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(div().truncate().child(row.name.clone()))
                    .child(self.secondary(row.package.clone()).truncate()),
            )
            .child(open)
            .into_any_element()
    }

    fn home_item(&self, ix: usize, cx: &mut Context<Self>) -> Item {
        if ix == 0 {
            return Item::apart(self.centered(self.status_island(cx)));
        }
        match &self.apps {
            Apps::None => Item::None,
            Apps::Reading => {
                Item::apart(self.centered(self.apps_island("Reading Android's apps…".into())))
            }
            Apps::Failed(why) => Item::apart(self.centered(self.apps_island(why.clone()))),
            Apps::Read(rows) if rows.is_empty() => {
                Item::apart(self.centered(self.apps_island("Android has no apps to open".into())))
            }
            Apps::Read(rows) => match rows.get(ix - 1) {
                Some(row) => Item::row(
                    Segment::at(ix - 1, rows.len()),
                    Some(ROW_TEXT),
                    self.app_row(ix - 1, row, cx),
                ),
                None => Item::None,
            },
        }
    }

    /// `element` in the middle, no wider than the column.
    fn centered(&self, element: impl IntoElement) -> Div {
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(div().w_full().max_w(px(COLUMN)).child(element))
    }

    fn home(&self, cx: &mut Context<Self>) -> AnyElement {
        island_list(
            &self.list,
            &self.look,
            self.status_top + INSET + content_top(),
            content_bottom(0.0, 0.0, 0.0),
            cx,
            |this, ix, _, cx| this.home_item(ix, cx),
        )
        .into_any_element()
    }

    /// A setting: its label, what it does, and its switch.
    fn setting(
        &self,
        id: &'static str,
        label: &'static str,
        detail: SharedString,
        on: Option<bool>,
        action: Option<Action>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut row = div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(12.))
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(label)
                    .child(self.secondary(detail)),
            )
            .child(
                self.toggle(on.unwrap_or(false))
                    .when(action.is_none(), |toggle| toggle.opacity(0.4)),
            );
        if let Some(action) = action {
            row = row
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| this.act(action, cx)));
        }
        row
    }

    fn separator(&self) -> Div {
        div().h(px(1.)).mx(px(16.)).bg(color(
            self.look.palette.separator,
            self.look.palette.separator_alpha,
        ))
    }

    fn page(&self, page: &Page, cx: &mut Context<Self>) -> AnyElement {
        let ready = matches!(self.state, State::Ready(_));
        let details = page
            .details
            .as_ref()
            .and_then(|details| details.as_ref().ok());
        let version = match (details, ready) {
            (_, false) => SharedString::from("Android does not run"),
            (Some(details), _) if !details.version.is_empty() => {
                format!("Version {}", details.version).into()
            }
            _ => page.row.package.clone(),
        };
        let mut open = self.button("open-page", "Open", true, ready);
        if ready {
            let row = page.row.clone();
            open = open.on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.open_app(row.clone(), cx);
            }));
        }
        let header = island(&self.look)
            .p(px(16.))
            .flex()
            .items_center()
            .gap(px(14.))
            .child(self.app_icon(page.row.icon.as_ref(), PAGE_ICON))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(relative(1.25))
                            .child(page.row.name.clone()),
                    )
                    .child(self.secondary(version)),
            )
            .child(open);

        let live = ready && !page.asking;
        let (background, background_action, background_detail) = match details {
            None => (None, None, waiting(&page.details)),
            Some(details) => match (details.background, details.background_fixed) {
                (_, true) => (
                    Some(true),
                    None,
                    SharedString::from("Android keeps it running"),
                ),
                (Some(on), false) => (
                    Some(on),
                    live.then_some(if on {
                        Action::RestrictBackground
                    } else {
                        Action::AllowBackground
                    }),
                    SharedString::from(if on {
                        "It may work while you are not using it"
                    } else {
                        "Android stops it once you leave it"
                    }),
                ),
                (None, false) => (None, None, "This Droidloom does not say".into()),
            },
        };
        let (keep, keep_action, keep_detail) = match details {
            None => (None, None, waiting(&page.details)),
            Some(details) => match details.keep_running {
                Some(on) => (
                    Some(on),
                    live.then_some(if on {
                        Action::StopWhenHidden
                    } else {
                        Action::KeepRunning
                    }),
                    SharedString::from(
                        "On another workspace or out of sight, as in Hyprland. \
                         Minimized on Denial, it still pauses",
                    ),
                ),
                None => (None, None, "This Droidloom does not offer it yet".into()),
            },
        };
        let settings = island(&self.look)
            .child(self.setting(
                "background",
                "Run in the background",
                background_detail,
                background,
                background_action,
                cx,
            ))
            .child(self.separator())
            .child(self.setting(
                "keep-running",
                "Keep running when hidden",
                keep_detail,
                keep,
                keep_action,
                cx,
            ));

        let mut islands = vec![header, settings];
        if let Some(note) = self.note_line() {
            islands.push(island(&self.look).p(px(16.)).child(note));
        }
        div()
            .cull_offscreen()
            // Nothing on the page follows the scroll: the last frame, moved.
            .replay_scroll(|_, _, _| false)
            .id("page")
            .size_full()
            .overflow_y_scroll()
            .px(px(CONTENT_EDGE))
            .pt(px(self.status_top + INSET + content_top()))
            .pb(px(content_bottom(0.0, 0.0, 0.0)))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(ISLAND_GAP))
            .children(
                islands
                    .into_iter()
                    .map(|island| div().w_full().max_w(px(COLUMN)).child(island)),
            )
            .into_any_element()
    }

    fn top_group(&self, cx: &mut Context<Self>) -> Div {
        let title = match &self.screen {
            Screen::Home => SharedString::from("Droidloom"),
            Screen::App(page) => page.row.name.clone(),
        };
        let back = matches!(self.screen, Screen::App(_)).then(|| {
            div()
                .id("back")
                .flex_none()
                .size(px(40.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| this.back(&Back, window, cx)))
                .child(icon(
                    Icon::Back,
                    px(22.),
                    solid(self.look.palette.foreground),
                ))
        });
        div()
            .absolute()
            .top(px(self.status_top + INSET))
            .left(px(INSET))
            .right(px(INSET))
            .h(px(GROUP_HEIGHT))
            .child(
                glass_group(&self.look)
                    .size_full()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(if back.is_some() { 8. } else { 17. }))
                    .children(back)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(20.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    ),
            )
    }
}

/// What the status island says about `state`.
fn describe(state: &State) -> (SharedString, Option<SharedString>) {
    match state {
        State::Off => ("Droidloom is off".into(), None),
        State::Stopped(None) => ("Android is stopped".into(), None),
        State::Stopped(Some(why)) => ("Android stopped".into(), Some(why.clone().into())),
        State::Starting => (
            "Android is starting".into(),
            Some("Apps open once it is ready".into()),
        ),
        State::Ready(Some(version)) => (
            "Android is running".into(),
            Some(format!("Android {version}").into()),
        ),
        State::Ready(None) => ("Android is running".into(), None),
    }
}

/// What a setting says until the app's details arrive.
fn waiting(details: &Option<Result<Details, SharedString>>) -> SharedString {
    match details {
        Some(Err(why)) => why.clone(),
        _ => "Asking Android…".into(),
    }
}

impl Render for Droidloom {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.screen {
            Screen::Home => self.home(cx),
            Screen::App(page) => self.page(page, cx),
        };
        div()
            .size_full()
            .relative()
            .key_context("Droidloom")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::back))
            .bg(backing(&self.look))
            .font(self.font.clone())
            .text_color(solid(self.look.palette.foreground))
            .child(content)
            .child(self.top_group(cx))
    }
}
