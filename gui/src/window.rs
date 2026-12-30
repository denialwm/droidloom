//! Droidloom's window, drawn to Denial's mobile materials (Islands,
//! denial/docs/MOBILE_APP_MATERIALS.md): whether Android runs, with Start,
//! Stop and Restart, Droidloom's own settings, its apps, and a page per app
//! with how it may run, its storage and what can be done to it.
//!
//! Everything shown is worked out when Droidloom's answers arrive; render
//! only reads it (denial-apps AGENTS.md, "Performance"). The app list is a
//! virtual island list. Droidloom is asked off the main thread, and only
//! while the window shows.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use denial_look::mobile::{
    CONTENT_EDGE, GROUP_HEIGHT, ISLAND_GAP, TOUCH, content_bottom, content_top,
};
use denial_look::motion::DIM_ALPHA;
use denial_look::{INSET, Look, SettingsWatch};
use denial_look_gpui::input::{Submitted, TextInput, press_anywhere};
use denial_look_gpui::{
    Icon, Item, Segment, backing, color, control_fill, control_radius, glass_group, icon, island,
    island_list, keep_count, list_state, modal_island, modal_layer, solid,
};
use gpui::{
    AnyElement, App, AsyncApp, ClipboardItem, Context, Div, Entity, FocusHandle, Focusable, Font,
    FontWeight, ListState, ObjectFit, SharedString, Stateful, Subscription, Task, WeakEntity,
    Window, actions, div, img, prelude::*, px, relative,
};

use crate::displays::{self, Display};
use crate::droidloom::{
    self, Action, Densities, Details, Figures, GamesDriver, GoogleRegistration, Renderer,
    RendererState, State,
};

actions!(droidloom_gui, [Back]);

/// How often the window asks whether Android runs, while it shows.
const POLL: Duration = Duration::from_secs(2);
/// How often the window re-checks for a Google registration ID while waiting
/// for Play services' first check-in.
const GOOGLE_ID_RETRY: Duration = Duration::from_secs(10);
/// An app's icon in the list, and on its page.
const ROW_ICON: f32 = 40.0;
const PAGE_ICON: f32 = 56.0;
/// Where a row's text starts, for the separator under it.
const ROW_TEXT: f32 = 14.0 + ROW_ICON + 12.0;
/// A column's widest, for a wide window.
const COLUMN: f32 = 640.0;
/// A window this wide has the apps beside Android and the settings, as
/// Denial's Settings has a page beside its list.
const TWO_PANES: f32 = 800.0;
/// The density per unit of scale the presenter takes when nothing is
/// chosen, and the sizes offered around it.
const DENSITY: f64 = 230.0;
const SIZES: [(&str, f64); 4] = [
    ("Small", 0.85),
    ("Default", 1.0),
    ("Large", 1.15),
    ("Larger", 1.3),
];
/// The densities Android takes.
const DPI: std::ops::RangeInclusive<u32> = 72..=1280;
/// The home list's islands above the apps, status and settings, where they
/// have no pane of their own.
const HOME_ISLANDS: usize = 2;

/// What happens to the whole runtime.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Life {
    Start,
    Stop,
    Restart,
}

/// A screen listed under the app size, with a size for it alone: each one
/// when there are several, and any that has a size of its own.
#[derive(Debug, PartialEq)]
struct Listed {
    name: SharedString,
    /// None while the screen is not in use.
    scale: Option<f64>,
}

/// A density being typed.
struct Typing {
    /// The screen it is for; None for every screen.
    screen: Option<SharedString>,
    /// The scale of the screen it is typed for.
    scale: f64,
}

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
    /// What the last action did, when nothing on the page shows it.
    said: Option<SharedString>,
    /// An action that waits for the user to confirm it.
    confirm: Option<Action>,
}

enum Screen {
    Home,
    App(Box<Page>),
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
    /// How long Android runs and what it holds, while it runs.
    figures: Option<SharedString>,
    /// Starting, stopping or restarting, until droidloomctl is done.
    busy: Option<&'static str>,
    /// The driver games start with, once read; Android must run for it.
    driver: Option<GamesDriver>,
    /// How apps draw, once read; Android must run for it.
    renderer: Option<RendererState>,
    /// A setting was chosen and is being written.
    choosing: bool,
    /// The densities per scale apps are laid out at.
    densities: Densities,
    displays: Vec<Display>,
    /// The screens to show a size for, worked out with the two above.
    listed: Vec<Listed>,
    /// The scale of the screen this window is on.
    scale: f64,
    typing: Option<Typing>,
    dpi_field: Entity<TextInput>,
    /// Whether Android apps may use the webcams; `None` until read, and
    /// where braun serves the cameras.
    webcams: Option<bool>,
    /// Google Play uncertified-device registration state when Google apps run.
    google_id: GoogleRegistration,
    /// When the window last asked droidloomd for the Google registration ID.
    google_checked_at: Option<Instant>,
    /// Feedback shown inside the Google Play certification row.
    google_note: Option<SharedString>,
    /// Checking the Google ID or clearing Play storage and restarting.
    google_busy: bool,
    /// Whether the Clear Play & restart confirmation dialog is open.
    confirm_clear_play: bool,
    /// The last thing that went wrong, until the next change.
    note: Option<SharedString>,
    apps: Apps,
    list: ListState,
    /// The window is at least `TWO_PANES` wide.
    wide: bool,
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
                        if this.google_id == GoogleRegistration::Waiting {
                            this.google_checked_at = None;
                        }
                        let _ = this.poke.try_send(());
                    }
                }),
            ];
        let (status_top, insets) =
            denial_look_gpui::under_status_bar(window, cx, |this: &mut Self| &mut this.status_top);
        subscriptions.extend(insets);
        let this = cx.weak_entity();
        subscriptions.push(cx.observe_displays(move |_, cx| {
            let _ = this.update(cx, |view, cx| view.read_displays(cx));
        }));
        let dpi_field = cx.new(|cx| TextInput::new("", &look, 1, cx));
        subscriptions.push(cx.observe(&dpi_field, |_, _, cx| cx.notify()));
        subscriptions.push(cx.subscribe_in(
            &dpi_field,
            window,
            |this, _, _: &Submitted, window, cx| this.take_typed(window, cx),
        ));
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
            figures: None,
            busy: None,
            driver: None,
            renderer: None,
            choosing: false,
            densities: Densities::default(),
            displays: Vec::new(),
            listed: Vec::new(),
            scale: 1.0,
            typing: None,
            dpi_field,
            webcams: None,
            google_id: GoogleRegistration::NotApplicable,
            google_checked_at: None,
            google_note: None,
            google_busy: false,
            confirm_clear_play: false,
            note: None,
            apps: Apps::None,
            list: list_state(HOME_ISLANDS),
            wide: false,
            screen: Screen::Home,
            visible: window.visibility().is_visible(),
            poke,
            _poll: cx.spawn(async move |this, cx| {
                let (densities, displays, webcams) = cx
                    .background_spawn(async {
                        (
                            droidloom::densities(),
                            displays::displays(),
                            droidloom::webcams(),
                        )
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.listed = listed(&displays, &densities);
                    view.densities = densities;
                    view.displays = displays;
                    view.webcams = webcams;
                    view.say_anew(cx);
                });
                Self::poll(this, poked, cx).await
            }),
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
                    let (state, figures) = cx.background_spawn(async { droidloom::state() }).await;
                    if this
                        .update(cx, |view, cx| view.take_state(state, figures, cx))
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
                view.dpi_field
                    .update(cx, |input, cx| input.restyle(&look, cx));
                view.look = look;
                cx.notify();
            });
            if taken.is_err() {
                return;
            }
        }
    }

    fn take_state(&mut self, state: State, figures: Figures, cx: &mut Context<Self>) {
        let figures = matches!(state, State::Starting | State::Ready(_))
            .then(|| say_figures(figures))
            .flatten();
        if figures != self.figures {
            self.figures = figures;
            self.say_anew(cx);
        }
        if state == self.state {
            if matches!(self.state, State::Ready(_))
                && self.google_id == GoogleRegistration::Waiting
                && !self.google_busy
                && self
                    .google_checked_at
                    .is_none_or(|checked| checked.elapsed() >= GOOGLE_ID_RETRY)
            {
                self.read_google_id(cx);
            }
            return;
        }
        let was_ready = matches!(self.state, State::Ready(_));
        let ready = matches!(state, State::Ready(_));
        (self.headline, self.detail) = describe(&state);
        self.state = state;
        if ready && !was_ready {
            self.google_note = None;
            self.read_apps(cx);
            self.read_driver(cx);
            self.read_renderer(cx);
            self.read_google_id(cx);
        } else if !ready {
            self.apps = Apps::None;
            self.driver = None;
            self.renderer = None;
            self.google_id = GoogleRegistration::NotApplicable;
            self.google_checked_at = None;
            self.google_busy = false;
            self.confirm_clear_play = false;
            if let Screen::App(page) = &mut self.screen {
                page.details = None;
                page.confirm = None;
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
        self.say_anew(cx);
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

    fn read_driver(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let driver = cx
                .background_spawn(async { droidloom::games_driver() })
                .await;
            let _ = this.update(cx, |view, cx| {
                if matches!(view.state, State::Ready(_)) {
                    view.driver = driver.ok();
                    view.say_anew(cx);
                }
            });
        })
        .detach();
    }

    fn read_renderer(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let renderer = cx.background_spawn(async { droidloom::renderer() }).await;
            let _ = this.update(cx, |view, cx| {
                if matches!(view.state, State::Ready(_)) {
                    view.renderer = renderer.ok();
                    view.say_anew(cx);
                }
            });
        })
        .detach();
    }

    fn read_google_id(&mut self, cx: &mut Context<Self>) {
        if self.google_busy {
            return;
        }
        self.google_busy = true;
        self.google_checked_at = Some(Instant::now());
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let registration = cx.background_spawn(async { droidloom::google_id() }).await;
            let _ = this.update(cx, |view, cx| {
                view.google_busy = false;
                if matches!(view.state, State::Ready(_)) {
                    view.google_id = registration;
                    view.say_anew(cx);
                }
            });
        })
        .detach();
    }

    fn copy_google_id_and_open(&mut self, id: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(id));
        cx.open_url(droidloom::GOOGLE_UNCERTIFIED_URL);
        self.note = None;
        self.google_note = Some(
            "ID copied. Paste it on Google's page, wait a few minutes, then tap Clear Play & restart."
                .into(),
        );
        self.say_anew(cx);
    }

    fn clear_play_and_restart(&mut self, cx: &mut Context<Self>) {
        self.confirm_clear_play = false;
        if self.google_busy || self.busy.is_some() {
            cx.notify();
            return;
        }
        self.google_busy = true;
        self.busy = Some("Restarting…");
        self.note = None;
        self.google_note = Some("Clearing Play Store and Play services…".into());
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_spawn(async { droidloom::clear_google_play_and_restart() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.google_busy = false;
                view.busy = None;
                match done {
                    Ok(()) => {
                        view.google_note =
                            Some("Play storage cleared. Android is restarting.".into());
                    }
                    Err(why) => {
                        view.google_note = None;
                        view.note = Some(why.into());
                    }
                }
                let _ = view.poke.try_send(());
                view.say_anew(cx);
            });
        })
        .detach();
    }

    fn choose_renderer(&mut self, choice: Renderer, cx: &mut Context<Self>) {
        if self.choosing || self.renderer.map(|now| now.choice) == Some(choice) {
            return;
        }
        self.choosing = true;
        self.note = None;
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_spawn(async move { droidloom::set_renderer(choice) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.choosing = false;
                match done {
                    Ok(state) => view.renderer = Some(state),
                    Err(why) => view.note = Some(why.into()),
                }
                view.say_anew(cx);
            });
        })
        .detach();
    }

    fn choose_driver(&mut self, driver: GamesDriver, cx: &mut Context<Self>) {
        if self.choosing || self.driver == Some(driver) {
            return;
        }
        self.choosing = true;
        self.note = None;
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_spawn(async move { droidloom::set_games_driver(driver) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.choosing = false;
                match done {
                    Ok(()) => view.driver = Some(driver),
                    Err(why) => view.note = Some(why.into()),
                }
                view.say_anew(cx);
            });
        })
        .detach();
    }

    fn choose_webcams(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.choosing || self.webcams == Some(on) {
            return;
        }
        self.choosing = true;
        self.note = None;
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_spawn(async move { droidloom::set_webcams(on) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.choosing = false;
                match done {
                    Ok(()) => view.webcams = Some(on),
                    Err(why) => {
                        view.note = Some(format!("Could not change the webcams: {why}").into());
                    }
                }
                view.say_anew(cx);
            });
        })
        .detach();
    }

    fn read_displays(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let displays = cx.background_spawn(async { displays::displays() }).await;
            let _ = this.update(cx, |view, cx| {
                if view.displays != displays {
                    view.listed = listed(&displays, &view.densities);
                    view.displays = displays;
                    view.say_anew(cx);
                }
            });
        })
        .detach();
    }

    /// Draws apps at `density` on `screen`, or on every one without a size of
    /// its own; None for a screen drops its own.
    fn choose_density(
        &mut self,
        screen: Option<SharedString>,
        density: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        if self.choosing {
            return;
        }
        self.choosing = true;
        self.note = None;
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_spawn(async move {
                    droidloom::set_density(screen.as_deref(), density)
                        .map(|()| droidloom::densities())
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.choosing = false;
                match done {
                    Ok(densities) => {
                        view.listed = listed(&view.displays, &densities);
                        view.densities = densities;
                    }
                    Err(why) => view.note = Some(format!("Could not keep the size: {why}").into()),
                }
                view.say_anew(cx);
            });
        })
        .detach();
    }

    /// Asks for a density for `screen`, starting from the one it has.
    fn type_density(
        &mut self,
        typing: Typing,
        now: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.typing = Some(typing);
        self.dpi_field.update(cx, |input, cx| {
            input.set_text(now.to_string(), cx);
            input.select_text(cx);
        });
        window.focus(&self.dpi_field.focus_handle(cx), cx);
        cx.notify();
    }

    /// The density typed, when Android takes it.
    fn typed(&self, cx: &Context<Self>) -> Option<u32> {
        let dpi = self.dpi_field.read(cx).text().trim().parse().ok()?;
        DPI.contains(&dpi).then_some(dpi)
    }

    fn take_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dpi) = self.typed(cx) else {
            return;
        };
        if let Some(typing) = self.stop_typing(window, cx) {
            self.choose_density(typing.screen, Some(f64::from(dpi) / typing.scale), cx);
        }
    }

    fn stop_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Typing> {
        window.focus(&self.focus_handle, cx);
        cx.notify();
        self.typing.take()
    }

    /// The islands above the apps in the home list: none where they have a
    /// pane of their own.
    fn above(&self) -> usize {
        if self.wide { 0 } else { HOME_ISLANDS }
    }

    /// The home list's items: the islands above the apps, then the apps'
    /// rows or one island about them.
    fn home_count(&self) -> usize {
        self.above()
            + match &self.apps {
                Apps::Read(rows) if !rows.is_empty() => rows.len(),
                Apps::None if !self.wide => 0,
                _ => 1,
            }
    }

    fn fit_list(&self) {
        keep_count(&self.list, self.home_count());
    }

    /// Draws the window again after something the status or the settings say
    /// changed. The list keeps the height it last measured for what is out
    /// of sight: told nothing, it would scroll back to an island of another
    /// height, and the rows under it would jump.
    fn say_anew(&self, cx: &mut Context<Self>) {
        self.list.remeasure_items(0..self.above());
        cx.notify();
    }

    fn change_life(&mut self, life: Life, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(match life {
            Life::Start => "Starting…",
            Life::Stop => "Stopping…",
            Life::Restart => "Restarting…",
        });
        self.note = None;
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_spawn(async move {
                    match life {
                        Life::Start => droidloom::start(),
                        Life::Stop => droidloom::stop(),
                        Life::Restart => droidloom::restart(),
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                if let Err(why) = done {
                    view.note = Some(why.into());
                }
                let _ = view.poke.try_send(());
                view.say_anew(cx);
            });
        })
        .detach();
    }

    fn open_app(&mut self, row: Row, cx: &mut Context<Self>) {
        self.note = None;
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let opened = cx
                .background_spawn(async move { droidloom::open(&row.app) })
                .await;
            if let Err(why) = opened {
                let _ = this.update(cx, |view, cx| {
                    view.note = Some(why.into());
                    view.say_anew(cx);
                });
            }
        })
        .detach();
    }

    fn show_page(&mut self, row: Row, cx: &mut Context<Self>) {
        let package = row.app.package.clone();
        self.note = None;
        self.screen = Screen::App(Box::new(Page {
            row,
            details: None,
            asking: false,
            said: None,
            confirm: None,
        }));
        self.read_details(package, cx);
        self.say_anew(cx);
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

    /// Asks the user first for what cannot be undone.
    fn ask_to(&mut self, action: Action, cx: &mut Context<Self>) {
        if let Screen::App(page) = &mut self.screen
            && !page.asking
        {
            page.confirm = Some(action);
            cx.notify();
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        if let Screen::App(page) = &mut self.screen {
            page.confirm = None;
            cx.notify();
        }
    }

    /// Takes `action` on the page's app, then reads its details again; an
    /// uninstalled app's page closes.
    fn act(&mut self, action: Action, cx: &mut Context<Self>) {
        let Screen::App(page) = &mut self.screen else {
            return;
        };
        page.confirm = None;
        if page.asking {
            return;
        }
        page.asking = true;
        page.said = None;
        let package = page.row.app.package.clone();
        self.note = None;
        self.say_anew(cx);
        cx.spawn(async move |this, cx| {
            let asked = package.clone();
            let done = cx
                .background_spawn(async move { droidloom::act(&asked, action) })
                .await;
            let _ = this.update(cx, |view, cx| {
                match done {
                    Err(why) => view.note = Some(why.into()),
                    Ok(()) if action == Action::Uninstall => {
                        if matches!(&view.screen, Screen::App(page) if page.row.app.package == package)
                        {
                            view.screen = Screen::Home;
                        }
                        if matches!(view.state, State::Ready(_)) {
                            view.read_apps(cx);
                            view.fit_list();
                        }
                        view.say_anew(cx);
                        return;
                    }
                    Ok(()) => {
                        if let Screen::App(page) = &mut view.screen
                            && page.row.app.package == package
                        {
                            page.said = said(action);
                        }
                    }
                }
                view.read_details(package, cx);
                view.say_anew(cx);
            });
        })
        .detach();
    }

    /// Denial's Back gesture and Escape: a question closes first, then an
    /// app's page goes back to the list, and the list leaves the window.
    fn back(&mut self, _: &Back, window: &mut Window, cx: &mut Context<Self>) {
        match &self.screen {
            Screen::App(page) if page.confirm.is_some() => self.dismiss(cx),
            Screen::App(_) => {
                self.screen = Screen::Home;
                self.note = None;
                self.say_anew(cx);
            }
            Screen::Home if self.typing.is_some() => {
                self.stop_typing(window, cx);
            }
            Screen::Home if self.confirm_clear_play => {
                self.confirm_clear_play = false;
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
        label: impl Into<SharedString>,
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
            .child(label.into())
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

    /// Whether Android runs, what it holds, and Start, Stop or Restart.
    fn status_island(&self, cx: &mut Context<Self>) -> Div {
        let running = matches!(self.state, State::Starting | State::Ready(_));
        let (label, life) = match (self.busy, running) {
            (Some(busy), _) => (busy, Life::Start),
            (None, true) => ("Stop", Life::Stop),
            (None, false) => ("Start", Life::Start),
        };
        let idle = self.busy.is_none();
        let mut button = self.button("start-stop", label, life == Life::Start, idle);
        if idle {
            button = button.on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.change_life(life, cx);
            }));
        }
        let restart = (running && idle).then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(self.secondary("Restart closes every Android app")),
                )
                .child(
                    self.button("restart", "Restart", false, true)
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.change_life(Life::Restart, cx);
                        })),
                )
        });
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
                            .children(self.detail.clone().map(|detail| self.secondary(detail)))
                            .children(self.figures.clone().map(|figures| self.secondary(figures))),
                    )
                    .child(button),
            )
            .children(restart)
            .children(self.note_line())
    }

    /// A choice of a few: its label, what it does, and one pill per option,
    /// the chosen one in the accent.
    fn choice<T: Copy + 'static>(
        &self,
        id: &'static str,
        (label, detail): (&'static str, &'static str),
        options: &[(&'static str, T, bool)],
        enabled: bool,
        choose: fn(&mut Self, T, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .px(px(16.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(label)
                    .child(self.secondary(detail)),
            )
            .child(self.pills(id, options, enabled, choose, cx))
    }

    fn pills<T: Copy + 'static>(
        &self,
        id: impl Into<SharedString>,
        options: &[(&'static str, T, bool)],
        enabled: bool,
        choose: impl Fn(&mut Self, T, &mut Context<Self>) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = id.into();
        let pills = options
            .iter()
            .enumerate()
            .map(|(ix, &(name, value, chosen))| {
                let pill = self
                    .button((id.clone(), ix), name, chosen, enabled)
                    .flex_1()
                    .px(px(8.));
                if enabled && !chosen {
                    let choose = choose.clone();
                    pill.on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        choose(this, value, cx);
                    }))
                } else {
                    pill
                }
            });
        div().flex().flex_wrap().gap(px(6.)).children(pills)
    }

    /// How big apps draw on `screen`, or on every one without a size of its
    /// own: the density, which opens to type another, and the sizes offered.
    fn size_row(&self, screen: Option<&Listed>, cx: &mut Context<Self>) -> Div {
        let free = !self.choosing;
        let own = screen.and_then(|screen| self.densities.outputs.get(&*screen.name).copied());
        let density = own.or(self.densities.every).unwrap_or(DENSITY);
        let sizes = SIZES.map(|(name, factor)| {
            let size = DENSITY * factor;
            (name, size, (density - size).abs() < 0.5)
        });
        let (label, detail) = match screen {
            None if self.listed.is_empty() => (
                "App size".into(),
                "How big Android apps draw on every screen. Open apps follow at once",
            ),
            None => (
                "App size".into(),
                "How big Android apps draw on every screen without a size of its own. Open apps follow at once",
            ),
            Some(screen) => (
                screen.name.clone(),
                match (own, screen.scale) {
                    (Some(_), Some(_)) => "A size of its own",
                    (Some(_), None) => "A size of its own. Not in use now",
                    (None, _) => "The size of every screen",
                },
            ),
        };
        let name = screen.map(|screen| screen.name.clone());
        let id = SharedString::from(format!("size-{}", name.as_deref().unwrap_or_default()));
        let reset = own.map(|_| {
            let name = name.clone();
            self.button((id.clone(), SIZES.len()), "Reset", false, free)
                .when(free, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.choose_density(name.clone(), None, cx);
                    }))
                })
        });
        let dpi = screen
            .map_or(Some(self.scale), |screen| screen.scale)
            .map(|scale| {
                let dpi = (density * scale).round() as u32;
                let custom = !sizes.iter().any(|&(_, _, chosen)| chosen);
                let name = name.clone();
                self.button(
                    (id.clone(), SIZES.len() + 1),
                    format!("{dpi} dpi"),
                    custom,
                    free,
                )
                .when(free, |button| {
                    button.on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let screen = name.clone();
                        this.type_density(Typing { screen, scale }, dpi, window, cx);
                    }))
                })
            });
        div()
            .px(px(16.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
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
                    .children(reset)
                    .children(dpi),
            )
            .child(self.pills(
                id,
                &sizes,
                free,
                move |this, size, cx| this.choose_density(name.clone(), Some(size), cx),
                cx,
            ))
    }

    /// The webcam switch: off until the user turns it on.
    fn webcams_row(&self, on: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let free = !self.choosing;
        div()
            .id("webcams")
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
                    .child("Webcams")
                    .child(self.secondary(
                        "Android apps may use this computer's cameras. Android still asks each app first",
                    )),
            )
            .child(self.toggle(on).when(!free, |toggle| toggle.opacity(0.4)))
            .when(free, |row| {
                row.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.choose_webcams(!on, cx)))
            })
    }

    /// Guided Google Play uncertified-device registration when Google apps run.
    fn google_registration_row(&self, cx: &mut Context<Self>) -> Div {
        let idle = !self.google_busy && self.busy.is_none();
        let (detail, controls) = match &self.google_id {
            GoogleRegistration::Ready(id) => {
                let id_for_copy = id.clone();
                let mut copy_open =
                    self.button("google-copy-open", "Copy ID & open Google", true, idle);
                if idle {
                    copy_open = copy_open.on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.copy_google_id_and_open(id_for_copy.clone(), cx);
                    }));
                }
                let mut clear_restart =
                    self.button("google-clear-restart", "Clear Play & restart", false, idle);
                if idle {
                    clear_restart = clear_restart.on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.confirm_clear_play = true;
                        cx.notify();
                    }));
                }
                (
                    "If Play Store says this device is not certified, copy this Android's ID and register it on Google's page once, then clear Play storage and restart.",
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .child(copy_open.flex_1())
                        .child(clear_restart.flex_1()),
                )
            }
            GoogleRegistration::Waiting => {
                let mut check = self.button(
                    "google-check-again",
                    if self.google_busy {
                        "Checking…"
                    } else {
                        "Check again"
                    },
                    false,
                    !self.google_busy,
                );
                if !self.google_busy {
                    check = check.on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.read_google_id(cx);
                    }));
                }
                (
                    "Google has not assigned an ID yet. Open Play Store with a working internet connection and wait a moment.",
                    div().flex().child(check),
                )
            }
            GoogleRegistration::NotApplicable => ("", div()),
        };
        div()
            .px(px(16.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child("Google Play certification")
                    .child(self.secondary(detail)),
            )
            .child(controls)
            .children(self.google_note.clone().map(|note| self.secondary(note)))
    }

    /// Droidloom's own settings: how big apps draw, how they draw, the
    /// games driver, and the webcams where braun does not serve the cameras.
    fn settings_island(&self, cx: &mut Context<Self>) -> Div {
        let free = !self.choosing;
        let ready = matches!(self.state, State::Ready(_));
        let drivers = [
            (
                "ANGLE",
                GamesDriver::Angle,
                self.driver == Some(GamesDriver::Angle),
            ),
            (
                "Mesa",
                GamesDriver::Mesa,
                self.driver == Some(GamesDriver::Mesa),
            ),
        ];
        let driver_detail = if ready {
            "The OpenGL driver games start with. Open games keep theirs until they start again"
        } else {
            "The OpenGL driver games start with, once Android runs"
        };
        let chosen = self.renderer.map(|now| now.choice);
        let renderers = [
            (
                "Automatic",
                Renderer::Automatic,
                chosen == Some(Renderer::Automatic),
            ),
            ("OpenGL", Renderer::Opengl, chosen == Some(Renderer::Opengl)),
            ("Vulkan", Renderer::Vulkan, chosen == Some(Renderer::Vulkan)),
        ];
        let renderer_detail = match self.renderer {
            _ if !ready => "How Android apps draw, once Android runs",
            Some(RendererState {
                choice: Renderer::Automatic,
                vulkan: true,
            }) => {
                "How Android apps draw. Automatic draws with Vulkan here. Open apps keep theirs until they start again"
            }
            Some(RendererState {
                choice: Renderer::Automatic,
                vulkan: false,
            }) => {
                "How Android apps draw. Automatic draws with OpenGL here. Open apps keep theirs until they start again"
            }
            _ => "How Android apps draw. Open apps keep theirs until they start again",
        };
        let mut island = island(&self.look).child(self.size_row(None, cx));
        for screen in &self.listed {
            island = island
                .child(self.separator())
                .child(self.size_row(Some(screen), cx));
        }
        island
            .child(self.separator())
            .child(self.choice(
                "driver",
                ("Games driver", driver_detail),
                &drivers,
                free && ready && self.driver.is_some(),
                Self::choose_driver,
                cx,
            ))
            .child(self.separator())
            .child(self.choice(
                "renderer",
                ("Renderer", renderer_detail),
                &renderers,
                free && ready && self.renderer.is_some(),
                Self::choose_renderer,
                cx,
            ))
            .when_some(self.webcams, |island, on| {
                island
                    .child(self.separator())
                    .child(self.webcams_row(on, cx))
            })
            .when(
                ready && !matches!(self.google_id, GoogleRegistration::NotApplicable),
                |island| {
                    island
                        .child(self.separator())
                        .child(self.google_registration_row(cx))
                },
            )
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
        let Some(ix) = ix.checked_sub(self.above()) else {
            return Item::apart(if ix == 0 {
                self.status_island(cx)
            } else {
                self.settings_island(cx)
            });
        };
        match &self.apps {
            Apps::None if self.wide => {
                Item::apart(self.apps_island("Android's apps show here once it runs".into()))
            }
            Apps::None => Item::None,
            Apps::Reading => Item::apart(self.apps_island("Reading Android's apps…".into())),
            Apps::Failed(why) => Item::apart(self.apps_island(why.clone())),
            Apps::Read(rows) if rows.is_empty() => {
                Item::apart(self.apps_island("Android has no apps to open".into()))
            }
            Apps::Read(rows) => match rows.get(ix) {
                Some(row) => Item::row(
                    Segment::at(ix, rows.len()),
                    Some(ROW_TEXT),
                    self.app_row(ix, row, cx),
                ),
                None => Item::None,
            },
        }
    }

    /// The list, no wider than the column: its rows take their island's
    /// width from it. In a wide window the status and the settings are a
    /// column of their own beside it.
    fn home(&self, cx: &mut Context<Self>) -> AnyElement {
        let list = island_list(
            &self.list,
            &self.look,
            self.status_top + INSET + content_top(),
            content_bottom(0.0, 0.0, 0.0),
            cx,
            |this, ix, _, cx| this.home_item(ix, cx),
        );
        let column = |content: AnyElement| {
            div()
                .h_full()
                .flex_1()
                .min_w_0()
                .max_w(px(COLUMN + 2.0 * CONTENT_EDGE))
                .child(content)
        };
        div()
            .size_full()
            .flex()
            .justify_center()
            .when(self.wide, |panes| {
                let islands = vec![self.status_island(cx), self.settings_island(cx)];
                panes.child(column(self.scrolling("android", islands)))
            })
            .child(column(list.into_any_element()))
            .into_any_element()
    }

    /// A screen of a few islands, or a pane of one: they scroll together.
    fn scrolling(&self, id: &'static str, islands: Vec<Div>) -> AnyElement {
        div()
            .cull_offscreen()
            // Nothing in it follows the scroll: the last frame, moved.
            .replay_scroll(|_, _, _| false)
            .id(id)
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
                    .child(self.secondary(version))
                    .children(
                        details
                            .filter(|_| ready)
                            .and_then(installed)
                            .map(|when| self.secondary(when)),
                    ),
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
        if let Some(details) = details.filter(|_| ready) {
            islands.push(self.storage_island(details, live, cx));
            islands.push(self.more_island(page, details, live, cx));
        }
        if let Some(note) = self.note_line() {
            islands.push(island(&self.look).p(px(16.)).child(note));
        }
        self.scrolling("page", islands)
    }

    /// A line of a figure: its label and its value.
    fn figure(&self, label: &'static str, value: SharedString) -> Div {
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .px(px(16.))
            .py(px(10.))
            .child(div().flex_1().min_w_0().child(label))
            .child(self.secondary(value))
    }

    /// What the app takes, and Clear cache and Clear data.
    fn storage_island(&self, details: &Details, live: bool, cx: &mut Context<Self>) -> Div {
        let total = details.app_bytes + details.data_bytes + details.cache_bytes;
        let mut clear_cache = self.button(
            "clear-cache",
            "Clear cache",
            false,
            live && details.cache_bytes > 0,
        );
        if live && details.cache_bytes > 0 {
            clear_cache = clear_cache.on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.act(Action::ClearCache, cx);
            }));
        }
        let mut clear_data = self.button("clear-data", "Clear data", false, live);
        if live {
            clear_data = clear_data.on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.ask_to(Action::ClearData, cx);
            }));
        }
        island(&self.look)
            .pt(px(6.))
            .child(self.figure("App", bytes(details.app_bytes)))
            .child(self.figure("Data", bytes(details.data_bytes)))
            .child(self.figure("Cache", bytes(details.cache_bytes)))
            .child(self.separator())
            .child(
                self.figure("Total", bytes(total))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                div()
                    .px(px(16.))
                    .pt(px(4.))
                    .pb(px(16.))
                    .flex()
                    .gap(px(8.))
                    .child(clear_cache.flex_1())
                    .child(clear_data.flex_1()),
            )
    }

    /// An action on its own row: its label and what it does. One that
    /// cannot be undone is in the error color and asks first.
    fn action_row(
        &self,
        id: &'static str,
        label: &'static str,
        detail: &'static str,
        action: Action,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let danger = matches!(action, Action::Uninstall | Action::ClearData);
        let label_color = if danger {
            self.look.palette.error
        } else {
            self.look.palette.foreground
        };
        let row = div()
            .id(id)
            .flex()
            .flex_col()
            .gap(px(2.))
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .text_color(solid(label_color))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(label),
            )
            .child(self.secondary(detail));
        if enabled {
            row.cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if danger {
                        this.ask_to(action, cx);
                    } else {
                        this.act(action, cx);
                    }
                }))
        } else {
            row.opacity(0.4)
        }
    }

    /// Force stop, Android's own App info, and Uninstall.
    fn more_island(
        &self,
        page: &Page,
        details: &Details,
        live: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let more = island(&self.look)
            .child(self.action_row(
                "force-stop",
                "Force stop",
                "Stops all of its processes now",
                Action::Stop,
                live,
                cx,
            ))
            .child(self.separator())
            .child(self.action_row(
                "app-info",
                "Android's app info",
                "Opens Android's own page for it, with its permissions and notifications",
                Action::Settings,
                live,
                cx,
            ));
        let more = if details.system {
            more
        } else {
            more.child(self.separator()).child(self.action_row(
                "uninstall",
                "Uninstall",
                "Removes it and all of its data from Android",
                Action::Uninstall,
                live,
                cx,
            ))
        };
        more.children(
            page.said
                .clone()
                .map(|said| div().px(px(16.)).pb(px(12.)).child(self.secondary(said))),
        )
    }

    /// The question before what cannot be undone, over a dimmed window.
    fn dialog(&self, page: &Page, action: Action, cx: &mut Context<Self>) -> AnyElement {
        let (title, body, confirm) = match action {
            Action::Uninstall => (
                format!("Uninstall {}?", page.row.name),
                "It goes from Android with all of its data. Installing it again starts afresh.",
                "Uninstall",
            ),
            _ => (
                format!("Clear the data of {}?", page.row.name),
                "Its files, settings, accounts and databases are deleted, as if it were \
                 newly installed.",
                "Clear data",
            ),
        };
        let buttons = div()
            .flex()
            .gap(px(8.))
            .child(
                self.button("dialog-cancel", "Cancel", false, true)
                    .flex_1()
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.dismiss(cx);
                    })),
            )
            .child(
                self.button("dialog-confirm", confirm, true, true)
                    .flex_1()
                    .bg(solid(self.look.palette.error))
                    .text_color(solid(0xffffff))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.act(action, cx);
                    })),
            );
        modal_layer(DIM_ALPHA)
            .id("dialog-dim")
            .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx)))
            .flex()
            .items_center()
            .justify_center()
            .px(px(CONTENT_EDGE))
            .child(
                modal_island(&self.look)
                    .id("dialog")
                    // A tap on the dialog itself keeps it.
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .w_full()
                    .max_w(px(420.))
                    .p(px(20.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(relative(1.25))
                            .child(title),
                    )
                    .child(self.secondary(body))
                    .child(buttons),
            )
            .into_any_element()
    }

    /// Confirmation before clearing Play Store and Play services storage.
    fn clear_play_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let buttons = div()
            .flex()
            .gap(px(8.))
            .child(
                self.button("clear-play-cancel", "Cancel", false, true)
                    .flex_1()
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.confirm_clear_play = false;
                        cx.notify();
                    })),
            )
            .child(
                self.button("clear-play-confirm", "Clear & restart", true, true)
                    .flex_1()
                    .bg(solid(self.look.palette.error))
                    .text_color(solid(0xffffff))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.clear_play_and_restart(cx);
                    })),
            );
        modal_layer(DIM_ALPHA)
            .id("clear-play-dim")
            .on_click(cx.listener(|this, _, _, cx| {
                this.confirm_clear_play = false;
                cx.notify();
            }))
            .flex()
            .items_center()
            .justify_center()
            .px(px(CONTENT_EDGE))
            .child(
                modal_island(&self.look)
                    .id("clear-play-dialog")
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .w_full()
                    .max_w(px(420.))
                    .p(px(20.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(relative(1.25))
                            .child("Clear Play Store and Play services?"),
                    )
                    .child(self.secondary(
                        "Clears only Google Play Store and Google Play services storage so they \
                         pick up your Google registration, then restarts Android. Your other apps \
                         and data stay.",
                    ))
                    .child(buttons),
            )
            .into_any_element()
    }

    /// Asks for a density to draw apps at.
    fn density_dialog(&self, typing: &Typing, cx: &mut Context<Self>) -> AnyElement {
        let (least, most) = (DPI.start(), DPI.end());
        let body = if typing.screen.is_none() && !self.listed.is_empty() {
            format!(
                "Enter a density from {least} to {most} dpi for this screen. \
                 The others draw apps at the same size."
            )
        } else {
            format!("Enter a density from {least} to {most} dpi.")
        };
        let ready = self.typed(cx).is_some();
        let buttons = div()
            .flex()
            .gap(px(8.))
            .child(
                self.button("density-cancel", "Cancel", false, true)
                    .flex_1()
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.stop_typing(window, cx);
                    })),
            )
            .child(
                self.button("density-set", "Set", true, ready)
                    .flex_1()
                    .when(ready, |button| {
                        button.on_click(cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.take_typed(window, cx);
                        }))
                    }),
            );
        modal_layer(DIM_ALPHA)
            .id("density-dim")
            .on_click(cx.listener(|this, _, window, cx| {
                this.stop_typing(window, cx);
            }))
            .flex()
            .items_center()
            .justify_center()
            .px(px(CONTENT_EDGE))
            .child(
                modal_island(&self.look)
                    .id("density-dialog")
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .w_full()
                    .max_w(px(420.))
                    .p(px(20.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(relative(1.25))
                            .child("Custom size"),
                    )
                    .child(self.secondary(body))
                    .child(
                        press_anywhere(div(), &self.dpi_field)
                            .h(px(TOUCH))
                            .px(px(14.))
                            .flex()
                            .items_center()
                            .rounded(control_radius(&self.look))
                            .bg(control_fill(&self.look))
                            .child(div().flex_1().min_w_0().child(self.dpi_field.clone())),
                    )
                    .child(buttons),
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

/// The screens to show a size for beside every screen's: `displays` when
/// there are several, and those with a density of their own, in use or not.
fn listed(displays: &[Display], densities: &Densities) -> Vec<Listed> {
    let mut screens: BTreeMap<&str, Option<f64>> = densities
        .outputs
        .keys()
        .map(|name| (name.as_str(), None))
        .collect();
    for display in displays {
        if displays.len() > 1 || screens.contains_key(display.name.as_str()) {
            screens.insert(&display.name, Some(display.scale));
        }
    }
    screens
        .into_iter()
        .map(|(name, scale)| Listed {
            name: name.to_owned().into(),
            scale,
        })
        .collect()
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

/// How long Android runs, and what it holds, in one line.
fn say_figures(figures: Figures) -> Option<SharedString> {
    let mut parts = Vec::new();
    if let Some(up) = figures.up {
        parts.push(format!("Up {}", duration(up)));
    }
    if let Some(boot) = figures.boot {
        parts.push(format!("booted in {:.1} s", boot.as_secs_f64()));
    }
    if let Some(memory) = figures.memory {
        parts.push(format!("{} memory", bytes(memory)));
    }
    match figures.app_processes {
        Some(1) => parts.push("1 app running".to_owned()),
        Some(apps) => parts.push(format!("{apps} apps running")),
        None => {}
    }
    (!parts.is_empty()).then(|| parts.join(" · ").into())
}

fn duration(time: Duration) -> String {
    let minutes = time.as_secs() / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) if minutes == 0 => "less than a minute".to_owned(),
        (0, 0) => format!("{minutes} min"),
        (0, _) => format!("{hours} h {minutes} min"),
        _ => format!("{days} d {hours} h"),
    }
}

/// Bytes as Android counts them, in thousands.
fn bytes(count: u64) -> SharedString {
    const UNITS: [&str; 4] = ["kB", "MB", "GB", "TB"];
    if count < 1000 {
        return format!("{count} B").into();
    }
    let mut value = count as f64 / 1000.0;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    let digits = if value < 10.0 { 1 } else { 0 };
    format!("{value:.digits$} {}", UNITS[unit]).into()
}

/// When the app came, and when it last changed.
fn installed(details: &Details) -> Option<SharedString> {
    let installed = day(details.installed_ms)?;
    match day(details.updated_ms) {
        Some(updated) if updated != installed => {
            Some(format!("Installed {installed}, updated {updated}").into())
        }
        _ => Some(format!("Installed {installed}").into()),
    }
}

/// The day of `ms` since the epoch, in UTC.
fn day(ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    // Howard Hinnant's days-to-civil.
    let days = ms.div_euclid(86_400_000) + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days - era * 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    Some(format!("{year}-{month:02}-{day:02}"))
}

/// What an action did, when the page shows nothing of it.
fn said(action: Action) -> Option<SharedString> {
    match action {
        Action::Stop => Some("Stopped".into()),
        Action::ClearData => Some("Its data is cleared".into()),
        _ => None,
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let wide = f32::from(window.viewport_size().width) >= TWO_PANES;
        if wide != self.wide {
            self.wide = wide;
            self.fit_list();
        }
        // The window's own zoom is no scale of the screen's.
        self.scale = displays::in_120ths(f64::from(window.scale_factor() / window.zoom()));
        let (content, dialog) = match &self.screen {
            Screen::Home => (
                self.home(cx),
                match &self.typing {
                    Some(typing) => Some(self.density_dialog(typing, cx)),
                    None => self.confirm_clear_play.then(|| self.clear_play_dialog(cx)),
                },
            ),
            Screen::App(page) => (
                self.page(page, cx),
                page.confirm.map(|action| self.dialog(page, action, cx)),
            ),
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
            .children(dialog)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_read_in_utc() {
        assert_eq!(day(0), None);
        assert_eq!(day(1), Some("1970-01-01".to_owned()));
        assert_eq!(day(951_782_400_000), Some("2000-02-29".to_owned()));
        assert_eq!(day(1_797_811_200_000), Some("2026-12-21".to_owned()));
    }

    #[test]
    fn screens_are_listed_beside_others_or_with_a_size_of_their_own() {
        let display = |name: &str, scale| Display {
            name: name.into(),
            scale,
        };
        let row = |name: &'static str, scale| Listed {
            name: name.into(),
            scale,
        };
        let own = |name: &str| Densities {
            every: Some(230.0),
            outputs: [(name.to_owned(), 140.0)].into(),
        };
        let one = [display("DSI-1", 2.0)];
        let two = [display("DSI-2", 2.0), display("DSI-1", 1.5)];
        assert_eq!(listed(&one, &Densities::default()), []);
        assert_eq!(listed(&one, &own("DSI-1")), [row("DSI-1", Some(2.0))]);
        assert_eq!(listed(&one, &own("DP-1")), [row("DP-1", None)]);
        assert_eq!(
            listed(&two, &own("DSI-1")),
            [row("DSI-1", Some(1.5)), row("DSI-2", Some(2.0))]
        );
    }

    #[test]
    fn bytes_read_as_android_counts_them() {
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1_500), "1.5 kB");
        assert_eq!(bytes(340_000_000), "340 MB");
        assert_eq!(bytes(2_345_000_000), "2.3 GB");
    }

    #[test]
    fn figures_make_one_line() {
        assert_eq!(say_figures(Figures::default()), None);
        let line = say_figures(Figures {
            up: Some(Duration::from_secs(3_900)),
            boot: Some(Duration::from_millis(8_420)),
            memory: Some(2_100_000_000),
            app_processes: Some(1),
        });
        assert_eq!(
            line.as_deref(),
            Some("Up 1 h 5 min · booted in 8.4 s · 2.1 GB memory · 1 app running")
        );
    }
}
